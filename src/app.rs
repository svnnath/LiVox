//! UI and recording lifecycle.
//!
//! The layout follows OBS Studio (preview on top; Scenes, Sources, Audio Mixer and Controls
//! docks below; status bar; Settings dialog) and its Spanish wording, so OBS users find
//! everything where they expect it. Its look is its own ("The Control Room", in `theme` and
//! DESIGN.md). Scenes and their layers are in `scene_ui`.

mod audio_ui;
mod font_ui;
mod output_ui;
mod phone_pro_ui;
mod phone_ui;
mod profile_ui;
mod scene_ui;
mod search_combo;
mod stream_ui;
mod theme;
mod tiktok_ui;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Button, Color32, ComboBox, CornerRadius, FontId, Layout, Margin, Rect, RichText, Sense,
    Stroke, TextureHandle, TextureOptions, Vec2, pos2, vec2,
};

use crate::audio::{self, Device, Input, InputKind, METER_FLOOR, Mixer};
use crate::camera::{self, Camera, CameraConfig, CameraDevice, CameraFrame, PixelRect, Place};
use crate::capture::{self, EncodingProfile, RecordConfig, Session, SessionOptions, Source, SourceId, VideoChoice};
use crate::platform::encoder::{Encoder, PendingFile};
use crate::config::{Config, HOTKEY_ACTIONS, Hotkeys, MAX_VOLUME, PreviewTab, Quality, RateControl, Region, Resolution, SECONDS_MOVE_UP, StreamConfig, StreamService, TargetCanvas, VideoCodec, WindowPlace};
use crate::hotkeys::{self, Binding, GlobalHotkeys};
use crate::i18n::{self, Language, tr};
use crate::rtmp::{StreamClient, StreamConnectionState, StreamHealth, StreamMeta, parse_rtmp_url};
use crate::tiktok::{self, Event as TikTokEvent, Room as TikTokRoom, Stage as TikTokStage};
use crate::tray::{Tray, TrayCommand, TrayState};
use crate::update::{self, Release};
use audio_ui::{ChannelId, ChannelMeter};
use scene_ui::{SCENE_HOTKEY_IDS, SceneUi};
use stream_ui::{LiveTarget, StreamUi, end_vertical};
use theme::*;

const DOCK_HEIGHT: f32 = 256.0;
/// Widest the update dialog gets, in points; its texts wrap within it.
const MAX_DIALOG_WIDTH: f32 = 440.0;

#[derive(Clone, Copy)]
enum Action {
    ToggleRecording,
    TogglePause,
    ToggleReplay,
    SaveReplay,
    Screenshot,
    ToggleMicMute,
    /// A push-to-talk hotkey (the first or second combination) went down (`true`) or up.
    Talk(usize, bool),
    ToggleStream,
    /// Switch to scene n (from 0).
    Scene(usize),
}

/// What each action with hotkeys is, in the order of `Hotkeys::slots`: its name, what it does,
/// and the ids of its first and second combination (the Linux desktop keeps shortcuts by id).
fn hotkey_actions() -> [(&'static str, Action, [&'static str; 2]); HOTKEY_ACTIONS] {
    [
        (tr!("Iniciar / Detener Grabación", "Start / Stop Recording"), Action::ToggleRecording, ["record", "record-2"]),
        (tr!("Pausar / Reanudar Grabación", "Pause / Resume Recording"), Action::TogglePause, ["pause", "pause-2"]),
        (tr!("Iniciar / Detener búfer de repetición", "Start / Stop Replay Buffer"), Action::ToggleReplay, ["replay", "replay-2"]),
        (tr!("Guardar repetición", "Save Replay"), Action::SaveReplay, ["save-replay", "save-replay-2"]),
        (tr!("Hacer captura de pantalla", "Take Screenshot"), Action::Screenshot, ["screenshot", "screenshot-2"]),
        (tr!("Silenciar / Activar Mic/Aux", "Mute / Unmute Mic/Aux"), Action::ToggleMicMute, ["mute-mic", "mute-mic-2"]),
        (tr!("Pulsar para hablar Mic/Aux", "Push-to-Talk Mic/Aux"), Action::Talk(0, false), [hotkeys::PUSH_TO_TALK, hotkeys::PUSH_TO_TALK_2]),
        (tr!("Iniciar / Detener transmisión", "Start / Stop Streaming"), Action::ToggleStream, ["stream", "stream-2"]),
    ]
}

/// The hotkeys to register, and what each does. A combination given twice (by hand in
/// settings.json) is registered once: the second registration would fail.
fn hotkey_bindings(hotkeys: &Hotkeys) -> (Vec<Binding>, Vec<Action>) {
    let mut bindings: Vec<Binding> = Vec::new();
    let mut actions = Vec::new();
    for ((name, action, ids), texts) in hotkey_actions().into_iter().zip(hotkeys.slots()) {
        for (n, text) in texts.into_iter().enumerate() {
            let Some(text) = text.clone() else { continue };
            if bindings.iter().any(|b| b.text == text) {
                continue;
            }
            let description = if n == 0 { name.to_owned() } else { format!("{name} (2)") };
            bindings.push(Binding { id: ids[n], description, text });
            actions.push(match action {
                Action::Talk(_, down) => Action::Talk(n, down),
                action => action,
            });
        }
    }
    for (n, text) in hotkeys.scenes.iter().take(SCENE_HOTKEY_IDS.len()).enumerate() {
        let Some(text) = text.clone() else { continue };
        if bindings.iter().any(|b| b.text == text) {
            continue;
        }
        let description = tr!("Cambiar a la escena {}", "Switch to Scene {}", n + 1);
        bindings.push(Binding { id: SCENE_HOTKEY_IDS[n], description, text });
        actions.push(Action::Scene(n));
    }
    (bindings, actions)
}

/// The indexes of the push-to-talk hotkeys that were registered. With none, push-to-talk stays off:
/// it would keep Mic/Aux silent for good.
fn registered_talks(bindings: &[Binding], actions: &[Action], failed: &[String]) -> Vec<usize> {
    let talks = bindings.iter().zip(actions).enumerate();
    talks.filter(|(_, (binding, action))| matches!(action, Action::Talk(..)) && !failed.contains(&binding.text)).map(|(i, _)| i).collect()
}

/// The notice for a hotkey that started or stopped the recording or the replay buffer, from
/// whether each ran before and after it: its text, and whether something started.
fn hotkey_notice(before: (bool, bool), after: (bool, bool)) -> Option<(&'static str, bool)> {
    match (before, after) {
        ((false, _), (true, _)) => Some((tr!("Grabación iniciada", "Recording started"), true)),
        ((true, _), (false, _)) => Some((tr!("Grabación detenida", "Recording stopped"), false)),
        ((_, false), (_, true)) => Some((tr!("Búfer de repetición iniciado", "Replay buffer started"), true)),
        ((_, true), (_, false)) => Some((tr!("Búfer de repetición detenido", "Replay buffer stopped"), false)),
        _ => None,
    }
}

/// What a bound hotkey asks for when it goes down or up: push-to-talk acts on both, the others
/// only when pressed.
fn hotkey_action(bound: Action, down: bool) -> Option<Action> {
    match bound {
        Action::Talk(n, _) => Some(Action::Talk(n, down)),
        action => down.then_some(action),
    }
}

enum RecState {
    Idle,
    /// Capturing and encoding, for a recording, the replay buffer, a live stream, or any combination.
    Active {
        /// Boxed: the session is large, and `RecState` is mostly `Idle`.
        session: Box<Session>,
        mixer: Option<Mixer>,
        recording: Option<Recording>,
        replay: bool,
        stream: Option<StreamClient>,
        /// The other stream targets of this live (multistreaming), each failing on its own.
        extras: Vec<LiveTarget>,
        /// The encoder settings the session runs with, whichever output started it.
        encoding: EncodingProfile,
        /// A vertical encoder runs for this stream (its canvas is then drawn on any tab).
        vertical_live: bool,
    },
    /// The last output was stopped and the recording is being written out.
    Saving(Receiver<Result<PathBuf, String>>),
}

/// A recording in progress (the session may also be running for the replay buffer).
struct Recording;

/// Updating this copy with the new release's installer (Windows, installed copies only).
#[cfg_attr(not(windows), allow(dead_code))]
enum Updating {
    No,
    /// The installer is being downloaded and checked; then LiVox closes to run it.
    Downloading(Receiver<Result<PathBuf, String>>),
    /// Why it could not be done; the dialog then links to the website instead.
    Failed(String),
}

struct UpdateCheck {
    result: Receiver<Result<Option<Release>, String>>,
    /// A requested check reports its outcome and ignores “Don't remind me”.
    manual: bool,
}

struct Status {
    text: String,
    file: Option<PathBuf>,
    error: bool,
    /// `file` is a recording (or a part of one) just saved: upscaled next, if that is on.
    recording: bool,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum SettingsPage {
    General,
    Stream,
    Output,
    Audio,
    Video,
    Hotkeys,
}

/// What the TikTok block in Settings asks for after the frame is drawn.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TikTokAction {
    Login,
    Cancel,
}

/// A TikTok login and room creation, or the last result of one.
#[derive(Default)]
enum TikTokState {
    #[default]
    Idle,
    Working { stage: TikTokStage },
    Ready { room: TikTokRoom, at: Instant },
    Failed(String),
}


/// The TikTok block's texts, computed before the settings dialog borrows the app.
struct TikTokView {
    busy: bool,
    ready: bool,
    error: bool,
    status: String,
    detail: String,
}

/// The Settings dialog edits a copy; tr!("Aceptar", "OK") applies it, tr!("Cancelar", "Cancel") discards it.
struct SettingsDialog {
    draft: Config,
    page: SettingsPage,
    /// The hotkey row waiting for a key combination.
    capturing: Option<usize>,
    show_stream_key: bool,
    /// The size of what is captured now, for the actual output size and bitrate the settings
    /// would give.
    source: Option<(u32, u32)>,
}

/// The video bitrate a session is set to instead of its quality's, bits a second: the stream's
/// with its settings, else the recording's own if one is set.
fn recording_bitrate(config: &Config, stream_settings: bool) -> Option<u32> {
    if stream_settings { Some(config.stream.video_bitrate_kbps * 1000) } else { config.recording_bitrate_kbps.map(|k| k * 1000) }
}

/// The webcam overlay being dragged on the preview.
struct CameraDrag {
    /// Where it was when the drag started (pixels of the recorded area).
    from: PixelRect,
    /// By its corner: resizing it rather than moving it.
    resize: bool,
    /// How far the pointer has gone, in points.
    moved: egui::Vec2,
}

impl CameraDrag {
    /// Where the overlay goes for the pointer `moved` that far (pixels) on an `area`-sized picture.
    fn place(&self, area: (u32, u32), moved: egui::Vec2) -> Place {
        let (x, y, w, h) = (self.from.0 as f32, self.from.1 as f32, self.from.2 as f32, self.from.3 as f32);
        if self.resize {
            // The corner follows the pointer, the camera keeping its aspect and its top left.
            let width = (w + (moved.x + moved.y * w / h) / 2.0).max(1.0);
            Place::at(area, (x, y), (width, width * h / w))
        } else {
            Place::at(area, (x + moved.x, y + moved.y), (w, h))
        }
    }
}

/// Process CPU usage as a share of all cores, like the OBS status bar.
struct CpuMeter {
    last: Option<(Instant, u64)>,
    percent: f64,
}

/// A running session's encoder settings that a stream must not be sent with as they are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StreamConflict {
    video_kbps: u32,
    cbr: bool,
    keyframe_secs: u32,
    /// The session's codec: anything but H.264 cannot be streamed at all.
    codec: VideoCodec,
}

/// A question asked before acting on Start / Stop Streaming.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Confirm {
    StartStream,
    StopStream,
    /// The recording or replay buffer runs with settings unfit for streaming: restart them with
    /// the stream's?
    StreamConflict(StreamConflict),
}

/// Peaks of Mic/Aux above this (-30 dBFS), before its gain, are taken for speech.
const TALK_PEAK: f32 = 0.0316;
/// Speech for this long while muted shows the warning...
const TALK_FOR: Duration = Duration::from_millis(300);
/// ...counting pauses between words up to this long as part of it...
const TALK_GAP: Duration = Duration::from_millis(400);
/// ...and the warning stays this long after the last of it.
const TALK_HOLD: Duration = Duration::from_secs(2);

/// Tells when Mic/Aux, muted by hand, keeps picking up a voice: the user forgot to unmute.
#[derive(Default)]
struct TalkWhileMuted {
    since: Option<Instant>,
    last_loud: Option<Instant>,
    shown_until: Option<Instant>,
}

impl TalkWhileMuted {
    /// With the mic muted and watched (`eligible`) and its raw `peak` now, whether to warn.
    fn update(&mut self, eligible: bool, peak: f32, now: Instant) -> bool {
        if !eligible {
            *self = Self::default();
            return false;
        }
        if peak >= TALK_PEAK {
            self.since.get_or_insert(now);
            self.last_loud = Some(now);
        } else if self.last_loud.is_none_or(|at| now.duration_since(at) > TALK_GAP) {
            self.since = None;
        }
        if let (Some(since), Some(last)) = (self.since, self.last_loud)
            && last.duration_since(since) >= TALK_FOR
        {
            self.shown_until = Some(last + TALK_HOLD);
        }
        self.shown_until.is_some_and(|until| now < until)
    }
}

/// How often the free space of the recording path is looked at.
const DISK_POLL: Duration = Duration::from_secs(7);

/// Figures for the status bar, taken in `poll` at their own pace rather than at every frame.
#[derive(Default)]
struct Telemetry {
    /// Frames encoded when last counted, and the output rate since.
    fps_sample: Option<(Instant, u64)>,
    fps: Option<f64>,
    encoder: Option<String>,
    /// Free space where recordings go, found on another thread (a network drive may be slow).
    disk_free: Arc<Mutex<Option<u64>>>,
    disk_busy: Arc<AtomicBool>,
    disk_checked: Option<(Instant, PathBuf)>,
    talk: TalkWhileMuted,
    mic_warning: bool,
    /// Memory this process uses, looked at once a second.
    memory: Option<u64>,
}

pub struct App {
    config: Config,
    sources: Vec<Source>,
    selected: Option<SourceId>,
    system_devices: Vec<Device>,
    mic_devices: Vec<Device>,
    preview: Option<Session>,
    rec: RecState,
    system: Option<Input>,
    mic: Option<Input>,
    /// Application Audio Capture, when its application is running.
    /// The applications captured on their own that are running, by executable.
    app_inputs: Vec<(String, Input)>,
    /// Plays the monitored channels; only while some channel is monitored.
    monitor: Option<audio::Monitor>,
    /// Windows' default output device, to tell whether monitoring plays where desktop audio
    /// records (refreshed with the devices).
    default_output: Option<String>,
    /// The channel whose Audio Filters window is open.
    audio_filters: Option<ChannelId>,
    audio_apps: Vec<capture::AudioApp>,
    cameras: Vec<CameraDevice>,
    camera: Option<Camera>,
    camera_texture: Option<TextureHandle>,
    camera_seq: Option<u64>,
    /// The settings as last saved, and when they were last compared with them.
    saved_settings: String,
    settings_checked: Instant,
    /// The error OK in Settings showed when the file could not be written, until a retry saves it.
    settings_error: Option<String>,
    /// The camera stopping by itself has been dealt with (see `camera_ended`).
    camera_ended_shown: bool,
    /// The mixer's meters, one per channel row (Desktop, Mic/Aux, then the applications).
    meters: Vec<ChannelMeter>,
    meter_last: Instant,
    /// For audio inputs to wake the UI when they start to make sound.
    ctx: egui::Context,
    /// When the window was last drawn, to tell when it is not shown (see `preview_hidden`).
    last_drawn: Instant,
    texture: Option<TextureHandle>,
    texture_seq: Option<u64>,
    /// The selected window was closed: until when a new one of the same name is looked for, and
    /// when next.
    window_gone: Option<(Instant, Instant)>,
    /// Choosing a region on the preview, and the drag in progress (start, end).
    picking_region: bool,
    /// Whether the last pass made no preview pictures (window hidden or preview disabled).
    preview_was_off: bool,
    region_drag: Option<(egui::Pos2, egui::Pos2)>,
    /// The webcam overlay being dragged on the preview (see `CameraDrag`).
    camera_drag: Option<CameraDrag>,
    status: Option<Status>,
    settings: Option<SettingsDialog>,
    cpu: CpuMeter,
    actions: Arc<Mutex<Vec<Action>>>,
    hotkeys: Option<GlobalHotkeys>,
    /// The global hotkeys are registered (see `sync_hotkeys`).
    hotkeys_bound: bool,
    /// The action of each bound hotkey, by index, shared with the hotkey handler.
    bound_actions: Arc<Mutex<Vec<Action>>>,
    /// A push-to-talk hotkey is registered: Mic/Aux is heard only while it is held.
    push_to_talk: bool,
    /// Each push-to-talk hotkey (first and second combination) is held.
    talking: [bool; 2],
    /// The indexes, among the bound hotkeys, of the push-to-talk ones that were registered.
    talk_bindings: Vec<usize>,
    /// The main window, for excluding it from capture.
    native_window: Option<isize>,
    /// Whether the window is currently kept out of screen captures: the setting is on and a
    /// recording, the replay buffer or a stream is running. While idle it is left in captures,
    /// so screenshots of LiVox show the window instead of a see-through hole.
    capture_excluded: bool,
    /// Where the window is, kept as it moves and saved when LiVox closes.
    window_place: Option<WindowPlace>,
    tray: Option<Tray>,
    tray_commands: Arc<Mutex<Vec<TrayCommand>>>,
    /// Minimized to the tray.
    hidden: bool,
    /// A newer release, once an update check has answered.
    update: Option<Release>,
    update_check: Option<UpdateCheck>,
    /// The dialog telling of `update` is open.
    update_dialog: bool,
    updating: Updating,
    /// Files being written in the background (a stopped recording, a replay).
    jobs: Vec<JoinHandle<Status>>,
    /// Recordings upscaled after they are saved (Settings › Output), one at a time.
    upscaler: crate::upscale::Upscaler,
    /// Output files named this run, which may not exist yet.
    named: HashSet<PathBuf>,
    /// The TikTok login window, while it is open.
    tiktok_job: Option<tiktok::Job>,
    /// The TikTok room being closed after the stream stops.
    tiktok_end: Option<tiktok::EndJob>,
    /// The id of the TikTok room the last sign-in created, for its viewer count.
    tiktok_room: Option<String>,
    /// TikTok's viewer count, asked for while streaming to that room.
    tiktok_viewers: Option<tiktok::ViewerWatch>,
    tiktok_state: TikTokState,
    /// TikTok's LIVE topics and games, and reading them.
    tiktok_ui: tiktok_ui::TikTokUi,
    /// The Profile menu's dialogs.
    profile_ui: profile_ui::ProfileUi,
    /// The Font Browser of text layers.
    font_ui: font_ui::FontUi,
    /// Start streaming as soon as the TikTok login supplies a key.
    tiktok_then_stream: bool,
    /// The question open about Start / Stop Streaming.
    confirm: Option<Confirm>,
    /// After a restart for streaming: whether to start the recording and the replay buffer
    /// again (with the stream's settings), once the old session is saved.
    restart_outputs: Option<(bool, bool)>,
    telemetry: Telemetry,
    scene_ui: SceneUi,
    /// Phone Mirroring's receiver, its Phone Audio channel and its window.
    phone: phone_ui::PhoneUi,
    /// Multistreaming, the stream delay, auto-record and the Stats window.
    stream_ui: StreamUi,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, mut config: Config) -> Self {
        // A TikTok key belongs to one live and dies with it, so a key carried over from the
        // last run would only be rejected. Signing in again fetches a fresh one.
        if config.stream.service == StreamService::TikTokLive && !config.stream.key.is_empty() {
            config.stream.key.clear();
            let _ = config.save();
        }
        // In the background: otherwise the first recording would start more than a second late.
        #[cfg(windows)]
        crate::platform::encoder::list_hardware_encoders_early();
        // Fonts downloaded or imported for text layers, private to this process, before any text
        // is drawn.
        crate::fonts::load_installed();
        apply_theme(&cc.egui_ctx, config.theme);
        let font_warning = apply_language(&cc.egui_ctx, config.language, crate::platform::sys::cjk_font);
        let actions = Arc::new(Mutex::new(Vec::new()));
        let bound_actions: Arc<Mutex<Vec<Action>>> = Arc::default();
        let on_key = {
            let (actions, bound, ctx) = (actions.clone(), bound_actions.clone(), cc.egui_ctx.clone());
            move |index: usize, down: bool| {
                if let Some(action) = bound.lock().unwrap().get(index).and_then(|&bound| hotkey_action(bound, down)) {
                    actions.lock().unwrap().push(action);
                    ctx.request_repaint();
                }
            }
        };
        let (hotkeys, hotkey_error) = match GlobalHotkeys::new(on_key) {
            Ok(hotkeys) => (Some(hotkeys), None),
            Err(e) => (None, Some(e)),
        };

        let mut app = Self {
            system: None,
            mic: None,
            app_inputs: Vec::new(),
            monitor: None,
            default_output: None,
            audio_filters: None,
            audio_apps: Vec::new(),
            cameras: Vec::new(),
            camera: None,
            camera_texture: None,
            camera_seq: None,
            saved_settings: serde_json::to_string(&config).unwrap_or_default(),
            settings_checked: Instant::now(),
            settings_error: None,
            camera_ended_shown: false,
            config,
            sources: Vec::new(),
            selected: None,
            system_devices: Vec::new(),
            mic_devices: Vec::new(),
            preview: None,
            rec: RecState::Idle,
            meters: Vec::new(),
            meter_last: Instant::now(),
            ctx: cc.egui_ctx.clone(),
            last_drawn: Instant::now(),
            texture: None,
            texture_seq: None,
            window_gone: None,
            picking_region: false,
            preview_was_off: false,
            region_drag: None,
            camera_drag: None,
            status: font_warning.map(|text| Status { text, file: None, error: true, recording: false }),
            settings: None,
            cpu: CpuMeter { last: None, percent: 0.0 },
            actions,
            hotkeys,
            hotkeys_bound: false,
            bound_actions,
            push_to_talk: false,
            talking: [false; 2],
            talk_bindings: Vec::new(),
            native_window: crate::platform::sys::window_handle(cc),
            capture_excluded: false,
            window_place: None,
            tray: None,
            tray_commands: Arc::new(Mutex::new(Vec::new())),
            hidden: false,
            update: None,
            update_check: None,
            update_dialog: false,
            updating: Updating::No,
            jobs: Vec::new(),
            upscaler: Default::default(),
            named: HashSet::new(),
            tiktok_job: None,
            tiktok_end: None,
            tiktok_room: None,
            tiktok_viewers: None,
            tiktok_state: TikTokState::Idle,
            tiktok_ui: Default::default(),
            profile_ui: Default::default(),
            font_ui: Default::default(),
            tiktok_then_stream: false,
            confirm: None,
            restart_outputs: None,
            telemetry: Telemetry::default(),
            scene_ui: SceneUi::default(),
            phone: Default::default(),
            stream_ui: StreamUi::default(),
        };
        app.stream_ui.auto_replay_pending = app.config.auto_start_replay_on_launch;
        // Still hidden: shown where it was, not first where the system puts a new window.
        #[cfg(windows)]
        if let (Some(window), Some(place)) = (app.native_window, app.config.window)
            && let Some(position) = place.position
        {
            crate::platform::sys::move_window(window, position, place.maximized);
        }
        // An installer downloaded by the last update has been run by now.
        #[cfg(windows)]
        let _ = std::fs::remove_file(update::installer_path());
        // The Flatpak has no network access, for privacy; Linux users follow the Releases page.
        if cfg!(windows) && app.config.check_updates {
            app.check_for_updates(&cc.egui_ctx, false);
        }
        let commands = app.tray_commands.clone();
        match Tray::new(&cc.egui_ctx, crate::TRAY_ICON_RGBA, 32, move |c| commands.lock().unwrap().push(c)) {
            Ok(tray) => app.tray = Some(tray),
            Err(e) => app.set_status(tr!("Icono de la bandeja no disponible: {}", "Tray icon unavailable: {}", e), None, true),
        }
        // LiVox started again: as if its tray icon were clicked.
        #[cfg(windows)]
        {
            let (commands, ctx) = (app.tray_commands.clone(), cc.egui_ctx.clone());
            crate::platform::sys::on_show_request(move || {
                commands.lock().unwrap().push(TrayCommand::Show);
                ctx.request_repaint();
            });
        }
        app.apply_capture_visibility();
        app.refresh_devices();
        // The application first: desktop audio leaves it out.
        app.restart_app_audios();
        app.restart_input(InputKind::System);
        app.restart_input(InputKind::Microphone);
        app.config.migrate_to_scenes();
        // The first scene may have been named before the language was known.
        crate::scene::localize_default_names(&mut app.config.scenes);
        app.load_scene_into_legacy();
        app.pick_saved_source();
        // A scene with a phone in it: the receiver waits for it from the start.
        if app.scenes_have_phone() {
            app.start_phone();
        }
        app.restart_preview(&cc.egui_ctx);
        app.restart_camera(&cc.egui_ctx);
        app.bind_hotkeys();
        if let Some(e) = hotkey_error {
            app.set_status(tr!("Atajos globales no disponibles: {}", "Global hotkeys unavailable: {}", e), None, true);
        }
        // Keys from an older version, in plain text: written encrypted now, not at the next change.
        if app.config.secrets_in_plain_text {
            let _ = app.config.save();
        }
        if app.config.secrets_lost {
            app.set_status(
                tr!(
                    "No se pudieron descifrar las claves de transmisión de los ajustes (¿copiados de otro equipo o usuario de Windows?) y se vaciaron. Vuelve a escribirlas en Ajustes › Emisión.",
                    "Stream keys in the settings could not be decrypted (copied from another computer or Windows user?) and were cleared. Enter them again in Settings › Stream."
                ),
                None,
                true,
            );
        }
        // Another LiVox may still be writing that recording.
        if crate::config::first_instance() {
            app.recover_last_recording();
        }
        app
    }

    /// A recording LiVox was writing when it stopped (a crash, a power cut) is still a
    /// fragmented MP4: make it a regular one. A finished recording is left as it is.
    fn recover_last_recording(&mut self) {
        let Some(path) = self.config.last_recording.take() else { return };
        // Saved before the repair: a file that crashed it would otherwise crash every start.
        let _ = self.config.save();
        match crate::mp4::repair(&path) {
            Ok(true) => {
                let shown = crate::platform::sys::display_path(&path);
                self.set_status(tr!("Se recuperó la grabación interrumpida '{}'", "Recovered the interrupted recording '{}'", shown.display()), Some(path), false);
            }
            // Another LiVox is still writing it: kept, in case that one stops before finishing it.
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => self.config.last_recording = Some(path),
            _ => {}
        }
    }

    /// `path` was finished whole: there is nothing to repair at the next start. Saved with the
    /// settings on exit; if LiVox stops before that, the repair finds a regular file.
    fn recording_finished(&mut self, path: &Path) {
        if self.config.last_recording.as_deref() == Some(path) {
            self.config.last_recording = None;
        }
    }

    /// `path` was saved: upscaled in the background once nothing records or streams, if
    /// Settings › Output asks for it.
    fn queue_upscale(&mut self, path: &Path) {
        if self.config.post_upscale.enabled {
            self.upscaler.push(crate::upscale::Job { input: path.to_owned(), settings: self.config.post_upscale.clone() });
        }
    }

    /// Starts the next upscale (none while a recording or a stream runs, which also stops the
    /// one running: it starts again after) and tells how the last one ended.
    fn upscale_upkeep(&mut self, ctx: &egui::Context) {
        use crate::upscale::Outcome;
        let busy = self.is_recording() || self.is_streaming();
        if let Some(outcome) = self.upscaler.tick(busy) {
            match outcome {
                Outcome::Done { output, encoder, took, replaced } => {
                    let shown = crate::platform::sys::display_path(&output);
                    let mut text = tr!("Escalado con {} en {} s: '{}'", "Upscaled with {} in {} s: '{}'", encoder.label(), took.as_secs(), shown.display());
                    if replaced {
                        text = format!("{text} · {}", tr!("original borrado", "original deleted"));
                    }
                    if self.config.notifications {
                        crate::platform::sys::notify(&text);
                    }
                    self.set_status(text, Some(output), false);
                }
                Outcome::Skipped { size: (w, h) } => {
                    self.set_status(tr!("Sin escalar: el vídeo ya mide {}×{}", "Not upscaled: the video is {}×{} already", w, h), None, false)
                }
                Outcome::Cancelled => self.set_status(tr!("Escalado cancelado", "Upscale cancelled"), None, false),
                Outcome::NoFfmpeg => self.set_status(
                    tr!("No se encontró FFmpeg: elígelo en Ajustes › Salida", "FFmpeg was not found: choose it in Settings › Output"),
                    None,
                    true,
                ),
                Outcome::Failed(e) => self.set_status(tr!("Error al escalar: {}", "Upscale failed: {}", e), None, true),
                Outcome::Paused(_) => {}
            }
        }
        if self.upscaler.view().is_some() {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    fn is_recording(&self) -> bool {
        matches!(self.rec, RecState::Active { recording: Some(_), .. })
    }

    fn is_replaying(&self) -> bool {
        matches!(self.rec, RecState::Active { replay: true, .. })
    }

    fn is_streaming(&self) -> bool {
        matches!(self.rec, RecState::Active { stream: Some(_), .. })
    }

    fn is_session_active(&self) -> bool {
        matches!(self.rec, RecState::Active { .. })
    }

    /// The capture session of a recording or the replay buffer.
    fn active_session(&self) -> Option<&Session> {
        match &self.rec {
            RecState::Active { session, .. } => Some(session),
            _ => None,
        }
    }

    fn is_paused(&self) -> bool {
        self.is_recording() && self.active_session().is_some_and(|s| s.shared.outputs.lock().unwrap().file_paused())
    }

    /// Recording and the encoder clock is running (pausing before that would be lost).
    fn is_live(&self) -> bool {
        self.is_recording() && self.active_session().is_some_and(|s| s.shared.encoder_ready.load(Ordering::Acquire))
    }

    /// Lists the sources again (windows come and go). The selection is left as it is: only the
    /// user changes it, and a source that went away is noticed when its capture ends.
    fn refresh_source_list(&mut self) {
        self.sources = capture::list_sources();
    }

    /// At start-up: selects the saved source, or else the first one.
    fn pick_saved_source(&mut self) {
        self.refresh_source_list();
        let saved = self.config.source_label.as_deref().and_then(|label| saved_source(&self.sources, label));
        match saved.map(|s| (s.id, s.label.clone())) {
            Some((id, label)) => {
                self.selected = Some(id);
                // A window found by its application has another title now: follow_window looks
                // for that one if the window closes and opens again.
                self.config.source_label = Some(label);
            }
            // A scene without a screen (a "Be right back" one) captures none.
            None if self.config.source_label.is_none() && !self.config.scenes_migrated && !self.config.scene().items.is_empty() => self.selected = None,
            None => {
                self.selected = self.sources.first().map(|s| s.id);
                // A region belongs to the source it was drawn on.
                self.config.region = None;
                if let Some(id) = self.selected
                    && self.config.scene().capture().is_none()
                {
                    self.set_scene_capture(id);
                }
            }
        }
    }

    fn refresh_devices(&mut self) {
        self.system_devices = audio::list_devices(InputKind::System);
        self.mic_devices = audio::list_devices(InputKind::Microphone);
        self.default_output = audio::default_output();
    }

    /// The chosen desktop audio device, if it is connected. One that is not (unplugged, a dock not
    /// seen yet) stays chosen, to be used again once it is back; the default device is used
    /// meanwhile.
    fn system_device(&self) -> Option<&str> {
        connected(&self.config.system_device, &self.system_devices)
    }

    fn selected_source(&self) -> Option<&Source> {
        self.selected.and_then(|id| self.sources.iter().find(|s| s.id == id))
    }

    /// Makes `id` the scene's screen or window. While recording or live (on Windows), the
    /// session captures it from now on without stopping.
    fn select_source(&mut self, ctx: &egui::Context, id: SourceId) {
        self.selected = Some(id);
        // A region belongs to the source it was drawn on.
        self.config.region = None;
        self.config.source_label = self.selected_source().map(|s| s.label.clone());
        self.set_scene_capture(id);
        self.apply_source_change(ctx, true, None);
    }

    fn set_status(&mut self, text: impl Into<String>, file: Option<PathBuf>, error: bool) {
        self.status = Some(Status { text: text.into(), file, error, recording: false });
    }

    fn channel(&self, kind: InputKind) -> (bool, Option<String>, f32) {
        let c = &self.config;
        match kind {
            InputKind::System | InputKind::SystemExcept(_) => {
                (c.system_audio, self.system_device().map(str::to_owned), channel_gain(c.system_volume, c.system_muted))
            }
            InputKind::Microphone => (c.mic, connected(&c.mic_device, &self.mic_devices).map(str::to_owned), self.mic_gain()),
            // Applications start in `start_app_audios`, each with its own volume; the phone's
            // sound with Phone Mirroring's receiver.
            InputKind::Application(_) | InputKind::Phone => (false, None, 0.0),
        }
    }

    /// Captures each configured application that is running now (each its own channel); one
    /// already captured from the same process keeps going.
    fn start_app_audios(&mut self) {
        let running = capture::list_audio_apps();
        let mut old = std::mem::take(&mut self.app_inputs);
        for app in self.config.app_audios.clone() {
            let Some(process) = running.iter().find(|a| a.exe.eq_ignore_ascii_case(&app.exe)) else { continue };
            let kind = InputKind::Application(process.pid);
            let kept = old.iter().position(|(exe, input)| exe.eq_ignore_ascii_case(&app.exe) && input.kind == kind && input.shared.error().is_none());
            let input = match kept {
                Some(i) => old.remove(i).1,
                None => {
                    let input = Input::start(kind, None, channel_gain(app.volume, app.muted), Some(self.ctx.clone()));
                    input.shared.set_settings(app.channel);
                    input
                }
            };
            self.app_inputs.push((app.exe.clone(), input));
        }
    }

    /// Restarts the applications' captures and, when that changes what desktop audio has to
    /// leave out, desktop audio too.
    fn restart_app_audios(&mut self) {
        self.start_app_audios();
        if self.system.as_ref().is_some_and(|s| s.kind != self.wanted_system_kind()) {
            self.restart_input(InputKind::System);
        }
        self.refresh_monitor();
    }

    fn restart_input(&mut self, kind: InputKind) {
        let kind = match kind {
            InputKind::System | InputKind::SystemExcept(_) => self.wanted_system_kind(),
            other => other,
        };
        let (enabled, device, gain) = self.channel(kind);
        let settings = match kind {
            InputKind::Microphone => self.config.mic_channel,
            _ => self.config.system_channel,
        };
        let slot = match kind {
            InputKind::Microphone => &mut self.mic,
            _ => &mut self.system,
        };
        *slot = None; // release the device before reopening it
        *slot = enabled.then(|| Input::start(kind, device, gain, Some(self.ctx.clone())));
        if let Some(input) = slot {
            input.shared.set_settings(settings);
        }
        if kind == InputKind::Microphone
            && let Some(mic) = &self.mic
        {
            mic.shared.set_denoise(self.config.mic_denoise);
        }
        self.refresh_monitor();
    }

    fn restart_camera(&mut self, ctx: &egui::Context) {
        (self.camera, self.camera_texture, self.camera_seq, self.camera_ended_shown) = (None, None, None, false);
        if let Some(session) = self.shown_session() {
            session.clear_camera();
        }
        if let Some(c) = &self.config.camera {
            self.camera = Some(Camera::start(c.device.clone(), Some(ctx.clone())));
        }
        self.connect_camera();
    }

    /// The camera overlay, when a camera is configured and running.
    fn overlay(&self) -> Option<Place> {
        self.camera.as_ref().filter(|c| !c.shared.ended()).and(self.config.camera.as_ref()).map(|c| c.place)
    }

    /// A camera that stopped by itself (unplugged, say): its picture leaves a recording going on,
    /// and the user is told once.
    fn camera_ended(&mut self) {
        let Some(camera) = &self.camera else { return };
        if !camera.shared.ended() || self.camera_ended_shown {
            return;
        }
        self.camera_ended_shown = true;
        *camera.shared.sink.lock().unwrap() = None;
        let error = camera.shared.error.lock().unwrap().clone().unwrap_or_default();
        if let Some(session) = self.shown_session() {
            session.clear_camera();
        }
        self.set_status(tr!("La cámara se detuvo: {}", "The camera stopped: {}", error), None, true);
    }

    fn restart_preview(&mut self, ctx: &egui::Context) {
        self.preview = None;
        self.texture_seq = None;
        if self.active_session().is_some() {
            return;
        }
        // The preview's vertical canvas went with it.
        self.scene_ui.pushed_vertical = None;
        #[cfg(windows)]
        if let Some(SourceId::Window(w)) = self.selected
            && !capture::window_open(w)
            && !self.follow_window(ctx)
        {
            return;
        }
        self.window_gone = None;
        // Without a screen, a scene's images, texts and webcam are still shown (Windows draws them).
        let layers = cfg!(windows) && self.config.scene().items.iter().any(|i| i.visible && !i.kind.is_capture());
        if self.selected.is_none() && !layers {
            return;
        }
        let composition = self.build_composition();
        let opts = SessionOptions {
            source: self.selected,
            fps: preview_capture_fps(self.config.preview_fps),
            cursor: self.config.cursor,
            preview_fps: self.config.preview_fps,
            record: None,
            canvas: self.canvas_setup(),
            composition: composition.clone(),
        };
        match Session::start(opts, Some(ctx.clone())) {
            Ok(s) => {
                self.preview = Some(s);
                self.scene_ui.pushed = Some(composition);
                self.sync_vertical(None);
                self.connect_camera();
            }
            Err(e) => self.source_lost(tr!("No se pudo capturar la fuente: {}", "Could not capture the source: {}", e)),
        }
    }

    /// The selected window was closed. A game switching between full screen and a window closes
    /// its window and opens a new one with the same name, maybe a moment later: that one is
    /// selected instead. It is looked for every 250 ms for 2 s; then the source is lost.
    #[cfg(windows)]
    fn follow_window(&mut self, ctx: &egui::Context) -> bool {
        // Only a window that was not there before: not another one already open with that name.
        let known: Vec<SourceId> = self.sources.iter().map(|s| s.id).collect();
        self.refresh_source_list();
        let label = self.config.source_label.as_deref();
        let new = self.sources.iter().find(|s| matches!(s.id, SourceId::Window(_)) && !known.contains(&s.id) && Some(s.label.as_str()) == label);
        if let Some(new) = new {
            self.selected = Some(new.id);
            return true;
        }
        let now = Instant::now();
        let (until, next) = self.window_gone.get_or_insert((now + Duration::from_secs(2), now));
        if now < *until {
            *next = now + Duration::from_millis(250);
            ctx.request_repaint_after(Duration::from_millis(250));
        } else {
            self.window_gone = None;
            // A message shown meanwhile, such as where the recording of that window went, stays.
            let shown = self.status.take().filter(|s| !s.error);
            self.source_lost(
                tr!("La fuente ya no está disponible. Añade otra con el botón +.", "The source is no longer available. Add another one with the + button.").into(),
            );
            if shown.is_some() {
                self.status = shown;
            }
        }
        false
    }

    /// The selected source cannot be captured (e.g. its window was closed): stop showing
    /// it as the source and drop its last frame from the preview.
    fn source_lost(&mut self, message: String) {
        self.preview = None;
        self.selected = None;
        self.texture = None;
        self.texture_seq = None;
        self.set_status(message, None, true);
    }

    fn handle(&mut self, ctx: &egui::Context, action: Action) {
        match action {
            Action::ToggleRecording => match self.rec {
                RecState::Saving(_) => {}
                RecState::Active { recording: Some(_), .. } => self.stop_recording(ctx),
                _ => self.start_recording(ctx),
            },
            Action::ToggleReplay => match self.rec {
                RecState::Saving(_) => {}
                RecState::Active { replay: true, .. } => self.stop_replay(ctx),
                _ => self.start_replay(ctx),
            },
            Action::SaveReplay => self.save_replay(ctx),
            Action::TogglePause => {
                if self.is_live()
                    && let Some(session) = self.active_session()
                {
                    let mut outputs = session.shared.outputs.lock().unwrap();
                    let paused = outputs.file_paused();
                    outputs.set_file_paused(!paused);
                }
            }
            Action::Screenshot => self.take_screenshot(ctx),
            Action::ToggleMicMute => {
                self.config.mic_muted = !self.config.mic_muted;
                self.apply_mic_gain();
            }
            Action::Talk(n, down) => {
                self.talking[n] = down;
                self.apply_mic_gain();
            }
            Action::ToggleStream => self.request_toggle_stream(ctx),
            Action::Scene(n) => self.switch_scene(ctx, n),
        }
    }

    /// Start / Stop Streaming from the button, the tray or a hotkey: asks first if set to.
    fn request_toggle_stream(&mut self, ctx: &egui::Context) {
        if matches!(self.rec, RecState::Saving(_)) {
            return;
        }
        // A second Stop while the delay is flushed cuts it short.
        if self.stream_ui.flushing {
            return self.discard_delay_and_stop(ctx);
        }
        let streaming = self.is_streaming();
        match stream_confirmation(streaming, &self.config) {
            Some(confirm) => self.ask(ctx, confirm),
            None if streaming => self.stop_streaming(ctx),
            None => self.start_streaming(ctx),
        }
    }

    /// Opens a question; a hotkey or the tray may have asked with the window out of sight.
    fn ask(&mut self, ctx: &egui::Context, confirm: Confirm) {
        self.confirm = Some(confirm);
        if self.hidden || ctx.input(|i| i.viewport().minimized) == Some(true) {
            self.show_window(ctx);
        }
    }

    /// What the answered question asked for.
    fn confirmed(&mut self, ctx: &egui::Context, confirm: Confirm) {
        match confirm {
            Confirm::StartStream if !self.is_streaming() => self.start_streaming(ctx),
            Confirm::StopStream if self.is_streaming() => self.stop_streaming(ctx),
            Confirm::StreamConflict(_) => self.restart_for_stream(ctx),
            _ => {}
        }
    }

    /// Stops the running session (its recording is saved) and starts it again with the stream's
    /// settings, the stream with it.
    fn restart_for_stream(&mut self, ctx: &egui::Context) {
        let RecState::Active { recording, replay, .. } = &self.rec else { return self.start_streaming(ctx) };
        self.restart_outputs = Some((recording.is_some(), *replay));
        self.stop_session(ctx, StopReason::User);
        // Only the replay buffer: nothing to save, so it starts again now.
        if matches!(self.rec, RecState::Idle) {
            self.resume_outputs(ctx);
        }
    }

    /// The second half of `restart_for_stream`, once the old session is saved.
    fn resume_outputs(&mut self, ctx: &egui::Context) {
        let Some((record, replay)) = self.restart_outputs.take() else { return };
        // Where the recording was saved stays on the status line unless starting fails.
        let saved = self.status.take();
        self.start_streaming(ctx);
        if self.is_streaming() {
            // Auto-record may have started it with the stream already.
            if record && !self.is_recording() {
                self.start_recording(ctx);
            }
            if replay {
                self.start_replay(ctx);
            }
        }
        if !self.status.as_ref().is_some_and(|s| s.error) && saved.is_some() {
            self.status = saved;
        }
    }

    /// Why a stream must not join the running session as it is, if it must not.
    fn active_stream_conflict(&self) -> Option<StreamConflict> {
        let RecState::Active { session, encoding, .. } = &self.rec else { return None };
        stream_conflict(encoding, self.output_size(session), &self.config.stream)
    }

    /// The size the session encodes at: known once its encoder exists, guessed until then.
    fn output_size(&self, session: &Session) -> (u32, u32) {
        // A vertical canvas is its own resolution.
        let vertical = if cfg!(windows) { self.config.canvas.size() } else { None };
        session.shared.sizes.lock().unwrap().map(|(_, out)| out).or(vertical).unwrap_or_else(|| {
            let fallback = self.texture.as_ref().map_or((1920, 1080), |t| {
                let s = t.resolution();
                (s[0] as u32, s[1] as u32)
            });
            self.config.resolution.apply(fallback)
        })
    }

    /// Mic/Aux is silent while push-to-talk is set up and its hotkey is not held.
    fn mic_waiting_to_talk(&self) -> bool {
        self.push_to_talk && !self.talking.contains(&true)
    }

    fn mic_gain(&self) -> f32 {
        channel_gain(self.config.mic_volume, self.config.mic_muted || self.mic_waiting_to_talk())
    }

    fn apply_mic_gain(&self) {
        if let Some(mic) = &self.mic {
            mic.shared.set_gain(self.mic_gain());
        }
    }

    fn start_recording(&mut self, ctx: &egui::Context) {
        if let Some(problem) = self.output_dir_problem() {
            return self.set_status(problem, None, true);
        }
        if let Err(e) = std::fs::create_dir_all(&self.config.output_dir) {
            return self.set_status(tr!("No se puede usar la ruta de grabación: {}", "Cannot use the recording path: {}", e), None, true);
        }
        let joins_stream = self.is_streaming();
        if !self.start_session(ctx, false) {
            return;
        }
        // Named by the template (the time, by default) and the scene on air.
        let stem = crate::config::file_stem(&self.config.filename_template, crate::platform::sys::local_time(), &self.config.scene().name);
        let split = self.config.split_mode;
        let RecState::Active { session, recording, .. } = &mut self.rec else { return };
        let path = unused_name(&self.config.output_dir, &stem, "mp4", &mut self.named);
        {
            let mut outputs = session.shared.outputs.lock().unwrap();
            outputs.set_split(split);
            outputs.start_file(path.clone());
        }
        *recording = Some(Recording);
        self.status = None;
        // Saved now, so the next start can repair the file if LiVox stops while writing it.
        self.config.last_recording = Some(path);
        let _ = self.config.save();
        // One encoder for both: the recording is made at the stream's bitrate.
        if joins_stream && let RecState::Active { session, encoding, .. } = &self.rec {
            let kbps = encoding.video_bitrate(self.output_size(session)) / 1000;
            let text = tr!("La grabación comparte el codificador de la transmisión ({} kbps, {}).", "Recording shares the stream encoder ({} kbps, {}).", kbps, rate_label(encoding.cbr));
            self.set_status(text, None, false);
        }
    }

    fn start_replay(&mut self, ctx: &egui::Context) {
        if !self.start_session(ctx, false) {
            return;
        }
        let RecState::Active { session, replay, .. } = &mut self.rec else { return };
        session.shared.outputs.lock().unwrap().set_replay(Some(self.config.replay_seconds));
        *replay = true;
    }

    fn start_streaming(&mut self, ctx: &egui::Context) {
        // A TikTok key is generated for one live and expires; with none, sign in first and
        // start as soon as the room exists (one click, as with StreamElements).
        if self.config.stream.service == StreamService::TikTokLive
            && self.config.stream.key.trim().is_empty()
        {
            self.tiktok_then_stream = true;
            if self.tiktok_job.is_none() {
                self.start_tiktok(ctx, tiktok::RoomRequest::from_config(&self.config.stream));
            }
            if self.settings.is_none() {
                self.open_settings_page(SettingsPage::Stream);
            }
            return;
        }
        let server = self.config.stream.effective_server();
        if let Err(e) = parse_rtmp_url(&server, &self.config.stream.key) {
            self.set_status(e, None, true);
            if self.settings.is_none() {
                self.open_settings_page(SettingsPage::Stream);
            }
            return;
        }
        // A recording or replay buffer running with its own settings (VBR at 24 Mbps, say) would
        // be sent to the server as it is: never silently. Only a target sent the main canvas is:
        // the vertical encoder is made for the stream (H.264, its bitrate).
        let canvases: Vec<TargetCanvas> =
            std::iter::once(self.config.stream.canvas).chain(self.config.stream.extra_targets.iter().filter(|t| t.enabled).map(|t| t.canvas)).collect();
        if stream_ui::sends_main(self.one_canvas(), &canvases)
            && let Some(conflict) = self.active_stream_conflict()
        {
            return self.ask(ctx, Confirm::StreamConflict(conflict));
        }
        if !self.start_session(ctx, true) {
            return;
        }
        let delay = self.config.stream.delay();
        let RecState::Active { session, .. } = &self.rec else { return };
        // Before the first target joins: one delay for every target (the vertical encoder's is
        // set as it starts).
        session.shared.outputs.lock().unwrap().set_stream_delay(delay);
        self.status = None;
        self.stream_ui.primary_error = None;
        // Every target of the live, each on its own connection and the canvas it asks for.
        let extras = self.config.stream.extra_targets.iter().filter(|t| t.enabled).map(|t| t.id);
        let ids: Vec<u64> = std::iter::once(stream_ui::PRIMARY).chain(extras).collect();
        self.launch_targets(ctx, &ids);
        if !self.is_streaming() {
            return;
        }
        // Nothing sends (the only targets could not start): the stream ends at once, saying why.
        if self.nothing_live() {
            let why = self.status.take();
            self.finish_stop_streaming(ctx);
            if why.is_some() {
                self.status = why;
            }
            return;
        }
        if stream_ui::auto_record_on_stream_start(self.config.auto_record_when_streaming, self.is_recording()) {
            self.start_recording(ctx);
            self.stream_ui.auto_recording = self.is_recording();
        }
    }

    /// What the stream is described with: what the encoder really runs with, which a session
    /// started for a recording sets.
    fn stream_meta(&self) -> Option<StreamMeta> {
        let RecState::Active { session, encoding, .. } = &self.rec else { return None };
        let (width, height) = self.output_size(session);
        let has_audio = self.has_audio_inputs();
        Some(StreamMeta {
            width,
            height,
            fps: encoding.fps,
            video_kbps: encoding.video_bitrate((width, height)) / 1000,
            audio_kbps: encoding.audio_bitrate / 1000,
            has_audio,
        })
    }

    /// Whether there is some audio to mix: the system's, the mic's, an application's or the
    /// phone's.
    fn has_audio_inputs(&self) -> bool {
        self.system.is_some() || self.mic.is_some() || !self.app_inputs.is_empty() || self.phone_input().is_some()
    }

    /// Stop Streaming: with a stream delay holding something, it is still sent at its pace (the
    /// end of the live is not cut off for viewers), and the streams stop once it is out; a second
    /// Stop cuts it short. Otherwise everything stops now.
    fn stop_streaming(&mut self, ctx: &egui::Context) {
        if self.stream_ui.flushing {
            return self.discard_delay_and_stop(ctx);
        }
        if !self.is_streaming() {
            return;
        }
        // The main encoder's delay and the vertical one's.
        if self.start_delay_flushes() {
            self.stream_ui.flushing = true;
            ctx.request_repaint();
            return;
        }
        self.finish_stop_streaming(ctx);
    }

    /// Discard Delay & Stop Now.
    fn discard_delay_and_stop(&mut self, ctx: &egui::Context) {
        self.discard_delays();
        self.finish_stop_streaming(ctx);
    }

    /// Stops every stream target now (the TikTok room is closed too), and the recording that
    /// auto-record started with the stream unless it is to go on.
    fn finish_stop_streaming(&mut self, ctx: &egui::Context) {
        let tiktok = self.config.stream.service == StreamService::TikTokLive;
        let stop_recording = stream_ui::auto_record_stops_with_stream(self.stream_ui.auto_recording, self.config.keep_recording_when_stream_stops, self.is_recording());
        (self.stream_ui.flushing, self.stream_ui.auto_recording, self.stream_ui.primary_error) = (false, false, None);
        self.stream_ui.vertical_held.clear();
        let RecState::Active { session, recording, replay, stream, extras, vertical_live, .. } = &mut self.rec else { return };
        let Some(client) = stream.take() else { return };
        session.shared.outputs.lock().unwrap().clear_streams();
        // The vertical encoder ran for the stream only (its streams are let go with it).
        end_vertical(vertical_live, || session.stop_vertical_encoder());
        let others: Vec<StreamClient> = extras.drain(..).filter_map(|t| t.client).collect();
        thread::spawn(move || {
            client.stop();
            others.into_iter().for_each(StreamClient::stop);
        });
        let last_output = recording.is_none() && !*replay;
        // Its canvas goes too unless it is shown.
        self.sync_vertical(None);
        // TikTok keeps the room listed after its ingest disappears: viewers get a frozen
        // frame and can still chat. Ending the stream ends the room as well.
        if tiktok {
            self.end_tiktok_live(ctx);
        }
        if last_output {
            self.stop_session(ctx, StopReason::User);
        } else if stop_recording {
            self.stop_recording(ctx);
        }
    }

    /// Closes the TikTok room the stream was publishing to, in the background: it reuses the
    /// login browser profile's session, the same one that created the room.
    fn end_tiktok_live(&mut self, ctx: &egui::Context) {
        if self.tiktok_end.is_some() {
            return;
        }
        self.tiktok_end = Some(tiktok::EndJob::start(self.config.stream.tiktok_browser, ctx.clone()));
        self.set_status(
            tr!("Cerrando el LIVE de TikTok…", "Ending the TikTok LIVE…"),
            None,
            false,
        );
        ctx.request_repaint();
    }

    /// Why files cannot go to the recordings folder, if they cannot.
    fn output_dir_problem(&self) -> Option<String> {
        crate::platform::sys::volatile(&self.config.output_dir).then(|| {
            tr!(
                "La ruta de grabación no está compartida con LiVox: lo que se guardara ahí se perdería al cerrarlo. Elige la carpeta con Examinar.",
                "The recording path is not shared with LiVox: anything saved there would be lost when it closes. Choose the folder with Browse."
            )
            .to_owned()
        })
    }

    /// Saves the replay buffer as a new file, in the background.
    fn save_replay(&mut self, ctx: &egui::Context) {
        let Some(session) = self.active_session().filter(|_| self.is_replaying()) else {
            return self.set_status(tr!("Inicia el búfer de repetición para poder guardar repeticiones.", "Start the replay buffer to save replays."), None, true);
        };
        if let Some(problem) = self.output_dir_problem() {
            return self.set_status(problem, None, true);
        }
        let replay = session.shared.outputs.lock().unwrap().replay();
        let replay = match replay {
            Ok(replay) => replay,
            Err(e) => return self.set_status(tr!("No se pudo guardar la repetición: {}", "Could not save the replay: {}", e), None, true),
        };
        let path = new_output(&self.config.output_dir, Some(tr!("Repetición", "Replay")), "mp4", &mut self.named);
        self.spawn_job(ctx, move || match std::fs::create_dir_all(path.parent().unwrap_or(&path)).map_err(|e| e.to_string()).and_then(|()| replay.save(path)) {
            Ok(path) => saved(tr!("Repetición guardada en '{}'", "Replay saved to '{}'", crate::platform::sys::display_path(&path).display()), path),
            Err(e) => failed(tr!("No se pudo guardar la repetición: {}", "Could not save the replay: {}", e)),
        });
    }

    /// Runs `job` on another thread; its status is shown when it ends, and exit waits for it.
    /// A recording cut into parts: each part done is finished in the background (the encoder
    /// goes on with the next), and the part being written is the one to repair after a crash.
    fn split_upkeep(&mut self, ctx: &egui::Context) {
        let RecState::Active { session, recording: Some(_), .. } = &self.rec else { return };
        let (done, current) = {
            let mut outputs = session.shared.outputs.lock().unwrap();
            (outputs.take_done_parts(), outputs.current_path().map(Path::to_owned))
        };
        for part in done {
            self.spawn_job(ctx, move || match part.finish() {
                Ok(path) => saved_recording(tr!("Parte guardada en '{}'", "Part saved to '{}'", crate::platform::sys::display_path(&path).display()), path),
                Err(e) => failed(tr!("Error al guardar la grabación: {}", "Error saving the recording: {}", e)),
            });
        }
        if let Some(current) = current
            && self.config.last_recording.as_ref() != Some(&current)
        {
            self.named.insert(current.clone());
            self.config.last_recording = Some(current);
            let _ = self.config.save();
        }
    }

    fn spawn_job(&mut self, ctx: &egui::Context, job: impl FnOnce() -> Status + Send + 'static) {
        let ctx = ctx.clone();
        self.jobs.push(thread::spawn(move || {
            let status = job();
            ctx.request_repaint();
            status
        }));
    }

    /// Starts capturing and encoding for a recording, stream or the replay buffer, unless already
    /// doing so. Returns whether the session is running.
    fn start_session(&mut self, ctx: &egui::Context, for_stream: bool) -> bool {
        match self.rec {
            RecState::Active { .. } => return true,
            RecState::Saving(_) => return false,
            RecState::Idle => {}
        }
        // On Windows a scene of images, texts or a webcam alone can be recorded too.
        let layers = cfg!(windows) && self.config.scene().items.iter().any(|i| i.visible);
        if self.selected.is_none() && !layers {
            self.set_status(tr!("Añade una fuente con el botón + del panel Fuentes.", "Add a source with the + button in the Sources dock."), None, true);
            return false;
        }
        let source = self.selected;
        // One capture session at a time: the recording session also feeds the preview.
        self.preview = None;
        // A menu left open (the session started from a hotkey) would still change the sources.
        egui::Popup::close_all(ctx);

        // The application may have started, restarted or exited since, and a device that failed
        // (unplugged) may be back.
        if !self.config.app_audios.is_empty() {
            let running = capture::list_audio_apps();
            let stale = self.config.app_audios.iter().any(|app| {
                let pid = running.iter().find(|a| a.exe.eq_ignore_ascii_case(&app.exe)).map(|a| a.pid);
                let input = self.app_inputs.iter().find(|(e, _)| e.eq_ignore_ascii_case(&app.exe)).map(|(_, i)| i);
                let captured = input.and_then(|i| match i.kind {
                    InputKind::Application(pid) => Some(pid),
                    _ => None,
                });
                app_audio_stale(captured, pid, input.is_some_and(|i| i.shared.error().is_some()))
            });
            if stale {
                self.restart_app_audios();
            }
        }
        if input_failed(&self.system) {
            self.restart_input(InputKind::System);
        }
        if input_failed(&self.mic) {
            self.restart_input(InputKind::Microphone);
        }
        // A camera that stopped (unplugged, say) may be back.
        if self.camera.as_ref().is_some_and(|c| c.shared.ended()) {
            self.restart_camera(ctx);
        }
        let inputs: Vec<_> = [self.system.as_ref(), self.mic.as_ref()]
            .into_iter()
            .flatten()
            .chain(self.app_inputs.iter().map(|(_, i)| i))
            .chain(self.phone.audio.as_ref())
            .map(|i| i.shared.clone())
            .collect();
        self.phone.late_audio = false;
        // The tracks recorded: Track 1 alone, or each one a channel is sent to.
        let settings: Vec<audio::ChannelSettings> = inputs.iter().map(|i| i.settings()).collect();
        let tracks = audio::output_tracks(self.config.multi_track_audio, &settings);
        // The stream's encoder settings for a stream, and for recordings if asked: a stream can
        // then join the session at any time.
        let stream_settings = for_stream || self.config.record_with_stream_settings;
        let record = RecordConfig {
            quality: self.config.quality,
            resolution: self.config.resolution,
            stretch_16_9: self.config.stretch_16_9,
            audio: !inputs.is_empty(),
            audio_tracks: tracks.len().max(1),
            region: self.config.region,
            overlay: self.overlay(),
            bitrate_override: recording_bitrate(&self.config, stream_settings),
            cbr: stream_settings && self.config.stream.rate_control == RateControl::Cbr,
            keyframe_secs: if stream_settings { self.config.stream.keyframe_interval_secs } else { 2 },
            audio_bitrate: if stream_settings { self.config.stream.audio_bitrate_bps() } else { 192_000 },
            // A session a stream may join is H.264, the only codec FLV carries; HEVC and AV1 are
            // for recordings and the replay buffer.
            video: VideoChoice {
                codec: if stream_settings { VideoCodec::H264 } else { self.config.video_codec },
                encoder: self.config.video_encoder.clone(),
                adapter: self.config.gpu_adapter,
            },
        };
        let encoding = EncodingProfile::new(&record, self.config.fps, stream_settings);
        let composition = self.build_composition();
        let opts = SessionOptions {
            source,
            fps: self.config.fps,
            cursor: self.config.cursor,
            preview_fps: self.config.preview_fps,
            record: Some(record),
            canvas: self.canvas_setup(),
            composition: composition.clone(),
        };
        let session = match Session::start(opts, Some(ctx.clone())) {
            Ok(s) => s,
            Err(e) => {
                self.restart_preview(ctx);
                self.set_status(tr!("No se pudo iniciar la grabación: {}", "Could not start recording: {}", e), None, true);
                return false;
            }
        };
        let mixer = (!inputs.is_empty()).then(|| {
            let shared = session.shared.clone();
            Mixer::start(inputs, tracks, shared.encoder_ready.clone(), shared.clock.clone(), move |pcm| {
                shared.push_audio(pcm);
            })
        });
        self.rec = RecState::Active { session: Box::new(session), mixer, recording: None, replay: false, stream: None, extras: Vec::new(), encoding, vertical_live: false };
        self.scene_ui.pushed = Some(composition);
        // A new session has no vertical canvas yet.
        self.scene_ui.pushed_vertical = None;
        self.sync_vertical(None);
        self.connect_camera();
        self.apply_capture_visibility();
        true
    }

    fn stop_recording(&mut self, ctx: &egui::Context) {
        // Stopped by hand (or failed): no longer the stream's to stop.
        self.stream_ui.auto_recording = false;
        let RecState::Active { session, recording, replay, stream, .. } = &mut self.rec else { return };
        if recording.is_none() {
            return;
        }
        if !*replay && stream.is_none() {
            return self.stop_session(ctx, StopReason::User);
        }
        *recording = None;
        // Another output keeps the session going: only the file ends.
        let file = session.shared.outputs.lock().unwrap().take_file();
        self.set_status(tr!("Guardando grabación…", "Saving recording…"), None, false);
        self.spawn_job(ctx, move || match file.map(PendingFile::finish) {
            Some(Ok(path)) => saved_recording(tr!("Grabación guardada en '{}'", "Recording saved to '{}'", crate::platform::sys::display_path(&path).display()), path),
            Some(Err(e)) => failed(tr!("Error al guardar la grabación: {}", "Error saving the recording: {}", e)),
            None => failed(tr!("no se capturó ningún fotograma", "no frames were captured").into()),
        });
    }

    fn stop_replay(&mut self, ctx: &egui::Context) {
        let RecState::Active { session, recording, replay, stream, .. } = &mut self.rec else { return };
        *replay = false;
        if recording.is_none() && stream.is_none() {
            return self.stop_session(ctx, StopReason::User);
        }
        session.shared.outputs.lock().unwrap().set_replay(None);
    }

    /// Ends capture and encoding, writing out the recording if there is one.
    fn stop_session(&mut self, ctx: &egui::Context, why: StopReason) {
        let RecState::Active { session, mixer, recording, stream, extras, .. } = std::mem::replace(&mut self.rec, RecState::Idle) else {
            return;
        };
        (self.stream_ui.flushing, self.stream_ui.auto_recording, self.stream_ui.primary_error) = (false, false, None);
        self.stream_ui.vertical_held.clear();
        session.shared.outputs.lock().unwrap().clear_streams();
        let clients: Vec<StreamClient> = stream.into_iter().chain(extras.into_iter().filter_map(|t| t.client)).collect();
        if !clients.is_empty() {
            thread::spawn(move || clients.into_iter().for_each(StreamClient::stop));
        }
        drop(mixer);
        if let Some(camera) = &self.camera {
            *camera.shared.sink.lock().unwrap() = None;
        }
        let (encoder, stop_error) = session.stop();
        let reason = stop_message(&why, stop_error.as_deref(), recording.is_some());
        if recording.is_none() {
            // Only the replay buffer: nothing to write; let the encoder wind down elsewhere.
            if let Some(encoder) = encoder {
                thread::spawn(move || encoder.finish().map(PendingFile::finish));
            }
            self.restart_preview(ctx);
            if let Some(reason) = reason {
                self.set_status(reason, None, true);
            }
            return;
        }
        let (tx, rx) = mpsc::channel();
        let ctx2 = ctx.clone();
        // Finalizing the MP4 can take a moment; keep the UI responsive.
        thread::spawn(move || {
            let result = match encoder.map(Encoder::finish) {
                Some(Some(file)) => file.finish(),
                _ => Err(stop_error.unwrap_or_else(|| tr!("no se capturó ningún fotograma", "no frames were captured").into())),
            };
            let _ = tx.send(result);
            ctx2.request_repaint();
        });
        self.rec = RecState::Saving(rx);
        self.set_status(reason.unwrap_or_else(|| tr!("Guardando grabación…", "Saving recording…").into()), None, false);
    }

    fn show_window(&mut self, ctx: &egui::Context) {
        if std::mem::take(&mut self.hidden) {
            self.set_taskbar_button(true);
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    /// Keeps where the window is and how big, for `on_exit` to save. Minimized or full screen it
    /// is not where it should open again; maximized, its size and place are the ones from before.
    fn track_window_place(&mut self, ctx: &egui::Context) {
        let zoom = ctx.zoom_factor();
        // The size from the area egui draws in, known everywhere: the window's own rectangles
        // need its position, which Wayland does not tell.
        let (minimized, maximized, fullscreen, outer, size, scale) = ctx.input(|i| {
            let v = i.viewport();
            (v.minimized, v.maximized, v.fullscreen, v.outer_rect, i.viewport_rect().size(), v.native_pixels_per_point)
        });
        if minimized == Some(true) || fullscreen == Some(true) {
            return;
        }
        let maximized = maximized == Some(true);
        let mut place = self.window_place.or(self.config.window).unwrap_or(WindowPlace { position: None, size: [1180.0, 800.0], maximized });
        place.maximized = maximized;
        if !maximized && size.x > 0.0 && size.y > 0.0 {
            place.size = [size.x * zoom, size.y * zoom];
            // egui's points are the desktop's pixels divided by the screen's scale and the zoom.
            let pixels = outer.zip(scale).map(|(outer, scale)| outer.min * scale * zoom);
            place.position = if cfg!(windows) { pixels.map(|p| [p.x.round() as i32, p.y.round() as i32]) } else { None };
        }
        self.window_place = Some(place);
    }

    fn set_taskbar_button(&self, visible: bool) {
        if let Some(window) = self.native_window {
            crate::platform::sys::set_taskbar_button(window, visible);
        }
    }

    /// Saves the newest frame of the current source as a PNG in the recordings folder.
    /// File › Export Settings: a copy of the settings in use wherever the user chooses.
    fn export_settings(&mut self, frame: &eframe::Frame) {
        let mut dialog = file_dialog(frame).set_file_name("settings.json").add_filter("JSON", &["json"]);
        if let Some(folder) = crate::config::export_folder() {
            dialog = dialog.set_directory(folder);
        }
        let Some(target) = dialog.save_file() else { return };
        match self.config.export_to(&target) {
            Ok(()) => {
                let shown = crate::platform::sys::display_path(&target);
                self.set_status(tr!("Ajustes exportados a '{}'", "Settings exported to '{}'", shown.display()), Some(target), false);
            }
            Err(e) => self.set_status(tr!("No se pudieron exportar los ajustes: {}", "Could not export the settings: {}", e), None, true),
        }
    }

    fn take_screenshot(&mut self, ctx: &egui::Context) {
        if matches!(self.rec, RecState::Saving(_)) {
            return self.set_status(tr!("Espera a que se guarde la grabación.", "Wait until the recording is saved."), None, true);
        }
        let Some(session) = self.active_session().or(self.preview.as_ref()) else {
            return self.set_status(tr!("Añade una fuente con el botón + del panel Fuentes.", "Add a source with the + button in the Sources dock."), None, true);
        };
        if let Some(problem) = self.output_dir_problem() {
            return self.set_status(problem, None, true);
        }
        #[cfg_attr(windows, allow(unused_mut))]
        let (mut width, mut height, mut rgba) = match session.snapshot() {
            Ok(image) => image,
            Err(e) => return self.set_status(tr!("No se pudo hacer la captura: {}", "Could not take the screenshot: {}", e), None, true),
        };
        // The canvas as recorded: every layer drawn, at the canvas size.
        #[cfg(windows)]
        return self.save_screenshot(ctx, width, height, rgba);
        #[cfg(not(windows))]
        let area = match capture::recorded_area(self.config.region, (width, height)) {
            Ok(area) => area,
            Err(e) => return self.set_status(tr!("No se pudo hacer la captura: {}", "Could not take the screenshot: {}", e), None, true),
        };
        #[cfg(not(windows))]
        if let Some(region) = area {
            rgba = capture::crop_rgba(&rgba, width, region);
            (width, height) = (region.width, region.height);
        }
        // Stretch to 16:9 records the source stretched to the frame, so the screenshot
        // shows that too, with the webcam placed as in the recording. The recording is
        // even-sized, so an odd-sized source loses its last row or column by cropping:
        // crop the snapshot to the recorded size first, or the resize would resample
        // the whole picture and blur it.
        #[cfg(not(windows))]
        if self.stretch_applies(Some(session), Some((width, height))) {
            let even = (width & !1, height & !1);
            if (width, height) != even {
                rgba = capture::crop_rgba(&rgba, width, Region { x: 0, y: 0, width: even.0, height: even.1 });
                (width, height) = even;
            }
            let frame = crate::config::canvas_size(true, (width, height));
            if frame != (width, height) {
                rgba = camera::resize(&rgba, (width, height), frame);
                (width, height) = frame;
            }
        }
        #[cfg(not(windows))]
        if let (Some(place), Some(camera)) = (self.overlay(), self.camera.as_ref())
            && let Some(frame) = camera.shared.latest.lock().unwrap().clone()
        {
            paste_camera(&mut rgba, width, height, &frame, place);
        }
        #[cfg(not(windows))]
        self.save_screenshot(ctx, width, height, rgba);
    }

    /// Writes the picture as a PNG in the recordings folder. PNG encoding of a large frame takes
    /// a moment, so it happens on another thread; exit waits for it, or the file would be left
    /// cut short.
    fn save_screenshot(&mut self, ctx: &egui::Context, width: u32, height: u32, rgba: Vec<u8>) {
        let path = new_output(&self.config.output_dir, Some(tr!("Captura", "Screenshot")), "png", &mut self.named);
        self.spawn_job(ctx, move || {
            match std::fs::create_dir_all(path.parent().unwrap_or(&path)).map_err(|e| e.to_string()).and_then(|()| capture::write_png(&path, width, height, &rgba)) {
                Ok(()) => saved(tr!("Captura guardada en '{}'", "Screenshot saved to '{}'", crate::platform::sys::display_path(&path).display()), path),
                Err(e) => failed(tr!("No se pudo guardar la captura: {}", "Could not save the screenshot: {}", e)),
            }
        });
    }

    /// Checks in the background, including when the automatic start-up check is disabled.
    fn check_for_updates(&mut self, ctx: &egui::Context, manual: bool) {
        if manual {
            self.set_status(tr!("Buscando actualizaciones…", "Checking for updates…"), None, false);
        }
        if let Some(check) = &mut self.update_check {
            // Reuse a pending start-up request instead of making a second GitHub request.
            check.manual |= manual;
            return;
        }
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let _ = tx.send(update::newer_release());
            ctx.request_repaint();
        });
        self.update_check = Some(UpdateCheck { result: rx, manual });
    }

    /// Background bookkeeping; runs even while the window is minimized.
    fn poll(&mut self, ctx: &egui::Context) {
        let actions: Vec<Action> = self.actions.lock().unwrap().drain(..).collect();
        for action in actions {
            let before = (self.is_recording(), self.is_replaying());
            let was_streaming = self.is_streaming();
            self.handle(ctx, action);
            // Said for hotkeys, which work while the window is out of sight.
            if self.config.notifications {
                if let Some((text, on)) = hotkey_notice(before, (self.is_recording(), self.is_replaying())) {
                    crate::platform::sys::flash(text, on);
                } else if !was_streaming && self.is_streaming() {
                    crate::platform::sys::flash(tr!("Transmisión iniciada", "Streaming started"), true);
                } else if was_streaming && !self.is_streaming() {
                    crate::platform::sys::flash(tr!("Transmisión detenida", "Streaming stopped"), false);
                }
            }
        }
        self.poll_tiktok(ctx);
        self.split_upkeep(ctx);
        self.upscale_upkeep(ctx);
        if let Some(e) = self.hotkeys.as_ref().and_then(GlobalHotkeys::take_error) {
            // The desktop took none of them: push-to-talk would keep Mic/Aux silent for good.
            self.set_push_to_talk(false);
            self.set_status(tr!("Atajos globales no disponibles: {}", "Global hotkeys unavailable: {}", e), None, true);
        }
        let unassigned = self.hotkeys.as_ref().map(GlobalHotkeys::take_unassigned).unwrap_or_default();
        let talks = &self.talk_bindings;
        if self.push_to_talk && !talks.is_empty() && talks.iter().all(|talk| unassigned.contains(talk)) {
            // The desktop gave them no key: nothing could ever let Mic/Aux through.
            self.set_push_to_talk(false);
            self.set_status(tr!("Pulsar para hablar no tiene tecla en el escritorio: Mic/Aux se oye siempre", "Push-to-Talk has no key on the desktop: Mic/Aux is always heard"), None, true);
        }
        if let Some(check) = &self.update_check {
            let result = match check.result.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some(Err(tr!("La búsqueda de actualizaciones se detuvo.", "The update check stopped.").to_owned())),
            };
            if let Some(result) = result {
                let manual = self.update_check.take().unwrap().manual;
                match result {
                    // The release being downloaded is the one installed; a check meanwhile changes nothing.
                    Ok(_) if matches!(self.updating, Updating::Downloading(_)) => {}
                    Ok(mut release) => {
                        // Only a copy where the installer put it can be updated by the installer.
                        if let Some(release) = &mut release
                            && !update::installed()
                        {
                            release.installer = None;
                        }
                        self.update_dialog = release.as_ref().is_some_and(|r| manual || self.config.skipped_version.as_ref() != Some(&r.version));
                        if manual && release.is_none() {
                            self.set_status(tr!("LiVox está actualizado.", "LiVox is up to date."), None, false);
                        } else if manual && self.status.as_ref().is_some_and(|s| s.text == tr!("Buscando actualizaciones…", "Checking for updates…")) {
                            // The dialog opens, and the status bar's link names the new version.
                            self.status = None;
                        }
                        self.update = release;
                        if matches!(self.updating, Updating::Failed(_)) {
                            self.updating = Updating::No;
                        }
                    }
                    Err(e) if manual => self.set_status(tr!("No se pudieron buscar actualizaciones: {}", "Could not check for updates: {}", e), None, true),
                    Err(_) => {} // An offline start-up check stays quiet.
                }
            }
        }
        if let Updating::Downloading(rx) = &self.updating
            && let Ok(result) = rx.try_recv()
        {
            self.updating = match result {
                // Started from a hotkey or the tray while downloading: closing would end it.
                Ok(_) if self.is_session_active() => Updating::Failed(
                    tr!("Detén la grabación y el búfer de repetición primero.", "Stop the recording and the replay buffer first.").to_owned(),
                ),
                Ok(msi) => {
                    #[cfg(windows)]
                    update::install_on_exit(msi);
                    #[cfg(not(windows))]
                    let _ = msi;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    Updating::No
                }
                Err(e) => Updating::Failed(tr!("No se pudo descargar la actualización: {}", "Could not download the update: {}", e)),
            };
        }
        let commands: Vec<TrayCommand> = self.tray_commands.lock().unwrap().drain(..).collect();
        for command in commands {
            match command {
                // Settings applies a copy of the config taken when it opened, which a session started
                // now would not be in; stopping is fine.
                TrayCommand::ToggleRecording | TrayCommand::ToggleReplay | TrayCommand::ToggleStream if self.settings.is_some() && !self.is_session_active() => {
                    self.set_status(tr!("Cierra los ajustes para empezar.", "Close Settings to start."), None, true);
                }
                TrayCommand::ToggleStream => self.handle(ctx, Action::ToggleStream),
                TrayCommand::ToggleRecording => self.handle(ctx, Action::ToggleRecording),
                TrayCommand::TogglePause => self.handle(ctx, Action::TogglePause),
                TrayCommand::ToggleReplay => self.handle(ctx, Action::ToggleReplay),
                TrayCommand::SaveReplay => self.handle(ctx, Action::SaveReplay),
                TrayCommand::Screenshot => self.handle(ctx, Action::Screenshot),
                TrayCommand::Show => self.show_window(ctx),
                TrayCommand::Exit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            }
        }
        self.track_window_place(ctx);
        // Minimize to tray: the window stays minimized (a hidden window would stop eframe from
        // handling hotkeys and tray clicks) and only loses its taskbar button.
        let minimized = ctx.input(|i| i.viewport().minimized);
        // If creating the tray icon failed, the taskbar must still offer a way back.
        let minimize_to_tray = self.config.minimize_to_tray && self.tray.is_some();
        if minimize_to_tray && !self.hidden && minimized == Some(true) {
            self.set_taskbar_button(false);
            self.hidden = true;
        } else if self.hidden && (!minimize_to_tray || minimized == Some(false)) {
            // Restored some other way (e.g. Alt+Tab), or no longer minimizing to the tray.
            self.set_taskbar_button(true);
            self.hidden = false;
        }
        let stream_state = match &self.rec {
            RecState::Active { stream: Some(client), .. } => Some(client.status().state),
            _ => None,
        };
        let state = TrayState {
            recording: self.is_recording(),
            paused: self.is_paused(),
            replay: self.is_replaying(),
            streaming: stream_state.is_some(),
            stream_connecting: matches!(stream_state, Some(StreamConnectionState::Connecting | StreamConnectionState::Reconnecting(_))),
            language: i18n::current(),
        };
        if let Some(tray) = &mut self.tray {
            tray.update(state);
        }

        if let RecState::Saving(rx) = &self.rec
            && let Ok(result) = rx.try_recv()
        {
            self.rec = RecState::Idle;
            // Before the status: if the source is gone, its error must not hide where the file went.
            self.restart_preview(ctx);
            match result {
                Ok(path) => {
                    self.recording_finished(&path);
                    self.queue_upscale(&path);
                    let msg = tr!("Grabación guardada en '{}'", "Recording saved to '{}'", crate::platform::sys::display_path(&path).display());
                    if self.config.notifications {
                        crate::platform::sys::notify(&msg);
                    }
                    self.set_status(msg, Some(path), false)
                }
                Err(e) => self.set_status(tr!("Error al guardar la grabación: {}", "Error saving the recording: {}", e), None, true),
            }
            // Restarting with the stream's settings: the old recording is saved, start again.
            self.resume_outputs(ctx);
        }

        let (done, running) = std::mem::take(&mut self.jobs).into_iter().partition(JoinHandle::is_finished);
        self.jobs = running;
        for job in done {
            if let Ok(status) = job.join() {
                // A recording saved while the replay buffer goes on, a replay or a screenshot.
                if let (false, Some(path)) = (status.error, &status.file) {
                    self.recording_finished(path);
                    if status.recording {
                        self.queue_upscale(path);
                    }
                    if self.config.notifications {
                        crate::platform::sys::notify(&status.text);
                    }
                }
                self.status = Some(status);
            }
        }

        // An encoder that failed ends the session, replay buffer included: nothing more would be
        // encoded. A recording that cannot be written (its folder, a full disk) is stopped now,
        // not when the user stops it, so the error shows right away.
        if let RecState::Active { session, recording, .. } = &self.rec {
            let outputs = session.shared.outputs.lock().unwrap();
            if let Some(e) = outputs.encoder_error().map(str::to_owned) {
                drop(outputs);
                return self.stop_session(ctx, StopReason::EncoderFailed(e));
            }
            if recording.is_some() && outputs.failed() {
                drop(outputs);
                return self.stop_recording(ctx);
            }
            drop(outputs);
            // Each stream target fails on its own, and the delay is flushed after Stop.
            if self.stream_upkeep(ctx) {
                return;
            }
        }
        self.auto_start_replay(ctx);
        if self.active_session().is_some_and(Session::is_finished) {
            return self.stop_session(ctx, StopReason::Ended);
        }
        if self.preview.as_ref().is_some_and(Session::is_finished) {
            let (_, error) = self.preview.take().expect("checked").stop();
            match error {
                Some(e) => self.source_lost(tr!("No se pudo capturar la fuente: {}", "Could not capture the source: {}", e)),
                #[cfg(windows)]
                None if matches!(self.selected, Some(SourceId::Window(w)) if capture::window_open(w)) => self.source_lost(
                    tr!("Windows dejó de capturar esta ventana. Usa Captura de pantalla.", "Windows stopped capturing this window. Use Display Capture instead.").into(),
                ),
                // Its window was closed: a new one of the same name is looked for.
                #[cfg(windows)]
                None if matches!(self.selected, Some(SourceId::Window(_))) => self.restart_preview(ctx),
                None => self.source_lost(
                    tr!("La fuente ya no está disponible. Añade otra con el botón +.", "The source is no longer available. Add another one with the + button.").into(),
                ),
            }
        }
        if self.window_gone.is_some_and(|(_, next)| Instant::now() >= next) && self.preview.is_none() {
            self.restart_preview(ctx);
        }
        self.sync_legacy_into_scene();
        if cfg!(windows) {
            self.push_composition(ctx);
        }
        self.camera_ended();
        self.cpu.update();
        self.update_telemetry();
    }

    /// The status bar's output rate, encoder, free disk space and microphone warning.
    fn update_telemetry(&mut self) {
        let now = Instant::now();
        if self.telemetry.fps_sample.is_none_or(|(at, _)| now.duration_since(at) >= Duration::from_secs(1)) {
            let encoder = self.active_session().and_then(|s| s.shared.encoder.lock().unwrap().as_ref().map(|e| (e.stats().0, e.name().to_owned())));
            let t = &mut self.telemetry;
            match encoder {
                Some((frames, name)) => {
                    if let Some((at, before)) = t.fps_sample {
                        t.fps = Some(output_fps(frames.saturating_sub(before), now.duration_since(at)));
                    }
                    (t.fps_sample, t.encoder) = (Some((now, frames)), Some(name));
                }
                None => (t.fps_sample, t.fps, t.encoder) = (None, None, None),
            }
            self.telemetry.memory = crate::platform::sys::process_memory_bytes();
        }
        let dir = &self.config.output_dir;
        let t = &mut self.telemetry;
        let due = t.disk_checked.as_ref().is_none_or(|(at, checked)| now.duration_since(*at) >= DISK_POLL || checked != dir);
        if due && !t.disk_busy.swap(true, Ordering::AcqRel) {
            t.disk_checked = Some((now, dir.clone()));
            let (dir, free, busy) = (dir.clone(), t.disk_free.clone(), t.disk_busy.clone());
            thread::spawn(move || {
                *free.lock().unwrap() = crate::platform::sys::free_disk_bytes(&dir);
                busy.store(false, Ordering::Release);
            });
        }
        // Muted by hand (not waiting for push-to-talk), while something is recorded or streamed.
        let eligible = self.config.mic && self.config.mic_muted && !self.mic_waiting_to_talk() && self.is_session_active() && self.mic.is_some() && !input_failed(&self.mic);
        // Before the gate, the compressor and the volume: a closed gate or a mute must not hide
        // the voice it warns about.
        let peak = self.mic.as_ref().map_or(0.0, |mic| mic.shared.raw_peak());
        self.telemetry.mic_warning = self.telemetry.talk.update(eligible, peak, now);
    }

    fn update_camera_texture(&mut self, ctx: &egui::Context) {
        let Some(camera) = &self.camera else { return };
        // Not drawn while the preview is disabled; it catches up when enabled again.
        if !self.config.preview && !self.picking_region {
            return;
        }
        let seq = camera.shared.seq.load(Ordering::Relaxed);
        if self.camera_seq == Some(seq) {
            return;
        }
        self.camera_seq = Some(seq);
        let Some(frame) = camera.shared.latest.lock().unwrap().clone() else {
            // The camera stopped: its last picture goes.
            self.camera_texture = None;
            return;
        };
        let rgba: Vec<u8> = frame.bgra.as_chunks::<4>().0.iter().flat_map(|&[b, g, r, a]| [r, g, b, a]).collect();
        let image = egui::ColorImage::from_rgba_unmultiplied([frame.width as usize, frame.height as usize], &rgba);
        match &mut self.camera_texture {
            Some(t) => t.set(image, TextureOptions::LINEAR),
            None => self.camera_texture = Some(ctx.load_texture("camera", image, TextureOptions::LINEAR)),
        }
    }

    fn update_texture(&mut self, ctx: &egui::Context) {
        let Some(session) = self.active_session().or(self.preview.as_ref()) else { return };
        let (seq, image) = {
            let guard = session.shared.preview.lock().unwrap();
            let Some(frame) = guard.as_ref() else { return };
            if self.texture_seq == Some(frame.seq) && self.texture.is_some() {
                return;
            }
            (frame.seq, egui::ColorImage::from_rgba_unmultiplied(frame.size, &frame.rgba))
        };
        self.texture_seq = Some(seq);
        match &mut self.texture {
            Some(t) => t.set(image, TextureOptions::LINEAR),
            None => self.texture = Some(ctx.load_texture("preview", image, TextureOptions::LINEAR)),
        }
    }

    fn open_settings(&mut self) {
        self.open_settings_page(SettingsPage::General);
    }

    fn open_settings_page(&mut self, page: SettingsPage) {
        self.refresh_devices();
        self.settings = Some(SettingsDialog {
            draft: self.config.clone(),
            page,
            capturing: None,
            show_stream_key: false,
            source: self.shown_session().and_then(Session::capture_size),
        });
        self.sync_hotkeys();
    }

    /// Opens the TikTok login window; the worker fills the server and key when it is done.
    fn start_tiktok(&mut self, ctx: &egui::Context, request: tiktok::RoomRequest) {
        if self.tiktok_job.is_some() {
            return;
        }
        // The previous room is still being closed in the browser; one browser at a time.
        if self.tiktok_end.is_some() {
            self.set_status(
                tr!(
                    "Terminando el LIVE de TikTok: espera un momento.",
                    "Ending the TikTok LIVE: wait a moment."
                ),
                None,
                false,
            );
            return;
        }
        self.tiktok_state = TikTokState::Working { stage: TikTokStage::Opening };
        let browser = request.browser.shown_name();
        self.tiktok_job = Some(tiktok::Job::start(request, ctx.clone()));
        self.set_status(
            tr!("Abriendo TikTok en {}…", "Opening TikTok in {}…", browser),
            None,
            false,
        );
        ctx.request_repaint();
    }

    fn cancel_tiktok(&mut self) {
        if let Some(job) = self.tiktok_job.take() {
            job.cancel();
        }
        self.tiktok_state = TikTokState::Idle;
        self.tiktok_then_stream = false;
    }

    /// Reports the room closing once TikTok answers.
    fn poll_tiktok_end(&mut self, ctx: &egui::Context) {
        let Some(job) = &self.tiktok_end else { return };
        let event = match job.rx.try_recv() {
            Ok(event) => event,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => tiktok::EndEvent::Failed(
                tr!(
                    "Se detuvo el cierre del LIVE de TikTok.",
                    "Ending the TikTok LIVE stopped."
                )
                .to_owned(),
            ),
        };
        self.tiktok_end = None;
        match event {
            tiktok::EndEvent::Ended => {
                // A TikTok key belongs to one live: keeping it would only fail the next start.
                if self.config.stream.service == StreamService::TikTokLive {
                    self.config.stream.key.clear();
                    if let Some(dialog) = &mut self.settings {
                        dialog.draft.stream.key.clear();
                    }
                }
                self.tiktok_state = TikTokState::Idle;
                self.set_status(
                    tr!(
                        "LIVE de TikTok cerrado: los espectadores ya no ven la sala.",
                        "TikTok LIVE ended: viewers no longer see the room."
                    ),
                    None,
                    false,
                );
            }
            tiktok::EndEvent::Failed(error) => {
                self.set_status(tr!("TikTok: {}", "TikTok: {}", error), None, true);
            }
        }
        ctx.request_repaint();
    }

    /// Receives the login worker's stages; on a room, copies TikTok's server and key into the
    /// stream settings (and the open dialog's draft), then starts the stream if that is what
    /// the Start Streaming button asked for.
    fn poll_tiktok(&mut self, ctx: &egui::Context) {
        self.poll_tiktok_end(ctx);
        self.tiktok_ui.poll();
        self.poll_tiktok_viewers(ctx);
        let mut events = Vec::new();
        let mut finished = false;
        if let Some(job) = &self.tiktok_job {
            loop {
                match job.rx.try_recv() {
                    Ok(event) => events.push(event),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        finished = true;
                        break;
                    }
                }
            }
            if events
                .iter()
                .any(|event| matches!(event, TikTokEvent::Ready(_) | TikTokEvent::Failed(_)))
            {
                finished = true;
            }
        }
        if events.is_empty() && !finished {
            return;
        }
        let mut start_stream = false;
        for event in events {
            match event {
                TikTokEvent::Stage(stage) => self.tiktok_state = TikTokState::Working { stage },
                TikTokEvent::Ready(room) => {
                    let server = room.server.clone();
                    let key = room.key.clone();
                    // Through switch_service: the target it replaces is kept in its own profile.
                    self.config.stream.switch_service(StreamService::TikTokLive);
                    self.config.stream.server = server.clone();
                    self.config.stream.key = key.clone();
                    if let Some(dialog) = &mut self.settings {
                        dialog.draft.stream.switch_service(StreamService::TikTokLive);
                        dialog.draft.stream.server = server;
                        dialog.draft.stream.key = key;
                    }
                    self.tiktok_room = room.id.clone();
                    self.tiktok_viewers = None;
                    self.tiktok_state = TikTokState::Ready { room, at: Instant::now() };
                    self.set_status(
                        tr!(
                            "Clave de TikTok lista. Inicia la transmisión en los próximos 5 minutos.",
                            "TikTok stream key ready. Start streaming within 5 minutes."
                        ),
                        None,
                        false,
                    );
                    start_stream = self.tiktok_then_stream;
                }
                TikTokEvent::Failed(error) => {
                    self.tiktok_state = TikTokState::Failed(error.clone());
                    self.set_status(
                        tr!("TikTok: {}", "TikTok: {}", error),
                        None,
                        true,
                    );
                }
            }
        }
        if finished {
            self.tiktok_job = None;
            if matches!(&self.tiktok_state, TikTokState::Working { .. }) {
                self.tiktok_state = TikTokState::Idle;
            }
        }
        ctx.request_repaint();
        if start_stream {
            self.tiktok_then_stream = false;
            // Start Streaming opened this dialog only to show the sign-in.
            if self.settings.as_ref().is_some_and(|dialog| dialog.page == SettingsPage::Stream) {
                self.settings = None;
                self.sync_hotkeys();
            }
            self.start_streaming(ctx);
        }
    }

    /// Asks TikTok for the viewer count while streaming to the room the sign-in created; once
    /// that stream stops, the room is over and its id forgotten.
    fn poll_tiktok_viewers(&mut self, ctx: &egui::Context) {
        let on_tiktok = self.is_streaming() && self.config.stream.service == StreamService::TikTokLive;
        match (&self.tiktok_viewers, on_tiktok, &self.tiktok_room) {
            (None, true, Some(id)) => self.tiktok_viewers = Some(tiktok::ViewerWatch::start(id.clone(), ctx.clone())),
            (Some(_), false, _) => (self.tiktok_viewers, self.tiktok_room) = (None, None),
            _ => {}
        }
    }

    /// The TikTok block's texts and state, for the settings page.
    fn tiktok_view(&self) -> TikTokView {
        let busy = self.tiktok_job.is_some();
        // The browser as Settings shows it now (the draft), which is the one a login opens.
        let browser = self
            .settings
            .as_ref()
            .map_or(self.config.stream.tiktok_browser, |dialog| dialog.draft.stream.tiktok_browser)
            .shown_name();
        match &self.tiktok_state {
            TikTokState::Idle => TikTokView {
                busy,
                ready: false,
                error: false,
                status: tr!(
                    "Inicia sesión para obtener la clave automáticamente.",
                    "Log in to get the stream key automatically."
                )
                .to_owned(),
                detail: tr!(
                    "Se abre una ventana de {}. La cuenta necesita acceso a LIVE y la clave se rellena aquí al terminar.",
                    "A {} window opens. The account needs LIVE access and the key is filled in here when done.",
                    browser
                ),
            },
            TikTokState::Working { stage } => TikTokView {
                busy,
                ready: false,
                error: false,
                status: match stage {
                    TikTokStage::Opening => {
                        tr!("Abriendo {}…", "Opening {}…", browser)
                    }
                    TikTokStage::WaitingForLogin => {
                        tr!("Esperando el inicio de sesión en TikTok…", "Waiting for the TikTok sign-in…").to_owned()
                    }
                    TikTokStage::CreatingRoom => {
                        tr!("Creando la sala en vivo…", "Creating the live room…").to_owned()
                    }
                },
                detail: tr!(
                    "Termina de iniciar sesión en la ventana de {}. Esta ventana sigue esperando.",
                    "Finish signing in in the {} window. This window keeps waiting.",
                    browser
                ),
            },
            TikTokState::Ready { room, at } => {
                let expired = at.elapsed() > Duration::from_secs(4 * 60 + 30);
                TikTokView {
                    busy,
                    ready: !expired,
                    error: false,
                    status: if expired {
                        tr!("La clave puede haber caducado. Obtén una nueva.", "The key may have expired. Get a new one.").to_owned()
                    } else {
                        tr!("Clave de transmisión lista.", "Stream key ready.").to_owned()
                    },
                    detail: room.share_url.clone().unwrap_or_else(|| {
                        tr!(
                            "El servidor y la clave ya están rellenos; pulsa Aceptar y luego Iniciar transmisión.",
                            "The server and key are filled in; press OK and then Start Streaming."
                        )
                        .to_owned()
                    }),
                }
            }
            TikTokState::Failed(error) => TikTokView {
                busy,
                ready: false,
                error: true,
                status: error.clone(),
                detail: tr!(
                    "Vuelve a intentarlo, o usa Personalizado (RTMP / RTMPS) con la clave del TikTok LIVE Center.",
                    "Try again, or use Custom (RTMP / RTMPS) with the key from TikTok LIVE Center."
                )
                .to_owned(),
            },
        }
    }

    fn apply_settings(&mut self, new: Config) {
        let old = self.config.clone();
        // Only Settings' fields come from its draft. Hotkeys and completed jobs can change
        // the live mute and recording state while the dialog is open.
        let c = &mut self.config;
        c.output_dir = typed_output_dir(new.output_dir, &c.output_dir);
        c.language = new.language;
        c.theme = new.theme;
        c.minimize_to_tray = new.minimize_to_tray;
        c.notifications = new.notifications;
        c.confirm_stream_start = new.confirm_stream_start;
        c.confirm_stream_stop = new.confirm_stream_stop;
        c.record_with_stream_settings = new.record_with_stream_settings;
        c.auto_record_when_streaming = new.auto_record_when_streaming;
        c.keep_recording_when_stream_stops = new.keep_recording_when_stream_stops;
        c.auto_start_replay_on_launch = new.auto_start_replay_on_launch;
        c.check_updates = new.check_updates;
        c.hide_from_capture = new.hide_from_capture;
        c.quality = new.quality;
        c.recording_bitrate_kbps = new.recording_bitrate_kbps;
        c.replay_seconds = new.replay_seconds;
        c.stream = new.stream;
        c.vertical_output = new.vertical_output;
        c.system_audio = new.system_audio;
        c.system_device = new.system_device;
        c.mic = new.mic;
        c.mic_device = new.mic_device;
        c.mic_denoise = new.mic_denoise;
        c.monitor_device = new.monitor_device;
        // Turned on: the usual track layout, unless the tracks were set by hand already.
        if new.multi_track_audio && !c.multi_track_audio {
            c.apply_track_preset();
        }
        c.multi_track_audio = new.multi_track_audio;
        c.resolution = new.resolution.clamped();
        c.fps = new.fps;
        c.video_codec = new.video_codec;
        c.video_encoder = new.video_encoder;
        c.gpu_adapter = new.gpu_adapter;
        c.filename_template = new.filename_template;
        c.split_mode = new.split_mode.clamped();
        c.preview_fps = new.preview_fps;
        c.hotkeys = new.hotkeys;
        c.hotkeys.move_seconds_up();
        // A recording keeps its canvas until it stops.
        let canvas_changed = (c.canvas, c.vertical_layout) != (new.canvas, new.vertical_layout) && !matches!(self.rec, RecState::Active { .. });
        if canvas_changed {
            (c.canvas, c.vertical_layout) = (new.canvas, new.vertical_layout);
            for scene in &mut c.scenes {
                scene.apply_canvas(new.canvas, new.vertical_layout);
            }
        }
        let c = &self.config;
        // Also when a chosen device was plugged in or out since its input started.
        let on_other = |input: &Option<Input>, wanted: Option<&str>| input.as_ref().is_some_and(|i| i.device.as_deref() != wanted);
        let system_changed = (old.system_audio, &old.system_device) != (c.system_audio, &c.system_device) || on_other(&self.system, self.system_device());
        let mic_changed = (old.mic, &old.mic_device) != (c.mic, &c.mic_device) || on_other(&self.mic, connected(&c.mic_device, &self.mic_devices));
        if old.theme != c.theme {
            apply_theme(&self.ctx, c.theme);
        }
        if old.language != c.language {
            if let Some(warning) = apply_language(&self.ctx, c.language, crate::platform::sys::cjk_font) {
                self.set_status(warning, None, true);
            }
            crate::scene::localize_default_names(&mut self.config.scenes);
            // Source names are translated ("Pantalla 1" / "Display 1").
            self.refresh_source_list();
            self.config.source_label = self.selected_source().map(|s| s.label.clone());
        }
        // OK also tries again a device that failed, when no session reads it.
        let active = self.is_session_active();
        if restart_on_ok(system_changed, input_failed(&self.system), active) {
            self.restart_input(InputKind::System);
        }
        if restart_on_ok(mic_changed, input_failed(&self.mic), active) {
            self.restart_input(InputKind::Microphone);
        }
        if let Some(mic) = &self.mic {
            mic.shared.set_denoise(self.config.mic_denoise);
        }
        self.apply_capture_visibility();
        // A recording keeps its preview rate until it stops.
        if old.preview_fps != self.config.preview_fps || canvas_changed {
            self.load_scene_into_legacy();
            let ctx = self.ctx.clone();
            self.restart_preview(&ctx);
        }
        self.sync_vertical(None);
        if let Err(e) = self.config.save() {
            let text = tr!("No se pudieron guardar los ajustes: {}", "Could not save the settings: {}", e);
            self.settings_error = Some(text.clone());
            self.set_status(text, None, true);
        }
    }

    /// Saves the settings once a second when they changed (a volume, a mute, the region…):
    /// signing out or shutting down Windows ends LiVox without its exit, which saved them.
    fn save_changed_settings(&mut self) {
        if self.settings_checked.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.settings_checked = Instant::now();
        let Ok(now) = serde_json::to_string(&self.config) else { return };
        if now != self.saved_settings && self.config.save().is_ok() {
            self.saved_settings = serde_json::to_string(&self.config).unwrap_or(now);
            // The error is no longer true; another message shown since stays.
            if let Some(text) = self.settings_error.take()
                && self.status.as_ref().is_some_and(|status| status.text == text)
            {
                self.status = None;
            }
        }
    }

    /// Registers the configured hotkeys, reporting the ones another application already uses.
    fn bind_hotkeys(&mut self) {
        self.hotkeys_bound = true;
        let Some(hotkeys) = &mut self.hotkeys else { return };
        let (bindings, actions) = hotkey_bindings(&self.config.hotkeys);
        // Before they are registered: a press of a new one must not be read as the old list's.
        *self.bound_actions.lock().unwrap() = actions.clone();
        let failed = hotkeys.bind(&bindings);
        self.talk_bindings = registered_talks(&bindings, &actions, &failed);
        self.set_push_to_talk(!self.talk_bindings.is_empty());
        if !failed.is_empty() {
            let list = failed.join(", ");
            self.set_status(tr!("Atajos no disponibles (¿los usa otra aplicación?): {}", "Hotkeys unavailable (used by another application?): {}", list), None, true);
        }
    }

    fn unbind_hotkeys(&mut self) {
        self.hotkeys_bound = false;
        if let Some(hotkeys) = &mut self.hotkeys {
            hotkeys.unbind();
        }
        self.set_push_to_talk(false);
    }

    /// Turns push-to-talk on or off; either way it starts with its hotkey up, as a release
    /// after the hotkeys changed is never told.
    fn set_push_to_talk(&mut self, on: bool) {
        self.push_to_talk = on;
        self.talking = [false; 2];
        self.apply_mic_gain();
    }

    /// While Settings is open the global hotkeys are let go: registered combinations never reach
    /// the window, so they could not be typed again. But not while a recording or the replay
    /// buffer runs, which locks every setting: Stop and Pause must still work from a game.
    fn sync_hotkeys(&mut self) {
        let wanted = hotkeys_wanted(self.settings.is_some(), self.is_session_active());
        if wanted != self.hotkeys_bound {
            if wanted {
                self.bind_hotkeys();
            } else {
                self.unbind_hotkeys();
            }
        }
    }

    /// Keeps the window out of captures only while it would end up in one: with the setting on,
    /// a running session excludes it; idle, it stays visible so screenshots (Snipping Tool,
    /// Print Screen, another app) show the window rather than a transparent hole.
    fn apply_capture_visibility(&mut self) {
        let exclude = self.config.hide_from_capture && self.is_session_active();
        if self.capture_excluded == exclude {
            return;
        }
        self.capture_excluded = exclude;
        if let Some(window) = self.native_window {
            crate::platform::sys::exclude_from_capture(window, exclude);
        }
    }

    // ------------------------------------------------------------------ main window

    fn menu_bar(&mut self, ui: &mut egui::Ui, frame: &eframe::Frame) {
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button(tr!("Archivo", "File"), |ui| {
                if ui.button(tr!("Hacer captura de pantalla", "Take Screenshot")).clicked() {
                    self.take_screenshot(ui.ctx());
                    ui.close();
                }
                if ui.button(tr!("Mostrar grabaciones", "Show Recordings")).clicked() {
                    crate::platform::sys::open_folder(&self.config.output_dir);
                    ui.close();
                }
                if ui.button(tr!("Ajustes", "Settings")).clicked() {
                    self.open_settings();
                    ui.close();
                }
                if ui.button(tr!("Exportar ajustes…", "Export Settings…")).clicked() {
                    ui.close();
                    self.export_settings(frame);
                }
                if cfg!(windows) {
                    let label = if self.update_check.is_some() {
                        tr!("Buscando actualizaciones…", "Checking for updates…")
                    } else {
                        tr!("Buscar actualizaciones…", "Check for updates…")
                    };
                    if ui.add_enabled(!matches!(self.updating, Updating::Downloading(_)), Button::new(label)).clicked() {
                        self.check_for_updates(ui.ctx(), true);
                        ui.close();
                    }
                }
                ui.separator();
                if ui.button(tr!("Salir", "Exit")).clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
            ui.menu_button(tr!("Ver", "View"), |ui| {
                if ui.checkbox(&mut self.stream_ui.stats_open, tr!("Estadísticas", "Stats")).clicked() {
                    ui.close();
                }
                if ui.button(tr!("Duplicación del teléfono (Android y iOS)…", "Phone Mirroring (Android & iOS)…")).clicked() {
                    self.open_phone_window();
                    ui.close();
                }
            });
            self.profile_menu(ui, frame);
        });
    }

    /// What the preview's tally shows: LIVE (or its connection's state) and REC, or Standby.
    fn tallies(&self) -> Vec<(Tally, String)> {
        let clock = |secs: u64| format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60);
        let mut tallies = Vec::new();
        if let RecState::Active { stream: Some(client), .. } = &self.rec {
            let st = client.status();
            tallies.push(match &st.state {
                StreamConnectionState::Live => (Tally::Live, format!("LIVE {}", clock(st.live_since.map_or(0, |t| t.elapsed().as_secs())))),
                StreamConnectionState::Connecting => (Tally::Waiting, tr!("Conectando…", "Connecting…").to_owned()),
                StreamConnectionState::Reconnecting(n) => (Tally::Waiting, format!("{} (#{n})", tr!("Reconectando…", "Reconnecting…"))),
                StreamConnectionState::Failed(_) => (Tally::Waiting, tr!("Error de transmisión", "Stream error").to_owned()),
                StreamConnectionState::Stopped => (Tally::Standby, "LIVE 00:00:00".to_owned()),
            });
        }
        if let (Some(session), RecState::Active { recording: Some(_), .. }) = (self.active_session(), &self.rec) {
            let (recorded, paused) = {
                let outputs = session.shared.outputs.lock().unwrap();
                (outputs.recorded(), outputs.file_paused())
            };
            let text = format!("REC {}", clock(recorded.as_secs()));
            tallies.push((if paused { Tally::Paused } else { Tally::Rec }, text));
        }
        if tallies.is_empty() {
            tallies.push((Tally::Standby, tr!("En espera", "Standby").to_owned()));
        }
        tallies
    }

    /// Under the monitor: the canvas size, the rate and the zoom on the left, the tally on the right.
    fn preview_strip(&self, ui: &egui::Ui, strip: Rect, frame: Option<(u32, u32)>, canvas: Rect, tallies: &[(Tally, String)]) {
        let painter = ui.painter_at(strip);
        let y = strip.center().y;
        let mut right = strip.right();
        for (tally, text) in tallies.iter().rev() {
            right = paint_tally(&painter, right, y, *tally, text).left() - 6.0;
        }
        if let Some((w, h)) = frame.filter(|&(w, _)| w > 0) {
            let zoom = canvas.width() * ui.ctx().pixels_per_point() / w as f32 * 100.0;
            let text = format!("{w}×{h}  ·  {} fps  ·  {zoom:.0}%", self.config.fps);
            let galley = painter.layout_no_wrap(text, FontId::monospace(11.0), pal().text_secondary);
            // Left out when the tally needs the room (a narrow window).
            if strip.left() + 2.0 + galley.size().x + 12.0 <= right {
                painter.galley(pos2(strip.left() + 2.0, y - galley.size().y / 2.0), galley, pal().text_secondary);
            }
        }
    }

    /// Whether Stretch to 16:9 applies to a frame of `size` from `session`: the checkbox is
    /// on, no region is set or being picked, and, while recording, the frame is the size the
    /// recording was set up for. The preview and the screenshot use the same check, as the
    /// recording does, except on Linux with a GPU, where a resized window stays stretched.
    fn stretch_applies(&self, session: Option<&Session>, size: Option<(u32, u32)>) -> bool {
        // On Windows the canvas is stretched already: the preview shows it as it is.
        cfg!(not(windows))
            && self.config.stretch_16_9
            && self.config.region.is_none()
            && !self.picking_region
            && session.and_then(Session::recorded_area).is_none_or(|area| {
                size.is_some_and(|s| (s.0 & !1, s.1 & !1) == area)
            })
    }

    /// Above the preview, with a vertical canvas beside the main one: Landscape | Vertical.
    fn preview_tabs(&mut self, ui: &mut egui::Ui) {
        let mut picked = None;
        ui.horizontal(|ui| {
            for (tab, text) in [(PreviewTab::Landscape, tr!("Horizontal", "Landscape")), (PreviewTab::Vertical, tr!("Vertical", "Vertical"))] {
                let tone = if self.config.preview_tab == tab { Tone::Primary } else { Tone::Quiet };
                if toned_button(ui, tone, text, vec2(90.0, 0.0)).clicked() {
                    picked = Some(tab);
                }
            }
        });
        ui.add_space(4.0);
        if let Some(tab) = picked.filter(|&t| t != self.config.preview_tab) {
            self.config.preview_tab = tab;
            if let Err(e) = self.config.save() {
                self.set_status(tr!("No se pudieron guardar los ajustes: {}", "Could not save the settings: {}", e), None, true);
            }
            self.sync_vertical(None);
        }
    }

    fn preview_area(&mut self, ui: &mut egui::Ui) {
        // The vertical canvas's tab is Windows' only: the Linux recording draws no layers.
        if self.second_canvas_size().is_some() {
            self.preview_tabs(ui);
        }
        let vertical = cfg!(windows) && self.vertical_shown();
        // On the Vertical tab, a line under the strip says where the layers are placed.
        let hint = if vertical { PREVIEW_STRIP } else { 0.0 };
        // The monitor, then its info strip: what the canvas is, and the tally.
        let available = ui.available_size();
        let monitor = vec2(available.x, (available.y - PREVIEW_STRIP - 4.0 - hint).max(0.0));
        let (rect, response) = ui.allocate_exact_size(monitor, Sense::click_and_drag());
        let strip = Rect::from_min_size(pos2(rect.left(), rect.bottom() + 4.0), vec2(rect.width(), PREVIEW_STRIP));
        ui.allocate_space(vec2(available.x, PREVIEW_STRIP + 4.0 + hint));
        if vertical {
            let text = tr!("Las capas se colocan en la pestaña Horizontal.", "Layers are placed on the Landscape tab.");
            let at = pos2(rect.center().x, strip.bottom() + hint / 2.0);
            ui.painter().text(at, Align2::CENTER_CENTER, text, FontId::proportional(12.0), pal().text_secondary);
        }
        let (source, stretch) = {
            let session = self.active_session().or(self.preview.as_ref());
            let source = session.and_then(Session::source_size);
            // Stretch to 16:9 shows the source filling the frame, as the recording will; a
            // region is pixel-exact and keeps the source shape, and one being picked is drawn
            // on the source as it is, so the picked region is in source pixels. While
            // recording, the stretch applies only while the frame is the size the recording
            // was set up for, as the recording does: a window resized during the recording
            // is shown as without Stretch (on Linux with a GPU the recording keeps stretching).
            let stretch = self.stretch_applies(session, source);
            (source, stretch)
        };
        // The Vertical tab shows the 9:16 canvas, centered on the bezel.
        let (source, stretch) = if vertical { (self.vertical_canvas(), false) } else { (source, stretch) };
        let preview_source = if stretch {
            source.map(|s| crate::config::canvas_size(true, s))
        } else {
            source
        };
        let mut screenshot = false;
        response.context_menu(|ui| {
            if ui.button(tr!("Hacer captura de pantalla", "Take Screenshot")).clicked() {
                screenshot = true;
                ui.close();
            }
            if ui.checkbox(&mut self.config.preview, tr!("Habilitar vista previa", "Enable Preview")).clicked() {
                ui.close();
            }
            // The layer right-clicked (selected by it), as in OBS's Transform menu.
            #[cfg(windows)]
            if !vertical && let Some(id) = self.scene_ui.selected.filter(|&id| self.config.scene().find(id).is_some_and(|i| !i.locked)) {
                ui.separator();
                self.arrange_menu(ui, id);
            }
        });
        if screenshot {
            self.take_screenshot(ui.ctx());
        }
        let painter = ui.painter_at(rect);
        let picture = self.texture.as_ref().map(|t| t.resolution());
        // Room around the canvas for the handles of a layer on its edge: half of each is outside.
        #[cfg(windows)]
        let room = rect.shrink(PREVIEW_PADDING.min(rect.width().min(rect.height()) / 8.0));
        #[cfg(not(windows))]
        let room = rect;
        let (canvas, _) = preview_canvas(room, ui.ctx().pixels_per_point(), preview_source, picture);
        // The capture thread makes the preview from the raw frame, so ask for the width the
        // source is drawn at, not the stretched width: for a narrow source the stretched
        // width asks it to read back and downscale up to three times more pixels than are
        // drawn. (Without Stretch the two widths are the same.)
        let (_, source_pixels) = preview_canvas(room, ui.ctx().pixels_per_point(), source, picture);
        if let Some(session) = self.active_session().or(self.preview.as_ref()) {
            session.shared.preview_width.store(source_pixels, Ordering::Relaxed);
        }
        painter.rect_filled(canvas, 0.0, Color32::BLACK);
        let tallies = self.tallies();
        if tallies.iter().any(|(t, _)| matches!(t, Tally::Live | Tally::Rec)) {
            // Going out: the monitor's edge turns red, outside the picture.
            painter.rect_stroke(canvas, 0.0, Stroke::new(2.0, pal().tally_red), egui::StrokeKind::Outside);
        } else {
            painter.rect_stroke(canvas, 0.0, Stroke::new(1.0, pal().hairline), egui::StrokeKind::Outside);
        }
        self.preview_strip(ui, strip, preview_source, canvas, &tallies);
        if !self.config.preview && !self.picking_region && self.selected.is_some() {
            let msg = tr!("Vista previa desactivada · clic derecho para activarla", "Preview disabled · right-click to enable it");
            painter.text(canvas.center(), Align2::CENTER_CENTER, msg, FontId::proportional(15.0), pal().text_secondary);
            return;
        }
        match &self.texture {
            Some(texture) => {
                let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                painter.image(texture.id(), canvas, uv, Color32::WHITE);
            }
            None => {
                let msg = if self.selected.is_none() { tr!("Añade una fuente con el botón +", "Add a source with the + button") } else { "" };
                painter.text(canvas.center(), Align2::CENTER_CENTER, msg, FontId::proportional(15.0), pal().text_secondary);
            }
        }
        let Some(source) = source.filter(|_| self.texture.is_some()) else { return };
        // The canvas shows every layer, the region cut out already: the layers can be picked,
        // moved and resized on it.
        #[cfg(windows)]
        {
            if self.picking_region {
                self.pick_region(ui, &response, &painter, canvas, source);
            } else if !vertical {
                // Layers are picked and moved on the landscape canvas only.
                self.scene_preview(ui, &response, &painter, canvas, source);
            }
        }
        #[cfg(not(windows))]
        let area = self.config.region.and_then(|r| r.fit(source));
        // The frame the recording is on: the region, or the whole source stretched to 16:9.
        #[cfg(not(windows))]
        let frame = preview_source.unwrap_or(source);
        #[cfg(not(windows))]
        let camera = self.overlay().zip(self.camera_texture.as_ref().map(|t| (t.id(), t.resolution())));
        #[cfg(not(windows))]
        if let Some((place, (texture, size))) = camera
            && !self.picking_region
        {
            // The overlay sits in the recorded area, at the recording's size: the region, or
            // the whole frame. Placed on the source, the stretch would squash it and move it,
            // while the recording places it on the frame.
            let area = area.unwrap_or(Region { x: 0, y: 0, width: frame.0, height: frame.1 });
            let at = camera::overlay_rect((area.width, area.height), (size[0] as u32, size[1] as u32), place);
            let rect = region_rect(Region { x: area.x + at.0, y: area.y + at.1, width: at.2, height: at.3 }, canvas, frame);
            painter.image(texture, rect, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
            self.move_camera(ui, &painter, rect, at, (area.width, area.height), frame.0 as f32 / canvas.width());
        }
        #[cfg(not(windows))]
        if self.picking_region {
            self.pick_region(ui, &response, &painter, canvas, source);
        } else if let Some(region) = self.config.region.and_then(|r| r.fit(source)) {
            outline_region(&painter, canvas, region_rect(region, canvas, source));
        }
    }

    /// Drag the webcam on the preview to move it, or its corner to resize it. `at` is where it is
    /// on the recorded `area` (pixels), drawn at `rect`; `scale` is pixels per point. (On Windows
    /// the webcam is a layer like the others: see `scene_preview`.)
    #[cfg_attr(windows, allow(dead_code))]
    fn move_camera(&mut self, ui: &egui::Ui, painter: &egui::Painter, rect: Rect, at: PixelRect, area: (u32, u32), scale: f32) {
        let id = ui.scope_id().with("camera overlay");
        let body = ui.interact(rect, id, Sense::drag());
        let handle = Rect::from_center_size(rect.max, vec2(12.0, 12.0));
        let corner = ui.interact(handle, id.with("corner"), Sense::drag());
        let resizing = corner.hovered() || corner.dragged();
        if body.drag_started() || corner.drag_started() {
            self.camera_drag = Some(CameraDrag { from: at, resize: corner.drag_started(), moved: egui::Vec2::ZERO });
        }
        let mut moved_to = None;
        if let Some(drag) = &mut self.camera_drag {
            drag.moved += body.drag_delta() + corner.drag_delta();
            let place = drag.place(area, drag.moved * scale);
            if let Some(camera) = &mut self.config.camera {
                camera.place = place;
                moved_to = Some(place);
            }
            if body.drag_stopped() || corner.drag_stopped() || !(body.dragged() || corner.dragged()) {
                self.camera_drag = None;
            }
        }
        // While recording or with the replay buffer on, the webcam moves there too.
        if let Some(place) = moved_to
            && let Some(session) = self.active_session()
        {
            session.set_webcam_place(place);
        }
        if resizing || self.camera_drag.as_ref().is_some_and(|d| d.resize) {
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeNwSe);
        } else if body.dragged() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
        } else if body.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
        }
        if body.hovered() || resizing || self.camera_drag.is_some() {
            painter.rect_stroke(rect, 0.0, Stroke::new(1.5, pal().accent_bright), egui::StrokeKind::Inside);
            painter.rect_filled(handle.shrink(2.0), 1.0, pal().accent_bright);
        }
        body.on_hover_text(tr!("Arrastra para mover la cámara; arrastra su esquina para cambiar el tamaño", "Drag to move the camera; drag its corner to resize it"));
    }

    /// Drag on the preview to choose the region to record; Escape cancels.
    fn pick_region(&mut self, ui: &egui::Ui, response: &egui::Response, painter: &egui::Painter, canvas: Rect, source: (u32, u32)) {
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            (self.picking_region, self.region_drag) = (false, None);
            return;
        }
        let pointer = response.interact_pointer_pos();
        if response.drag_started()
            && let Some(p) = pointer
        {
            self.region_drag = Some((p, p));
        }
        if let (Some(drag), Some(p)) = (&mut self.region_drag, pointer) {
            drag.1 = p;
        }
        match self.region_drag {
            Some((start, end)) => {
                let selection = Rect::from_two_pos(start, end).intersect(canvas);
                outline_region(painter, canvas, selection);
                if response.drag_stopped() {
                    self.config.region = picked_region(self.config.region, selection, canvas, source);
                    (self.picking_region, self.region_drag) = (false, None);
                }
            }
            None => {
                painter.rect_filled(canvas, 0.0, Color32::from_black_alpha(90));
                let hint = tr!("Arrastra para elegir la región que se grabará · Esc para cancelar", "Drag to choose the region to record · Esc to cancel");
                painter.text(canvas.center(), Align2::CENTER_CENTER, hint, FontId::proportional(15.0), Color32::WHITE);
            }
        }
    }

    fn docks(&mut self, ui: &mut egui::Ui) {
        let gap = 4.0;
        let width = ui.available_width() - gap * 2.0;
        let height = ui.available_height();
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            let width = width - gap;
            dock(ui, tr!("Escenas", "Scenes"), vec2(width * 0.19, height), |ui| self.scenes_dock(ui));
            dock(ui, tr!("Fuentes", "Sources"), vec2(width * 0.24, height), |ui| self.sources_dock(ui));
            dock(ui, tr!("Mezclador de audio", "Audio Mixer"), vec2(width * 0.31, height), |ui| self.mixer_dock(ui));
            dock(ui, tr!("Controles", "Controls"), vec2(width * 0.26, height), |ui| self.controls_dock(ui));
        });
    }

    fn mixer_dock(&mut self, ui: &mut egui::Ui) {
        // Three channels do not always fit the dock's height.
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| self.mixer_channels(ui));
    }

    /// Three tiers, as on a control surface: the stream (the one main action), recording and the
    /// replay buffer, then the utilities.
    fn controls_dock(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let full = ui.available_width();
        let (main, height) = (34.0, 28.0);
        let saving = matches!(self.rec, RecState::Saving(_));
        let stream_hint = hotkey_hint(&self.config.hotkeys.stream, &self.config.hotkeys.second.stream);
        if self.stream_ui.flushing {
            let text = tr!("Descartar retraso y detener", "Discard Delay & Stop Now");
            let button = toned(ui, Tone::Live, |ui| ui.add_sized([full, main], Button::new(text)));
            if button.on_hover_text(self.flush_text()).clicked() {
                self.discard_delay_and_stop(&ctx);
            }
        } else if self.is_streaming() {
            let text = tr!("Detener transmisión", "Stop Streaming");
            let button = toned(ui, Tone::Live, |ui| ui.add_sized([full, main], Button::new(text)));
            status_dot(ui, &button, text, Color32::WHITE);
            if button.on_hover_text(stream_hint).clicked() {
                self.handle(&ctx, Action::ToggleStream);
            }
        } else {
            let start = Button::new(tr!("Iniciar transmisión", "Start Streaming"));
            let button = toned(ui, Tone::Primary, |ui| ui.add_enabled_ui(!saving, |ui| ui.add_sized([full, main], start)).inner);
            if button.on_hover_text(stream_hint).clicked() {
                self.handle(&ctx, Action::ToggleStream);
            }
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            match &self.rec {
                RecState::Idle | RecState::Active { recording: None, .. } => {
                    if ui.add_sized([full, height], Button::new(tr!("Iniciar Grabación", "Start Recording"))).on_hover_text(hotkey_hint(&self.config.hotkeys.record, &self.config.hotkeys.second.record)).clicked() {
                        self.handle(&ctx, Action::ToggleRecording);
                    }
                }
                RecState::Active { .. } => {
                    let text = tr!("Detener Grabación", "Stop Recording");
                    let paused = self.is_paused();
                    let stop = ui.add_sized([full - height - 4.0, height], Button::new(text));
                    status_dot(ui, &stop, text, if paused { pal().amber } else { pal().red });
                    if stop.on_hover_text(hotkey_hint(&self.config.hotkeys.record, &self.config.hotkeys.second.record)).clicked() {
                        self.handle(&ctx, Action::ToggleRecording);
                    }
                    let tip = if paused { tr!("Reanudar Grabación", "Resume Recording") } else { tr!("Pausar Grabación", "Pause Recording") };
                    if icon_button(ui, if paused { Icon::Play } else { Icon::Pause }, height, self.is_live(), paused)
                        .on_hover_text(format!("{tip} {}", hotkey_hint(&self.config.hotkeys.pause, &self.config.hotkeys.second.pause)))
                        .clicked()
                    {
                        self.handle(&ctx, Action::TogglePause);
                    }
                }
                RecState::Saving(_) => {
                    ui.add_enabled(false, Button::new(tr!("Guardando…", "Saving…")).min_size(vec2(full, height)));
                }
            }
        });
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let hint = hotkey_hint(&self.config.hotkeys.replay, &self.config.hotkeys.second.replay);
            let saving = matches!(self.rec, RecState::Saving(_));
            if self.is_replaying() {
                let text = tr!("Detener búfer de repetición", "Stop Replay Buffer");
                let stop = ui.add_sized([full - height - 4.0, height], Button::new(text));
                status_dot(ui, &stop, text, pal().accent);
                if stop.on_hover_text(hint).clicked() {
                    self.handle(&ctx, Action::ToggleReplay);
                }
                let tip = format!("{} {}", tr!("Guardar repetición", "Save Replay"), hotkey_hint(&self.config.hotkeys.save_replay, &self.config.hotkeys.second.save_replay));
                if icon_button(ui, Icon::Save, height, true, false).on_hover_text(tip).clicked() {
                    self.handle(&ctx, Action::SaveReplay);
                }
            } else {
                let start = Button::new(tr!("Iniciar búfer de repetición", "Start Replay Buffer"));
                let tip = tr!("Guarda en memoria los últimos {} s, para guardarlos cuando quieras. {}", "Keeps the last {} s in memory, to save whenever you want. {}", self.config.replay_seconds, hint);
                if ui.add_enabled_ui(!saving, |ui| ui.add_sized([full, height], start)).inner.on_hover_text(tip).clicked() {
                    self.handle(&ctx, Action::ToggleReplay);
                }
            }
        });
        // The utilities, apart from the outputs: one row when the three fit, else two.
        ui.add_space(6.0);
        let line = ui.cursor().min.y;
        ui.painter().hline(ui.max_rect().x_range(), line, Stroke::new(1.0, pal().hairline));
        ui.add_space(6.0);
        let stats = tr!("Estadísticas", "Stats");
        let settings = tr!("Ajustes", "Settings");
        let exit = tr!("Salir", "Exit");
        let gap = 4.0;
        let one_row = [stats, settings, exit].iter().all(|t| button_width(ui, t) <= (full - 2.0 * gap) / 3.0);
        let mut clicked = None;
        toned(ui, Tone::Quiet, |ui| {
            let rows: &[&[&str]] = if one_row { &[&[stats, settings, exit]] } else { &[&[stats, settings], &[exit]] };
            for row in rows {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    let width = (full - gap * (row.len() - 1) as f32) / row.len() as f32;
                    for &text in *row {
                        if ui.add_sized([width, 24.0], Button::new(text)).clicked() {
                            clicked = Some(text);
                        }
                    }
                });
            }
        });
        match clicked {
            Some(t) if t == stats => self.stream_ui.stats_open = true,
            Some(t) if t == settings => self.open_settings(),
            Some(_) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            None => {}
        }
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.set_min_height(18.0);
            if let Some(status) = &self.status {
                let color = if status.error { pal().red } else { pal().text_secondary };
                let label = ui.add(
                    egui::Label::new(RichText::new(&status.text).small().color(color)).truncate().sense(Sense::click()),
                );
                if let Some(file) = &status.file
                    && label.on_hover_text(tr!("Mostrar en la carpeta", "Show in folder")).clicked()
                {
                    crate::platform::sys::show_in_folder(file);
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                self.recording_indicator(ui);
                separator_dot(ui);
                let cpu = ui.add(egui::Label::new(telemetry(format!("CPU {:>5.1}%", self.cpu.percent), pal().text_secondary)).sense(Sense::click()));
                if cpu.on_hover_text(tr!("Clic para ver las estadísticas", "Click to show the stats")).clicked() {
                    self.stream_ui.stats_open = true;
                }
                self.telemetry_labels(ui);
                self.upscale_indicator(ui);
                if let Some(release) = &self.update {
                    let text = tr!("Nueva versión {} disponible", "New version {} available", release.version);
                    let link = ui.add(egui::Label::new(RichText::new(text).small().color(pal().accent_bright).underline()).sense(Sense::click()));
                    if link.clicked() {
                        self.update_dialog = true;
                    }
                }
            });
        });
    }

    /// The upscale running (how far) or waiting, and a button cancelling them (laid out right to
    /// left).
    fn upscale_indicator(&mut self, ui: &mut egui::Ui) {
        use crate::upscale::View;
        let Some(view) = self.upscaler.view() else { return };
        separator_dot(ui);
        if ui.small_button("×").on_hover_text(tr!("Cancelar el escalado", "Cancel the upscale")).clicked() {
            self.upscaler.cancel_all();
        }
        let text = match view {
            View::Running { tag, percent, queued: 0 } => tr!("Escalando {} · {}%", "Upscaling {} · {}%", tag, percent),
            View::Running { tag, percent, queued } => format!("{} (+{queued})", tr!("Escalando {} · {}%", "Upscaling {} · {}%", tag, percent)),
            View::Queued(n) => tr!("Escalado en cola ({})", "Upscale queued ({})", n),
        };
        ui.label(telemetry(text, pal().accent_bright)).on_hover_text(tr!(
            "Solo se ejecuta mientras no se graba ni se transmite.",
            "Runs only while nothing is recording or streaming."
        ));
    }

    /// Output rate and encoder while a session runs, free disk space, and the microphone warning
    /// (laid out right to left, after the CPU figure).
    fn telemetry_labels(&self, ui: &mut egui::Ui) {
        let t = &self.telemetry;
        if self.is_session_active() {
            if let Some(fps) = t.fps {
                separator_dot(ui);
                ui.label(telemetry(format!("{fps:>5.1} fps"), pal().text_secondary));
            }
            if let Some(name) = &t.encoder {
                separator_dot(ui);
                ui.label(telemetry(encoder_badge(name), pal().accent_bright)).on_hover_text(name);
            }
        }
        if let Some(free) = *t.disk_free.lock().unwrap() {
            let color = match disk_level(free) {
                DiskLevel::Critical => pal().red,
                DiskLevel::Low => pal().amber,
                DiskLevel::Ok => pal().text_secondary,
            };
            separator_dot(ui);
            ui.label(telemetry(tr!("Disco: {}", "Disk: {}", format_bytes(free)), color))
                .on_hover_text(tr!("Espacio libre en la ruta de grabación", "Free space in the recording path"));
        }
        if t.mic_warning {
            separator_dot(ui);
            ui.label(RichText::new(tr!("Mic silenciado mientras hablas", "Mic muted while talking")).small().color(pal().amber));
        }
    }

    fn recording_indicator(&self, ui: &mut egui::Ui) {
        if let RecState::Active { stream: Some(client), .. } = &self.rec {
            let st = client.status();
            let health = st.health(Instant::now());
            let (health_color, label) = match &st.state {
                StreamConnectionState::Live => {
                    let secs = st.live_since.map_or(0, |t| t.elapsed().as_secs());
                    let time = format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60);
                    let color = if st.dropped_frames > 0 || matches!(health, Some(StreamHealth::Starting | StreamHealth::Stalled(_))) { pal().amber } else { pal().green };
                    (color, format!("LIVE {time}"))
                }
                StreamConnectionState::Connecting => (pal().amber, tr!("Conectando…", "Connecting…").to_owned()),
                StreamConnectionState::Reconnecting(n) => (pal().amber, format!("{} (#{n})", tr!("Reconectando…", "Reconnecting…"))),
                StreamConnectionState::Failed(_) => (pal().red, tr!("Error de transmisión", "Stream error").to_owned()),
                StreamConnectionState::Stopped => (pal().text_faint, "LIVE 00:00:00".to_owned()),
            };
            if st.dropped_frames > 0 {
                ui.label(telemetry(format!("Drop {}", st.dropped_frames), pal().amber));
            }
            if let Some(watch) = &self.tiktok_viewers {
                ui.label(telemetry(viewers_text(watch.viewers()), pal().text_secondary)).on_hover_text(tr!(
                    "Espectadores en TikTok ahora, cada 20 s.",
                    "TikTok viewers now, updated every 20 s."
                ));
            }
            match health {
                Some(StreamHealth::Flowing(k)) => {
                    ui.label(telemetry(format!("{k:>5} kb/s"), pal().text_secondary));
                }
                Some(h) => {
                    let label = ui.label(telemetry(rate_text(h), pal().amber));
                    if matches!(h, StreamHealth::Stalled(_)) {
                        label.on_hover_text(tr!(
                            "Conectado, pero no se envían datos. Revisa la conexión a Internet.",
                            "Connected, but no data is being sent. Check your internet connection."
                        ));
                    }
                }
                // Connecting, reconnecting, failed or stopped: there is no rate to show.
                None => {}
            }
            ui.label(telemetry(label, pal().text));
            // The connection's health: green, amber while it struggles, red when it failed.
            let (dot, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
            ui.painter().circle_filled(dot.center(), 3.5, health_color);
            self.multistream_indicator(ui);
            separator_dot(ui);
        }
        if self.is_replaying() {
            ui.label(RichText::new(tr!("Búfer de repetición activo", "Replay buffer active")).small().color(pal().accent_bright));
            separator_dot(ui);
        }
        let (Some(session), RecState::Active { recording: Some(_), .. }) = (self.active_session(), &self.rec) else {
            status_icon(ui, Icon::Record, None, "00:00:00");
            return;
        };
        let shared = &session.shared;
        if !shared.encoder_ready.load(Ordering::Acquire) {
            // Hardware encoder start-up takes 0.2–1 s (more when cold); nothing is recorded yet.
            ui.label(RichText::new(tr!("Preparando…", "Starting…")).small().color(pal().text_secondary));
            ui.spinner();
            return;
        }
        let (recorded, paused) = {
            let outputs = shared.outputs.lock().unwrap();
            (outputs.recorded(), outputs.file_paused())
        };
        let secs = recorded.as_secs();
        let time = format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60);
        if paused {
            status_icon(ui, Icon::Pause, Some(pal().amber), &time);
        } else {
            status_icon(ui, Icon::Record, Some(pal().red), &time);
        }
        if let Some((encoded, lagged)) = shared.encoder.lock().unwrap().as_ref().map(|e| e.stats())
            && lagged > 0
        {
            let pct = lagged as f64 * 100.0 / (encoded + lagged).max(1) as f64;
            ui.label(RichText::new(tr!("Fotogramas perdidos {} ({:.1}%)", "Dropped frames {} ({:.1}%)", lagged, pct)).small().color(pal().amber))
                .on_hover_text(tr!("El equipo no da abasto: prueba a bajar la resolución o los FPS en Ajustes › Vídeo", "This computer can't keep up: try a lower resolution or FPS in Settings › Video"));
        }
    }

    // ------------------------------------------------------------------ settings dialog

    fn settings_dialog(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        if self.settings.is_none() {
            return;
        }
        // A recording may have started or stopped since the dialog opened.
        self.sync_hotkeys();
        // Read before the dialog borrows the app: the TikTok block shows the login's progress.
        let tiktok = self
            .settings
            .as_ref()
            .filter(|dialog| {
                dialog.page == SettingsPage::Stream && dialog.draft.stream.service == StreamService::TikTokLive
            })
            .map(|_| self.tiktok_view());
        let mut tiktok_action = None;
        let mut refresh_catalog = false;
        let Some(dialog) = &mut self.settings else { return };
        let recording = matches!(self.rec, RecState::Active { .. });
        // Read before the dialog runs: Escape there ends the wait for a hotkey, and must not then
        // also close the dialog.
        let capturing = dialog.capturing.is_some();
        let mut decision = None;
        let response = egui::Modal::new(egui::Id::unique("settings"))
            .frame(dialog_frame(12))
            .show(ctx, |ui| {
                ui.set_width(660.0);
                ui.heading(tr!("Ajustes", "Settings"));
                ui.add_space(8.0);
                // Fixed body size: a modal has unbounded height, so nothing may grow to fill it.
                // The stream page carries the TikTok block on top of its two grids.
                let body = if dialog.page == SettingsPage::Stream { 452.0 } else { 356.0 };
                ui.horizontal_top(|ui| {
                    ui.allocate_ui_with_layout(vec2(130.0, body), Layout::top_down(Align::Min), |ui| {
                        for (page, name) in [
                            (SettingsPage::General, "General"),
                            (SettingsPage::Stream, tr!("Emisión", "Stream")),
                            (SettingsPage::Output, tr!("Salida", "Output")),
                            (SettingsPage::Audio, "Audio"),
                            (SettingsPage::Video, tr!("Vídeo", "Video")),
                            (SettingsPage::Hotkeys, tr!("Atajos", "Hotkeys")),
                        ] {
                            if settings_nav_item(ui, name, dialog.page == page).clicked() {
                                // A hotkey wait only makes sense on its own page.
                                (dialog.page, dialog.capturing) = (page, None);
                            }
                        }
                    });
                    let (line, _) = ui.allocate_exact_size(vec2(9.0, body), Sense::hover());
                    ui.painter().vline(line.center().x, line.y_range(), Stroke::new(1.0, pal().hairline_strong));
                    ui.allocate_ui_with_layout(vec2(ui.available_width(), body), Layout::top_down(Align::Min), |ui| {
                        ui.set_min_height(body);
                        if recording {
                            ui.label(RichText::new(tr!("Detén la grabación y el búfer de repetición para cambiar estos ajustes.", "Stop recording and the replay buffer to change these settings.")).color(pal().amber));
                            ui.add_space(6.0);
                        }
                        ui.add_enabled_ui(!recording, |ui| {
                            // The stream page, with its extra targets, can be taller than the body.
                            egui::ScrollArea::vertical().id_salt("settings page").auto_shrink([false, false]).show(ui, |ui| {
                                settings_page(
                                    ui,
                                    dialog,
                                    &self.system_devices,
                                    &self.mic_devices,
                                    frame,
                                    TikTokPage { view: tiktok.as_ref(), action: &mut tiktok_action, state: &mut self.tiktok_ui, refresh_catalog: &mut refresh_catalog },
                                );
                            });
                        });
                    });
                });
                ui.add_space(8.0);
                let y = ui.cursor().min.y;
                ui.painter().hline(ui.max_rect().x_range(), y, Stroke::new(1.0, pal().hairline));
                ui.add_space(10.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(Button::new(tr!("Cancelar", "Cancel")).min_size(vec2(90.0, 26.0))).clicked() {
                        decision = Some(false);
                    }
                    if toned_button(ui, Tone::Primary, tr!("Aceptar", "OK"), vec2(90.0, 26.0)).clicked() {
                        decision = Some(true);
                    }
                });
            });
        if response.should_close() && decision.is_none() && !capturing {
            decision = Some(false);
        }
        if refresh_catalog {
            self.tiktok_ui.refresh(ctx);
        }
        if let Some(action) = tiktok_action {
            match action {
                TikTokAction::Login => {
                    // The room as set in the dialog: its title, topic and game.
                    let request = self
                        .settings
                        .as_ref()
                        .map(|dialog| tiktok::RoomRequest::from_config(&dialog.draft.stream))
                        .unwrap_or_default();
                    self.start_tiktok(ctx, request);
                }
                TikTokAction::Cancel => self.cancel_tiktok(),
            }
        }
        match decision {
            Some(true) => {
                let draft = self.settings.take().expect("dialog is open").draft;
                self.apply_settings(draft);
                self.sync_hotkeys();
            }
            Some(false) => {
                // The dialog is the only place that shows the login: closing it abandons the wait.
                self.cancel_tiktok();
                self.settings = None;
                self.sync_hotkeys();
            }
            None => {}
        }
    }

    /// The question about Start / Stop Streaming, if one is open: Confirm or Cancel (Escape).
    fn confirm_dialog(&mut self, ctx: &egui::Context) {
        let Some(confirm) = self.confirm else { return };
        let tiktok = self.config.stream.service == StreamService::TikTokLive;
        let stream = &self.config.stream;
        let (title, body, ok): (String, Vec<String>, &str) = match confirm {
            Confirm::StartStream => (tr!("¿Iniciar la transmisión?", "Start streaming?").to_owned(), Vec::new(), tr!("Confirmar", "Confirm")),
            Confirm::StopStream => {
                let mut body = vec![tr!("Los espectadores dejarán de ver la transmisión.", "Viewers will stop seeing the stream.").to_owned()];
                if tiktok {
                    body.push(tr!("También se cerrará la sala del LIVE de TikTok.", "The TikTok LIVE room will also be closed.").to_owned());
                }
                (tr!("¿Detener la transmisión?", "Stop streaming?").to_owned(), body, tr!("Confirmar", "Confirm"))
            }
            Confirm::StreamConflict(c) if !c.codec.streamable() => (
                tr!("Ajustes de codificación no aptos para transmitir", "Encoder settings not suitable for streaming").to_owned(),
                vec![
                    tr!(
                        "La grabación o el búfer de repetición se codifica en {}, que una transmisión no puede llevar: las transmisiones son siempre H.264.",
                        "The recording or replay buffer is encoded in {}, which a stream cannot carry: streams are always H.264.",
                        c.codec.label()
                    ),
                    tr!(
                        "¿Reiniciarlos con los ajustes de la transmisión y emitir? La grabación se guarda y sigue en un archivo nuevo.",
                        "Restart them with the stream settings and go live? The recording is saved and continues in a new file."
                    )
                    .to_owned(),
                ],
                tr!("Reiniciar y emitir", "Restart and go live"),
            ),
            Confirm::StreamConflict(c) => (
                tr!("Ajustes de codificación no aptos para transmitir", "Encoder settings not suitable for streaming").to_owned(),
                vec![
                    tr!(
                        "La grabación o el búfer de repetición codifica a {} kbps ({}, un keyframe cada {} s). Los ajustes de la transmisión son {} kbps ({}). Enviarlo así podría ser rechazado por el servidor o verse mal.",
                        "The recording or replay buffer is encoding at {} kbps ({}, a keyframe every {} s). The stream settings are {} kbps ({}). Sending it as it is could be rejected by the server or play badly for viewers.",
                        c.video_kbps,
                        rate_label(c.cbr),
                        c.keyframe_secs,
                        stream.video_bitrate_kbps,
                        rate_label(stream.rate_control == RateControl::Cbr)
                    ),
                    tr!(
                        "¿Reiniciarlos con los ajustes de la transmisión y emitir? La grabación se guarda y sigue en un archivo nuevo.",
                        "Restart them with the stream settings and go live? The recording is saved and continues in a new file."
                    )
                    .to_owned(),
                ],
                tr!("Reiniciar y emitir", "Restart and go live"),
            ),
        };
        let mut decision = None;
        let response = egui::Modal::new(egui::Id::unique("confirm_stream"))
            .frame(dialog_frame(16))
            .show(ctx, |ui| {
                ui.set_max_width(MAX_DIALOG_WIDTH);
                ui.heading(title);
                for text in &body {
                    ui.add_space(6.0);
                    ui.label(text);
                }
                ui.add_space(14.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(Button::new(tr!("Cancelar", "Cancel")).min_size(vec2(90.0, 26.0))).clicked() {
                        decision = Some(false);
                    }
                    let tone = if confirm == Confirm::StopStream { Tone::Live } else { Tone::Primary };
                    if toned_button(ui, tone, ok, vec2(90.0, 26.0)).clicked() {
                        decision = Some(true);
                    }
                });
            });
        // Escape or a click outside cancels.
        if response.should_close() && decision.is_none() {
            decision = Some(false);
        }
        match decision {
            Some(true) => {
                self.confirm = None;
                self.confirmed(ctx, confirm);
            }
            Some(false) => self.confirm = None,
            None => {}
        }
    }

    /// Waits for the settings dialog to close: OK there would save its older copy of the config.
    fn update_dialog(&mut self, ctx: &egui::Context) {
        let Some(release) = self.update.as_ref().filter(|_| self.update_dialog && self.settings.is_none()) else { return };
        // An installed copy can update itself; a portable one, or after a failure, gets the website.
        let installer = release.installer.as_ref();
        let downloading = matches!(self.updating, Updating::Downloading(_));
        let busy = self.is_session_active();
        let mut skip = false;
        let mut start = None;
        let response = egui::Modal::new(egui::Id::unique("update"))
            .frame(dialog_frame(16))
            .show(ctx, |ui| {
                // Long texts (an error from Windows) wrap instead of widening the dialog.
                ui.set_max_width(MAX_DIALOG_WIDTH);
                ui.heading(tr!("Nueva versión disponible", "New version available"));
                ui.add_space(8.0);
                ui.label(tr!(
                    "Ya está disponible LiVox {}. Tienes la {}.",
                    "LiVox {} is available. You have {}.",
                    release.version,
                    env!("CARGO_PKG_VERSION")
                ));
                match &self.updating {
                    Updating::Failed(e) => {
                        ui.add_space(6.0);
                        ui.label(RichText::new(e).color(pal().red));
                    }
                    _ if installer.is_some() => {
                        ui.add_space(6.0);
                        ui.label(RichText::new(tr!("LiVox se cierra, se actualiza y se vuelve a abrir.", "LiVox closes, updates and opens again.")).color(pal().text_secondary));
                    }
                    _ => {}
                }
                ui.add_space(14.0);
                // The buttons, the widest row, set the dialog's width (it differs by language).
                ui.horizontal(|ui| {
                    ui.add_enabled_ui(!downloading, |ui| {
                        if ui.add(Button::new(tr!("No recordar", "Don't remind me")).min_size(vec2(0.0, 26.0))).clicked() {
                            skip = true;
                            ui.close();
                        }
                        if ui.add(Button::new(tr!("Cerrar", "Close")).min_size(vec2(90.0, 26.0))).clicked() {
                            ui.close();
                        }
                    });
                    match installer.filter(|_| !matches!(self.updating, Updating::Failed(_))) {
                        Some(installer) => {
                            let text = if downloading { tr!("Descargando…", "Downloading…") } else { tr!("Actualizar ahora", "Update now") };
                            let button = Button::new(text).min_size(vec2(90.0, 26.0));
                            let mut response = toned(ui, Tone::Primary, |ui| ui.add_enabled(!downloading && !busy, button));
                            if busy {
                                response = response.on_disabled_hover_text(tr!(
                                    "Detén la grabación y el búfer de repetición primero.",
                                    "Stop the recording and the replay buffer first."
                                ));
                            }
                            if response.clicked() {
                                start = Some(installer.clone());
                            }
                            // For whoever prefers to download it themselves.
                            let web = ui.add_enabled(!downloading, Button::new(tr!("Web", "Web")).min_size(vec2(0.0, 26.0)));
                            if web.on_hover_text(update::download_page()).clicked() {
                                open_url(update::download_page());
                                ui.close();
                            }
                        }
                        None => {
                            if toned_button(ui, Tone::Primary, tr!("Descargar", "Download"), vec2(90.0, 26.0)).on_hover_text(update::download_page()).clicked() {
                                open_url(update::download_page());
                                ui.close();
                            }
                        }
                    }
                });
            });
        if skip {
            self.config.skipped_version = Some(release.version.clone());
            let _ = self.config.save();
        }
        #[cfg(windows)]
        if let Some(installer) = start {
            let (tx, rx) = mpsc::channel();
            let ctx = ctx.clone();
            thread::spawn(move || {
                let _ = tx.send(update::download(&installer));
                ctx.request_repaint();
            });
            self.updating = Updating::Downloading(rx);
        }
        #[cfg(not(windows))]
        let _ = start;
        // While downloading, Escape or a click outside does not close it: it closes LiVox.
        if response.should_close() && !downloading {
            self.update_dialog = false;
        }
    }
}

/// Opens a web page in the default browser (only the update check, on Windows, has any).
fn open_url(url: &str) {
    #[cfg(windows)]
    crate::platform::sys::open_url(url);
    #[cfg(not(windows))]
    let _ = url;
}

fn file_dialog(frame: &eframe::Frame) -> rfd::FileDialog {
    let dialog = rfd::FileDialog::new();
    // Windows keeps an owned modal dialog above its owner and disables input to the owner.
    if cfg!(windows) { dialog.set_parent(frame) } else { dialog }
}

/// What the Stream page needs for TikTok LIVE: the session as shown, the action the user asked
/// for, the page's own state, and whether the category list should be fetched again.
struct TikTokPage<'a> {
    view: Option<&'a TikTokView>,
    action: &'a mut Option<TikTokAction>,
    state: &'a mut tiktok_ui::TikTokUi,
    refresh_catalog: &'a mut bool,
}

fn settings_page(
    ui: &mut egui::Ui,
    dialog: &mut SettingsDialog,
    system: &[Device],
    mic: &[Device],
    frame: &eframe::Frame,
    tiktok_page: TikTokPage<'_>,
) {
    let TikTokPage { view: tiktok, action: tiktok_action, state: tiktok_ui, refresh_catalog } = tiktok_page;
    let SettingsDialog { draft: c, page, capturing, show_stream_key, source } = dialog;
    let source = *source;
    let grid = |id: &str| egui::Grid::new(id).num_columns(2).spacing([16.0, 10.0]);
    match page {
        SettingsPage::General => {
            group_title(ui, "General");
            grid("general").show(ui, |ui| {
                ui.label(tr!("Idioma", "Language"));
                let options: Vec<_> = std::iter::once(None).chain(Language::ALL.map(Some)).collect();
                // Japanese and Chinese names are boxes unless a font for them is loaded.
                let body = egui::TextStyle::Body.resolve(ui.style());
                let names = Language::ALL.map(|l| {
                    if ui.ctx().fonts_mut(|f| f.has_glyphs(&body, l.name())) { l.name() } else { l.english_name() }
                });
                let name = |l: Option<Language>| match l {
                    None => tr!("Automático (idioma del sistema)", "Automatic (system language)").to_owned(),
                    Some(l) => names[Language::ALL.iter().position(|&a| a == l).unwrap_or_default()].to_owned(),
                };
                combo(ui, "language", &mut c.language, &options, name, 260.0);
                ui.end_row();
                ui.label(tr!("Tema", "Theme"));
                combo(ui, "theme", &mut c.theme, &crate::config::Theme::ALL, |t| t.name().to_owned(), 260.0);
                ui.end_row();
                ui.label(tr!("Bandeja del sistema", "System Tray"));
                ui.checkbox(&mut c.minimize_to_tray, tr!("Minimizar a la bandeja del sistema", "Minimize to the system tray"));
                ui.end_row();
                ui.label(tr!("Notificaciones", "Notifications"));
                ui.checkbox(&mut c.notifications, tr!("Mostrar notificaciones", "Show notifications"));
                ui.end_row();
                ui.label(tr!("Emisión", "Stream"));
                ui.vertical(|ui| {
                    ui.checkbox(&mut c.confirm_stream_start, tr!("Preguntar antes de iniciar la transmisión", "Ask before starting the stream"));
                    ui.checkbox(&mut c.confirm_stream_stop, tr!("Preguntar antes de detener la transmisión", "Ask before stopping the stream"));
                });
                ui.end_row();
                ui.label(tr!("Salida", "Output"));
                ui.vertical(|ui| {
                    ui.checkbox(&mut c.auto_record_when_streaming, tr!("Grabar automáticamente al transmitir", "Automatically record when streaming"));
                    ui.add_enabled_ui(c.auto_record_when_streaming, |ui| {
                        ui.checkbox(&mut c.keep_recording_when_stream_stops, tr!("Seguir grabando al detener la transmisión", "Keep recording when the stream stops"));
                    });
                    ui.checkbox(&mut c.auto_start_replay_on_launch, tr!("Iniciar el búfer de repetición al abrir", "Start the replay buffer at launch"));
                });
                ui.end_row();
                // Neither applies on Linux: the Flatpak has no network access, and Wayland
                // cannot keep a window out of screen captures.
                if cfg!(windows) {
                    ui.label(tr!("Actualizaciones", "Updates"));
                    ui.checkbox(&mut c.check_updates, tr!("Buscar versiones nuevas al iniciar", "Check for new versions at startup"));
                    ui.end_row();
                    ui.label(tr!("Captura", "Capture"));
                    ui.checkbox(&mut c.hide_from_capture, tr!("Ocultar LiVox de la captura de pantalla", "Hide LiVox from screen capture"));
                    ui.end_row();
                }
            });
        }
        SettingsPage::Stream => {
            group_title(ui, tr!("Servicio de transmisión", "Stream Service"));
            grid("stream_service").show(ui, |ui| {
                ui.label(tr!("Servicio", "Service"));
                ui.horizontal(|ui| {
                    let mut selected = c.stream.service;
                    let dash_label = tr!("Panel", "Dashboard");
                    let width = fit(ui, 280.0, button_width(ui, dash_label));
                    combo(ui, "stream_service_combo", &mut selected, &StreamService::ALL, |s| s.label().into(), width);
                    if selected != c.stream.service {
                        c.stream.switch_service(selected);
                    }
                    let dash = c.stream.service.dashboard_url();
                    let btn = ui.add_enabled(dash.is_some(), Button::new(dash_label));
                    if let Some(url) = dash
                        && btn.on_hover_text(url).clicked()
                    {
                        open_url(url);
                    }
                });
                ui.end_row();
                ui.label(tr!("Servidor", "Server"));
                ui.add(
                    egui::TextEdit::singleline(&mut c.stream.server)
                        .hint_text("rtmps://... or rtmp://...")
                        .desired_width(280.0),
                );
                ui.end_row();
                ui.label(tr!("Clave de transmisión", "Stream Key"));
                ui.horizontal(|ui| {
                    let toggle_text = if *show_stream_key { tr!("Ocultar", "Hide") } else { tr!("Mostrar", "Show") };
                    let width = fit(ui, 280.0, button_width(ui, toggle_text));
                    ui.add(
                        egui::TextEdit::singleline(&mut c.stream.key)
                            .password(!*show_stream_key)
                            .desired_width(width),
                    );
                    if ui.button(toggle_text).clicked() {
                        *show_stream_key = !*show_stream_key;
                    }
                });
                ui.end_row();
                if cfg!(windows) {
                    ui.label(tr!("Lienzo", "Canvas"));
                    stream_ui::canvas_combo(ui, "stream_canvas", &mut c.stream.canvas, c.canvas.is_vertical());
                    ui.end_row();
                }
                if c.stream.service == StreamService::TikTokLive {
                    ui.label(tr!("Título del directo", "Live Title"));
                    ui.add(
                        egui::TextEdit::singleline(&mut c.stream.tiktok_title)
                            .hint_text("Live")
                            .desired_width(280.0),
                    )
                    .on_hover_text(tr!(
                        "El título con el que se crea la sala en TikTok.",
                        "The title the TikTok room is created with."
                    ));
                    ui.end_row();
                    tiktok_ui::browser_row(ui, &mut c.stream);
                    tiktok_ui::topic_rows(ui, &mut c.stream, tiktok_ui, refresh_catalog);
                }
            });
            if c.stream.service == StreamService::TikTokLive {
                ui.add_space(4.0);
                group_title(ui, "TikTok LIVE");
                if let Some(view) = tiktok {
                    ui.horizontal(|ui| {
                        if view.busy {
                            ui.spinner();
                            if ui.button(tr!("Cancelar", "Cancel")).clicked() {
                                *tiktok_action = Some(TikTokAction::Cancel);
                            }
                        } else {
                            let text = if view.error {
                                tr!("Reintentar", "Retry")
                            } else {
                                tr!("Iniciar sesión y obtener la clave", "Sign In and Get the Key")
                            };
                            if toned_button(ui, Tone::Primary, text, Vec2::ZERO).clicked() {
                                *tiktok_action = Some(TikTokAction::Login);
                            }
                        }
                        let color = if view.error { pal().red } else if view.ready { pal().green } else { pal().text };
                        ui.add(egui::Label::new(RichText::new(&view.status).small().color(color)).wrap());
                    });
                    ui.add(egui::Label::new(RichText::new(&view.detail).small().color(pal().text_secondary)).wrap());
                }
            }
            ui.add_space(8.0);
            group_title(ui, tr!("Codificación en vivo", "Live Encoding"));
            grid("stream_encoding").show(ui, |ui| {
                ui.label(tr!("Bitrate de vídeo", "Video Bitrate"));
                ui.add(egui::DragValue::new(&mut c.stream.video_bitrate_kbps).range(500..=25_000).speed(50).suffix(" kbps"));
                ui.end_row();
                ui.label(tr!("Control de tasa", "Rate Control"));
                combo(ui, "stream_rc", &mut c.stream.rate_control, &RateControl::ALL, |r| r.label().into(), 260.0);
                ui.end_row();
                ui.label(tr!("Intervalo de keyframes", "Keyframe Interval"));
                ui.add(egui::DragValue::new(&mut c.stream.keyframe_interval_secs).range(1..=4).suffix(" s"));
                ui.end_row();
                ui.label(tr!("Bitrate de audio", "Audio Bitrate"));
                combo(ui, "stream_abr", &mut c.stream.audio_bitrate_kbps, &[96, 128, 160, 192], |b| format!("{b} kbps"), 160.0);
                ui.end_row();
                ui.label(tr!("Reconexión", "Reconnect"));
                ui.checkbox(&mut c.stream.auto_reconnect, tr!("Reconectar automáticamente al desconectarse", "Reconnect automatically on disconnect"));
                ui.end_row();
                stream_ui::delay_settings(ui, &mut c.stream);
            });
            ui.add_space(8.0);
            stream_ui::multistream_settings(ui, &mut c.stream, *show_stream_key, c.canvas.is_vertical());
        }
        SettingsPage::Output => {
            group_title(ui, tr!("Grabación", "Recording"));
            grid("output").show(ui, |ui| {
                ui.label(tr!("Preajuste de calidad", "Quality Preset"));
                ui.vertical(|ui| {
                    let width = fit(ui, 360.0, 0.0);
                    ui.set_max_width(width); // the hint wraps to the combo's width, never widening the dialog
                    let current = crate::presets::QualityPreset::matching(c);
                    let shown = current.map_or(tr!("Personalizado", "Custom"), |p| p.label());
                    ComboBox::from_id_salt("quality_preset").width(width).selected_text(shown).show_ui(ui, |ui| {
                        for preset in crate::presets::QualityPreset::ALL {
                            if ui.selectable_label(current == Some(preset), preset.label()).clicked() {
                                preset.apply(c);
                            }
                        }
                    });
                    let hint = tr!("Ajusta resolución, FPS, bitrate de transmisión y calidad de grabación.", "Sets resolution, FPS, stream bitrate and recording quality.");
                    ui.add(egui::Label::new(RichText::new(hint).small().color(pal().text_secondary)).wrap());
                });
                ui.end_row();
                ui.label(tr!("Ruta de grabación", "Recording Path"));
                ui.horizontal(|ui| {
                    let shown = crate::platform::sys::display_path(&c.output_dir);
                    let mut path = shown.display().to_string();
                    // A folder granted through the folder picker (in the Linux sandbox) shows
                    // where it really is, which cannot be typed back in: only Browse changes it.
                    let editable = shown == c.output_dir;
                    let browse = tr!("Examinar", "Browse");
                    let width = fit(ui, 290.0, button_width(ui, browse));
                    let field = egui::TextEdit::singleline(&mut path).desired_width(width).interactive(editable);
                    if ui.add(field).changed() {
                        c.output_dir = PathBuf::from(path);
                    }
                    if ui.button(browse).clicked()
                        && let Some(dir) = file_dialog(frame).set_directory(&c.output_dir).pick_folder()
                    {
                        c.output_dir = dir;
                    }
                });
                ui.end_row();
                ui.label(tr!("Calidad de grabación", "Recording Quality"));
                combo(ui, "quality", &mut c.quality, &Quality::ALL, |q| q.label().into(), 360.0);
                ui.end_row();
                output_ui::recording_bitrate_row(ui, c, source);
                ui.label(tr!("Formato de grabación", "Recording Format"));
                ui.label("MP4");
                ui.end_row();
                output_ui::encoder_rows(ui, c);
                let scene = c.scenes.get(c.active_scene).map(|s| s.name.clone()).unwrap_or_default();
                output_ui::file_rows(ui, c, &scene);
                ui.label("");
                ui.checkbox(&mut c.record_with_stream_settings, tr!("Grabar con los ajustes de la transmisión", "Record with the stream's encoder settings"))
                    .on_hover_text(tr!("Así una transmisión puede unirse a una grabación en curso sin reiniciarla.", "A stream can then join a running recording without restarting it."));
                ui.end_row();
            });
            ui.add_space(8.0);
            group_title(ui, tr!("Búfer de repetición", "Replay Buffer"));
            grid("replay").show(ui, |ui| {
                ui.label(tr!("Tiempo máximo de repetición", "Maximum Replay Time"));
                ui.add(egui::DragValue::new(&mut c.replay_seconds).range(5..=600).suffix(" s"));
                ui.end_row();
            });
            ui.add_space(8.0);
            group_title(ui, tr!("Escalado tras la grabación", "Post-Recording Upscale"));
            grid("upscale").show(ui, |ui| output_ui::upscale_rows(ui, c, frame));
        }
        SettingsPage::Audio => {
            group_title(ui, tr!("Dispositivos de audio globales", "Global Audio Devices"));
            grid("audio").show(ui, |ui| {
                ui.label(tr!("Audio del escritorio", "Desktop Audio"));
                device_combo(ui, "sysdev", &mut c.system_audio, &mut c.system_device, system);
                ui.end_row();
                ui.label(tr!("Dispositivo de audio Mic/auxiliar", "Mic/Auxiliary Audio"));
                device_combo(ui, "micdev", &mut c.mic, &mut c.mic_device, mic);
                ui.end_row();
                ui.label("");
                ui.checkbox(&mut c.mic_denoise, tr!("Supresión de ruido del micrófono (RNNoise)", "Microphone noise suppression (RNNoise)"));
                ui.end_row();
            });
            ui.add_space(8.0);
            group_title(ui, tr!("Avanzado", "Advanced"));
            grid("audio advanced").show(ui, |ui| {
                ui.label(tr!("Dispositivo de monitorización", "Monitoring Device"));
                output_combo(ui, "monitordev", &mut c.monitor_device, system);
                ui.end_row();
                ui.label(tr!("Pistas de audio", "Audio Tracks"));
                ui.checkbox(&mut c.multi_track_audio, tr!("Grabar varias pistas de audio", "Record multiple audio tracks"))
                    .on_hover_text(tr!(
                        "Cada canal va a las pistas marcadas en sus filtros de audio. La pista 1 se transmite.",
                        "Each channel goes to the tracks ticked in its Audio Filters. Track 1 is streamed."
                    ));
                ui.end_row();
            });
        }
        SettingsPage::Video => {
            group_title(ui, tr!("Vídeo", "Video"));
            grid("video").show(ui, |ui| {
                // Images, texts and vertical canvases are drawn by the Windows compositor.
                #[cfg(windows)]
                {
                    ui.label(tr!("Lienzo", "Canvas"));
                    combo(ui, "canvas", &mut c.canvas, &crate::scene::CanvasMode::ALL, |m| m.label().into(), 200.0);
                    ui.end_row();
                    if c.canvas.is_vertical() {
                        ui.label(tr!("Diseño vertical", "Vertical Layout"));
                        combo(ui, "vertical", &mut c.vertical_layout, &crate::scene::VerticalLayout::ALL, |l| l.label().into(), 200.0);
                        ui.end_row();
                    }
                }
                output_ui::video_rows(ui, c, source);
                ui.label(tr!("FPS de la vista previa", "Preview FPS"));
                combo(ui, "preview_fps", &mut c.preview_fps, &[5, 10, 15, 30, 60], |f| f.to_string(), 200.0);
                ui.end_row();
            });
            // The second canvas exists only beside a landscape main one.
            #[cfg(windows)]
            if !c.canvas.is_vertical() {
                ui.add_space(8.0);
                group_title(ui, tr!("Salida vertical", "Vertical Output"));
                grid("vertical_output").show(ui, |ui| {
                    ui.label(tr!("Tamaño vertical", "Vertical Size"));
                    combo(ui, "vertical_size", &mut c.vertical_output.size, &[crate::scene::CanvasMode::Vertical720, crate::scene::CanvasMode::Vertical1080], |m| m.label().into(), 200.0);
                    ui.end_row();
                    ui.label(tr!("Diseño vertical", "Vertical Layout"));
                    combo(ui, "vertical_output_layout", &mut c.vertical_output.layout, &crate::scene::VerticalLayout::ALL, |l| l.label().into(), 200.0);
                    ui.end_row();
                    ui.label(tr!("Bitrate vertical", "Vertical Bitrate"));
                    ui.add(egui::DragValue::new(&mut c.vertical_output.bitrate_kbps).range(1000..=20_000).speed(50).suffix(" kbps"));
                    ui.end_row();
                });
            }
        }
        SettingsPage::Hotkeys => {
            group_title(ui, tr!("Atajos globales", "Global Hotkeys"));
            let scene_names = App::scene_hotkey_names(&c.scenes);
            let mut scene_keys = std::mem::take(&mut c.hotkeys.scenes);
            scene_keys.resize(scene_names.len(), None);
            let mut slots = c.hotkeys.slots_mut();
            // A second combination moves up when the first is cleared, or taken by another action.
            for (i, [first, second]) in slots.iter_mut().enumerate() {
                if SECONDS_MOVE_UP && first.is_none() && second.is_some() && !matches!(*capturing, Some(row) if row % HOTKEY_ACTIONS == i) {
                    **first = second.take();
                }
            }
            grid("hotkeys").show(ui, |ui| {
                let (mut firsts, mut seconds) = (Vec::new(), Vec::new());
                let mut set = None;
                // Rows 0 to 6 are the first combinations, 7 to 13 the second ones.
                for (i, ((name, action, _), [first, second])) in hotkey_actions().into_iter().zip(slots).enumerate() {
                    // Only push-to-talk can be a key alone: held, it types nothing; a toggle on
                    // Ctrl or Alt would fire with every combination that uses it.
                    let alone = matches!(action, Action::Talk(..));
                    let more = i + HOTKEY_ACTIONS;
                    let shown = second.is_some() || *capturing == Some(more);
                    ui.label(name);
                    let (now_set, add) = hotkey_field(ui, i, first, capturing, alone, first.is_some() && !shown);
                    if now_set {
                        set = Some(i);
                    }
                    if add {
                        wait_for_key(ui, capturing, more);
                    }
                    ui.end_row();
                    if shown || add {
                        ui.label("");
                        if hotkey_field(ui, more, second, capturing, alone, false).0 {
                            set = Some(more);
                        }
                        ui.end_row();
                    }
                    firsts.push(first);
                    seconds.push(second);
                }
                // Then the scenes' (rows from 2 × the actions on), one combination each.
                let mut scenes = Vec::new();
                for (n, (name, key)) in scene_names.iter().zip(scene_keys.iter_mut()).enumerate() {
                    let row = 2 * HOTKEY_ACTIONS + n;
                    ui.label(name);
                    if hotkey_field(ui, row, key, capturing, false, false).0 {
                        set = Some(row);
                    }
                    ui.end_row();
                    scenes.push(key);
                }
                if let Some(row) = set {
                    let mut slots: Vec<&mut Option<String>> = firsts.into_iter().chain(seconds).chain(scenes).collect();
                    take_from_others(&mut slots, row);
                }
            });
            while scene_keys.last().is_some_and(Option::is_none) {
                scene_keys.pop();
            }
            c.hotkeys.scenes = scene_keys;
            ui.add_space(6.0);
            ui.label(RichText::new(tr!("Funcionan aunque LiVox esté minimizado o en segundo plano.", "They work even when LiVox is minimized or in the background.")).small().color(pal().text_secondary));
            #[cfg(target_os = "linux")]
            ui.label(
                RichText::new(tr!(
                    "El escritorio guarda los atajos: LiVox le propone estos, y se pueden cambiar en la configuración del sistema.",
                    "The desktop keeps the shortcuts: LiVox proposes these, and they can be changed in the system settings."
                ))
                .small()
                .color(pal().text_secondary),
            );
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.phone_upkeep();
        self.phone_pro_upkeep(ctx);
        self.poll(ctx);
        self.audio_upkeep();
        self.save_changed_settings();
        // A session that ended puts the window back into captures; one that started takes it out.
        self.apply_capture_visibility();
        let hidden = preview_hidden(ctx.input(|i| i.viewport().visible()), self.last_drawn.elapsed());
        // A disabled preview makes no pictures either, except while a region is being picked on it.
        let no_preview = hidden || (!self.config.preview && !self.picking_region);
        if let Some(session) = self.active_session().or(self.preview.as_ref()) {
            session.shared.preview_hidden.store(no_preview, Ordering::Release);
            #[cfg(windows)]
            if !no_preview && (self.texture.is_some() || self.active_session().is_some()) {
                session.refresh_preview_if_needed();
            }
        }
        if let Some(camera) = &self.camera {
            camera.shared.hidden.store(no_preview, Ordering::Relaxed);
        }
        // Shown again without a picture, as when the source was changed with the preview off: a
        // still source sends no new frame, so its capture starts again, which sends one.
        if self.preview_was_off && !no_preview && self.texture.is_none() {
            self.restart_preview(ctx);
        }
        self.preview_was_off = no_preview;
        // The meters fall only while drawn: hidden, they would keep the window waking 15 times a
        // second. They start again from silence when it shows.
        if hidden {
            self.meters.clear();
        }
        ctx.request_repaint_after(repaint_interval(self.active_session().is_some(), &self.meters.iter().map(|m| m.level).collect::<Vec<_>>()));
        // The gate's light and the compressor's reduction move with the sound.
        if self.audio_filters.is_some() && !hidden {
            ctx.request_repaint_after(Duration::from_millis(66));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.last_drawn = Instant::now();
        let ctx = ui.ctx().clone();
        self.update_texture(&ctx);
        self.update_camera_texture(&ctx);
        // Menu and status bar on the base tone, split from the rest by a hairline; the docks and
        // the preview's bezel on the darkest one, so the docks' boxes and the picture stand out.
        let bar = egui::Frame::new().fill(pal().base).inner_margin(Margin::symmetric(8, 3));
        egui::Panel::top("menu").frame(bar).show_separator_line(true).show(ui, |ui| self.menu_bar(ui, frame));
        egui::Panel::bottom("status")
            .frame(bar.inner_margin(Margin::symmetric(10, 3)))
            .show_separator_line(true)
            .show(ui, |ui| self.status_bar(ui));
        egui::Panel::bottom("docks")
            .frame(egui::Frame::new().fill(pal().void).inner_margin(Margin::symmetric(4, 4)))
            .show_separator_line(false)
            .resizable(false)
            .exact_size(DOCK_HEIGHT)
            .show(ui, |ui| self.docks(ui));
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(pal().void).inner_margin(Margin::same(6)))
            .show(ui, |ui| self.preview_area(ui));
        self.properties_window(&ctx);
        self.audio_filters_window(&ctx);
        self.font_browser_window(&ctx);
        self.stats_window(&ctx);
        self.phone_window(&ctx);
        self.settings_dialog(&ctx, frame);
        self.profile_dialog(&ctx);
        self.confirm_dialog(&ctx);
        self.update_dialog(&ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        #[cfg(windows)]
        crate::platform::sys::stop_show_requests();
        if self.window_place.is_some() {
            self.config.window = self.window_place;
        }
        // Saved first, in case finishing the recording hangs.
        let _ = self.config.save();
        if let Some(path) = finish_on_exit(std::mem::replace(&mut self.rec, RecState::Idle)) {
            self.recording_finished(&path);
            let _ = self.config.save();
        }
        for job in self.jobs.drain(..) {
            let _ = job.join();
        }
        // FFmpeg stopped, and its unfinished file deleted.
        drop(std::mem::take(&mut self.upscaler));
    }
}

fn saved(text: String, file: PathBuf) -> Status {
    Status { text, file: Some(file), error: false, recording: false }
}

/// A recording, or a part of one, saved.
fn saved_recording(text: String, file: PathBuf) -> Status {
    Status { recording: true, ..saved(text, file) }
}

fn failed(text: String) -> Status {
    Status { text, file: None, error: true, recording: false }
}

/// Never leaves the MP4 half-written when the app closes mid-recording or mid-save. Returns the
/// recording if it was finished whole.
fn finish_on_exit(rec: RecState) -> Option<PathBuf> {
    match rec {
        RecState::Active { session, mixer, stream, extras, .. } => {
            session.shared.outputs.lock().unwrap().clear_streams();
            stream.into_iter().chain(extras.into_iter().filter_map(|t| t.client)).for_each(StreamClient::stop);
            drop(mixer);
            let (encoder, _) = session.stop();
            encoder?.finish()?.finish().ok()
        }
        RecState::Saving(rx) => rx.recv_timeout(Duration::from_secs(10)).ok()?.ok(),
        RecState::Idle => None,
    }
}

impl CpuMeter {
    fn update(&mut self) {
        let now = Instant::now();
        if self.last.is_some_and(|(at, _)| now.duration_since(at) < Duration::from_secs(1)) {
            return;
        }
        let Some(cpu) = crate::platform::sys::process_cpu_time() else { return };
        if let Some((at, before)) = self.last {
            let cores = thread::available_parallelism().map_or(1, |n| n.get()) as f64;
            let wall = now.duration_since(at).as_secs_f64() * 1e7; // 100 ns units
            self.percent = (cpu.saturating_sub(before)) as f64 / wall / cores * 100.0;
        }
        self.last = Some((now, cpu));
    }
}

/// Whether the window is not shown, so the capture need not make preview pictures. Windows says
/// when the window is minimized (`visible`); Wayland never does, but there the compositor stops
/// asking for frames, so the window is not drawn. A shown window draws at least once a second
/// (`repaint_interval`).
fn preview_hidden(visible: Option<bool>, since_drawn: Duration) -> bool {
    visible == Some(false) || since_drawn > Duration::from_secs(3)
}

/// How soon to draw again. Meters move at 15 fps while there is sound; the recording timer
/// counts whole seconds, so a quarter of a second keeps it on time; a silent, idle window only
/// needs the CPU figure, once a second (an input that starts to make sound wakes it at once, and
/// the preview and camera wake it for new pictures).
fn repaint_interval(active: bool, meters: &[f32]) -> Duration {
    if meters.iter().any(|m| *m > METER_FLOOR) {
        Duration::from_millis(66)
    } else if active {
        Duration::from_millis(250)
    } else {
        Duration::from_secs(1)
    }
}

/// A file in `dir` named after the current time (after `prefix`): never one that exists or was
/// named before this run, since two saves can come in the same second and files are written
/// in the background.
fn new_output(dir: &Path, prefix: Option<&str>, ext: &str, named: &mut HashSet<PathBuf>) -> PathBuf {
    let time = time_stamp(crate::platform::sys::local_time());
    let stem = prefix.map_or_else(|| time.clone(), |p| format!("{p} {time}"));
    unused_name(dir, &stem, ext, named)
}

/// A local time (year, month, day, hour, minute, second) as file names show it:
/// `2026-10-18 17-43-13`.
fn time_stamp([year, month, day, hour, minute, second]: [u32; 6]) -> String {
    format!("{year:04}-{month:02}-{day:02} {hour:02}-{minute:02}-{second:02}")
}

/// `dir/stem.ext`, or `dir/stem (2).ext` and so on if that is taken.
fn unused_name(dir: &Path, stem: &str, ext: &str, named: &mut HashSet<PathBuf>) -> PathBuf {
    let path = (1..)
        .map(|n| dir.join(if n == 1 { format!("{stem}.{ext}") } else { format!("{stem} ({n}).{ext}") }))
        .find(|p| !named.contains(p) && !p.exists())
        .expect("an unused name");
    named.insert(path.clone());
    path
}

/// A typed recording path that is empty or relative would put recordings wherever LiVox was
/// started from: the previous folder is kept instead.
fn typed_output_dir(typed: PathBuf, previous: &Path) -> PathBuf {
    if typed.is_absolute() { typed } else { previous.to_owned() }
}

/// The volume sliders' handle, a little smaller than egui's (9.6 at this height).
const VOLUME_HANDLE_RADIUS: f32 = 7.0;

/// A mixer volume slider `width` wide: 100 % in the middle, up to +12 dB for a quiet source, with
/// a mark at 100 %. Drawn here rather than with egui's slider, which jumps to any click: this one
/// moves only when dragged by its handle, so a stray click changes nothing, and a double click
/// goes back to 100 %. Only the handle lights up, under the pointer or dragged; the cursor stays
/// the same. With focus (Tab) the arrow keys step it. Whether it changed.
fn volume_slider(ui: &mut egui::Ui, volume: &mut f32, muted: bool, width: f32) -> bool {
    const STEP: f32 = 0.05;
    let old = *volume;
    let (rect, mut response) = ui.allocate_exact_size(vec2(width, ui.spacing().interact_size.y), egui::Sense::click_and_drag());
    let radius = VOLUME_HANDLE_RADIUS;
    let track = rect.left() + radius..=rect.right() - radius;
    let handle_x = |v: f32| egui::remap_clamp(v, 0.0..=MAX_VOLUME, track.clone());

    // Where the handle was taken, from its center, kept for the drag; none if taken beside it.
    let grab_id = response.id.with("grab");
    if response.drag_started() {
        let offset = ui.input(|i| i.pointer.press_origin()).map(|p| p.x - handle_x(old)).filter(|o| o.abs() <= radius + 2.0);
        ui.data_mut(|d| d.insert_temp(grab_id, offset));
    }
    let grab = ui.data(|d| d.get_temp::<Option<f32>>(grab_id)).flatten().filter(|_| response.dragged());
    if let (Some(offset), Some(p)) = (grab, response.interact_pointer_pos()) {
        *volume = egui::remap_clamp(p.x - offset, track.clone(), 0.0..=MAX_VOLUME);
    }
    if response.drag_stopped() {
        ui.data_mut(|d| d.remove::<Option<f32>>(grab_id));
    }
    if response.double_clicked() {
        *volume = 1.0;
    }
    if response.has_focus() {
        // The arrows step the volume instead of moving the focus.
        let filter = egui::EventFilter { horizontal_arrows: true, ..Default::default() };
        ui.memory_mut(|m| m.set_focus_lock_filter(response.id, filter));
        let steps = ui.input(|i| i.num_presses(egui::Key::ArrowRight) as f32 - i.num_presses(egui::Key::ArrowLeft) as f32);
        if steps != 0.0 {
            // On whole steps, so that 100 % stays exactly 100 %.
            *volume = ((*volume / STEP).round() + steps).clamp(0.0, MAX_VOLUME / STEP) * STEP;
        }
    }
    if *volume != old {
        response.mark_changed();
    }
    response.widget_info(|| egui::WidgetInfo::slider(true, f64::from(*volume), ""));

    let x = handle_x(*volume);
    let on_handle = response.hover_pos().is_some_and(|p| (p.x - x).abs() <= radius + 2.0);
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let corner = ui.visuals().widgets.inactive.corner_radius;
        let y = rect.center().y;
        // The mark first, so it shows above and below the rail and the handle covers it.
        painter.line_segment([pos2(rect.center().x, y - radius), pos2(rect.center().x, y + radius)], Stroke::new(1.0, pal().hairline_strong));
        let rail_radius = ui.spacing().slider_rail_height / 2.0;
        let rail = Rect::from_min_max(pos2(rect.left(), y - rail_radius), pos2(rect.right(), y + rail_radius));
        painter.rect_filled(rail, corner, pal().base);
        painter.rect_stroke(rail, corner, Stroke::new(1.0, pal().hairline), egui::StrokeKind::Outside);
        painter.rect_filled(Rect::from_min_max(rail.min, pos2(x, rail.max.y)), corner, if muted { pal().text_faint } else { pal().accent });
        let lit = grab.is_some() || on_handle || response.has_focus();
        let (fill, stroke, grow) = if lit { (pal().text, Stroke::new(1.5, pal().accent_bright), 1.0) } else { (pal().text, Stroke::new(1.0, pal().base), 0.0) };
        painter.circle(pos2(x, y), radius + grow, fill, stroke);
    }
    *volume != old
}

/// Slider position (0..MAX_VOLUME) to linear gain; squared for a more natural loudness curve.
fn channel_gain(volume: f32, muted: bool) -> f32 {
    if muted { 0.0 } else { volume * volume }
}

/// The saved source: the one with the saved name, or else the only window of the same
/// application, as a window's title changes (Discord's shows the channel). With several, which
/// one was meant is not known. Store apps (ApplicationFrameHost.exe) and folders (explorer.exe)
/// share their executable with unrelated windows, so they need the same name.
fn saved_source<'a>(sources: &'a [Source], label: &str) -> Option<&'a Source> {
    sources.iter().find(|s| s.label == label).or_else(|| {
        let app = window_app(label).filter(|app| !["ApplicationFrameHost.exe", "explorer.exe"].iter().any(|h| app.eq_ignore_ascii_case(h)))?;
        let mut same = sources
            .iter()
            .filter(|s| matches!(s.id, SourceId::Window(_)) && window_app(&s.label).is_some_and(|a| a.eq_ignore_ascii_case(app)));
        let only = same.next()?;
        same.next().is_none().then_some(only)
    })
}

/// The executable at the end of a window's name ("title — app.exe"); the title may contain " — ".
fn window_app(label: &str) -> Option<&str> {
    label.rsplit_once(" — ").map(|(_, app)| app).filter(|app| !app.is_empty())
}

/// `id` if it is one of `devices`.
fn connected<'a>(id: &'a Option<String>, devices: &[Device]) -> Option<&'a str> {
    id.as_deref().filter(|id| devices.iter().any(|d| d.id == *id))
}

/// Where `region` of a `source`-sized image falls on the preview `canvas`.
#[cfg_attr(windows, allow(dead_code))]
fn region_rect(region: Region, canvas: Rect, source: (u32, u32)) -> Rect {
    let scale = vec2(canvas.width() / source.0 as f32, canvas.height() / source.1 as f32);
    let min = canvas.min + vec2(region.x as f32, region.y as f32) * scale;
    Rect::from_min_size(min, vec2(region.width as f32, region.height as f32) * scale)
}

/// The region a drag over the preview picked; one too short for a region (a mis-click) leaves
/// `previous` as it was.
fn picked_region(previous: Option<Region>, selection: Rect, canvas: Rect, source: (u32, u32)) -> Option<Region> {
    region_from_rect(selection, canvas, source).or(previous)
}

/// The source region under `selection` on the preview `canvas`.
fn region_from_rect(selection: Rect, canvas: Rect, source: (u32, u32)) -> Option<Region> {
    let scale = vec2(source.0 as f32 / canvas.width(), source.1 as f32 / canvas.height());
    let min = (selection.min - canvas.min) * scale;
    let size = selection.size() * scale;
    let px = |v: f32| v.round().max(0.0) as u32;
    Region { x: px(min.x), y: px(min.y), width: px(size.x), height: px(size.y) }.fit(source)
}

/// Dims the preview outside `inner` and outlines it.
fn outline_region(painter: &egui::Painter, canvas: Rect, inner: Rect) {
    let shade = Color32::from_black_alpha(140);
    for part in [
        Rect::from_min_max(canvas.min, pos2(canvas.max.x, inner.min.y)),
        Rect::from_min_max(pos2(canvas.min.x, inner.max.y), canvas.max),
        Rect::from_min_max(pos2(canvas.min.x, inner.min.y), pos2(inner.min.x, inner.max.y)),
        Rect::from_min_max(pos2(inner.max.x, inner.min.y), pos2(canvas.max.x, inner.max.y)),
    ] {
        if part.is_positive() {
            painter.rect_filled(part, 0.0, shade);
        }
    }
    painter.rect_stroke(inner, 0.0, Stroke::new(1.5, pal().accent_bright), egui::StrokeKind::Inside);
}

/// Draws the webcam onto an RGBA screenshot where the recording would show it.
#[cfg_attr(windows, allow(dead_code))]
fn paste_camera(rgba: &mut [u8], width: u32, height: u32, frame: &CameraFrame, place: Place) {
    let (x, y, w, h) = camera::overlay_rect((width, height), (frame.width, frame.height), place);
    let scaled = camera::resize(&frame.bgra, (frame.width, frame.height), (w, h));
    // The overlay is at least 2×2: on a picture 1 pixel wide or high it is cut to the picture.
    let (cols, rows) = (w.min(width.saturating_sub(x)) as usize, h.min(height.saturating_sub(y)) as usize);
    if cols == 0 {
        return;
    }
    for (row, src) in scaled.chunks(w as usize * 4).enumerate().take(rows) {
        let start = ((y as usize + row) * width as usize + x as usize) * 4;
        for (dst, &[b, g, r, a]) in rgba[start..start + cols * 4].as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0) {
            *dst = [r, g, b, a];
        }
    }
}

/// A page in the Settings sidebar: the open one on the overlay tone with the accent bar.
fn settings_nav_item(ui: &mut egui::Ui, name: &str, selected: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(130.0, 28.0), Sense::click());
    if selected {
        ui.painter().rect_filled(rect, 2, pal().selected);
        paint_row(ui, Rect::from_min_size(rect.min, vec2(3.0, rect.height())), true, false);
    } else if response.hovered() {
        ui.painter().rect_filled(rect, 2, pal().raised);
    }
    let color = if selected { pal().text } else { pal().text_secondary };
    let galley = ui.painter().layout_no_wrap(name.to_owned(), egui::TextStyle::Button.resolve(ui.style()), color);
    ui.painter().galley(pos2(rect.left() + 12.0, rect.center().y - galley.size().y / 2.0), galley, color);
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::Tab, true, selected, name));
    response
}

/// A row of the Sources list that cannot be selected (an application's audio): it only answers
/// right-clicks.
fn list_row(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let response = select_row(ui, text, false, 26.0, pal().text);
    response.on_hover_text(format!("{text}\n{}", tr!("Clic derecho para ver sus opciones", "Right-click for its options")))
}

/// Stereo volume meter, read like an instrument: two bars with dimmed colour zones, peak hold,
/// reference marks at -20 and -9 dB and a 0 dB line, and the dB scale under them.
fn meter(ui: &mut egui::Ui, db: [f32; 2], peak_db: [f32; 2], muted: bool) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(width, 20.0), Sense::hover());
    let bars_top = rect.top();
    let bar_h = 4.0;
    let gap = 1.0;
    let bars_bottom = bars_top + bar_h * 2.0 + gap;
    let painter = ui.painter();
    let x_of = |db: f32| rect.left() + width * ((db + 60.0) / 60.0).clamp(0.0, 1.0);
    let zones = if muted {
        [(-60.0, -20.0, pal().raised, pal().text_faint), (-20.0, -9.0, pal().raised, pal().text_faint), (-9.0, 0.0, pal().raised, pal().text_faint)]
    } else {
        [(-60.0, -20.0, pal().green_dim, pal().green), (-20.0, -9.0, pal().amber_wash, pal().amber), (-9.0, 0.0, pal().red_wash, pal().red)]
    };
    for ch in 0..2 {
        let y0 = bars_top + ch as f32 * (bar_h + gap);
        let bar = Rect::from_min_size(pos2(rect.left(), y0), vec2(width, bar_h));
        let level = x_of(db[ch]);
        for (from, to, dim, lit) in zones {
            // A pixel between zones, as on a hardware meter's segments.
            let zone = Rect::from_x_y_ranges(x_of(from)..=x_of(to) - 1.0, bar.y_range());
            painter.rect_filled(zone, 1, dim);
            if level > zone.left() {
                painter.rect_filled(Rect::from_x_y_ranges(zone.left()..=level.min(zone.right()), bar.y_range()), 1, lit);
            }
        }
        if !muted && peak_db[ch] > -60.0 {
            let px = x_of(peak_db[ch]).clamp(bar.left() + 1.0, bar.right() - 1.0);
            let peak_color = if peak_db[ch] >= -9.0 {
                pal().red
            } else if peak_db[ch] >= -20.0 {
                pal().amber
            } else {
                pal().green
            };
            painter.line_segment([pos2(px, bar.top()), pos2(px, bar.bottom())], Stroke::new(2.0, peak_color));
        }
    }
    // The zones' edges run through both bars and the scale; 0 dB is the brightest.
    for (mark, color) in [(-20.0, pal().hairline_strong), (-9.0, pal().hairline_strong), (0.0, pal().text_secondary)] {
        let x = x_of(mark) - if mark == 0.0 { 0.5 } else { 0.0 };
        painter.line_segment([pos2(x, bars_top - 1.0), pos2(x, bars_bottom + 3.0)], Stroke::new(1.0, color));
    }
    for tick in [-60, -50, -40, -30, -20, -10, 0] {
        let x = x_of(tick as f32);
        painter.line_segment([pos2(x, bars_bottom + 1.0), pos2(x, bars_bottom + 3.0)], Stroke::new(1.0, pal().text_faint));
        let align = match tick {
            -60 => Align2::LEFT_TOP,
            0 => Align2::RIGHT_TOP,
            _ => Align2::CENTER_TOP,
        };
        painter.text(pos2(x, bars_bottom + 3.0), align, tick.to_string(), FontId::monospace(8.5), pal().text_secondary);
    }
}

#[derive(Clone, Copy)]
enum Icon {
    Record,
    Pause,
    Play,
    Save,
}

/// Draws an icon centred on `c`; drawn with shapes because the bundled fonts lack these glyphs.
fn paint_icon(painter: &egui::Painter, icon: Icon, c: egui::Pos2, s: f32, color: Color32) {
    match icon {
        Icon::Record => {
            painter.circle_filled(c, s * 0.8, color);
        }
        Icon::Pause => {
            let bar = vec2(s * 0.55, s * 1.8);
            painter.rect_filled(Rect::from_center_size(c - vec2(s * 0.45, 0.0), bar), 1.0, color);
            painter.rect_filled(Rect::from_center_size(c + vec2(s * 0.45, 0.0), bar), 1.0, color);
        }
        Icon::Play => {
            let pts = vec![c + vec2(-s * 0.7, -s), c + vec2(-s * 0.7, s), c + vec2(s, 0.0)];
            painter.add(egui::Shape::convex_polygon(pts, color, Stroke::NONE));
        }
        Icon::Save => {
            // A downward arrow onto a tray.
            let stroke = Stroke::new(1.6, color);
            painter.line_segment([c + vec2(0.0, -s), c + vec2(0.0, s * 0.35)], stroke);
            let head = vec![c + vec2(-s * 0.55, -s * 0.05), c + vec2(s * 0.55, -s * 0.05), c + vec2(0.0, s * 0.55)];
            painter.add(egui::Shape::convex_polygon(head, color, Stroke::NONE));
            painter.line_segment([c + vec2(-s, s), c + vec2(s, s)], stroke);
        }
    }
}

/// Square button with a drawn icon (the pause button next to tr!("Detener Grabación", "Stop Recording")).
fn icon_button(ui: &mut egui::Ui, icon: Icon, size: f32, enabled: bool, checked: bool) -> egui::Response {
    let button = Button::new("").min_size(vec2(size, size));
    let response = if checked { toned(ui, Tone::Primary, |ui| ui.add_enabled(enabled, button)) } else { ui.add_enabled(enabled, button) };
    let color = match (enabled, checked) {
        (false, _) => pal().text_faint,
        (true, true) => pal().on_fill,
        (true, false) => pal().text,
    };
    paint_icon(ui.painter(), icon, response.rect.center(), 6.0, color);
    response
}

/// A dot before a button's centred text, saying what runs (red: recording, teal: the replay
/// buffer); left out when the text leaves it no room.
fn status_dot(ui: &egui::Ui, button: &egui::Response, text: &str, color: Color32) {
    let text_width = button_width(ui, text) - 2.0 * ui.spacing().button_padding.x;
    let room = (button.rect.width() - text_width) / 2.0;
    if room >= 22.0 {
        let c = pos2(button.rect.center().x - text_width / 2.0 - 10.0, button.rect.center().y);
        ui.painter().circle_filled(c, 3.5, color);
    }
}

/// Speaker button that turns red with a cross when muted.
fn mute_button(ui: &mut egui::Ui, muted: bool) -> egui::Response {
    let button = Button::new("").min_size(vec2(28.0, 22.0)).corner_radius(CornerRadius::same(4));
    // Muted stays red whatever the pointer does: it is a state, not a hover.
    let response = ui.add(if muted { button.fill(pal().red_wash).stroke(Stroke::new(1.0, pal().tally_red_pressed)) } else { button });
    let c = response.rect.center() - vec2(2.5, 0.0);
    let color = if muted { pal().red } else { pal().text };
    let painter = ui.painter();

    // Rounded speaker base + tapered cone.
    painter.rect_filled(Rect::from_min_max(c + vec2(-6.5, -2.8), c + vec2(-2.8, 2.8)), CornerRadius::same(1), color);
    let cone = vec![
        c + vec2(-3.2, -2.8),
        c + vec2(1.4, -6.2),
        c + vec2(2.0, -5.8),
        c + vec2(2.0, 5.8),
        c + vec2(1.4, 6.2),
        c + vec2(-3.2, 2.8),
    ];
    painter.add(egui::Shape::convex_polygon(cone, color, Stroke::NONE));

    if muted {
        let stroke = Stroke::new(1.8, color);
        painter.line_segment([c + vec2(5.0, -3.0), c + vec2(10.5, 3.0)], stroke);
        painter.line_segment([c + vec2(10.5, -3.0), c + vec2(5.0, 3.0)], stroke);
    } else {
        let stroke = Stroke::new(1.5, color);
        let arc_origin = c + vec2(2.2, 0.0);
        for (radius, max_angle) in [(3.6f32, 0.72f32), (6.6f32, 0.82f32)] {
            const STEPS: usize = 12;
            let pts: Vec<egui::Pos2> = (0..=STEPS)
                .map(|i| {
                    let t = i as f32 / STEPS as f32;
                    let a = -max_angle + 2.0 * max_angle * t;
                    arc_origin + vec2(a.cos() * radius, a.sin() * radius)
                })
                .collect();
            painter.add(egui::Shape::line(pts, stroke));
        }
    }
    response
}

/// A timer and its icon in the status bar; `None` while nothing runs.
fn status_icon(ui: &mut egui::Ui, icon: Icon, color: Option<Color32>, text: &str) {
    ui.label(telemetry(text.to_owned(), if color.is_some() { pal().text } else { pal().text_faint }));
    let (rect, _) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
    paint_icon(ui.painter(), icon, rect.center(), 5.0, color.unwrap_or(pal().text_faint));
}

/// The rate shown for a live stream: kb/s when data flows, otherwise a word, never a misleading `0 kb/s`.
/// The status bar's viewer count: a dash while TikTok has not said.
fn viewers_text(viewers: Option<u64>) -> String {
    match viewers {
        Some(n) => tr!("{} espectadores", "{} viewers", n),
        None => tr!("{} espectadores", "{} viewers", "—"),
    }
}

fn rate_text(health: StreamHealth) -> String {
    match health {
        StreamHealth::Flowing(k) => format!("{k} kb/s"),
        StreamHealth::Starting => tr!("Iniciando…", "Starting…").to_owned(),
        StreamHealth::Stalled(d) => tr!("Sin datos {} s", "Stalled {} s", d.as_secs()),
    }
}

/// A figure that changes (a time, a rate, a percentage): monospaced, so its digits stay put.
fn telemetry(text: impl Into<String>, color: Color32) -> RichText {
    RichText::new(text.into()).monospace().color(color)
}

/// The dot between two figures of the status bar.
fn separator_dot(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(3.0, 10.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), 1.2, pal().text_faint);
}

fn combo<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    id: &str,
    value: &mut T,
    options: &[T],
    label: impl Fn(T) -> String,
    width: f32,
) {
    ComboBox::from_id_salt(id).width(fit(ui, width, 0.0)).selected_text(label(*value)).show_ui(ui, |ui| {
        for &option in options {
            ui.selectable_value(value, option, label(option));
        }
    });
}

/// `wanted` wide, or less when the row has no room for it and for `then` after it: a long label
/// in some languages must not widen the Settings dialog.
fn fit(ui: &egui::Ui, wanted: f32, then: f32) -> f32 {
    let room = ui.available_width() - if then > 0.0 { then + ui.spacing().item_spacing.x } else { 0.0 };
    wanted.min(room).max(0.0)
}

/// How wide a button with `text` is.
fn button_width(ui: &egui::Ui, text: &str) -> f32 {
    let galley = egui::WidgetText::from(text).into_galley(ui, Some(egui::TextWrapMode::Extend), f32::INFINITY, egui::TextStyle::Button);
    galley.size().x + 2.0 * ui.spacing().button_padding.x
}

/// OBS-style device picker: "(Por defecto)", "Deshabilitado" or a specific device.
fn device_combo(ui: &mut egui::Ui, id: &str, enabled: &mut bool, device: &mut Option<String>, devices: &[Device]) {
    let default = tr!("(Por defecto)", "Default");
    let disabled = tr!("Deshabilitado", "Disabled");
    let current = if !*enabled {
        disabled.to_owned()
    } else {
        device
            .as_ref()
            .and_then(|id| devices.iter().find(|d| &d.id == id))
            .map_or(default.to_owned(), |d| d.name.clone())
    };
    ComboBox::from_id_salt(id).width(fit(ui, 330.0, 0.0)).height(360.0).truncate().selected_text(current).show_ui(ui, |ui| {
        if ui.selectable_label(*enabled && device.is_none(), default).clicked() {
            (*enabled, *device) = (true, None);
        }
        if ui.selectable_label(!*enabled, disabled).clicked() {
            *enabled = false;
        }
        for d in devices {
            let selected = *enabled && device.as_deref() == Some(d.id.as_str());
            if ui.selectable_label(selected, &d.name).clicked() {
                (*enabled, *device) = (true, Some(d.id.clone()));
            }
        }
    });
}

/// The output monitored channels are heard on: Windows' default, or a chosen device.
fn output_combo(ui: &mut egui::Ui, id: &str, device: &mut Option<String>, devices: &[Device]) {
    let default = tr!("(Por defecto)", "Default");
    let current = device.as_ref().and_then(|id| devices.iter().find(|d| &d.id == id)).map_or(default.to_owned(), |d| d.name.clone());
    ComboBox::from_id_salt(id).width(fit(ui, 330.0, 0.0)).height(360.0).truncate().selected_text(current).show_ui(ui, |ui| {
        if ui.selectable_label(device.is_none(), default).clicked() {
            *device = None;
        }
        for d in devices {
            if ui.selectable_label(device.as_deref() == Some(d.id.as_str()), &d.name).clicked() {
                *device = Some(d.id.clone());
            }
        }
    });
}

/// Sets the interface language and the fonts it needs. The bundled fonts have no Chinese or
/// Japanese characters, so those take the system's; without one the text would be empty boxes,
/// so LiVox shows in English and says why.
fn apply_language(
    ctx: &egui::Context,
    choice: Option<Language>,
    cjk_font: impl FnOnce(Language) -> Option<(Vec<u8>, u32)>,
) -> Option<String> {
    let language = choice.unwrap_or_else(Language::system);
    let mut fonts = egui::FontDefinitions::default();
    let font = if language.needs_cjk_font() { cjk_font(language) } else { None };
    let found = font.is_some() || !language.needs_cjk_font();
    if let Some((bytes, index)) = font {
        fonts.font_data.insert("cjk".into(), Arc::new(egui::FontData::from_blob(Arc::new(bytes), index)));
        for family in fonts.families.values_mut() {
            family.push("cjk".into());
        }
    }
    ctx.set_fonts(fonts);
    i18n::set(if found { language } else { Language::English });
    (!found).then(|| format!("No font with {} characters was found, so LiVox shows in English.", language.english_name()))
}

/// "(Ctrl+Alt+R)" or "(Ctrl+Alt+R, F9)" for tooltips, or nothing when unassigned.
fn hotkey_hint(first: &Option<String>, second: &Option<String>) -> String {
    let set: Vec<&str> = [first, second].into_iter().filter_map(|h| h.as_deref()).collect();
    if set.is_empty() { String::new() } else { format!("({})", set.join(", ")) }
}

/// OBS-style hotkey field: click it, then press the combination; Escape cancels, × clears, and
/// `add` shows a + that asks for a second combination. Whether a new combination was just set,
/// and whether + was clicked.
/// `alone`: a key that can be a hotkey by itself (Ctrl, Alt, Shift, Caps Lock), pressed and let go
/// alone, is taken too (push-to-talk).
fn hotkey_field(ui: &mut egui::Ui, row: usize, slot: &mut Option<String>, capturing: &mut Option<usize>, alone: bool, add: bool) -> (bool, bool) {
    let mut set = false;
    let mut added = false;
    ui.horizontal(|ui| {
        let waiting = *capturing == Some(row);
        let waited_on = egui::Id::unique(KEYS_WAITED_ON);
        if !waiting && ui.data(|d| d.get_temp::<KeyWait>(waited_on)).is_some_and(|wait| wait.row == row) {
            ui.data_mut(|d| d.remove::<KeyWait>(waited_on));
        }
        let text = if waiting {
            tr!("Pulsa una combinación…", "Press a combination…").to_owned()
        } else {
            slot.clone().unwrap_or_else(|| tr!("(ninguno)", "(none)").to_owned())
        };
        // Narrow buttons, so that × and + fit beside the longest names.
        ui.spacing_mut().button_padding.x = 5.0;
        // A rare very long combination still shows whole, the dialog growing for it. Room is
        // kept for + in every row, so the fields line up.
        let buttons = button_width(ui, "×") + ui.spacing().item_spacing.x + button_width(ui, "+");
        let width = fit(ui, 220.0, buttons);
        let button = Button::new(RichText::new(text).monospace()).min_size(vec2(width, 24.0));
        let button = if waiting { button.fill(pal().accent_wash).stroke(Stroke::new(1.0, pal().accent)) } else { button.fill(pal().raised) };
        if ui.add(button).clicked() {
            wait_for_key(ui, capturing, row);
        }
        if ui.add_enabled(slot.is_some(), Button::new("×")).on_hover_text(tr!("Quitar", "Clear")).clicked() {
            *slot = None;
        }
        if add && ui.button("+").on_hover_text(tr!("Añadir otra combinación", "Add another combination")).clicked() {
            added = true;
        }
        if waiting {
            let mut wait = match ui.data(|d| d.get_temp::<KeyWait>(waited_on)) {
                Some(wait) if wait.row == row => wait,
                _ => KeyWait { row, ..Default::default() },
            };
            let pressed = ui.input(|i| {
                // The window left: the keys it let go meanwhile (Alt of Alt+Tab, say) go unseen, or
                // are made-up releases that come with leaving. It starts over.
                if i.events.iter().any(|e| matches!(e, egui::Event::WindowFocused(false))) {
                    wait = KeyWait { row, ..Default::default() };
                    return None;
                }
                wait.frame(&i.events, alone)
            });
            if pressed.is_some() {
                ui.data_mut(|d| d.remove::<KeyWait>(waited_on));
            } else {
                ui.data_mut(|d| d.insert_temp(waited_on, wait));
            }
            if let Some(text) = pressed {
                if text.is_some() {
                    *slot = text;
                    set = true;
                }
                *capturing = None;
            }
        }
    });
    (set, added)
}

/// Where the waiting hotkey field keeps its `KeyWait`.
const KEYS_WAITED_ON: &str = "keys waited on";

/// Makes the hotkey field of `row` wait for a key, none pressed yet.
fn wait_for_key(ui: &egui::Ui, capturing: &mut Option<usize>, row: usize) {
    *capturing = Some(row);
    ui.data_mut(|d| d.remove::<KeyWait>(egui::Id::unique(KEYS_WAITED_ON)));
}

/// The keys a hotkey field has seen while it waits. Ctrl, Alt and Shift arrive as key presses of
/// their own before the actual key, so one let go is a key alone only if no other key was pressed
/// since all were last up: not after a combination that is refused (Shift+T) or that egui turns
/// into Copy, Cut or Paste. A key egui never tells of (Ctrl+V with nothing to paste, one another
/// application registered as a hotkey) counts when it is let go before the modifier or in the same
/// frame, and Windows is asked whether one is still down when the modifier goes first. One that a
/// keyboard hook swallows (AutoHotkey) cannot be seen at all. Keys are told apart by where
/// they are on the keyboard: one let go can be named after other modifiers than when pressed
/// (Shift+1 is "!" pressed and "1" let go if Shift goes first).
#[derive(Clone, Default)]
struct KeyWait {
    row: usize,
    /// Pressed during the wait and not let go yet.
    down: Vec<egui::Key>,
    /// Pressed since `down` was last empty; `Copy` for a press egui did not tell.
    pressed: Vec<egui::Key>,
    /// Already held when the wait began (seen as they repeat).
    before: Vec<egui::Key>,
}

impl KeyWait {
    /// What a frame's events end the wait with, if they do. A key alone is not taken when a key
    /// whose press went unseen is let go after it in the same frame: let go after the modifier,
    /// but before Windows could be asked whether it is down.
    fn frame(&mut self, events: &[egui::Event], alone: bool) -> Option<Option<String>> {
        let place = |key: &egui::Key, physical_key: &Option<egui::Key>| physical_key.unwrap_or(*key);
        for (i, event) in events.iter().enumerate() {
            let Some(end) = self.event(event, alone) else { continue };
            let later = &events[i + 1..];
            let pressed_later: Vec<egui::Key> = later
                .iter()
                .filter_map(|e| match e {
                    egui::Event::Key { key, physical_key, pressed: true, .. } => Some(place(key, physical_key)),
                    _ => None,
                })
                .collect();
            let unseen_let_go = later.iter().any(|e| {
                matches!(e, egui::Event::Key { key, physical_key, pressed: false, .. }
                    if !pressed_later.contains(&place(key, physical_key)) && !self.before.contains(&place(key, physical_key)))
            });
            if !(matches!(event, egui::Event::Key { pressed: false, .. }) && unseen_let_go) {
                return Some(end);
            }
        }
        None
    }

    /// What one event ends the wait with, if it does: a combination, a key alone (`alone`), or
    /// none (Escape).
    fn event(&mut self, event: &egui::Event, alone: bool) -> Option<Option<String>> {
        match event {
            egui::Event::Key { key: egui::Key::Escape, pressed: true, .. } => Some(None),
            egui::Event::Key { key, physical_key, pressed: true, repeat, modifiers } => {
                let place = physical_key.unwrap_or(*key);
                if self.down.contains(&place) || self.before.contains(&place) {
                    return None; // held down, repeating
                }
                if *repeat && self.down.is_empty() {
                    // Held since before the wait: egui saw it go down then.
                    self.before.push(place);
                    return None;
                }
                self.down.push(place);
                self.pressed.push(*key);
                hotkeys::format(*modifiers, *key).map(Some)
            }
            egui::Event::Key { key, physical_key, pressed: false, .. } => {
                let place = physical_key.unwrap_or(*key);
                if let Some(i) = self.before.iter().position(|k| *k == place) {
                    self.before.remove(i);
                    return None;
                }
                let Some(i) = self.down.iter().position(|k| *k == place) else {
                    // Its press went elsewhere (Ctrl+V with nothing to paste, another
                    // application's hotkey): another key all the same.
                    if !self.down.is_empty() {
                        self.pressed.push(egui::Key::Copy);
                    }
                    return None;
                };
                self.down.remove(i);
                // A key egui never told of may still be down (see `other_key_down`); not in tests,
                // where the keys are made up.
                let others = || !cfg!(test) && crate::platform::hotkeys::other_key_down();
                let set = if alone { key_alone(&self.pressed, *key).filter(|_| !others()).and_then(hotkeys::format_alone) } else { None };
                if self.down.is_empty() {
                    self.pressed.clear();
                }
                set.map(Some)
            }
            egui::Event::Copy | egui::Event::Cut | egui::Event::Paste(_) | egui::Event::PasteImage(_) => {
                if !self.down.is_empty() {
                    self.pressed.push(egui::Key::Copy);
                }
                None
            }
            _ => None,
        }
    }
}

/// The key alone that letting go of `key` gives, from the keys pressed since all were up: `key`,
/// if it was the only one. AltGr is Right Alt, also when Windows' made-up Left Ctrl that comes with it
/// gets through (a program with a keyboard hook can hold back the Right Alt it is told apart by),
/// as the hotkey then sees it.
fn key_alone(pressed: &[egui::Key], key: egui::Key) -> Option<egui::Key> {
    use egui::Key::{AltRight, ControlLeft};
    match pressed {
        [only] if *only == key => Some(key),
        [a, b] if cfg!(windows) && matches!((*a, *b), (ControlLeft, AltRight) | (AltRight, ControlLeft)) && [ControlLeft, AltRight].contains(&key) => Some(AltRight),
        _ => None,
    }
}

/// Where the preview picture goes in `rect`, with `ppp` pixels per point, and how many pixels
/// wide to ask for it. Its shape is the source's (`source`; before it is known, the `picture`'s,
/// else 16:9), never the picture's: that one's height is rounded down, so the width asked from its
/// shape changed the next picture's, which changed the width again, and the preview went back
/// and forth between two sizes, never drawn pixel for pixel. A picture as wide as asked is drawn
/// pixel for pixel, on whole pixels; another (the window was just resized, or the source is
/// smaller than the preview) is scaled to fit.
/// Points kept free around the canvas on the preview, for the handles on its edges.
#[cfg(windows)]
const PREVIEW_PADDING: f32 = 11.0;
/// Height of the strip under the preview (canvas, rate, zoom, tally).
const PREVIEW_STRIP: f32 = 20.0;

/// How often an idle preview captures: a little more often than it shows pictures (up to
/// 60), so a capture out of step with the preview never leaves it a picture short.
fn preview_capture_fps(preview_fps: u32) -> u32 {
    (preview_fps + preview_fps / 2).clamp(preview_fps.max(1), 60.max(preview_fps))
}

fn preview_canvas(rect: Rect, ppp: f32, source: Option<(u32, u32)>, picture: Option<[usize; 2]>) -> (Rect, usize) {
    let aspect = match (source, picture) {
        (Some((w, h)), _) if w > 0 && h > 0 => w as f32 / h as f32,
        (_, Some([w, h])) if w > 0 && h > 0 => w as f32 / h as f32,
        _ => 16.0 / 9.0,
    };
    let fitted = if rect.width() / rect.height() > aspect {
        vec2(rect.height() * aspect, rect.height())
    } else {
        vec2(rect.width(), rect.width() / aspect)
    };
    // Rounded down, so that it is never wider than drawn.
    let pixels = (fitted.x * ppp + 0.001).floor().max(1.0) as usize;
    match picture {
        Some([w, h]) if w == pixels && h as f32 <= fitted.y * ppp + 1.0 => {
            let size = vec2(w as f32, h as f32);
            let min = (rect.center() * ppp - size / 2.0).round() / ppp;
            (Rect::from_min_size(min, size / ppp), pixels)
        }
        _ => (Rect::from_center_size(rect.center(), fitted), pixels),
    }
}

/// A combination set for one action is taken from any other that had it: the system would
/// refuse the second registration, and blame another application.
fn take_from_others(slots: &mut [&mut Option<String>], row: usize) {
    let taken = slots[row].clone();
    for (i, slot) in slots.iter_mut().enumerate() {
        if i != row && **slot == taken {
            **slot = None;
        }
    }
}

/// An audio input that stopped with an error (its device was unplugged, say).
/// What Start / Stop Streaming asks first, as set in Settings › General.
fn stream_confirmation(streaming: bool, config: &Config) -> Option<Confirm> {
    if streaming {
        config.confirm_stream_stop.then_some(Confirm::StopStream)
    } else {
        config.confirm_stream_start.then_some(Confirm::StartStream)
    }
}

/// Why a stream must not join a session running with `profile` at `output` size, if it must not:
/// a bitrate well above the stream's, VBR where the stream asks for CBR, or keyframes further
/// apart than ingest servers take (4 s). A session made with the stream settings always fits.
fn stream_conflict(profile: &EncodingProfile, output: (u32, u32), stream: &StreamConfig) -> Option<StreamConflict> {
    // HEVC or AV1 (a recording's codec) never reaches an RTMP server, which takes H.264 only.
    let wrong_codec = !profile.codec.streamable();
    if profile.stream_settings && !wrong_codec {
        return None;
    }
    let video_kbps = profile.video_bitrate(output) / 1000;
    let too_high = video_kbps > stream.video_bitrate_kbps + stream.video_bitrate_kbps / 10;
    let not_cbr = stream.rate_control == RateControl::Cbr && !profile.cbr;
    let keyframes_too_far = profile.keyframe_secs > 4;
    (wrong_codec || too_high || not_cbr || keyframes_too_far).then_some(StreamConflict { video_kbps, cbr: profile.cbr, keyframe_secs: profile.keyframe_secs, codec: profile.codec })
}

fn rate_label(cbr: bool) -> &'static str {
    if cbr { "CBR" } else { "VBR" }
}

/// A short name for the status bar from the encoder's full name (a Media Foundation transform's
/// or a GStreamer element's).
fn encoder_badge(name: &str) -> String {
    let n = name.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| n.contains(w));
    let short = if has(&["nvidia", "nvenc", "nvh264"]) {
        "NVENC"
    } else if has(&["quick sync", "quicksync", "intel", "qsv"]) {
        "QSV"
    } else if has(&["amd", "amf", "radeon"]) {
        "AMF"
    } else if has(&["vaapi", "vah264"]) {
        "VA-API"
    } else if has(&["software", "microsoft", "x264", "openh264"]) || n.trim() == "h264 encoder mft" {
        "H.264 SW"
    } else {
        let trimmed = name.trim().trim_end_matches("MFT").trim_end().trim_end_matches("Encoder").trim();
        return trimmed.chars().take(12).collect();
    };
    short.to_owned()
}

/// Frames a second from `frames` encoded in `elapsed`.
fn output_fps(frames: u64, elapsed: Duration) -> f64 {
    frames as f64 / elapsed.as_secs_f64().max(1e-3)
}

const GIB: u64 = 1024 * 1024 * 1024;

/// A size as the status bar shows it: "42.3 GB", "1.2 TB", "512 MB" (binary units, as Windows does).
fn format_bytes(bytes: u64) -> String {
    let b = bytes as f64;
    if bytes >= 1024 * GIB {
        format!("{:.1} TB", b / (1024.0 * GIB as f64))
    } else if bytes >= GIB {
        format!("{:.1} GB", b / GIB as f64)
    } else {
        format!("{:.0} MB", b / (1024.0 * 1024.0))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiskLevel {
    Ok,
    /// Under 5 GB: shown in yellow.
    Low,
    /// Under 1 GB: shown in red.
    Critical,
}

fn disk_level(free: u64) -> DiskLevel {
    if free < GIB {
        DiskLevel::Critical
    } else if free < 5 * GIB {
        DiskLevel::Low
    } else {
        DiskLevel::Ok
    }
}

fn input_failed(input: &Option<Input>) -> bool {
    input.as_ref().is_some_and(|i| i.shared.error().is_some())
}

/// Whether OK in Settings restarts an audio input: its device changed, or it failed (unplugged,
/// then plugged back in). Not while recording: the mixer reads the inputs it started with, so a
/// new one would move the meter while the recording stayed silent. Starting the next session
/// tries a failed input again.
fn restart_on_ok(changed: bool, failed: bool, session_active: bool) -> bool {
    !session_active && (changed || failed)
}

/// Whether the global hotkeys should be registered (see `App::sync_hotkeys`).
fn hotkeys_wanted(settings_open: bool, session_active: bool) -> bool {
    !settings_open || session_active
}

/// Whether the application's audio has to be captured again: the process captured is not the
/// one running now (the application started, restarted or exited since), or its capture failed.
fn app_audio_stale(captured: Option<u32>, running: Option<u32>, failed: bool) -> bool {
    captured != running || failed
}

/// Why a recording session is stopped.
enum StopReason {
    /// The user stopped it.
    User,
    /// The capture ended by itself: the source went away, or it failed.
    Ended,
    /// The encoder failed.
    EncoderFailed(String),
}

/// What the status line says when a session stops, given the error the capture ended with
/// (if any) and whether a recording is being saved; `None` keeps the usual messages.
fn stop_message(why: &StopReason, capture_error: Option<&str>, recording: bool) -> Option<String> {
    match (why, capture_error) {
        // A recording being saved says what went wrong once it is saved.
        (StopReason::User, _) | (StopReason::EncoderFailed(_), _) if recording => None,
        (StopReason::User, _) => None,
        (StopReason::EncoderFailed(e), _) => Some(tr!("Búfer de repetición detenido: {}", "Replay buffer stopped: {}", e)),
        // E.g. the encoder could not be made for the first frame.
        (StopReason::Ended, Some(e)) if recording => Some(tr!("La captura se detuvo: {}; guardando…", "Capture stopped: {}; saving…", e)),
        (StopReason::Ended, Some(e)) => {
            Some(tr!("La captura se detuvo: {}; búfer de repetición detenido.", "Capture stopped: {}; replay buffer stopped.", e))
        }
        (StopReason::Ended, None) if recording => {
            Some(tr!("La fuente dejó de estar disponible; guardando…", "The source is no longer available; saving…").into())
        }
        (StopReason::Ended, None) => Some(
            tr!("La fuente dejó de estar disponible; búfer de repetición detenido.", "The source is no longer available; replay buffer stopped.")
                .into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;

    /// The interface language is global; tests that depend on it take this lock.
    use crate::i18n::TEST_LOCK as LANGUAGE;

    pub(super) fn test_app() -> App {
        App {
            config: Config::default(),
            sources: Vec::new(),
            selected: None,
            system_devices: Vec::new(),
            mic_devices: Vec::new(),
            preview: None,
            rec: RecState::Idle,
            system: None,
            mic: None,
            app_inputs: Vec::new(),
            monitor: None,
            default_output: None,
            audio_filters: None,
            audio_apps: Vec::new(),
            cameras: Vec::new(),
            camera: None,
            camera_texture: None,
            camera_seq: None,
            saved_settings: String::new(),
            settings_checked: Instant::now(),
            settings_error: None,
            tiktok_job: None,
            tiktok_end: None,
            tiktok_room: None,
            tiktok_viewers: None,
            tiktok_state: TikTokState::Idle,
            tiktok_ui: Default::default(),
            profile_ui: Default::default(),
            font_ui: Default::default(),
            tiktok_then_stream: false,
            camera_ended_shown: false,
            meters: Vec::new(),
            meter_last: Instant::now(),
            ctx: egui::Context::default(),
            last_drawn: Instant::now(),
            texture: None,
            texture_seq: None,
            window_gone: None,
            picking_region: false,
            preview_was_off: false,
            region_drag: None,
            camera_drag: None,
            status: None,
            settings: None,
            cpu: CpuMeter { last: None, percent: 0.0 },
            actions: Arc::new(Mutex::new(Vec::new())),
            hotkeys: None,
            hotkeys_bound: false,
            bound_actions: Arc::default(),
            push_to_talk: false,
            talking: [false; 2],
            talk_bindings: Vec::new(),
            native_window: None,
            capture_excluded: false,
            window_place: None,
            tray: None,
            tray_commands: Arc::new(Mutex::new(Vec::new())),
            hidden: false,
            update: None,
            update_check: None,
            update_dialog: false,
            updating: Updating::No,
            jobs: Vec::new(),
            upscaler: Default::default(),
            named: HashSet::new(),
            confirm: None,
            restart_outputs: None,
            telemetry: Telemetry::default(),
            scene_ui: SceneUi::default(),
            phone: Default::default(),
            stream_ui: StreamUi::default(),
        }
    }

    #[test]
    fn a_selection_on_the_preview_maps_to_source_pixels() {
        // A 200×100 preview of a 1920×960 source.
        let canvas = Rect::from_min_size(pos2(100.0, 50.0), vec2(200.0, 100.0));
        let selection = Rect::from_min_max(pos2(150.0, 75.0), pos2(250.0, 125.0));
        let region = region_from_rect(selection, canvas, (1920, 960)).unwrap();
        assert_eq!(region, Region { x: 480, y: 240, width: 960, height: 480 });
        assert_eq!(region_rect(region, canvas, (1920, 960)), selection);
        // A click without a drag selects nothing.
        let click = Rect::from_min_max(pos2(150.0, 75.0), pos2(150.5, 75.5));
        assert_eq!(region_from_rect(click, canvas, (1920, 960)), None);
    }

    #[test]
    fn a_drag_too_short_for_a_region_keeps_the_one_there_was() {
        let canvas = Rect::from_min_size(pos2(100.0, 50.0), vec2(200.0, 100.0));
        let previous = Some(Region { x: 0, y: 0, width: 800, height: 600 });
        // A mis-click while choosing another region lost it, and nothing said so.
        let click = Rect::from_min_max(pos2(150.0, 75.0), pos2(150.5, 75.5));
        assert_eq!(picked_region(previous, click, canvas, (1920, 960)), previous);
        let drag = Rect::from_min_max(pos2(150.0, 75.0), pos2(250.0, 125.0));
        assert_eq!(picked_region(previous, drag, canvas, (1920, 960)), Some(Region { x: 480, y: 240, width: 960, height: 480 }));
    }

    #[test]
    fn exit_waits_for_the_screenshot_being_written() {
        let dir = std::env::temp_dir().join(format!("livox-shot-{}", std::process::id()));
        let mut app = test_app();
        app.config.output_dir = dir.clone();
        app.save_screenshot(&egui::Context::default(), 2, 2, vec![255; 2 * 2 * 4]);
        // Exiting right after taking a screenshot left a PNG cut short: the thread writing it
        // was not one exit waits for.
        assert_eq!(app.jobs.len(), 1, "not a job exit waits for");
        let status = app.jobs.pop().unwrap().join().unwrap();
        let png = std::fs::read_dir(&dir).unwrap().next().expect("a screenshot").unwrap().path();
        let decoded = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(&png).unwrap())).read_info();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!status.error, "{}", status.text);
        assert_eq!(status.file.as_deref(), Some(png.as_path()));
        assert_eq!(decoded.unwrap().info().width, 2);
    }

    #[test]
    fn exit_waits_for_the_recording_being_saved() {
        let (tx, rx) = mpsc::channel();
        let saved = Arc::new(AtomicBool::new(false));
        let saver = thread::spawn({
            let saved = saved.clone();
            move || {
                thread::sleep(Duration::from_millis(100));
                saved.store(true, Ordering::SeqCst);
                let _ = tx.send(Ok(PathBuf::from("rec.mp4")));
            }
        });
        assert_eq!(finish_on_exit(RecState::Saving(rx)), Some(PathBuf::from("rec.mp4")));
        assert!(saved.load(Ordering::SeqCst), "exited before the recording was finalized");
        saver.join().unwrap();
    }

    #[test]
    fn a_volume_or_mute_change_is_saved_without_waiting_for_exit() {
        let _settings = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let mut app = test_app();
        app.saved_settings = serde_json::to_string(&app.config).unwrap();
        // Signing out or shutting down Windows ends LiVox without its exit, which saved them.
        app.config.mic_muted = true;
        app.config.system_volume = 0.25;
        app.settings_checked -= Duration::from_secs(2);
        app.save_changed_settings();
        let saved = Config::load();
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join(format!("livox-test-{}", std::process::id())));
        assert!(saved.mic_muted && saved.system_volume == 0.25, "not saved");
    }

    #[test]
    fn a_failed_background_save_is_retried_without_another_edit() {
        let _settings = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("livox-test-{}", std::process::id()));
        let path = dir.join("settings.json");
        let mut app = test_app();
        app.config.save().unwrap();
        app.saved_settings = serde_json::to_string(&app.config).unwrap();
        app.config.system_volume = 0.25;
        // The settings disk is temporarily unwritable. Its old contents must remain.
        let blocked = path.with_extension(format!("{}.new", std::process::id()));
        std::fs::create_dir(&blocked).unwrap();
        app.settings_checked -= Duration::from_secs(2);
        app.save_changed_settings();
        let during_failure = Config::load().system_volume;
        std::fs::remove_dir(&blocked).unwrap();
        // No further slider movement: the once-a-second save must still try again.
        app.settings_checked -= Duration::from_secs(2);
        app.save_changed_settings();
        let after_retry = Config::load().system_volume;
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(during_failure, 1.0);
        assert_eq!(after_retry, 0.25, "the failed write was marked saved and never retried");
    }

    #[test]
    fn ok_in_settings_copies_the_recording_bitrate_both_ways() {
        let _settings = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let mut app = test_app();
        app.config.recording_bitrate_kbps = Some(20_000);
        let mut draft = app.config.clone();
        draft.recording_bitrate_kbps = None;
        app.apply_settings(draft);
        assert_eq!(app.config.recording_bitrate_kbps, None, "a preset's automatic bitrate must reach the live config");
        let mut draft = app.config.clone();
        draft.recording_bitrate_kbps = Some(30_000);
        app.apply_settings(draft);
        assert_eq!(app.config.recording_bitrate_kbps, Some(30_000));
    }

    #[test]
    fn ok_in_settings_copies_the_vertical_output() {
        let _settings = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let mut app = test_app();
        let mut draft = app.config.clone();
        draft.vertical_output = crate::config::VerticalOutput { size: crate::scene::CanvasMode::Vertical720, layout: crate::scene::VerticalLayout::CropCenter, bitrate_kbps: 3500 };
        draft.stream.canvas = crate::config::TargetCanvas::Vertical;
        draft.stream.add_extra_target();
        draft.stream.extra_targets[0].canvas = crate::config::TargetCanvas::Vertical;
        app.apply_settings(draft);
        let v = app.config.vertical_output;
        assert_eq!((v.size, v.layout, v.bitrate_kbps), (crate::scene::CanvasMode::Vertical720, crate::scene::VerticalLayout::CropCenter, 3500));
        assert_eq!(app.config.stream.canvas, crate::config::TargetCanvas::Vertical);
        assert_eq!(app.config.stream.extra_targets[0].canvas, crate::config::TargetCanvas::Vertical);
    }

    #[test]
    fn applying_settings_reports_a_failed_write_and_the_new_choice_can_be_saved_later() {
        let _settings = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("livox-test-{}", std::process::id()));
        let path = dir.join("settings.json");
        let mut app = test_app();
        app.config.save().unwrap();
        let before = app.config.replay_seconds;
        app.saved_settings = serde_json::to_string(&app.config).unwrap();
        let blocked = path.with_extension(format!("{}.new", std::process::id()));
        std::fs::create_dir(&blocked).unwrap();

        let mut draft = app.config.clone();
        draft.replay_seconds = before + 5;
        app.apply_settings(draft);
        let reported = app.status.as_ref().is_some_and(|status| status.error);
        let during_failure = Config::load().replay_seconds;
        std::fs::remove_dir(&blocked).unwrap();

        app.settings_checked -= Duration::from_secs(2);
        app.save_changed_settings();
        let saved_later = Config::load().replay_seconds;
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(during_failure, before, "the previous file should still be readable");
        assert_eq!(saved_later, before + 5, "the draft should still be retried after a failure");
        assert!(reported, "applying settings did not report the write failure");
        assert!(app.status.is_none(), "the error stayed after the retry saved the settings");
    }

    #[test]
    fn ok_in_settings_keeps_a_microphone_mute_changed_since_it_opened() {
        let _settings = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let mut app = test_app();
        // The dialog holds a copy while recording hotkeys remain active.
        let mut draft = app.config.clone();
        draft.notifications = true;
        app.handle(&egui::Context::default(), Action::ToggleMicMute);
        assert!(app.config.mic_muted);
        app.apply_settings(draft);
        assert!(app.config.mic_muted, "OK restored the old mute state");
        assert!(app.config.notifications, "the edited setting was not applied");
    }

    #[test]
    fn ok_in_settings_applies_the_preview_rate() {
        let _settings = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let mut app = test_app();
        assert_eq!(app.config.preview_fps, 30, "the default");
        // Restarting the preview forgets the picture shown.
        app.texture_seq = Some(1);
        app.apply_settings(app.config.clone());
        assert_eq!(app.texture_seq, Some(1), "restarted with the rate unchanged");
        let mut draft = app.config.clone();
        draft.preview_fps = 60;
        app.apply_settings(draft);
        assert_eq!((app.config.preview_fps, app.texture_seq), (60, None));
    }

    #[test]
    fn ok_in_settings_does_not_swap_an_input_the_recording_reads() {
        // The mixer reads the inputs it was started with: a new one would move the meter while
        // the recording stays silent. The device is tried again when the next session starts.
        assert!(!restart_on_ok(false, true, true));
        assert!(restart_on_ok(false, true, false), "an input that failed is tried again");
        assert!(restart_on_ok(true, false, false));
        assert!(!restart_on_ok(false, false, false));
    }

    #[test]
    fn dragging_the_webcam_moves_or_resizes_it() {
        let area = (1920, 1080);
        let from = camera::overlay_rect(area, (640, 480), Place::default());
        // Moved 600 pixels left and 300 up, the size kept.
        let drag = CameraDrag { from, resize: false, moved: egui::Vec2::ZERO };
        let moved = camera::overlay_rect(area, (640, 480), drag.place(area, egui::vec2(-600.0, -300.0)));
        assert_eq!((moved.0, moved.1, moved.2, moved.3), (from.0 - 600, from.1 - 300, from.2, from.3));
        // By its corner, 192 pixels wider: the top left stays, the aspect too.
        let drag = CameraDrag { from: (100, 100, 576, 432), resize: true, moved: egui::Vec2::ZERO };
        let resized = camera::overlay_rect(area, (640, 480), drag.place(area, egui::vec2(192.0, 144.0)));
        assert_eq!(resized, (100, 100, 768, 576));
    }

    #[test]
    fn a_hotkey_that_starts_or_stops_something_says_so() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        i18n::set(Language::English);
        // (recording, replay buffer) before and after the hotkey.
        assert_eq!(hotkey_notice((false, false), (true, false)), Some(("Recording started", true)));
        assert_eq!(hotkey_notice((true, true), (false, true)), Some(("Recording stopped", false)));
        assert_eq!(hotkey_notice((true, false), (true, true)), Some(("Replay buffer started", true)));
        assert_eq!(hotkey_notice((false, true), (false, false)), Some(("Replay buffer stopped", false)));
        // Nothing changed (a pause, a screenshot, a start that failed): nothing to say.
        assert_eq!(hotkey_notice((true, false), (true, false)), None);
        assert_eq!(hotkey_notice((false, false), (false, false)), None);
        i18n::set(Language::Spanish);
    }

    #[test]
    fn push_to_talk_acts_on_press_and_release_the_others_on_press() {
        assert!(matches!(hotkey_action(Action::Talk(0, false), true), Some(Action::Talk(0, true))));
        assert!(matches!(hotkey_action(Action::Talk(1, true), false), Some(Action::Talk(1, false))));
        assert!(matches!(hotkey_action(Action::ToggleRecording, true), Some(Action::ToggleRecording)));
        // Letting go of Start / Stop must not stop the recording it just started.
        assert!(hotkey_action(Action::ToggleRecording, false).is_none());
        assert!(hotkey_action(Action::ToggleMicMute, false).is_none());
    }

    #[test]
    fn push_to_talk_lets_the_mic_through_only_while_held() {
        let ctx = egui::Context::default();
        let mut app = test_app();
        app.config.mic_volume = 0.5;
        app.mic = Some(Input::idle(InputKind::Microphone));
        // What the mixer takes from the running input, and what a restarted input starts with.
        let mic_gain = |app: &App| {
            let live = app.mic.as_ref().unwrap().shared.gain();
            assert_eq!(live, app.channel(InputKind::Microphone).2);
            live
        };
        app.apply_mic_gain();
        assert_eq!(mic_gain(&app), 0.25, "without push-to-talk the mic is heard");
        app.set_push_to_talk(true);
        assert_eq!(mic_gain(&app), 0.0, "push-to-talk set and not held");
        app.handle(&ctx, Action::Talk(0, true));
        assert_eq!(mic_gain(&app), 0.25, "held");
        app.handle(&ctx, Action::Talk(0, false));
        assert_eq!(mic_gain(&app), 0.0, "let go");
        // Both combinations held: let go of one, the other still lets the mic through.
        app.handle(&ctx, Action::Talk(0, true));
        app.handle(&ctx, Action::Talk(1, true));
        app.handle(&ctx, Action::Talk(0, false));
        assert_eq!(mic_gain(&app), 0.25, "the second still held");
        app.handle(&ctx, Action::Talk(1, false));
        assert_eq!(mic_gain(&app), 0.0, "both let go");
        // Muted stays muted while held.
        app.config.mic_muted = true;
        app.handle(&ctx, Action::Talk(0, true));
        assert_eq!(mic_gain(&app), 0.0, "muted and held");
        app.config.mic_muted = false;
        // Hotkeys let go (Settings open) while held: the release never comes, so it is not
        // waited for, and push-to-talk starts again with the hotkey up.
        app.unbind_hotkeys();
        assert_eq!(mic_gain(&app), 0.25, "push-to-talk off while its hotkey is not registered");
        app.set_push_to_talk(true);
        assert_eq!(mic_gain(&app), 0.0, "on again, not held");
    }

    #[test]
    fn push_to_talk_that_cannot_be_registered_does_not_silence_the_mic() {
        let registered = |first: Option<&str>, second: Option<&str>, failed: &[&str]| {
            let second = crate::config::SecondHotkeys { push_to_talk: second.map(Into::into), ..Default::default() };
            let hotkeys = Hotkeys { push_to_talk: first.map(Into::into), second, ..Default::default() };
            let (bindings, actions) = hotkey_bindings(&hotkeys);
            let failed: Vec<String> = failed.iter().map(|&f| f.into()).collect();
            !registered_talks(&bindings, &actions, &failed).is_empty()
        };
        assert!(registered(Some("F9"), None, &[]));
        assert!(registered(Some("F9"), None, &["Ctrl+Alt+R"]));
        // Taken by another application: nothing could ever let the mic through.
        assert!(!registered(Some("F9"), None, &["F9"]));
        assert!(!registered(None, None, &[]));
        // One of two taken: the other still works.
        assert!(registered(Some("F9"), Some("F10"), &["F9"]));
        assert!(!registered(Some("F9"), Some("F10"), &["F9", "F10"]));
        // The same as another action's: registered once, for that action.
        assert!(!registered(Some("Ctrl+Alt+R"), None, &[]));
        // Only the registered one counts, so a desktop that gives it no key turns push-to-talk off.
        let second = crate::config::SecondHotkeys { push_to_talk: Some("F10".into()), ..Default::default() };
        let hotkeys = Hotkeys { push_to_talk: Some("F9".into()), second, ..Default::default() };
        let (bindings, actions) = hotkey_bindings(&hotkeys);
        assert_eq!(registered_talks(&bindings, &actions, &["F9".into()]), [3], "Start / Stop, Pause, F9, F10");
        // Global hotkeys unavailable on this desktop.
        let mut app = test_app();
        app.config.hotkeys.push_to_talk = Some("F9".into());
        assert!(app.hotkeys.is_none());
        app.bind_hotkeys();
        assert_eq!(app.channel(InputKind::Microphone).2, 1.0);
    }

    #[test]
    fn hotkeys_stay_registered_while_settings_are_locked() {
        // Settings open while recording: everything there is locked, and Stop and Pause must
        // still work from a game.
        assert!(hotkeys_wanted(true, true));
        // Settings open otherwise: let go, so a combination can be typed there.
        assert!(!hotkeys_wanted(true, false));
        assert!(hotkeys_wanted(false, false));
        let mut app = test_app();
        app.settings = Some(SettingsDialog { draft: Config::default(), page: SettingsPage::General, capturing: None, show_stream_key: false, source: None });
        app.sync_hotkeys();
        assert!(!app.hotkeys_bound);
        app.settings = None;
        app.sync_hotkeys();
        assert!(app.hotkeys_bound);
    }

    #[test]
    fn a_camera_that_stopped_is_left_out_and_the_user_told() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let ctx = egui::Context::default();
        let mut app = test_app();
        app.config.camera = Some(CameraConfig { device: "cam".into(), name: "Cam".into(), place: Place { x: 1.0, y: 1.0, width: 0.2 } });
        app.camera = Some(Camera::start_with(|_, _| Err("unplugged".into()), true, None));
        let start = Instant::now();
        while !app.camera.as_ref().unwrap().shared.ended() && start.elapsed() < Duration::from_secs(1) {
            thread::sleep(Duration::from_millis(5));
        }
        app.poll(&ctx);
        assert!(app.overlay().is_none(), "screenshots and new recordings would still get the camera");
        let status = app.status.as_ref().expect("a status");
        assert!(status.text.contains("unplugged"), "status: {}", status.text);
    }

    #[test]
    fn application_audio_follows_the_application_to_its_new_process() {
        // (process captured, process of that application running now, capture failed)
        assert!(app_audio_stale(None, Some(2), false), "started after livox");
        assert!(app_audio_stale(Some(1), Some(2), false), "restarted: a new process");
        assert!(app_audio_stale(Some(1), None, false), "exited: desktop audio must take it back");
        assert!(app_audio_stale(Some(1), Some(1), true), "its capture failed");
        assert!(!app_audio_stale(Some(1), Some(1), false));
        assert!(!app_audio_stale(None, None, false));
    }

    #[test]
    fn opening_the_add_menu_does_not_pick_a_source() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let mut app = test_app();
        app.config.region = Some(Region { x: 100, y: 100, width: 800, height: 600 });
        app.source_lost("gone".into());
        // The + menu lists the sources again: the region drawn on the window that went away
        // must not end up recording another source the user never chose.
        app.refresh_source_list();
        assert!(app.selected.is_none(), "{:?} chosen without the user", app.selected);
    }

    #[test]
    fn a_recording_saved_whole_is_not_repaired_at_the_next_start() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let ctx = egui::Context::default();
        for (result, kept) in [(Ok(PathBuf::from("rec.mp4")), false), (Err("disk full".to_owned()), true)] {
            let mut app = test_app();
            app.config.last_recording = Some(PathBuf::from("rec.mp4"));
            let (tx, rx) = mpsc::channel();
            tx.send(result).unwrap();
            app.rec = RecState::Saving(rx);
            app.poll(&ctx);
            assert_eq!(app.config.last_recording.is_some(), kept);
        }
    }

    #[test]
    fn a_session_that_ended_says_why() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let encoder = "could not start the H.264 encoder";
        for recording in [false, true] {
            // Without an error the source went away; with one, that error is what is shown.
            let gone = stop_message(&StopReason::Ended, None, recording).unwrap();
            let message = stop_message(&StopReason::Ended, Some(encoder), recording).unwrap();
            assert!(message.contains(encoder) && !message.contains(&gone[..gone.find(';').unwrap()]), "{message}");
        }
        let message = stop_message(&StopReason::EncoderFailed(encoder.into()), None, false).unwrap();
        assert!(message.contains(encoder), "{message}");
        assert!(stop_message(&StopReason::User, None, false).is_none());
    }

    #[test]
    fn a_saved_window_is_found_again_when_its_title_changed() {
        let window = |id, label: &str| Source { id: SourceId::Window(id), label: label.into() };
        let sources = vec![
            Source { id: SourceId::Monitor(1), label: "Display 1 (1920×1080)".into() },
            window(2, "#general | Server - Discord — Discord.exe"),
            window(3, "Page — Mozilla Firefox — firefox.exe"),
            window(4, "Mail — Mozilla Firefox — firefox.exe"),
            window(5, "Settings — ApplicationFrameHost.exe"),
            window(6, "Downloads — explorer.exe"),
            window(7, "Untitled — "),
        ];
        let found = |label| saved_source(&sources, label).map(|s| s.id);
        // The same name first, also with other windows of the application.
        assert_eq!(found("Mail — Mozilla Firefox — firefox.exe"), Some(SourceId::Window(4)));
        assert_eq!(found("Display 1 (1920×1080)"), Some(SourceId::Monitor(1)));
        // Its title changed: the only window of the application.
        assert_eq!(found("#old | Server - Discord — discord.exe"), Some(SourceId::Window(2)));
        // Not which of several, nor a Store app or a folder (other applications): none.
        assert_eq!(found("Other — Mozilla Firefox — firefox.exe"), None);
        assert_eq!(found("Calculator — ApplicationFrameHost.exe"), None);
        assert_eq!(found("Pictures — explorer.exe"), None);
        // Not open, an application whose name could not be read, a display that is gone: none.
        assert_eq!(found("Chat — Slack.exe"), None);
        assert_eq!(found("Other — "), None);
        assert_eq!(found("Display 2 (1920×1080)"), None);
    }

    #[test]
    fn saved_message_survives_a_source_that_is_gone() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let ctx = egui::Context::default();
        let mut app = test_app();
        // The recorded window was closed: its handle no longer exists.
        app.selected = Some(SourceId::Window(0));
        let (tx, rx) = mpsc::channel();
        tx.send(Ok(PathBuf::from("rec.mp4"))).unwrap();
        app.rec = RecState::Saving(rx);
        app.poll(&ctx);
        let status = app.status.as_ref().expect("status");
        assert!(status.text.starts_with("Grabación guardada"), "status: {}", status.text);
        assert_eq!(status.file.as_deref(), Some(std::path::Path::new("rec.mp4")));
        // A new window of the same name is looked for a moment (a game switching to full screen
        // opens one), then the closed window is no longer the source.
        #[cfg(windows)]
        {
            assert!(app.window_gone.is_some(), "a new window is not looked for");
            let now = Instant::now();
            app.window_gone = Some((now, now));
            app.restart_preview(&ctx);
        }
        assert!(app.selected.is_none(), "the closed window is still shown as the source");
        let status = app.status.as_ref().expect("status");
        assert!(status.text.starts_with("Grabación guardada"), "status: {}", status.text);
    }

    #[test]
    fn a_new_release_opens_the_dialog_unless_skipped() {
        let ctx = egui::Context::default();
        let release = Release { version: "9.0.0".into(), installer: None };
        for (skipped, dialog) in [(None, true), (Some("8.0.0"), true), (Some("9.0.0"), false)] {
            let mut app = test_app();
            app.config.skipped_version = skipped.map(str::to_owned);
            let (tx, rx) = mpsc::channel();
            tx.send(Ok(Some(release.clone()))).unwrap();
            app.update_check = Some(UpdateCheck { result: rx, manual: false });
            app.poll(&ctx);
            assert_eq!(app.update_dialog, dialog, "skipped version: {skipped:?}");
            assert_eq!(app.update.as_ref(), Some(&release), "the status bar link is always shown");
        }
        let mut app = test_app();
        let (tx, rx) = mpsc::channel();
        tx.send(Ok(None)).unwrap();
        app.update_check = Some(UpdateCheck { result: rx, manual: false });
        app.poll(&ctx);
        assert!(!app.update_dialog, "no newer release");
    }

    #[test]
    fn a_requested_update_check_reuses_a_pending_check_and_shows_a_skipped_release() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let ctx = egui::Context::default();
        let mut app = test_app();
        app.config.check_updates = false;
        app.updating = Updating::Failed("previous download failed".into());
        app.config.skipped_version = Some("9.0.0".into());
        let (tx, rx) = mpsc::channel();
        app.update_check = Some(UpdateCheck { result: rx, manual: false });
        app.check_for_updates(&ctx, true);
        tx.send(Ok(Some(Release { version: "9.0.0".into(), installer: None }))).unwrap();
        app.poll(&ctx);
        assert!(app.update_dialog, "an explicit check shows even a skipped release");
        assert_eq!(app.update.unwrap().version, "9.0.0", "the pending request was reused");
        assert!(!app.config.check_updates, "the start-up preference is unchanged");
        assert_eq!(app.config.skipped_version.as_deref(), Some("9.0.0"));
        assert!(app.update_check.is_none());
        assert!(matches!(app.updating, Updating::No), "a fresh result clears an earlier download failure");
        assert!(app.status.is_none(), "the dialog and the status bar's link name the release, not the status too");
    }

    #[test]
    fn an_update_check_answering_during_a_download_keeps_the_release_being_installed() {
        let ctx = egui::Context::default();
        let mut app = test_app();
        let installing = Release { version: "9.0.0".into(), installer: None };
        (app.update, app.update_dialog) = (Some(installing.clone()), true);
        let (_download, downloading) = mpsc::channel();
        app.updating = Updating::Downloading(downloading);
        let (tx, rx) = mpsc::channel();
        tx.send(Ok(None)).unwrap();
        app.update_check = Some(UpdateCheck { result: rx, manual: true });
        app.poll(&ctx);
        assert_eq!(app.update.as_ref(), Some(&installing));
        assert!(app.update_dialog, "the dialog shows the download");
        assert!(app.update_check.is_none(), "another check can be requested later");
    }

    #[test]
    fn a_requested_update_check_reports_success_failure_and_a_stopped_worker() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        i18n::set(Language::English);
        let ctx = egui::Context::default();
        for (result, expected, error) in [
            (Some(Ok(None)), "LiVox is up to date.", false),
            (Some(Err("offline".into())), "Could not check for updates: offline", true),
            (None, "Could not check for updates: The update check stopped.", true),
        ] {
            let mut app = test_app();
            app.update = Some(Release { version: "9.0.0".into(), installer: None });
            let (tx, rx) = mpsc::channel();
            app.update_check = Some(UpdateCheck { result: rx, manual: true });
            app.poll(&ctx);
            assert!(app.status.is_none(), "a pending check has no result yet");
            if let Some(result) = result {
                tx.send(result).unwrap();
            }
            drop(tx);
            app.poll(&ctx);
            let status = app.status.unwrap();
            assert_eq!(status.text, expected);
            assert_eq!(status.error, error);
            assert_eq!(app.update.is_some(), error, "a failed check keeps the known release; an up-to-date result clears it");
            assert!(app.update_check.is_none(), "another check can now be requested");
        }
        let mut app = test_app();
        let (tx, rx) = mpsc::channel();
        tx.send(Err("offline".into())).unwrap();
        app.update_check = Some(UpdateCheck { result: rx, manual: false });
        app.poll(&ctx);
        assert!(app.status.is_none(), "automatic checks remain quiet on failure");
        i18n::set(Language::Spanish);
    }

    #[test]
    fn a_failed_update_download_is_told() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        i18n::set(Language::English);
        let ctx = egui::Context::default();
        let mut app = test_app();
        let (tx, rx) = mpsc::channel();
        tx.send(Err("the file does not match its SHA-256".into())).unwrap();
        app.updating = Updating::Downloading(rx);
        app.poll(&ctx);
        match &app.updating {
            Updating::Failed(e) => assert_eq!(e, "Could not download the update: the file does not match its SHA-256"),
            _ => panic!("not failed"),
        }
        i18n::set(Language::Spanish);
    }

    #[test]
    fn the_window_place_is_kept_while_shown_normally_and_not_while_minimized() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        // A 1.5 screen scale: egui's points are the desktop's pixels / 1.5.
        // `outer` is None where the desktop does not tell where the window is (Wayland).
        let pass = |app: &mut App, minimized: bool, maximized: bool, outer: Option<Rect>, inner: Rect| {
            let info = egui::ViewportInfo {
                native_pixels_per_point: Some(1.5),
                outer_rect: outer,
                inner_rect: outer.map(|_| inner),
                minimized: Some(minimized),
                maximized: Some(maximized),
                fullscreen: Some(false),
                ..Default::default()
            };
            let mut input = egui::RawInput { screen_rect: Some(inner), ..Default::default() };
            input.viewports.insert(egui::ViewportId::ROOT, info);
            let mut output = ctx.run_ui(input, |ui| app.track_window_place(ui.ctx()));
            output.textures_delta.clear(); // no renderer
        };
        let normal = Rect::from_min_size(egui::pos2(200.0, 100.0), vec2(1000.0, 700.0));
        pass(&mut app, false, false, Some(normal), normal.shrink(5.0));
        let kept = WindowPlace { position: cfg!(windows).then_some([300, 150]), size: [990.0, 690.0], maximized: false };
        assert_eq!(app.window_place, Some(kept));
        // Maximized: the size and place to restore to stay.
        let screen = Rect::from_min_size(egui::Pos2::ZERO, vec2(1280.0, 720.0));
        pass(&mut app, false, true, Some(screen), screen);
        assert_eq!(app.window_place, Some(WindowPlace { maximized: true, ..kept }));
        // Minimized (to the tray, say) it is not where it should open again.
        pass(&mut app, true, false, None, Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::ZERO));
        assert_eq!(app.window_place, Some(WindowPlace { maximized: true, ..kept }));
        // Where the window's position is not known, its size still is.
        pass(&mut app, false, false, None, Rect::from_min_size(egui::Pos2::ZERO, vec2(1100.0, 750.0)));
        assert_eq!(app.window_place.map(|w| (w.size, w.maximized)), Some(([1100.0, 750.0], false)));
    }

    /// Every symbol the window draws is in its fonts: a missing one shows as an empty box (as
    /// "✕" did on the multistream rows). Comments are left out; CJK text gets a system font at
    /// run time and lives in the translation tables, not here.
    #[test]
    fn every_symbol_in_the_window_has_a_glyph() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = vec![src.join("app.rs")];
        files.extend(std::fs::read_dir(src.join("app")).unwrap().map(|e| e.unwrap().path()));
        let sources: Vec<String> = files.iter().map(|f| std::fs::read_to_string(f).unwrap()).collect();
        assert!(sources.len() >= 7, "app.rs and its modules");
        let mut chars: Vec<char> = sources
            .iter()
            .flat_map(|s| s.lines())
            .filter(|line| !line.trim_start().starts_with("//"))
            .map(|line| line.split(" // ").next().unwrap_or(line))
            .flat_map(str::chars)
            .filter(|c| !c.is_ascii())
            .collect();
        chars.sort_unstable();
        chars.dedup();
        let ctx = egui::Context::default();
        apply_theme(&ctx, crate::config::Theme::ModernDark);
        ctx.run_ui(egui::RawInput::default(), |_| {}).textures_delta.clear();
        let missing: Vec<char> = ctx.fonts_mut(|fonts| {
            let font = egui::FontId::proportional(14.0);
            chars.iter().copied().filter(|&c| !fonts.has_glyph(&font, c)).collect()
        });
        assert!(missing.is_empty(), "no glyph for {missing:?}");
        assert!(chars.contains(&'×'), "the remove buttons' sign is checked");
    }

    #[test]
    fn the_settings_dialog_keeps_its_width_on_every_page_in_every_language() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let pages = [SettingsPage::General, SettingsPage::Stream, SettingsPage::Output, SettingsPage::Audio, SettingsPage::Video, SettingsPage::Hotkeys];
        // The Hotkeys page also while its first and push-to-talk rows wait for a key, and while a second
        // combination is being added (row 14: push-to-talk's).
        // The Stream page also with TikTok LIVE chosen (its category and game rows), and the Output
        // and Video pages with HEVC, a split, a custom size and 120 fps (their notes).
        let cases = pages.map(|page| (page, None, false)).into_iter().chain([
            (SettingsPage::Hotkeys, Some(0), false),
            (SettingsPage::Hotkeys, Some(6), false),
            (SettingsPage::Hotkeys, Some(14), false),
            (SettingsPage::Stream, None, true),
            (SettingsPage::Output, None, true),
            (SettingsPage::Video, None, true),
        ]);
        let cases: Vec<_> = cases.collect();
        let mut other = Config::default();
        other.stream.switch_service(StreamService::TikTokLive);
        other.stream.tiktok_game_tag_id = Some(1);
        other.stream.tiktok_game_tag_name = "Mobile Legends: Bang Bang".into();
        (other.video_codec, other.split_mode, other.resolution, other.fps) = (VideoCodec::Hevc, crate::config::SplitMode::BY_SIZE, Resolution::CUSTOM_DEFAULT, 120);
        other.recording_bitrate_kbps = Some(30_000);
        other.post_upscale.enabled = true;
        for language in Language::ALL {
            i18n::set(language);
            let mut widths = Vec::new();
            for &(page, capturing, variant) in &cases {
                let mut app = test_app();
                let draft = if variant { other.clone() } else { Config::default() };
                app.settings = Some(SettingsDialog { draft, page, capturing, show_stream_key: false, source: Some((1366, 768)) });
                let ctx = egui::Context::default();
                apply_theme(&ctx, crate::config::Theme::ModernDark); // the spacing users see
                let frame = eframe::Frame::_new_kittest();
                let mut shapes = Vec::new();
                // The first passes size the dialog.
                for _ in 0..4 {
                    let input = egui::RawInput { screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1280.0, 720.0))), ..Default::default() };
                    let mut output = ctx.run_ui(input, |ui| app.settings_dialog(ui.ctx(), &frame));
                    output.textures_delta.clear(); // no renderer
                    shapes = output.shapes;
                }
                let rect = ctx.memory(|m| m.area_rect(egui::Id::unique("settings"))).expect("the dialog was shown");
                widths.push(rect.width());
                let mut pending: Vec<egui::Shape> = shapes.into_iter().map(|c| c.shape).collect();
                while let Some(shape) = pending.pop() {
                    match shape {
                        egui::Shape::Vec(inner) => pending.extend(inner),
                        egui::Shape::Text(t) => assert!(!t.galley.elided, "{language:?} {page:?}: {:?} is cut", t.galley.text()),
                        _ => {}
                    }
                }
            }
            assert!(widths.iter().all(|&w| w == widths[0]), "{language:?}: {widths:?}");
        }
        i18n::set(Language::Spanish);
    }

    #[test]
    fn the_four_docks_fit_a_small_window_in_every_language() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        for language in Language::ALL {
            i18n::set(language);
            let mut app = test_app();
            app.config.migrate_to_scenes();
            let ctx = egui::Context::default();
            apply_theme(&ctx, crate::config::Theme::ModernDark);
            let size = vec2(900.0, 620.0);
            let mut shapes = Vec::new();
            for _ in 0..3 {
                let input = egui::RawInput { screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, size)), ..Default::default() };
                let mut output = ctx.run_ui(input, |ui| {
                    egui::Panel::bottom("docks").resizable(false).exact_size(DOCK_HEIGHT).show(ui, |ui| app.docks(ui));
                });
                output.textures_delta.clear();
                shapes = output.shapes;
            }
            let mut titles = HashSet::new();
            let mut pending: Vec<egui::Shape> = shapes.into_iter().map(|c| c.shape).collect();
            while let Some(shape) = pending.pop() {
                match shape {
                    egui::Shape::Vec(inner) => pending.extend(inner),
                    egui::Shape::Text(t) => {
                        let text = t.galley.text().to_owned();
                        if text.trim().is_empty() {
                            continue;
                        }
                        let rect = t.visual_bounding_rect();
                        // A glyph may overhang its box by a fraction of a pixel.
                        assert!(rect.left() >= -1.0 && rect.right() <= size.x + 1.0, "{language:?}: {text:?} leaves the window at {rect:?}");
                        assert!(!t.galley.elided, "{language:?}: {text:?} is cut");
                        if [tr!("Escenas", "Scenes"), tr!("Fuentes", "Sources"), tr!("Mezclador de audio", "Audio Mixer"), tr!("Controles", "Controls")].contains(&text.as_str()) {
                            titles.insert(text);
                        }
                    }
                    _ => {}
                }
            }
            assert_eq!(titles.len(), 4, "{language:?}: the four docks are drawn");
        }
        i18n::set(Language::Spanish);
    }

    #[test]
    fn scenes_are_switched_with_their_source_and_webcam() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let mut app = test_app();
        app.config.source_label = Some("Display 1".into());
        app.config.camera = Some(CameraConfig { device: "cam".into(), name: "Cam".into(), place: Place::default() });
        app.config.migrate_to_scenes();
        let mut ids = crate::scene::IdSource::after(&app.config.scenes);
        app.config.scenes.push(crate::scene::Scene::preset(crate::scene::Preset::Brb, None, None, &mut ids));
        let ctx = egui::Context::default();
        app.switch_scene(&ctx, 1);
        assert_eq!(app.config.active_scene, 1);
        assert_eq!((app.config.source_label.as_ref(), app.config.camera.as_ref(), app.selected), (None, None, None), "the BRB scene has neither");
        app.switch_scene(&ctx, 0);
        assert_eq!(app.config.source_label.as_deref(), Some("Display 1"));
        assert_eq!(app.config.camera.as_ref().map(|c| c.device.as_str()), Some("cam"));
        // A change made the old way (the region picked on the preview) reaches the scene.
        app.config.region = Some(Region { x: 0, y: 0, width: 640, height: 360 });
        app.sync_legacy_into_scene();
        assert_eq!(app.config.scene().capture().and_then(|i| i.kind.capture()).and_then(|c| c.region).map(|r| r.width), Some(640));
        // A scene hotkey switches too.
        app.config.hotkeys.scenes = vec![None, Some("Ctrl+Alt+2".into())];
        let (bindings, actions) = hotkey_bindings(&app.config.hotkeys);
        let at = bindings.iter().position(|b| b.id == "scene-2").expect("the scene hotkey is registered");
        assert!(matches!(actions[at], Action::Scene(1)));
        app.handle(&ctx, actions[at]);
        assert_eq!(app.config.active_scene, 1);
    }

    /// A test app whose scene has a screen and a webcam.
    fn app_with_screen_and_webcam() -> App {
        let mut app = test_app();
        app.config.source_label = Some("Display 1".into());
        app.config.camera = Some(CameraConfig { device: "cam".into(), name: "Cam".into(), place: Place::default() });
        app.config.migrate_to_scenes();
        app
    }

    #[test]
    fn the_vertical_composition_lays_out_a_copy_of_the_scene() {
        let mut app = app_with_screen_and_webcam();
        app.config.vertical_output.layout = crate::scene::VerticalLayout::SplitScreen;
        let before = app.config.scene().clone();
        let vertical = app.build_vertical_composition().expect("a vertical composition");
        assert_eq!(vertical.canvas, (1080, 1920));
        // Split screen: the screen on the top half.
        let capture = vertical.capture_layer().expect("the screen is drawn");
        let main = app.build_composition();
        assert_ne!(Some(capture), main.capture_layer(), "laid out for the vertical canvas");
        assert_eq!(app.config.scene(), &before, "the scene in the settings is not changed");
    }

    #[test]
    fn no_vertical_composition_on_a_vertical_main_canvas() {
        let mut app = app_with_screen_and_webcam();
        app.config.canvas = crate::scene::CanvasMode::Vertical1080;
        assert!(app.build_vertical_composition().is_none());
        assert!(!app.vertical_wanted());
    }

    #[test]
    fn a_scene_change_reaches_both_canvases() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let mut app = app_with_screen_and_webcam();
        // A second scene with only a screen, at half opacity: switching to it starts no preview
        // session here (no source is open in tests), and both canvases draw it differently.
        let mut second = app.config.scene().clone();
        second.items.retain(|i| i.kind.is_capture());
        if let Some(item) = second.capture_mut() {
            item.transform.opacity = 0.5;
        }
        app.config.scenes.push(second);
        assert!(!app.vertical_wanted(), "the Landscape tab and no vertical target: no vertical canvas");
        app.config.preview_tab = crate::config::PreviewTab::Vertical;
        assert!(app.vertical_wanted());
        let before = (app.build_composition(), app.build_vertical_composition().expect("a vertical composition"));
        app.switch_scene(&egui::Context::default(), 1);
        let after = (app.build_composition(), app.build_vertical_composition().expect("a vertical composition"));
        assert_ne!(before.0, after.0, "the landscape canvas shows the new scene");
        assert_ne!(before.1, after.1, "the vertical canvas shows the new scene");
        let camera = |c: &crate::scene::Composition| c.layers.iter().any(|l| l.content == crate::scene::Content::Camera);
        assert!(camera(&before.1) && !camera(&after.1), "the old scene's webcam is gone from the vertical canvas");
    }

    #[test]
    fn update_dialog_buttons_stay_inside_it_in_every_language() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let installer = crate::update::Installer { url: "https://example.com".into(), sha256: String::new() };
        let error = "Could not download the update: ".to_owned() + &"a long message from Windows ".repeat(8);
        let cases = |l| [(l, None, false), (l, Some(installer.clone()), false), (l, Some(installer.clone()), true)];
        for (language, installer, failed) in Language::ALL.into_iter().flat_map(cases) {
            i18n::set(language);
            let mut app = test_app();
            if failed {
                app.updating = Updating::Failed(error.clone());
            }
            let can_update = installer.is_some() && !failed;
            app.update = Some(Release { version: "10.10.10".into(), installer });
            app.update_dialog = true;
            let ctx = egui::Context::default();
            let input = || egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1280.0, 720.0))),
                ..Default::default()
            };
            // The first passes size the dialog.
            let mut shapes = Vec::new();
            for _ in 0..3 {
                let mut output = ctx.run_ui(input(), |ui| app.update_dialog(ui.ctx()));
                output.textures_delta.clear(); // no renderer
                shapes = output.shapes;
            }
            let mut flat = Vec::new();
            let mut pending: Vec<egui::Shape> = shapes.into_iter().map(|c| c.shape).collect();
            while let Some(shape) = pending.pop() {
                match shape {
                    egui::Shape::Vec(inner) => pending.extend(inner),
                    shape => flat.push(shape),
                }
            }
            let title = tr!("Nueva versión disponible", "New version available");
            let title_pos = flat
                .iter()
                .find_map(|s| match s {
                    egui::Shape::Text(t) if t.galley.text() == title => Some(t.pos),
                    _ => None,
                })
                .expect("dialog title drawn");
            // All but the backdrop and the frame, the shapes around the title.
            let left = flat
                .iter()
                .map(egui::Shape::visual_bounding_rect)
                .filter(|r| r.is_positive() && !r.contains(title_pos))
                .map(|r| r.min.x)
                .fold(f32::INFINITY, f32::min);
            assert!(left >= title_pos.x - 0.5, "{language:?}: something starts at x = {left}, left of the title at {}", title_pos.x);
            let update_now = tr!("Actualizar ahora", "Update now");
            let drawn = flat.iter().any(|s| matches!(s, egui::Shape::Text(t) if t.galley.text() == update_now));
            assert_eq!(drawn, can_update, "{language:?}: Update now is offered only with an installer, and not after a failure");
            // Nor does anything stick out of the width the dialog is kept to.
            let right = flat
                .iter()
                .map(egui::Shape::visual_bounding_rect)
                .filter(|r| r.is_positive() && !r.contains(title_pos))
                .map(|r| r.max.x)
                .fold(f32::NEG_INFINITY, f32::max);
            let width = right - title_pos.x;
            assert!(width <= MAX_DIALOG_WIDTH + 0.5, "{language:?}: the dialog content is {width} wide");
        }
        i18n::set(Language::Spanish);
    }

    #[test]
    fn chinese_or_japanese_without_a_font_shows_in_english() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let ctx = egui::Context::default();
        let warning = apply_language(&ctx, Some(Language::Japanese), |_| None);
        assert_eq!(i18n::current(), Language::English);
        assert!(warning.is_some_and(|w| w.contains("Japanese")));
        let warning = apply_language(&ctx, Some(Language::German), |_| panic!("German needs no extra font"));
        assert_eq!((warning, i18n::current()), (None, Language::German));
        i18n::set(Language::Spanish);
    }

    #[test]
    fn the_system_font_draws_chinese_and_japanese() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        for language in [Language::Japanese, Language::ChineseSimplified, Language::ChineseTraditional] {
            // Not every machine has one; then the test above covers what happens.
            let Some(font) = crate::platform::sys::cjk_font(language) else { continue };
            let ctx = egui::Context::default();
            assert_eq!(apply_language(&ctx, Some(language), |_| Some(font)), None);
            // Fonts change at the next pass.
            ctx.run_ui(egui::RawInput::default(), |_| {}).textures_delta.clear();
            let font_id = FontId::proportional(14.0);
            assert!(ctx.fonts_mut(|f| f.has_glyphs(&font_id, language.name())), "{language:?}");
            assert!(ctx.fonts_mut(|f| f.has_glyphs(&font_id, tr!("Ajustes", "Settings"))), "{language:?}");
        }
        i18n::set(Language::Spanish);
    }

    #[test]
    fn a_recording_cut_short_is_repaired_at_start_up() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("livox-recover-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cut.mp4");
        // Writing stopped inside the last fragment's data.
        let (mut file, _, _) = crate::mp4::tests::fragmented();
        file.truncate(file.len() - 42);
        std::fs::write(&path, file).unwrap();

        let mut app = test_app();
        app.config.last_recording = Some(path.clone());
        app.config.save().unwrap();
        app.recover_last_recording();
        // Cleared on disk at once, not at exit: a file that crashed the repair would crash every start.
        let on_disk = Config::load().last_recording;
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join(format!("livox-test-{}", std::process::id())));
        assert!(on_disk.is_none(), "still on disk: {on_disk:?}");
        let status = app.status.as_ref().expect("a status");
        assert!(status.text.starts_with("Se recuperó la grabación interrumpida"), "status: {}", status.text);
        assert_eq!(status.file.as_deref(), Some(path.as_path()));
        assert!(app.config.last_recording.is_none(), "repaired once");
        assert!(!crate::mp4::repair(&path).unwrap(), "now a regular MP4");

        // A recording that finished (so is regular), or that is gone: nothing to say.
        for last in [path.clone(), dir.join("gone.mp4")] {
            let mut app = test_app();
            app.config.last_recording = Some(last);
            app.recover_last_recording();
            assert!(app.status.is_none());
            assert!(app.config.last_recording.is_none());
        }
        std::fs::remove_dir_all(&dir).unwrap();
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join(format!("livox-test-{}", std::process::id())));
    }

    /// One pass of the settings dialog with `events` as input.
    fn settings_pass(ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>) {
        let frame = eframe::Frame::_new_kittest();
        let mut output = ctx.run_ui(egui::RawInput { events, ..Default::default() }, |ui| app.settings_dialog(ui.ctx(), &frame));
        output.textures_delta.clear();
    }

    /// One pass of the Sources dock with `events` as input; the texts drawn, and where.
    fn sources_pass(ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>) -> Vec<(String, egui::Pos2)> {
        let input = egui::RawInput { events, screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(400.0, 300.0))), ..Default::default() };
        let mut output = ctx.run_ui(input, |ui| app.sources_dock(ui));
        output.textures_delta.clear();
        let mut texts = Vec::new();
        let mut pending: Vec<egui::Shape> = output.shapes.into_iter().map(|c| c.shape).collect();
        while let Some(shape) = pending.pop() {
            match shape {
                egui::Shape::Vec(inner) => pending.extend(inner),
                egui::Shape::Text(t) => texts.push((t.galley.text().to_owned(), t.visual_bounding_rect().center())),
                _ => {}
            }
        }
        texts
    }

    /// A click of `button` at `at`: pressed in one pass, released in the next.
    fn click(ctx: &egui::Context, app: &mut App, at: egui::Pos2, button: egui::PointerButton) -> Vec<(String, egui::Pos2)> {
        let event = |pressed| egui::Event::PointerButton { pos: at, button, pressed, modifiers: egui::Modifiers::NONE };
        sources_pass(ctx, app, vec![egui::Event::PointerMoved(at), event(true)]);
        sources_pass(ctx, app, vec![event(false)]);
        sources_pass(ctx, app, Vec::new())
    }

    #[test]
    fn a_source_is_changed_by_right_clicking_it() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let mut app = test_app();
        app.sources = vec![Source { id: SourceId::Monitor(1), label: "Display 1".into() }];
        app.selected = Some(SourceId::Monitor(1));
        app.config.source_label = Some("Display 1".into());
        app.config.camera = Some(CameraConfig { device: "cam".into(), name: "Cam".into(), place: Place::default() });
        // Settings from before scenes: the screen and the camera become the scene's layers.
        app.config.migrate_to_scenes();
        let ctx = egui::Context::default();
        sources_pass(&ctx, &mut app, Vec::new());
        let texts = sources_pass(&ctx, &mut app, Vec::new());
        let find = |texts: &[(String, egui::Pos2)], start: &str| texts.iter().find(|(t, _)| t.starts_with(start)).map(|(_, at)| *at);
        let remove = tr!("Quitar fuente", "Remove source");
        assert!(find(&texts, remove).is_none(), "no options before the right click");
        // Right-click the camera's row, then its option.
        let row = find(&texts, tr!("Dispositivo de captura de vídeo", "Video Capture Device")).expect("camera row drawn");
        let texts = click(&ctx, &mut app, row, egui::PointerButton::Secondary);
        let option = find(&texts, remove).expect("the camera's options open on a right click");
        assert!(find(&texts, tr!("Seleccionar región…", "Select Region…")).is_none(), "only the camera's options");
        click(&ctx, &mut app, option, egui::PointerButton::Primary);
        assert!(app.config.camera.is_none(), "the camera was not removed");
        assert!(app.config.scene().webcam().is_none(), "nor its layer");
        // The screen's row has its own.
        let texts = sources_pass(&ctx, &mut app, Vec::new());
        let row = find(&texts, tr!("Captura de pantalla", "Display Capture")).expect("source row drawn");
        let texts = click(&ctx, &mut app, row, egui::PointerButton::Secondary);
        assert!(find(&texts, tr!("Seleccionar región…", "Select Region…")).is_some());
    }

    #[test]
    fn escape_while_waiting_for_a_hotkey_keeps_the_dialog_open() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let mut app = test_app();
        app.settings = Some(SettingsDialog { draft: Config::default(), page: SettingsPage::Hotkeys, capturing: Some(0), show_stream_key: false, source: None });
        let escape = egui::Event::Key { key: egui::Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE };
        let ctx = egui::Context::default();
        settings_pass(&ctx, &mut app, Vec::new());
        settings_pass(&ctx, &mut app, vec![escape.clone()]);
        let dialog = app.settings.as_ref().expect("still open");
        assert!(dialog.capturing.is_none(), "the wait for a hotkey ended");
        // Another Escape, with no wait, closes it.
        settings_pass(&ctx, &mut app, vec![escape]);
        assert!(app.settings.is_none());
    }

    #[test]
    fn a_key_alone_is_taken_only_for_push_to_talk() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let ctx = egui::Context::default();
        // Rows: Start / Stop Recording is the first, push-to-talk the last (6).
        // Each row's hotkey before, and the one wanted after.
        for (lone, row, before, wanted) in [
            (egui::Key::AltRight, 0, Some("Ctrl+Alt+R"), None),
            (egui::Key::ControlLeft, 0, Some("Ctrl+Alt+R"), None),
            (egui::Key::AltRight, 6, None, cfg!(windows).then_some("AltRight")),
            (egui::Key::ControlLeft, 6, None, cfg!(windows).then_some("ControlLeft")),
            (egui::Key::CapsLock, 6, None, cfg!(windows).then_some("CapsLock")),
        ] {
            let key = |pressed| egui::Event::Key { key: lone, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE };
            let mut app = test_app();
            app.settings = Some(SettingsDialog { draft: Config::default(), page: SettingsPage::Hotkeys, capturing: Some(row), show_stream_key: false, source: None });
            settings_pass(&ctx, &mut app, Vec::new());
            settings_pass(&ctx, &mut app, vec![key(true)]);
            settings_pass(&ctx, &mut app, vec![key(false)]);
            let dialog = app.settings.as_ref().unwrap();
            let hotkeys = &dialog.draft.hotkeys;
            let set = if row == 0 { hotkeys.record.as_deref() } else { hotkeys.push_to_talk.as_deref() };
            if wanted.is_some() {
                assert_eq!(set, wanted);
                assert!(dialog.capturing.is_none(), "the wait ended");
            } else {
                assert_eq!(set, before, "a key alone was taken");
                assert_eq!(dialog.capturing, Some(row), "still waiting for a combination");
            }
        }
    }

    #[test]
    fn a_key_alone_is_one_let_go_with_no_other_pressed_since_the_wait_began() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        use egui::Key::{AltLeft, AltRight, C, ControlLeft, Exclamationmark, Num1, ShiftLeft, T, V};
        let key = |key, pressed| egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE };
        // The key on the 1 key, named after the modifiers held.
        let one = |key, pressed| egui::Event::Key { key, physical_key: Some(Num1), pressed, repeat: false, modifiers: egui::Modifiers::NONE };
        let shift_one = || vec![vec![key(ShiftLeft, true)], vec![one(Exclamationmark, true)], vec![key(ShiftLeft, false)], vec![one(Num1, false)]];
        let ctrl_alone = [vec![key(ControlLeft, true)], vec![key(ControlLeft, false)]];
        // Push-to-talk's hotkey (row 6) waits; each frame's keys, and what is set.
        for (frames, wanted) in [
            // Shift+T is refused: letting go of Shift afterwards does not make Shift alone.
            (vec![vec![key(ShiftLeft, true)], vec![key(T, true), key(T, false)], vec![key(ShiftLeft, false)]], None),
            // AltGr, with Windows' made-up Left Ctrl let go before Right Alt.
            (vec![vec![key(ControlLeft, true), key(AltRight, true)], vec![key(ControlLeft, false)], vec![key(AltRight, false)]], cfg!(windows).then_some("AltRight")),
            // A key held before the wait began, let go during it, then pressed and let go alone.
            (vec![vec![key(ShiftLeft, false)], vec![key(ShiftLeft, true)], vec![key(ShiftLeft, false)]], cfg!(windows).then_some("ShiftLeft")),
            // A refused key let go first, then a key alone.
            (vec![vec![key(T, true)], vec![key(T, false)], vec![key(ControlLeft, true)], vec![key(ControlLeft, false)]], cfg!(windows).then_some("ControlLeft")),
            // The window left with Alt down (Alt+Tab): the made-up release that comes with leaving
            // is not Alt alone; a key alone once back is.
            (vec![vec![key(AltLeft, true)], vec![key(AltLeft, false), egui::Event::WindowFocused(false)], vec![egui::Event::WindowFocused(true), key(ControlLeft, true)], vec![key(ControlLeft, false)]], cfg!(windows).then_some("ControlLeft")),
            // Ctrl+C, which egui turns into Copy, with Ctrl let go first.
            (vec![vec![key(ControlLeft, true)], vec![egui::Event::Copy], vec![key(ControlLeft, false)], vec![key(C, false)]], None),
            // Ctrl+V with nothing to paste: egui tells only the V let go.
            (vec![vec![key(ControlLeft, true)], vec![key(V, false)], vec![key(ControlLeft, false)]], None),
            // The same with Ctrl let go just before V, in one frame; then Shift alone is taken.
            (vec![vec![key(ControlLeft, true)], vec![key(ControlLeft, false), key(V, false)], vec![key(ShiftLeft, true)], vec![key(ShiftLeft, false)]], cfg!(windows).then_some("ShiftLeft")),
            // Ctrl alone, then T pressed and let go, all in one frame: Ctrl alone.
            (vec![vec![key(ControlLeft, true)], vec![key(ControlLeft, false), key(T, true), key(T, false)]], cfg!(windows).then_some("ControlLeft")),
            // Shift+1 with Shift let go first, so the key goes down as "!" and up as "1", twice
            // (egui then still thinks "!" is held), and then a key alone.
            (
                [shift_one(), shift_one(), ctrl_alone.to_vec()].concat(),
                cfg!(windows).then_some("ControlLeft"),
            ),
        ] {
            let ctx = egui::Context::default();
            let mut app = test_app();
            app.settings = Some(SettingsDialog { draft: Config::default(), page: SettingsPage::Hotkeys, capturing: Some(6), show_stream_key: false, source: None });
            settings_pass(&ctx, &mut app, Vec::new());
            for events in frames {
                settings_pass(&ctx, &mut app, events);
            }
            let dialog = app.settings.as_ref().unwrap();
            assert_eq!(dialog.draft.hotkeys.push_to_talk.as_deref(), wanted);
            assert_eq!(dialog.capturing, if wanted.is_some() { None } else { Some(6) });
        }
        // Shift pressed before the wait began, held until it repeats, then let go: not taken.
        let ctx = egui::Context::default();
        let mut app = test_app();
        app.settings = Some(SettingsDialog { draft: Config::default(), page: SettingsPage::Hotkeys, capturing: None, show_stream_key: false, source: None });
        settings_pass(&ctx, &mut app, vec![key(ShiftLeft, true)]);
        app.settings.as_mut().unwrap().capturing = Some(6);
        settings_pass(&ctx, &mut app, vec![key(ShiftLeft, true)]);
        settings_pass(&ctx, &mut app, vec![key(ShiftLeft, false)]);
        let dialog = app.settings.as_ref().unwrap();
        assert_eq!((dialog.draft.hotkeys.push_to_talk.as_deref(), dialog.capturing), (None, Some(6)));
        // Pressed again during the wait and let go alone: taken.
        settings_pass(&ctx, &mut app, vec![key(ShiftLeft, true)]);
        settings_pass(&ctx, &mut app, vec![key(ShiftLeft, false)]);
        assert_eq!(app.settings.as_ref().unwrap().draft.hotkeys.push_to_talk.as_deref(), cfg!(windows).then_some("ShiftLeft"));
    }

    #[test]
    fn the_preview_keeps_one_size_and_is_drawn_pixel_for_pixel() {
        // The capture's picture for a width asked (`preview_pixels`, `preview_due`).
        let picture = |(w, h): (u32, u32), asked: usize| {
            let (w, h) = (w as usize, h as usize);
            let pw = asked.clamp(64.min(w), w);
            [pw, (h * pw / w).max(1)]
        };
        for source in [(1920, 1080), (2560, 1440), (1366, 768), (1280, 1024)] {
            for ppp in [1.0, 1.25, 1.5] {
                for height in (300..700).step_by(7) {
                    // 490 points high in a 1168 point wide area went back and forth before.
                    for width in [1168.0, height as f32 * 1.2] {
                        let rect = Rect::from_min_size(pos2(4.0, 60.0), vec2(width, height as f32));
                        let (_, first) = preview_canvas(rect, ppp, Some(source), None);
                        let shown = picture(source, first);
                        let (canvas, again) = preview_canvas(rect, ppp, Some(source), Some(shown));
                        assert_eq!(again, first, "{source:?} at {ppp} in {width}x{height}");
                        assert!(rect.expand(0.01).contains_rect(canvas), "{source:?} at {ppp} in {width}x{height}: {canvas:?}");
                        if shown[0] == first {
                            // Pixel for pixel, on whole pixels.
                            let px = canvas.size() * ppp;
                            assert!((px.x - shown[0] as f32).abs() < 0.01 && (px.y - shown[1] as f32).abs() < 0.01, "{px:?} for {shown:?}");
                            let min = canvas.min * ppp;
                            assert!((min.x - min.x.round()).abs() < 0.01 && (min.y - min.y.round()).abs() < 0.01, "{min:?}");
                        }
                    }
                }
            }
        }
        // A source smaller than the preview: scaled up to fill it.
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(1168.0, 490.0));
        let (canvas, asked) = preview_canvas(rect, 1.0, Some((640, 360)), Some([640, 360]));
        assert_eq!((asked, canvas.height()), (871, 490.0));
    }

    #[test]
    fn both_combinations_of_an_action_are_registered_once_each() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        i18n::set(Language::English);
        let mut hotkeys = Hotkeys::default();
        hotkeys.second.record = Some("F9".into());
        hotkeys.push_to_talk = Some("F10".into());
        hotkeys.second.push_to_talk = Some("ControlLeft".into());
        // Given twice by hand: registered for the first action only.
        hotkeys.second.pause = Some("Ctrl+Alt+R".into());
        let (bindings, actions) = hotkey_bindings(&hotkeys);
        let seen: Vec<(&str, &str, &str)> = bindings.iter().map(|b| (b.id, b.description.as_str(), b.text.as_str())).collect();
        assert_eq!(
            seen,
            [
                ("record", "Start / Stop Recording", "Ctrl+Alt+R"),
                ("record-2", "Start / Stop Recording (2)", "F9"),
                ("pause", "Pause / Resume Recording", "Ctrl+Alt+P"),
                ("push-to-talk", "Push-to-Talk Mic/Aux", "F10"),
                ("push-to-talk-2", "Push-to-Talk Mic/Aux (2)", "ControlLeft"),
            ]
        );
        assert!(matches!(actions[..], [Action::ToggleRecording, Action::ToggleRecording, Action::TogglePause, Action::Talk(0, _), Action::Talk(1, _)]));
        i18n::set(Language::Spanish);
    }

    #[test]
    fn a_second_combination_is_added_and_moves_up_when_the_first_is_cleared() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let key = |key, pressed| egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE };
        let ctx = egui::Context::default();
        let mut app = test_app();
        // + was clicked on the first row: its second combination waits for a key (row 8).
        app.settings = Some(SettingsDialog { draft: Config::default(), page: SettingsPage::Hotkeys, capturing: Some(8), show_stream_key: false, source: None });
        settings_pass(&ctx, &mut app, Vec::new());
        settings_pass(&ctx, &mut app, vec![key(egui::Key::F9, true)]);
        let dialog = app.settings.as_ref().unwrap();
        assert_eq!((dialog.draft.hotkeys.record.as_deref(), dialog.draft.hotkeys.second.record.as_deref()), (Some("Ctrl+Alt+R"), Some("F9")));
        assert_eq!(dialog.capturing, None);
        // Pause's first combination given to Start / Stop's second: taken from Pause.
        app.settings.as_mut().unwrap().capturing = Some(8);
        settings_pass(&ctx, &mut app, Vec::new());
        let ctrl_alt = egui::Modifiers { alt: true, ctrl: true, ..Default::default() };
        settings_pass(&ctx, &mut app, vec![egui::Event::Key { key: egui::Key::P, physical_key: None, pressed: true, repeat: false, modifiers: ctrl_alt }]);
        let hotkeys = &app.settings.as_ref().unwrap().draft.hotkeys;
        assert_eq!((hotkeys.second.record.as_deref(), hotkeys.pause.as_deref()), (Some("Ctrl+Alt+P"), None));
        // The first cleared: the second moves up (not on Linux, see `SECONDS_MOVE_UP`).
        app.settings.as_mut().unwrap().draft.hotkeys.record = None;
        settings_pass(&ctx, &mut app, Vec::new());
        let hotkeys = &app.settings.as_ref().unwrap().draft.hotkeys;
        let wanted = if SECONDS_MOVE_UP { (Some("Ctrl+Alt+P"), None) } else { (None, Some("Ctrl+Alt+P")) };
        assert_eq!((hotkeys.record.as_deref(), hotkeys.second.record.as_deref()), wanted);
        // Adding one, then Escape: nothing changes.
        app.settings.as_mut().unwrap().capturing = Some(14);
        settings_pass(&ctx, &mut app, Vec::new());
        settings_pass(&ctx, &mut app, vec![key(egui::Key::Escape, true)]);
        let dialog = app.settings.as_ref().unwrap();
        assert_eq!((dialog.capturing, dialog.draft.hotkeys.second.push_to_talk.as_deref()), (None, None));
    }

    #[test]
    fn a_hotkey_set_for_one_action_is_taken_from_another() {
        // F9 was just set for the first action, and the second had it.
        let (mut a, mut b, mut c) = (Some("F9".to_owned()), Some("F9".to_owned()), None);
        take_from_others(&mut [&mut a, &mut b, &mut c], 0);
        assert_eq!((a.as_deref(), b, c), (Some("F9"), None, None));
    }

    #[test]
    fn the_tray_does_not_start_a_session_while_settings_is_open() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        for command in [TrayCommand::ToggleRecording, TrayCommand::ToggleStream] {
            let mut app = test_app();
            app.settings = Some(SettingsDialog { draft: Config::default(), page: SettingsPage::General, capturing: None, show_stream_key: false, source: None });
            app.tray_commands.lock().unwrap().push(command);
            app.poll(&egui::Context::default());
            let status = app.status.as_ref().expect("a status");
            assert!(status.text.contains("ajustes"), "{command:?} status: {}", status.text);
            assert!(matches!(app.rec, RecState::Idle));
            assert_eq!(app.confirm, None);
        }
    }

    #[test]
    fn start_and_stop_streaming_ask_first_only_when_set_to() {
        let mut config = Config::default();
        assert_eq!(stream_confirmation(false, &config), None, "starting goes live at once by default");
        assert_eq!(stream_confirmation(true, &config), Some(Confirm::StopStream), "stopping asks by default");
        (config.confirm_stream_start, config.confirm_stream_stop) = (true, false);
        assert_eq!(stream_confirmation(false, &config), Some(Confirm::StartStream));
        assert_eq!(stream_confirmation(true, &config), None);
        // From the tray, with starting set to ask: the question opens and nothing starts.
        let mut app = test_app();
        app.config.confirm_stream_start = true;
        app.tray_commands.lock().unwrap().push(TrayCommand::ToggleStream);
        app.poll(&egui::Context::default());
        assert_eq!(app.confirm, Some(Confirm::StartStream));
        assert!(matches!(app.rec, RecState::Idle));
    }

    #[test]
    fn escape_cancels_the_stream_question() {
        let mut app = test_app();
        app.confirm = Some(Confirm::StopStream);
        let ctx = egui::Context::default();
        let pass = |app: &mut App, events: Vec<egui::Event>| {
            let input = egui::RawInput { screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1280.0, 720.0))), events, ..Default::default() };
            let mut output = ctx.run_ui(input, |ui| app.confirm_dialog(ui.ctx()));
            output.textures_delta.clear(); // no renderer
        };
        pass(&mut app, Vec::new());
        assert_eq!(app.confirm, Some(Confirm::StopStream), "stays open until answered");
        let escape = egui::Event::Key { key: egui::Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE };
        pass(&mut app, vec![escape]);
        assert_eq!(app.confirm, None);
    }

    fn profile(quality: Quality, stream: Option<&StreamConfig>) -> EncodingProfile {
        EncodingProfile {
            quality,
            bitrate_override: stream.map(|s| s.video_bitrate_kbps * 1000),
            cbr: stream.is_some_and(|s| s.rate_control == RateControl::Cbr),
            keyframe_secs: stream.map_or(2, |s| s.keyframe_interval_secs),
            audio_bitrate: stream.map_or(192_000, StreamConfig::audio_bitrate_bps),
            fps: 60,
            codec: VideoCodec::H264,
            stream_settings: stream.is_some(),
        }
    }

    #[test]
    fn a_stream_does_not_join_a_recording_encoded_for_files() {
        let stream = StreamConfig::default(); // 4500 kbps CBR, keyframe every 2 s
        let hd = (1920, 1080);
        // Started by Start Recording at High quality: VBR at 28 Mbps.
        let conflict = stream_conflict(&profile(Quality::High, None), hd, &stream).expect("28 Mbps VBR must not reach the server");
        assert_eq!(conflict, StreamConflict { video_kbps: 28_000, cbr: false, keyframe_secs: 2, codec: VideoCodec::H264 });
        // Even at a low bitrate, VBR where the stream asks for CBR.
        assert!(stream_conflict(&profile(Quality::Low, None), (1280, 720), &stream).is_some());
        // A VBR stream setting takes a recording within its bitrate, but not one far above it.
        let vbr = StreamConfig { rate_control: RateControl::Vbr, video_bitrate_kbps: 8000, ..StreamConfig::default() };
        assert_eq!(stream_conflict(&profile(Quality::Low, None), (1280, 720), &vbr), None, "5 Mbps VBR (the floor at 60 FPS)");
        assert!(stream_conflict(&profile(Quality::Medium, None), hd, &vbr).is_some(), "15 Mbps");
        // Keyframes further apart than ingest servers take.
        let far = EncodingProfile { keyframe_secs: 8, ..profile(Quality::Low, None) };
        assert!(stream_conflict(&far, (1280, 720), &vbr).is_some());
        // Started for a stream, or with "record with the stream's settings": always fits.
        assert_eq!(stream_conflict(&profile(Quality::High, Some(&stream)), hd, &stream), None);
        // A recording in HEVC or AV1 never: FLV carries H.264 only, whatever the bitrate.
        for codec in [VideoCodec::Hevc, VideoCodec::Av1] {
            let hevc = EncodingProfile { codec, ..profile(Quality::Low, Some(&stream)) };
            assert_eq!(stream_conflict(&hevc, hd, &stream).map(|c| c.codec), Some(codec));
        }
    }

    #[test]
    fn the_stream_metadata_follows_the_encoder_that_runs() {
        let stream = StreamConfig { video_bitrate_kbps: 6000, audio_bitrate_kbps: 128, ..StreamConfig::default() };
        let p = profile(Quality::High, Some(&stream));
        if cfg!(windows) {
            assert_eq!(p.video_bitrate((1920, 1080)) / 1000, 6000);
        }
        assert_eq!(p.audio_bitrate / 1000, 128);
        assert_eq!(profile(Quality::Medium, None).video_bitrate((1920, 1080)) / 1000, 15_000);
    }

    #[test]
    fn a_recording_bitrate_of_its_own_is_used_unless_the_stream_settings_are() {
        let mut config = Config::default();
        assert_eq!(recording_bitrate(&config, false), None, "the quality's bitrate");
        config.recording_bitrate_kbps = Some(30_000);
        assert_eq!(recording_bitrate(&config, false), Some(30_000_000));
        assert_eq!(recording_bitrate(&config, true), Some(config.stream.video_bitrate_kbps * 1000), "the stream's settings win");
        let custom = EncodingProfile { bitrate_override: recording_bitrate(&config, false), ..profile(Quality::Low, None) };
        assert_eq!(custom.video_bitrate((1366, 768)), 30_000_000);
        assert_eq!(profile(Quality::High, None).video_bitrate((1366, 768)), 16_797_000, "1366 x 768 at 60 FPS");
    }

    #[test]
    fn encoder_names_get_short_badges() {
        assert_eq!(encoder_badge("NVIDIA H.264 Encoder MFT"), "NVENC");
        assert_eq!(encoder_badge("Intel® Quick Sync Video H.264 Encoder MFT"), "QSV");
        assert_eq!(encoder_badge("AMDh264Encoder"), "AMF");
        assert_eq!(encoder_badge("H264 Encoder MFT"), "H.264 SW");
        assert_eq!(encoder_badge("H.264 (software)"), "H.264 SW");
        assert_eq!(encoder_badge("x264enc"), "H.264 SW");
        assert_eq!(encoder_badge("vah264enc"), "VA-API");
        assert_eq!(encoder_badge("Qualcomm H.264 Encoder MFT"), "Qualcomm H.2", "a name it does not know, cut short");
    }

    #[test]
    fn free_space_is_shown_readably_with_warning_levels() {
        assert_eq!(format_bytes(45_419_644_928), "42.3 GB");
        assert_eq!(format_bytes(512 * 1024 * 1024), "512 MB");
        assert_eq!(format_bytes(1_319_413_953_331), "1.2 TB");
        assert_eq!(disk_level(42 * GIB), DiskLevel::Ok);
        assert_eq!(disk_level(4 * GIB), DiskLevel::Low);
        assert_eq!(disk_level(GIB - 1), DiskLevel::Critical);
        assert!((output_fps(599, Duration::from_millis(10_000)) - 59.9).abs() < 1e-9);
    }

    #[test]
    fn talking_into_a_muted_mic_warns_after_a_moment_and_for_a_while() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut talk = TalkWhileMuted::default();
        // A cough is not talking.
        assert!(!talk.update(true, 0.2, at(0)));
        assert!(!talk.update(true, 0.0, at(500)));
        // Speech held for 300 ms, short pauses between words included.
        assert!(!talk.update(true, 0.1, at(1000)));
        assert!(!talk.update(true, 0.01, at(1150)), "a pause between words");
        assert!(talk.update(true, 0.1, at(1300)));
        // Shown about 2 s after the voice stops, then gone.
        assert!(talk.update(true, 0.0, at(2500)));
        assert!(!talk.update(true, 0.0, at(3400)));
        // Quiet room noise below -30 dB never warns.
        let mut quiet = TalkWhileMuted::default();
        assert!((0..20).all(|n| !quiet.update(true, 0.02, at(n * 100))));
        // Unmuted (or waiting for push-to-talk, or nothing recorded): no warning, at once.
        let mut talk = TalkWhileMuted::default();
        talk.update(true, 0.5, at(0));
        assert!(talk.update(true, 0.5, at(400)));
        assert!(!talk.update(false, 0.5, at(450)));
    }

    #[test]
    fn the_mic_warning_needs_a_manual_mute_and_a_session() {
        let mut app = test_app();
        app.config.mic_muted = true;
        // No session and no microphone: nothing to watch, whatever the input says.
        app.update_telemetry();
        assert!(!app.telemetry.mic_warning);
        // Waiting for push-to-talk counts as meant to be silent.
        app.push_to_talk = true;
        assert!(app.mic_waiting_to_talk());
        app.update_telemetry();
        assert!(!app.telemetry.mic_warning);
    }

    #[test]
    fn a_missing_tray_keeps_the_minimized_window_on_the_taskbar() {
        let ctx = egui::Context::default();
        let mut app = test_app();
        app.config.minimize_to_tray = true;
        let mut input = egui::RawInput::default();
        input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().minimized = Some(true);
        let mut output = ctx.run_ui(input, |ui| app.poll(ui.ctx()));
        output.textures_delta.clear(); // No renderer in this test.
        assert!(!app.hidden, "without a tray icon, minimizing must keep the taskbar button");
    }

    #[test]
    fn turning_off_minimize_to_tray_restores_a_hidden_taskbar_button() {
        let ctx = egui::Context::default();
        let mut app = test_app();
        app.config.minimize_to_tray = false;
        app.hidden = true;
        let mut input = egui::RawInput::default();
        input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().minimized = Some(true);
        let mut output = ctx.run_ui(input, |ui| app.poll(ui.ctx()));
        output.textures_delta.clear(); // No renderer in this test.
        assert!(!app.hidden, "the taskbar button stays hidden after the option is turned off");
    }

    #[test]
    fn outputs_named_in_the_same_second_get_different_names() {
        let dir = std::env::temp_dir().join(format!("livox-names-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let name = |n: &str| dir.join(n);
        let mut named = HashSet::new();
        assert_eq!(unused_name(&dir, "Replay 1", "mp4", &mut named), name("Replay 1.mp4"));
        // The first is still being written in the background: its name is taken anyway.
        assert_eq!(unused_name(&dir, "Replay 1", "mp4", &mut named), name("Replay 1 (2).mp4"));
        // Files from another run.
        std::fs::write(name("Replay 1.mp4"), b"").unwrap();
        std::fs::write(name("Replay 1 (2).mp4"), b"").unwrap();
        assert_eq!(unused_name(&dir, "Replay 1", "mp4", &mut HashSet::new()), name("Replay 1 (3).mp4"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_typed_recording_path_must_be_absolute() {
        let previous = Config::default().output_dir;
        assert_eq!(typed_output_dir(PathBuf::new(), &previous), previous);
        assert_eq!(typed_output_dir(PathBuf::from("Videos"), &previous), previous);
        let typed = std::env::temp_dir().join("recordings");
        assert_eq!(typed_output_dir(typed.clone(), &previous), typed);
    }

    #[test]
    fn mute_silences_regardless_of_volume() {
        assert_eq!(channel_gain(1.0, true), 0.0);
        assert_eq!(channel_gain(0.5, true), 0.0);
    }

    #[test]
    fn no_preview_pictures_for_a_window_that_is_not_shown() {
        let just = Duration::from_millis(200);
        assert!(!preview_hidden(Some(true), just));
        assert!(!preview_hidden(None, just), "Wayland: drawn recently, so shown");
        assert!(preview_hidden(Some(false), just), "minimized");
        assert!(preview_hidden(None, Duration::from_secs(4)), "Wayland: no frames asked for");
        assert!(!preview_hidden(None, Duration::from_millis(1500)), "an idle window draws once a second");
    }

    #[test]
    fn a_silent_idle_window_repaints_rarely() {
        let fast = Duration::from_millis(66);
        assert_eq!(repaint_interval(false, &[0.0, 0.0, 0.0]), Duration::from_secs(1));
        assert_eq!(repaint_interval(false, &[0.0, 0.2, 0.0]), fast, "a meter is moving");
        assert_eq!(repaint_interval(false, &[0.002, 0.0, 0.0]), fast, "a meter is still falling");
        assert_eq!(repaint_interval(true, &[0.0; 3]), Duration::from_millis(250), "the recording timer counts whole seconds");
        assert_eq!(repaint_interval(true, &[0.2, 0.0, 0.0]), fast, "a meter moves while recording");
    }

    #[test]
    fn the_volume_slider_moves_only_when_dragged_by_its_handle() {
        let ctx = egui::Context::default();
        let mut time = 0.0;
        let mut volume = 1.0;
        // One frame with these events; returns where the slider is.
        let mut frame = |events: Vec<egui::Event>, volume: &mut f32| {
            time += 0.05;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(400.0, 100.0))),
                time: Some(time),
                events,
                ..Default::default()
            };
            let mut rect = Rect::NOTHING;
            let mut output = ctx.run_ui(input, |ui| {
                volume_slider(ui, volume, false, 200.0);
                rect = ui.min_rect();
            });
            output.textures_delta.clear(); // no renderer
            // Where the handle is drawn.
            let handle = output.shapes.iter().find_map(|c| match &c.shape {
                egui::Shape::Circle(circle) => Some(circle.center.x),
                _ => None,
            });
            (rect, handle.unwrap_or(f32::NAN))
        };
        fn button(pos: egui::Pos2, pressed: bool) -> egui::Event {
            egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() }
        }
        fn click(frame: &mut impl FnMut(Vec<egui::Event>, &mut f32) -> (Rect, f32), pos: egui::Pos2, volume: &mut f32) {
            frame(vec![egui::Event::PointerMoved(pos)], volume);
            frame(vec![button(pos, true)], volume);
            frame(vec![button(pos, false)], volume);
        }

        let (rect, at_100) = frame(vec![], &mut volume);
        assert!((at_100 - rect.center().x).abs() < 0.5, "100 % is drawn in the middle");
        // A click on the rail beside the handle changes nothing, not even for a frame while held.
        let beside = pos2(rect.left() + rect.width() * 0.85, rect.center().y);
        frame(vec![egui::Event::PointerMoved(beside)], &mut volume);
        for (events, when) in [(vec![button(beside, true)], "pressed"), (vec![], "held"), (vec![button(beside, false)], "released")] {
            let (_, drawn) = frame(events, &mut volume);
            assert_eq!(volume, 1.0, "{when} beside the handle");
            assert_eq!(drawn, at_100, "{when} beside the handle, the handle is drawn where it was");
        }

        // Taken a little right of its center and dragged 50 points: it moves 50 points, no jump.
        let handle = rect.center() + vec2(3.0, 0.0);
        frame(vec![egui::Event::PointerMoved(handle)], &mut volume);
        frame(vec![button(handle, true)], &mut volume);
        frame(vec![egui::Event::PointerMoved(handle + vec2(20.0, 0.0))], &mut volume);
        frame(vec![egui::Event::PointerMoved(handle + vec2(50.0, 0.0))], &mut volume);
        frame(vec![button(handle + vec2(50.0, 0.0), false)], &mut volume);
        let track = rect.width() - 2.0 * VOLUME_HANDLE_RADIUS;
        let dragged = 1.0 + 50.0 / track * MAX_VOLUME;
        assert!((volume - dragged).abs() < 0.01, "dragged to {volume}, expected {dragged}");

        // Pressed beside the handle and dragged: nothing either.
        let start = pos2(rect.left() + rect.width() * 0.1, rect.center().y);
        frame(vec![egui::Event::PointerMoved(start)], &mut volume);
        frame(vec![button(start, true)], &mut volume);
        frame(vec![egui::Event::PointerMoved(start + vec2(40.0, 0.0))], &mut volume);
        frame(vec![button(start + vec2(40.0, 0.0), false)], &mut volume);
        assert!((volume - dragged).abs() < 0.01, "a drag from beside the handle moved it to {volume}");

        // A double click anywhere on it goes back to 100 %.
        click(&mut frame, start, &mut volume);
        click(&mut frame, start, &mut volume);
        assert_eq!(volume, 1.0, "a double click goes back to 100 %");

        // Reached with Tab, the right arrow steps it up.
        let key = |key| egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() };
        let right = key(egui::Key::ArrowRight);
        frame(vec![key(egui::Key::Tab)], &mut volume);
        frame(vec![right.clone()], &mut volume);
        frame(vec![right], &mut volume);
        assert!((volume - 1.1).abs() < 1e-4, "two steps up: {volume}");
        let left = key(egui::Key::ArrowLeft);
        frame(vec![left.clone()], &mut volume);
        frame(vec![left], &mut volume);
        assert_eq!(volume, 1.0, "two steps down again: exactly 100 %");
    }

    #[test]
    fn volume_uses_a_squared_curve() {
        assert_eq!(channel_gain(1.0, false), 1.0);
        assert_eq!(channel_gain(0.5, false), 0.25);
        assert_eq!(channel_gain(0.0, false), 0.0);
        // The slider's end boosts a quiet source by 12 dB.
        assert!((20.0 * channel_gain(MAX_VOLUME, false).log10() - 12.04).abs() < 0.01);
    }

    #[test]
    fn files_are_named_after_the_local_time() {
        assert_eq!(time_stamp([2026, 1, 2, 3, 4, 5]), "2026-01-02 03-04-05");
        assert_eq!(time_stamp([2026, 12, 31, 23, 59, 59]), "2026-12-31 23-59-59");
        let [year, month, day, hour, minute, second] = crate::platform::sys::local_time();
        assert!(year >= 2026, "{year}");
        assert!((1..=12).contains(&month) && (1..=31).contains(&day), "{month}-{day}");
        assert!(hour < 24 && minute < 60 && second <= 60, "{hour}:{minute}:{second}");
    }

    #[test]
    fn a_chosen_device_that_is_not_connected_stays_chosen() {
        let mut app = test_app();
        app.config.mic_device = Some("usb-mic".into());
        app.refresh_devices();
        assert_eq!(app.config.mic_device.as_deref(), Some("usb-mic"), "the choice was forgotten");
        assert_eq!(app.channel(InputKind::Microphone).1, None, "the default microphone is used meanwhile");
        // Plugged in again.
        app.mic_devices.push(Device { id: "usb-mic".into(), name: "USB".into() });
        assert_eq!(app.channel(InputKind::Microphone).1.as_deref(), Some("usb-mic"));
    }

    #[test]
    fn the_webcam_is_pasted_on_a_screenshot_of_any_size() {
        let frame = CameraFrame { width: 4, height: 3, bgra: [10, 20, 30, 255].repeat(12) };
        // A window 1 pixel wide or high crashed LiVox on the screenshot.
        for (width, height) in [(1, 1), (1, 500), (500, 1), (2, 2), (640, 360)] {
            let mut rgba = vec![0; width as usize * height as usize * 4];
            paste_camera(&mut rgba, width, height, &frame, Place::default());
            assert!(rgba.chunks(4).any(|p| p == [30, 20, 10, 255]), "{width}x{height}: no webcam");
        }
    }

    #[test]
    fn the_rate_text_names_the_state_instead_of_showing_zero() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let before = crate::i18n::current();
        crate::i18n::set(crate::i18n::Language::English);
        assert_eq!(rate_text(StreamHealth::Flowing(2500)), "2500 kb/s");
        assert_eq!(viewers_text(Some(128)), "128 viewers");
        assert_eq!(viewers_text(None), "— viewers");
        assert_eq!(rate_text(StreamHealth::Starting), "Starting…");
        assert_eq!(rate_text(StreamHealth::Stalled(Duration::from_secs(3))), "Stalled 3 s");
        crate::i18n::set(before);
    }
}
