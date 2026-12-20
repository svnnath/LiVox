//! Live streaming beyond the main target: multistreaming (one encode sent to several servers,
//! each target failing, retried and stopped on its own), the stream delay and its flush when the
//! stream stops, auto-record and the auto-started replay buffer, the canvas each target is sent
//! (the main one or the vertical one, with its own encoder), and the floating Stats window.

use std::collections::HashMap;

use super::*;
use crate::config::{DELAY_RANGE, MAX_EXTRA_TARGETS, TargetCanvas};
use crate::media::DelayStatus;
#[cfg(windows)]
use crate::platform::encoder::EncoderSettings;
use crate::platform::encoder::Outputs;
use crate::rtmp::{StreamHealth, StreamSink, StreamStatus};

/// The id of the main target among the stream targets (`media::Outputs`).
pub(super) const PRIMARY: u64 = 0;

/// One of the other targets of a live: its connection while it runs, or why it does not.
pub(super) struct LiveTarget {
    pub id: u64,
    pub name: String,
    pub client: Option<StreamClient>,
    pub error: Option<String>,
    /// The canvas it is sent.
    pub canvas: TargetCanvas,
}

/// What the window keeps about the live besides the settings.
#[derive(Default)]
pub(super) struct StreamUi {
    pub stats_open: bool,
    /// The counters when Reset Stats was last pressed.
    pub baseline: StatsBaseline,
    /// Stop Streaming was pressed while the delay held something: it is still being sent.
    pub flushing: bool,
    /// The recording was started by the stream (auto-record).
    pub auto_recording: bool,
    /// The replay buffer is to start once there is a source (Settings › General).
    pub auto_replay_pending: bool,
    /// The main target failed while other targets go on.
    pub primary_error: Option<String>,
    /// The canvas the main target is sent.
    pub primary_canvas: TargetCanvas,
    /// Vertical targets connected while the vertical canvas waits for the source's first
    /// picture: they are fed once its encoder starts.
    pub vertical_held: Vec<(u64, StreamSink)>,
    /// Vertical targets are being started: their canvas is wanted meanwhile.
    pub vertical_starting: bool,
}

/// The canvas a target is sent: the one it asks for, unless there is only the main canvas
/// (`second_canvas`).
pub(super) fn route(one_canvas: bool, canvas: TargetCanvas) -> TargetCanvas {
    if one_canvas { TargetCanvas::Main } else { canvas }
}

/// The size of the vertical canvas drawn beside the main one: the settings', on Windows only,
/// whose compositor draws it (the Linux recording has one canvas), and none when the main canvas
/// is vertical: the running session's (`session_main_vertical`), which keeps its canvas while it
/// encodes (a change in Settings applies to the next session, so a live keeps its vertical
/// output), else the settings'.
pub(super) fn second_canvas(windows: bool, session_main_vertical: Option<bool>, config: &Config) -> Option<(u32, u32)> {
    match session_main_vertical {
        _ if !windows => None,
        Some(true) => None,
        Some(false) => config.vertical_output.size.size(),
        None => config.vertical_size(),
    }
}

/// Whether some of the targets asking for `canvases` is sent the main canvas (`route`).
pub(super) fn sends_main(one_canvas: bool, canvases: &[TargetCanvas]) -> bool {
    canvases.iter().any(|&canvas| route(one_canvas, canvas) == TargetCanvas::Main)
}

/// What starting some of a live's targets comes to.
#[derive(Debug, Default, PartialEq)]
pub(super) struct TargetStart {
    /// The targets that start now, each with the canvas it is sent.
    pub now: Vec<(u64, TargetCanvas)>,
    /// Vertical targets that wait for the vertical canvas (no picture from the source yet).
    pub waiting: Vec<u64>,
    /// Vertical targets that do not start: the vertical encoder could not (`error`).
    pub failed: Vec<u64>,
    pub error: Option<String>,
}

impl TargetStart {
    /// Whether some target is now sent the vertical encoder's stream.
    pub fn vertical_started(&self) -> bool {
        self.now.iter().any(|&(_, canvas)| canvas == TargetCanvas::Vertical)
    }
}

/// Which of `targets` (`(id, canvas asked for)`) start: each is routed (`route`); if any is sent
/// the vertical canvas, its encoder is started first (`start`, `Ok` too if it runs already), and
/// if it cannot, those targets do not start while the others do. While the vertical canvas waits
/// for the source's first picture (`canvas_pending`), the vertical targets wait.
pub(super) fn start_targets(one_canvas: bool, canvas_pending: bool, targets: &[(u64, TargetCanvas)], start: impl FnOnce() -> Result<(), String>) -> TargetStart {
    let routed: Vec<(u64, TargetCanvas)> = targets.iter().map(|&(id, canvas)| (id, route(one_canvas, canvas))).collect();
    let vertical: Vec<u64> = routed.iter().filter(|(_, c)| *c == TargetCanvas::Vertical).map(|(id, _)| *id).collect();
    let landscape = || routed.iter().copied().filter(|(_, c)| *c == TargetCanvas::Main).collect();
    if vertical.is_empty() {
        return TargetStart { now: routed, ..Default::default() };
    }
    if canvas_pending {
        return TargetStart { now: landscape(), waiting: vertical, ..Default::default() };
    }
    match start() {
        Ok(()) => TargetStart { now: routed, ..Default::default() },
        Err(e) => TargetStart { now: landscape(), failed: vertical, error: Some(e), ..Default::default() },
    }
}

/// The stream stopped: the vertical encoder that ran for it stops (`stop`).
pub(super) fn end_vertical(vertical_live: &mut bool, stop: impl FnOnce()) {
    if std::mem::take(vertical_live) {
        stop();
    }
}

/// The vertical encoder's settings: H.264, CBR at the vertical output's bitrate, at the stream's
/// keyframe interval and audio bitrate, Track 1 only (with audio), at `fps` (the main canvas's),
/// on the graphics card and encoder preference of Settings › Output.
#[cfg(windows)]
pub(super) fn vertical_settings(config: &Config, size: (u32, u32), fps: u32, audio: bool) -> EncoderSettings {
    EncoderSettings {
        output: size,
        fps: fps.max(1),
        bitrate: config.vertical_output.bitrate_kbps * 1000,
        cbr: true,
        keyframe_secs: config.stream.keyframe_interval_secs,
        audio_tracks: usize::from(audio),
        audio_bitrate: config.stream.audio_bitrate_bps(),
        video: VideoChoice { codec: VideoCodec::H264, encoder: config.video_encoder.clone(), adapter: config.gpu_adapter },
    }
}

/// Where a target sent on `canvas` is fed: the main outputs, or the vertical encoder's while it
/// runs.
fn outputs_for(session: &Session, canvas: TargetCanvas) -> Option<Arc<Mutex<Outputs>>> {
    match canvas {
        TargetCanvas::Main => Some(session.shared.outputs.clone()),
        TargetCanvas::Vertical => session.vertical_outputs(),
    }
}

/// The outputs a live's targets are fed from: the main ones, and the vertical encoder's.
fn stream_outputs(session: &Session) -> Vec<Arc<Mutex<Outputs>>> {
    std::iter::once(session.shared.outputs.clone()).chain(session.vertical_outputs()).collect()
}

/// Feeds target `id` the stream of `canvas`, held `delay` seconds behind as the others (set
/// again for a target joining outputs that feed none: it went with the last one).
fn feed(session: &Session, canvas: TargetCanvas, id: u64, sink: StreamSink, delay: Option<u32>) -> Result<(), String> {
    let Some(outputs) = outputs_for(session, canvas) else {
        return Err(vertical_error(tr!("el codificador vertical no está en marcha", "the vertical encoder is not running")));
    };
    if outputs.lock().unwrap().join_stream(id, sink, delay) { Ok(()) } else { Err(not_streamable()) }
}

/// "Vertical output: …".
pub(super) fn vertical_error(e: impl std::fmt::Display) -> String {
    tr!("Salida vertical: {}", "Vertical output: {}", e)
}

/// How long a delay still holds the stream: what is left to flush, or what it holds.
fn delay_length(d: &DelayStatus) -> (bool, f32) {
    (d.flushing, if d.flushing { d.remaining_flush_secs } else { d.buffered_secs })
}

/// Counters as they were at Reset Stats: shown figures count from them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct StatsBaseline {
    pub encoded: u64,
    pub lagged: u64,
    /// By target: frames sent and dropped.
    pub targets: HashMap<u64, (u64, u64)>,
}

/// Whether a stream that started should start a recording: auto-record is on and nothing is
/// recorded yet.
pub(super) fn auto_record_on_stream_start(auto_record: bool, recording: bool) -> bool {
    auto_record && !recording
}

/// Whether stopping the stream stops the recording: the stream started it, it is to stop with
/// it, and it still runs.
pub(super) fn auto_record_stops_with_stream(started_by_stream: bool, keep_recording: bool, recording: bool) -> bool {
    started_by_stream && !keep_recording && recording
}

/// A counter since `base`; a counter lower than its base started again (a new session).
pub(super) fn counter_delta(now: u64, base: u64) -> u64 {
    if now >= base { now - base } else { now }
}

/// `part` as a percentage of `whole`.
pub(super) fn share(part: u64, whole: u64) -> f64 {
    if whole == 0 { 0.0 } else { part as f64 * 100.0 / whole as f64 }
}

/// How long `bytes` last at `bits_per_second`, as "3 h 12 min".
pub(super) fn time_left(bytes: u64, bits_per_second: u64) -> Option<String> {
    let secs = bytes.checked_mul(8)?.checked_div(bits_per_second)?;
    Some(format!("{} h {:02} min", secs / 3600, secs / 60 % 60))
}

/// "01:02:03".
fn clock_text(secs: u64) -> String {
    format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
}

/// A target's state, as a colour and a word.
fn state_look(state: &StreamConnectionState) -> (Color32, String) {
    match state {
        StreamConnectionState::Live => (pal().green, "LIVE".to_owned()),
        StreamConnectionState::Connecting => (pal().amber, tr!("Conectando…", "Connecting…").to_owned()),
        StreamConnectionState::Reconnecting(n) => (pal().amber, format!("{} (#{n})", tr!("Reconectando…", "Reconnecting…"))),
        StreamConnectionState::Failed(_) => (pal().red, tr!("Error de transmisión", "Stream error").to_owned()),
        StreamConnectionState::Stopped => (pal().text_faint, tr!("Detenido", "Stopped").to_owned()),
    }
}

/// A target still sending, or trying to.
fn healthy(state: &StreamConnectionState) -> bool {
    matches!(state, StreamConnectionState::Live | StreamConnectionState::Connecting | StreamConnectionState::Reconnecting(_))
}

/// What the Stats window shows of one target.
struct TargetRow {
    id: u64,
    name: String,
    status: Option<StreamStatus>,
    error: Option<String>,
}

impl App {
    /// The size of the vertical canvas beside the main one (`second_canvas`); none when there is
    /// only the main one.
    pub(super) fn second_canvas_size(&self) -> Option<(u32, u32)> {
        second_canvas(cfg!(windows), self.active_session().map(Session::main_canvas_vertical), &self.config)
    }

    /// Whether there is only the main canvas: every target is sent it.
    pub(super) fn one_canvas(&self) -> bool {
        self.second_canvas_size().is_none()
    }

    /// The canvas each of the live's targets `ids` asks for (the main one is `PRIMARY`); one no
    /// longer in the settings is left out.
    fn target_canvases(&self, ids: &[u64]) -> Vec<(u64, TargetCanvas)> {
        let canvas = |id| match id {
            PRIMARY => Some(self.config.stream.canvas),
            _ => self.config.stream.extra_targets.iter().find(|t| t.id == id).map(|t| t.canvas),
        };
        ids.iter().filter_map(|&id| canvas(id).map(|c| (id, c))).collect()
    }

    /// The vertical encoder's settings (`vertical_settings`), at the main canvas's fps.
    #[cfg(windows)]
    pub(super) fn vertical_encoder_settings(&self) -> EncoderSettings {
        let fps = match &self.rec {
            RecState::Active { encoding, .. } => encoding.fps,
            _ => self.config.fps,
        };
        let size = self.vertical_canvas().or(self.config.vertical_output.size.size()).unwrap_or((1080, 1920));
        vertical_settings(&self.config, size, fps, self.vertical_audio())
    }

    /// Whether the vertical encoder has audio (Track 1): the session mixes some.
    fn vertical_audio(&self) -> bool {
        match &self.rec {
            RecState::Active { mixer, .. } => mixer.is_some(),
            _ => self.has_audio_inputs(),
        }
    }

    /// Starts the vertical canvas's encoder on the running session; `Ok` if it runs already.
    #[cfg(windows)]
    fn start_vertical(&self) -> Result<(), String> {
        let Some(session) = self.active_session() else { return Err(tr!("todavía no hay imagen de la fuente", "there is no image from the source yet").to_owned()) };
        session.start_vertical_encoder(self.vertical_encoder_settings())
    }

    /// The vertical canvas is drawn by the Windows compositor only.
    #[cfg(not(windows))]
    fn start_vertical(&self) -> Result<(), String> {
        Err(tr!("todavía no disponible en Linux", "not available on Linux yet").to_owned())
    }

    /// What a stream sent on `canvas` is described with: `stream_meta` for the main canvas; the
    /// vertical canvas's size and bitrate, at the session's fps, for the vertical one.
    pub(super) fn stream_meta_for(&self, canvas: TargetCanvas) -> Option<StreamMeta> {
        match canvas {
            TargetCanvas::Main => self.stream_meta(),
            TargetCanvas::Vertical => {
                let RecState::Active { encoding, .. } = &self.rec else { return None };
                let (width, height) = self.vertical_canvas()?;
                Some(StreamMeta {
                    width,
                    height,
                    fps: encoding.fps,
                    video_kbps: self.config.vertical_output.bitrate_kbps,
                    audio_kbps: self.config.stream.audio_bitrate_bps() / 1000,
                    has_audio: self.vertical_audio(),
                })
            }
        }
    }

    /// Starts (or starts again) the live's targets `ids`, the main one (`PRIMARY`) first, each on
    /// the canvas it is sent (`start_targets`): those on the vertical canvas once its encoder
    /// started, made for them; if it cannot start they do not ("Vertical output: …"), and the
    /// others go on. While the vertical canvas waits for the source's first picture they connect,
    /// and are fed once it is there (`release_vertical_held`).
    pub(super) fn launch_targets(&mut self, ctx: &egui::Context, ids: &[u64]) {
        let one_canvas = self.one_canvas();
        let targets = self.target_canvases(ids);
        if targets.iter().any(|&(_, canvas)| route(one_canvas, canvas) == TargetCanvas::Vertical) {
            // Its canvas is made (or kept) before its encoder starts.
            self.stream_ui.vertical_starting = true;
            self.sync_vertical(None);
        }
        let pending = self.active_session().map(Session::vertical_canvas_pending);
        let plan = pending.map(|pending| start_targets(one_canvas, pending, &targets, || self.start_vertical()));
        self.stream_ui.vertical_starting = false;
        let Some(plan) = plan else { return };
        if plan.vertical_started() {
            self.vertical_went_live();
        }
        let error = plan.error.as_ref().map(vertical_error);
        for &(id, _) in &targets {
            if plan.failed.contains(&id) {
                self.fail_target(id, error.clone().unwrap_or_default());
                continue;
            }
            let (canvas, wait) = match plan.now.iter().find(|(other, _)| *other == id) {
                Some(&(_, canvas)) => (canvas, false),
                None => (TargetCanvas::Vertical, true),
            };
            let Some(sink) = self.connect_target(ctx, id, canvas) else {
                // The main target could not connect: none of the others joins.
                if id == PRIMARY {
                    break;
                }
                continue;
            };
            if wait {
                self.stream_ui.vertical_held.push((id, sink));
            } else {
                self.place_target(id, canvas, sink);
            }
        }
        // Gone if nothing is sent it and it is not shown.
        self.sync_vertical(None);
        if let Some(e) = error {
            self.set_status(e, None, true);
        }
    }

    /// The vertical canvas has had its first picture: the targets connected meanwhile are fed
    /// it, once its encoder starts, or fail if it cannot.
    fn release_vertical_held(&mut self) {
        let held = std::mem::take(&mut self.stream_ui.vertical_held);
        let targets: Vec<(u64, TargetCanvas)> = held.iter().map(|(id, _)| (*id, TargetCanvas::Vertical)).collect();
        self.stream_ui.vertical_starting = true;
        let plan = start_targets(self.one_canvas(), false, &targets, || self.start_vertical());
        self.stream_ui.vertical_starting = false;
        if plan.vertical_started() {
            self.vertical_went_live();
        }
        let error = plan.error.as_ref().map(vertical_error);
        for (id, sink) in held {
            match plan.now.iter().find(|(other, _)| *other == id) {
                Some(&(_, canvas)) => self.place_target(id, canvas, sink),
                None => self.fail_target(id, error.clone().unwrap_or_default()),
            }
        }
        self.sync_vertical(None);
        if let Some(e) = error {
            self.set_status(e, None, true);
        }
    }

    /// The vertical encoder now runs for the stream: it holds the stream delay too.
    fn vertical_went_live(&mut self) {
        let delay = self.config.stream.delay();
        let RecState::Active { session, vertical_live, .. } = &mut self.rec else { return };
        if !*vertical_live
            && let Some(outputs) = session.vertical_outputs()
        {
            outputs.lock().unwrap().set_stream_delay(delay);
            *vertical_live = true;
        }
    }

    /// Connects target `id` to its server, described as the stream of `canvas`, in place of
    /// its connection if it had one; the sink to feed it, unless it cannot connect (the main
    /// one says why; an extra one is listed with why).
    fn connect_target(&mut self, ctx: &egui::Context, id: u64, canvas: TargetCanvas) -> Option<StreamSink> {
        let meta = self.stream_meta_for(canvas)?;
        let auto_reconnect = self.config.stream.auto_reconnect;
        if id == PRIMARY {
            let rtmp = match parse_rtmp_url(&self.config.stream.effective_server(), &self.config.stream.key) {
                Ok(rtmp) => rtmp,
                Err(e) => {
                    self.set_status(e, None, true);
                    return None;
                }
            };
            let RecState::Active { stream, .. } = &mut self.rec else { return None };
            let (client, sink) = StreamClient::start(rtmp, meta, auto_reconnect, Some(ctx.clone()));
            if let Some(old) = stream.replace(client) {
                thread::spawn(move || old.stop());
            }
            self.stream_ui.primary_error = None;
            self.stream_ui.primary_canvas = canvas;
            return Some(sink);
        }
        let target = self.config.stream.extra_targets.iter().find(|t| t.id == id)?.clone();
        let RecState::Active { extras, stream: Some(_), .. } = &mut self.rec else { return None };
        let mut live = LiveTarget { id, name: target.label(), client: None, error: None, canvas };
        let sink = match parse_rtmp_url(&target.effective_server(), &target.key) {
            Ok(rtmp) => {
                let (client, sink) = StreamClient::start(rtmp, meta, auto_reconnect, Some(ctx.clone()));
                live.client = Some(client);
                Some(sink)
            }
            Err(e) => {
                live.error = Some(e);
                None
            }
        };
        put_target(extras, live);
        sink
    }

    /// Feeds target `id` the stream of `canvas`; it fails if it cannot be.
    fn place_target(&mut self, id: u64, canvas: TargetCanvas, sink: StreamSink) {
        let delay = self.config.stream.delay();
        let RecState::Active { session, extras, .. } = &mut self.rec else { return };
        if let Err(e) = feed(session, canvas, id, sink, delay) {
            return self.fail_target(id, e);
        }
        match id {
            PRIMARY => self.stream_ui.primary_canvas = canvas,
            _ => extras.iter_mut().filter(|t| t.id == id).for_each(|t| t.canvas = canvas),
        }
    }

    /// Target `id` does not go (on) for `why`: its connection stops; the main one stays listed
    /// as failed, the others go on without it.
    fn fail_target(&mut self, id: u64, why: String) {
        let RecState::Active { stream, extras, .. } = &mut self.rec else { return };
        if id == PRIMARY {
            if let Some(old) = stream.replace(StreamClient::failed(why.clone())) {
                thread::spawn(move || old.stop());
            }
            self.stream_ui.primary_error = Some(why);
            return;
        }
        let name = self.config.stream.extra_targets.iter().find(|t| t.id == id).map_or_else(String::new, |t| t.label());
        let canvas = extras.iter().find(|t| t.id == id).map_or(TargetCanvas::Vertical, |t| t.canvas);
        put_target(extras, LiveTarget { id, name, client: None, error: Some(why), canvas });
    }

    /// Whether nothing of the live sends: the main target failed and no other one has a
    /// connection.
    pub(super) fn nothing_live(&self) -> bool {
        let RecState::Active { stream: Some(_), extras, .. } = &self.rec else { return false };
        self.stream_ui.primary_error.is_some() && extras.iter().all(|t| t.client.is_none())
    }

    /// The vertical encoder of the stream failed: its targets fail ("Vertical output: …"), the
    /// others go on. Or it stopped under them: they start again, on the canvas they are sent now.
    /// (The main canvas turned vertical in Settings does not stop it: the session keeps its
    /// canvases until it stops.)
    fn vertical_upkeep(&mut self, ctx: &egui::Context) {
        let RecState::Active { session, extras, vertical_live, .. } = &mut self.rec else { return };
        if !*vertical_live {
            return;
        }
        let failed = match session.vertical_outputs() {
            Some(outputs) => match outputs.lock().unwrap().encoder_error() {
                Some(e) => Some(e.to_owned()),
                None => return,
            },
            None => None,
        };
        *vertical_live = false;
        let primary = (self.stream_ui.primary_canvas == TargetCanvas::Vertical && self.stream_ui.primary_error.is_none()).then_some(PRIMARY);
        let others = extras.iter().filter(|t| t.canvas == TargetCanvas::Vertical && t.client.is_some()).map(|t| t.id);
        let ids: Vec<u64> = primary.into_iter().chain(others).collect();
        let Some(e) = failed else { return self.launch_targets(ctx, &ids) };
        session.stop_vertical_encoder();
        let why = vertical_error(e);
        for id in ids {
            self.fail_target(id, why.clone());
        }
        self.sync_vertical(None);
        self.set_status(why, None, true);
    }

    /// Stops one extra target; the main one and the others go on.
    pub(super) fn stop_extra(&mut self, id: u64) {
        let RecState::Active { session, extras, .. } = &mut self.rec else { return };
        if let Some(target) = extras.iter_mut().find(|t| t.id == id) {
            if let Some(outputs) = outputs_for(session, target.canvas) {
                outputs.lock().unwrap().remove_stream(id);
            }
            target.error = None;
            if let Some(client) = target.client.take() {
                thread::spawn(move || client.stop());
            }
        }
    }

    /// Retry (or Start) a target while live: an extra one from its settings, or the main one
    /// after it failed while others went on.
    pub(super) fn retry_target(&mut self, ctx: &egui::Context, id: u64) {
        if self.stream_ui.flushing || !self.is_streaming() {
            return;
        }
        self.launch_targets(ctx, &[id]);
    }

    /// Each target failing on its own, and the delay flushed when the stream stops. True if the
    /// stream stopped (the rest of `poll` waits for the next pass).
    pub(super) fn stream_upkeep(&mut self, ctx: &egui::Context) -> bool {
        if self.stream_ui.flushing {
            let RecState::Active { session, .. } = &self.rec else { return false };
            let now = session.shared.clock.elapsed().as_nanos() as i64 / 100;
            // Both encoders' delays: done once each one flushing is empty.
            let mut done = true;
            for outputs in stream_outputs(session) {
                let mut outputs = outputs.lock().unwrap();
                outputs.pump_delay(now);
                done &= !outputs.delay_flushing() || outputs.delay_flushed();
            }
            ctx.request_repaint_after(Duration::from_millis(250));
            if done {
                self.finish_stop_streaming(ctx);
                return true;
            }
        } else if self.is_streaming() {
            self.vertical_upkeep(ctx);
            if !self.stream_ui.vertical_held.is_empty() && self.active_session().is_some_and(|s| !s.vertical_canvas_pending()) {
                self.release_vertical_held();
            }
        }
        let RecState::Active { session, stream, extras, .. } = &mut self.rec else { return false };
        // An extra target that failed stops being fed; the others go on.
        for target in extras.iter_mut() {
            if let Some(client) = &target.client
                && let StreamConnectionState::Failed(e) = client.status().state
            {
                if let Some(outputs) = outputs_for(session, target.canvas) {
                    outputs.lock().unwrap().remove_stream(target.id);
                }
                target.error = Some(e);
                let client = target.client.take().expect("checked");
                thread::spawn(move || client.stop());
            }
        }
        let others_live = extras.iter().any(|t| t.client.as_ref().is_some_and(|c| healthy(&c.status().state)));
        let Some(client) = stream else { return false };
        let StreamConnectionState::Failed(err) = client.status().state else { return false };
        // Already told: the live goes on while another target still sends.
        if self.stream_ui.primary_error.is_some() && others_live {
            return false;
        }
        if others_live {
            // The main target failed: the other targets of the live keep going.
            if let Some(outputs) = outputs_for(session, self.stream_ui.primary_canvas) {
                outputs.lock().unwrap().remove_stream(PRIMARY);
            }
            self.set_status(tr!("Error de transmisión (principal): {}", "Stream error (main target): {}", err), None, true);
            self.stream_ui.primary_error = Some(err);
            return false;
        }
        self.discard_delays();
        self.finish_stop_streaming(ctx);
        self.set_status(format!("Stream error: {err}"), None, true);
        true
    }

    /// Starts the replay buffer once LiVox has started and has something to record.
    pub(super) fn auto_start_replay(&mut self, ctx: &egui::Context) {
        if !self.stream_ui.auto_replay_pending || self.settings.is_some() || !matches!(self.rec, RecState::Idle) {
            return;
        }
        let layers = cfg!(windows) && self.config.scene().items.iter().any(|i| i.visible);
        if self.selected.is_none() && !layers {
            return;
        }
        self.stream_ui.auto_replay_pending = false;
        self.start_replay(ctx);
    }

    /// Drops what the stream delays hold, both encoders' (Discard Delay & Stop Now).
    pub(super) fn discard_delays(&self) {
        if let Some(session) = self.active_session() {
            for outputs in stream_outputs(session) {
                outputs.lock().unwrap().discard_delay();
            }
        }
    }

    /// Stop Streaming with a delay: what each encoder's delay holds is still sent. False if
    /// neither holds anything.
    pub(super) fn start_delay_flushes(&self) -> bool {
        let Some(session) = self.active_session() else { return false };
        // Each one, not only until one holds something.
        stream_outputs(session).iter().fold(false, |any, outputs| outputs.lock().unwrap().start_delay_flush() | any)
    }

    /// The stream delay: the longer of the two encoders' (the main one's and the vertical one's).
    pub(super) fn delay_status(&self) -> Option<DelayStatus> {
        let session = self.active_session()?;
        stream_outputs(session)
            .iter()
            .filter_map(|outputs| outputs.lock().unwrap().delay_status())
            .max_by(|a, b| delay_length(a).partial_cmp(&delay_length(b)).unwrap_or(std::cmp::Ordering::Equal))
    }

    /// "Flushing stream delay (12 s)…", while the delay is still sent.
    pub(super) fn flush_text(&self) -> String {
        let remaining = self.delay_status().map_or(0.0, |d| d.remaining_flush_secs);
        tr!("Vaciando el retraso de la transmisión ({} s)…", "Flushing stream delay ({} s)…", remaining.ceil() as u64)
    }

    /// In the status bar after the main target: the other targets, and the delay.
    pub(super) fn multistream_indicator(&self, ui: &mut egui::Ui) {
        let RecState::Active { extras, .. } = &self.rec else { return };
        if !extras.is_empty() {
            let states: Vec<Option<StreamStatus>> = extras.iter().map(|t| t.client.as_ref().map(|c| c.status())).collect();
            let now = Instant::now();
            // Healthy: live and bytes going out, not just connected.
            let live = states.iter().filter(|s| s.as_ref().is_some_and(|s| matches!(s.health(now), Some(StreamHealth::Flowing(k)) if k > 0))).count();
            let color = if states.iter().any(|s| s.as_ref().is_none_or(|s| matches!(s.state, StreamConnectionState::Failed(_)))) {
                pal().red
            } else if live < states.len() {
                pal().amber
            } else {
                pal().green
            };
            let text = format!("+{live}/{}", states.len());
            let label = ui.add(egui::Label::new(RichText::new(text).small().color(color)).sense(Sense::click()));
            if label.on_hover_text(tr!("Destinos adicionales en directo (clic para ver las estadísticas)", "Extra targets live (click to show the stats)")).clicked() {
                // Opened from the status bar: the window shows each target and its buttons.
                ui.ctx().data_mut(|d| d.insert_temp(egui::Id::unique("open stats"), true));
            }
        }
        if self.stream_ui.flushing {
            ui.label(RichText::new(self.flush_text()).small().color(pal().amber));
        } else if let Some(delay) = self.delay_status() {
            ui.label(RichText::new(tr!("Retraso {} s", "Delay {} s", delay.target_secs)).small().color(pal().text_secondary));
        }
    }

    /// The targets shown in the Stats window: the main one, then the extra ones.
    fn target_rows(&self) -> Vec<TargetRow> {
        let RecState::Active { stream: Some(client), extras, .. } = &self.rec else { return Vec::new() };
        let main = TargetRow {
            id: PRIMARY,
            name: format!("{} ({})", self.config.stream.service.label(), tr!("principal", "main")),
            status: Some(client.status()),
            error: self.stream_ui.primary_error.clone(),
        };
        let others = extras.iter().map(|t| TargetRow { id: t.id, name: t.name.clone(), status: t.client.as_ref().map(StreamClient::status), error: t.error.clone() });
        std::iter::once(main).chain(others).collect()
    }

    /// The counters Reset Stats counts from.
    fn current_counters(&self) -> StatsBaseline {
        let (encoded, lagged) = self.active_session().and_then(|s| s.shared.encoder.lock().unwrap().as_ref().map(|e| e.stats())).unwrap_or((0, 0));
        let targets = self.target_rows().into_iter().filter_map(|r| r.status.map(|s| (r.id, (s.sent_frames, s.dropped_frames)))).collect();
        StatsBaseline { encoded, lagged, targets }
    }

    /// The floating Stats window (View › Stats, or a click on the status bar's figures).
    pub(super) fn stats_window(&mut self, ctx: &egui::Context) {
        if ctx.data_mut(|d| d.remove_temp::<bool>(egui::Id::unique("open stats"))).is_some() {
            self.stream_ui.stats_open = true;
        }
        if !self.stream_ui.stats_open {
            return;
        }
        let mut open = true;
        let mut reset = false;
        let mut retry = None;
        let mut stop = None;
        let rows = self.target_rows();
        let base = self.stream_ui.baseline.clone();
        egui::Window::new(tr!("Estadísticas", "Stats"))
            .id(egui::Id::unique("stats window"))
            .open(&mut open)
            .collapsible(true)
            .resizable(false)
            .default_width(420.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().max_height(ctx.content_rect().height() * 0.75).show(ui, |ui| {
                    self.stats_system(ui);
                    ui.add_space(6.0);
                    self.stats_video(ui, &base);
                    ui.add_space(6.0);
                    group_title(ui, tr!("Destinos de transmisión", "Streaming Targets"));
                    if rows.is_empty() {
                        ui.label(RichText::new(tr!("Sin transmisión", "Not streaming")).color(pal().text_secondary));
                    }
                    for row in &rows {
                        if let Some(action) = self.stats_target(ui, row, &base) {
                            match action {
                                true => retry = Some(row.id),
                                false => stop = Some(row.id),
                            }
                        }
                    }
                    ui.add_space(6.0);
                    self.stats_recording(ui);
                    ui.add_space(8.0);
                    if ui.button(tr!("Restablecer estadísticas", "Reset Stats")).clicked() {
                        reset = true;
                    }
                });
            });
        self.stream_ui.stats_open = open;
        if reset {
            self.stream_ui.baseline = self.current_counters();
        }
        if let Some(id) = retry {
            self.retry_target(ctx, id);
        }
        if let Some(id) = stop {
            self.stop_extra(id);
        }
        // Figures move while it is open.
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    fn stats_system(&self, ui: &mut egui::Ui) {
        group_title(ui, tr!("Sistema", "System"));
        egui::Grid::new("stats system").num_columns(2).spacing([16.0, 4.0]).show(ui, |ui| {
            ui.label("CPU");
            ui.label(format!("{:.1} %", self.cpu.percent));
            ui.end_row();
            ui.label("RAM");
            ui.label(self.telemetry.memory.map_or("-".to_owned(), |b| format!("{:.1} MB", b as f64 / (1024.0 * 1024.0))));
            ui.end_row();
            let free = *self.telemetry.disk_free.lock().unwrap();
            ui.label(tr!("Espacio libre", "Free Disk Space"));
            ui.label(free.map_or("-".to_owned(), format_bytes));
            ui.end_row();
            if let (Some(free), RecState::Active { session, encoding, recording: Some(_), .. }) = (free, &self.rec) {
                let tracks = session.shared.outputs.lock().unwrap().audio_tracks() as u64;
                let bits = u64::from(encoding.video_bitrate(self.output_size(session))) + u64::from(encoding.audio_bitrate) * tracks;
                ui.label(tr!("Tiempo de grabación restante", "Recording Time Left"));
                ui.label(time_left(free, bits).unwrap_or_else(|| "-".to_owned()));
                ui.end_row();
            }
        });
    }

    fn stats_video(&self, ui: &mut egui::Ui, base: &StatsBaseline) {
        group_title(ui, tr!("Vídeo y codificación", "Video & Encoding"));
        egui::Grid::new("stats video").num_columns(2).spacing([16.0, 4.0]).show(ui, |ui| {
            let session = self.active_session();
            let target_fps = match &self.rec {
                RecState::Active { encoding, .. } => encoding.fps,
                _ => self.config.fps,
            };
            ui.label(tr!("FPS de salida", "Output FPS"));
            ui.label(match self.telemetry.fps {
                Some(fps) => format!("{fps:.1} / {target_fps}"),
                None => format!("- / {target_fps}"),
            });
            ui.end_row();
            if let Some((canvas, output)) = session.and_then(|s| *s.shared.sizes.lock().unwrap()) {
                ui.label(tr!("Lienzo » salida", "Canvas » Output"));
                ui.label(format!("{}×{} » {}×{}", canvas.0, canvas.1, output.0, output.1));
                ui.end_row();
            }
            ui.label(tr!("Codificador", "Encoder"));
            ui.label(self.telemetry.encoder.clone().unwrap_or_else(|| "-".to_owned()));
            ui.end_row();
            let (encoded, lagged) = session.and_then(|s| s.shared.encoder.lock().unwrap().as_ref().map(|e| e.stats())).unwrap_or((0, 0));
            let (encoded, lagged) = (counter_delta(encoded, base.encoded), counter_delta(lagged, base.lagged));
            ui.label(tr!("Fotogramas codificados", "Encoded Frames"));
            ui.label(encoded.to_string());
            ui.end_row();
            ui.label(tr!("Fotogramas omitidos (retraso de codificación)", "Skipped Frames (encoding lag)"));
            let pct = share(lagged, encoded + lagged);
            ui.label(RichText::new(format!("{lagged} ({pct:.1} %)")).color(if lagged > 0 { pal().amber } else { pal().text }));
            ui.end_row();
        });
    }

    /// One target's figures, with Retry and Stop for the extra ones (and Retry for the main one
    /// after it failed): `Some(true)` for Retry, `Some(false)` for Stop.
    fn stats_target(&self, ui: &mut egui::Ui, row: &TargetRow, base: &StatsBaseline) -> Option<bool> {
        let mut action = None;
        inset_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            let (color, state) = match (&row.status, &row.error) {
                (_, Some(_)) => (pal().red, tr!("Error de transmisión", "Stream error").to_owned()),
                (Some(s), None) => {
                    let (color, text) = state_look(&s.state);
                    // Live, but not sending (yet): amber, like the status bar.
                    let waiting = matches!(s.health(Instant::now()), Some(StreamHealth::Starting | StreamHealth::Stalled(_)));
                    (if waiting { pal().amber } else { color }, text)
                }
                (None, None) => (pal().text_faint, tr!("Detenido", "Stopped").to_owned()),
            };
            ui.horizontal(|ui| {
                let (dot, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                ui.painter().circle_filled(dot.center(), 5.0, color);
                ui.label(RichText::new(&row.name).strong());
                ui.label(RichText::new(state).color(color));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let running = row.status.as_ref().is_some_and(|s| healthy(&s.state)) && row.error.is_none();
                    if row.id != PRIMARY && running && ui.button(tr!("Detener", "Stop")).clicked() {
                        action = Some(false);
                    }
                    let can_retry = !running && !self.stream_ui.flushing && (row.id != PRIMARY || row.error.is_some());
                    if can_retry {
                        let text = if row.error.is_some() { tr!("Reintentar", "Retry") } else { tr!("Iniciar", "Start") };
                        if ui.button(text).clicked() {
                            action = Some(true);
                        }
                    }
                });
            });
            if let Some(e) = &row.error {
                ui.add(egui::Label::new(RichText::new(e).small().color(pal().red)).wrap());
            }
            let Some(status) = &row.status else { return };
            let (sent0, dropped0) = base.targets.get(&row.id).copied().unwrap_or((0, 0));
            let (sent, dropped) = (counter_delta(status.sent_frames, sent0), counter_delta(status.dropped_frames, dropped0));
            let live = status.live_since.map_or(0, |t| t.elapsed().as_secs());
            ui.label(
                RichText::new(tr!(
                    "{} · {} · fotogramas perdidos (red) {} ({:.1} %)",
                    "{} · {} · network dropped frames {} ({:.1} %)",
                    clock_text(live),
                    status.health(Instant::now()).map_or_else(|| format!("{} kb/s", status.bitrate_kbps), rate_text),
                    dropped,
                    share(dropped, sent + dropped)
                ))
                .small()
                .color(if dropped > 0 || color == pal().amber { pal().amber } else { pal().text_secondary }),
            );
        });
        // The delay is the same for every target: shown once, under the main one.
        if row.id == PRIMARY
            && let Some(delay) = self.delay_status()
        {
            let text = if delay.flushing {
                self.flush_text()
            } else {
                tr!("Retraso de la transmisión: {} s (en búfer {:.1} s)", "Stream delay: {} s ({:.1} s buffered)", delay.target_secs, delay.buffered_secs)
            };
            ui.label(RichText::new(text).small().color(if delay.flushing { pal().amber } else { pal().text_secondary }));
        }
        ui.add_space(3.0);
        action
    }

    fn stats_recording(&self, ui: &mut egui::Ui) {
        group_title(ui, tr!("Grabación y repetición", "Recording & Replay"));
        egui::Grid::new("stats recording").num_columns(2).spacing([16.0, 4.0]).show(ui, |ui| {
            ui.label(tr!("Grabación", "Recording"));
            match (&self.rec, self.active_session()) {
                (RecState::Active { recording: Some(_), .. }, Some(session)) => {
                    let (recorded, paused, tracks) = {
                        let outputs = session.shared.outputs.lock().unwrap();
                        (outputs.recorded(), outputs.file_paused(), outputs.audio_tracks())
                    };
                    let state = if paused { tr!("En pausa", "Paused") } else { tr!("Grabando", "Recording") };
                    ui.label(RichText::new(format!("{state} · {}", clock_text(recorded.as_secs()))).color(if paused { pal().amber } else { pal().red }));
                    ui.end_row();
                    ui.label(tr!("Pistas de audio", "Audio Tracks"));
                    ui.label(tracks.to_string());
                }
                _ => {
                    ui.label(RichText::new(tr!("Detenido", "Stopped")).color(pal().text_secondary));
                }
            }
            ui.end_row();
            ui.label(tr!("Búfer de repetición", "Replay Buffer"));
            if self.is_replaying() {
                ui.label(RichText::new(tr!("Activo ({} s)", "Active ({} s)", self.config.replay_seconds)).color(pal().accent_bright));
            } else {
                ui.label(RichText::new(tr!("Detenido", "Stopped")).color(pal().text_secondary));
            }
            ui.end_row();
        });
    }
}

/// The stream delay's row in Settings › Stream › Live Encoding.
pub(super) fn delay_settings(ui: &mut egui::Ui, stream: &mut StreamConfig) {
    ui.label(tr!("Retraso de la transmisión", "Stream Delay"));
    ui.horizontal(|ui| {
        ui.checkbox(&mut stream.delay_enabled, tr!("Activar", "Enable"));
        ui.add_enabled(stream.delay_enabled, egui::DragValue::new(&mut stream.delay_secs).range(DELAY_RANGE).suffix(" s"));
    })
    .response
    .on_hover_text(tr!(
        "Los espectadores ven la transmisión con este retraso (contra el stream sniping). Al detenerla se envía lo que queda.",
        "Viewers see the stream this much later (against stream sniping). Stopping sends what is left."
    ));
    ui.end_row();
}

/// The combo choosing the canvas a target is sent; disabled while the main canvas is vertical
/// (there is only one then).
pub(super) fn canvas_combo(ui: &mut egui::Ui, id: &str, canvas: &mut TargetCanvas, main_vertical: bool) {
    let label = |c: &TargetCanvas| match c {
        TargetCanvas::Main => tr!("Principal", "Main"),
        TargetCanvas::Vertical => tr!("Vertical", "Vertical"),
    };
    ui.add_enabled_ui(!main_vertical, |ui| {
        combo(ui, id, canvas, &TargetCanvas::ALL, |c| label(&c).into(), 120.0);
    })
    .response
    .on_disabled_hover_text(tr!("El lienzo principal ya es vertical.", "The main canvas is already vertical."));
}

/// Settings › Stream › Multistream: the other servers sent the same stream at the same time.
pub(super) fn multistream_settings(ui: &mut egui::Ui, stream: &mut StreamConfig, show_keys: bool, main_vertical: bool) {
    group_title(ui, tr!("Multistream (destinos adicionales)", "Multistream (extra targets)"));
    ui.label(
        RichText::new(tr!(
            "Una sola codificación enviada a la vez a cada destino activado. Si uno falla, los demás siguen.",
            "One encode sent at once to every enabled target. If one fails, the others go on."
        ))
        .small()
        .color(pal().text_secondary),
    );
    let services: Vec<StreamService> = StreamService::ALL.into_iter().filter(|s| *s != StreamService::TikTokLive).collect();
    let mut remove = None;
    for (n, target) in stream.extra_targets.iter_mut().enumerate() {
        ui.add_space(4.0);
        inset_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.checkbox(&mut target.enabled, "");
                ui.add(egui::TextEdit::singleline(&mut target.name).hint_text(tr!("Nombre", "Name")).desired_width(110.0));
                let mut selected = target.service;
                combo(ui, &format!("extra service {n}"), &mut selected, &services, |s| s.label().into(), 190.0);
                if selected != target.service {
                    target.switch_service(selected);
                    target.server = selected.default_server().unwrap_or("").to_owned();
                }
                if ui.button("×").on_hover_text(tr!("Quitar destino", "Remove target")).clicked() {
                    remove = Some(n);
                }
            });
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut target.server).hint_text("rtmps://... or rtmp://...").desired_width(200.0));
                ui.add(egui::TextEdit::singleline(&mut target.key).password(!show_keys).hint_text(tr!("Clave de transmisión", "Stream Key")).desired_width(ui.available_width()));
            });
            if cfg!(windows) {
                ui.horizontal(|ui| {
                    ui.label(tr!("Lienzo", "Canvas"));
                    canvas_combo(ui, &format!("extra canvas {n}"), &mut target.canvas, main_vertical);
                });
            }
        });
    }
    if let Some(n) = remove {
        stream.extra_targets.remove(n);
    }
    ui.add_space(4.0);
    let full = stream.extra_targets.len() >= MAX_EXTRA_TARGETS;
    let add = ui.add_enabled(!full, Button::new(tr!("+ Añadir destino", "+ Add Target")));
    if full {
        add.on_disabled_hover_text(tr!("Máximo {} destinos adicionales.", "At most {} extra targets.", MAX_EXTRA_TARGETS));
    } else if add.clicked() {
        stream.add_extra_target();
    }
}

/// Puts `live` in the place of the extra target with its id, whose connection stops, or adds it.
fn put_target(extras: &mut Vec<LiveTarget>, live: LiveTarget) {
    match extras.iter_mut().find(|t| t.id == live.id) {
        Some(slot) => {
            if let Some(old) = slot.client.take() {
                thread::spawn(move || old.stop());
            }
            *slot = live;
        }
        None => extras.push(live),
    }
}

/// Why a target was not started: the session's video is HEVC or AV1, which FLV cannot carry.
pub(super) fn not_streamable() -> String {
    tr!(
        "El video de esta sesión no es H.264, que un stream necesita: detén la grabación y el búfer de repetición y vuelve a emitir.",
        "This session's video is not H.264, which a stream needs: stop the recording and the replay buffer, then go live again."
    )
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_record_starts_with_the_stream_and_stops_with_it_unless_kept() {
        assert!(auto_record_on_stream_start(true, false));
        assert!(!auto_record_on_stream_start(true, true), "a recording already running is left alone");
        assert!(!auto_record_on_stream_start(false, false));
        assert!(auto_record_stops_with_stream(true, false, true));
        assert!(!auto_record_stops_with_stream(true, true, true), "kept going when asked to");
        assert!(!auto_record_stops_with_stream(false, false, true), "a recording started by hand goes on");
        assert!(!auto_record_stops_with_stream(true, false, false), "already stopped");
    }

    #[test]
    fn stats_count_from_their_reset_and_a_new_session() {
        assert_eq!(counter_delta(150, 100), 50);
        assert_eq!(counter_delta(30, 100), 30, "a new session counts from zero again");
        assert_eq!(counter_delta(7, 0), 7);
        assert_eq!(share(0, 0), 0.0);
        assert!((share(5, 200) - 2.5).abs() < 1e-9);
        assert_eq!(time_left(3_600 * 1_000_000 / 8, 1_000_000).as_deref(), Some("1 h 00 min"));
        assert_eq!(time_left(1, 0), None);
        assert_eq!(clock_text(3_723), "01:02:03");
    }

    #[test]
    fn a_target_counts_as_healthy_until_it_fails_or_stops() {
        assert!(healthy(&StreamConnectionState::Reconnecting(2)));
        assert!(healthy(&StreamConnectionState::Connecting));
        assert!(!healthy(&StreamConnectionState::Failed("x".into())));
        assert!(!healthy(&StreamConnectionState::Stopped));
    }

    #[test]
    fn targets_follow_the_main_canvas_when_it_is_vertical() {
        assert_eq!(route(true, TargetCanvas::Vertical), TargetCanvas::Main);
        assert_eq!(route(false, TargetCanvas::Vertical), TargetCanvas::Vertical);
        assert_eq!(route(false, TargetCanvas::Main), TargetCanvas::Main);
        assert_eq!(route(true, TargetCanvas::Main), TargetCanvas::Main);
    }

    #[test]
    fn linux_has_no_second_canvas() {
        // A TikTok target (set to Vertical) on Linux, with the landscape main canvas: no vertical
        // canvas there, so it is sent the main one, as before.
        let config = Config::default();
        assert_eq!(second_canvas(false, None, &config), None);
        assert_eq!(second_canvas(false, Some(false), &config), None);
        assert_eq!(second_canvas(true, None, &config), Some((1080, 1920)));
        let mut vertical_main = Config::default();
        vertical_main.canvas = crate::scene::CanvasMode::Vertical720;
        assert_eq!(second_canvas(true, None, &vertical_main), None, "the main canvas is vertical");
        let one_canvas = second_canvas(false, None, &config).is_none();
        assert_eq!(route(one_canvas, TargetCanvas::Vertical), TargetCanvas::Main);
    }

    #[test]
    fn a_main_canvas_turned_vertical_mid_live_applies_to_the_next_session() {
        // Settings › Video › Canvas turned vertical while a live runs: the session's main canvas
        // stays landscape while it encodes, so its vertical output stays, and vertical targets
        // (retried, reconnected) are still sent it, not a 16:9 picture.
        let mut vertical_main = Config::default();
        vertical_main.canvas = crate::scene::CanvasMode::Vertical720;
        assert_eq!(second_canvas(true, Some(false), &vertical_main), Some((1080, 1920)));
        let one_canvas = second_canvas(true, Some(false), &vertical_main).is_none();
        assert_eq!(route(one_canvas, TargetCanvas::Vertical), TargetCanvas::Vertical);
        // The next session is made vertical: one canvas then.
        assert_eq!(second_canvas(true, Some(true), &vertical_main), None);
        assert_eq!(second_canvas(true, Some(true), &Config::default()), None, "a vertical session's canvas, whatever the settings say now");
    }

    #[cfg(windows)]
    #[test]
    fn vertical_targets_being_started_are_encoded_at_the_size_drawn() {
        use crate::scene::{CanvasMode, Composition};
        let mut app = super::super::tests::test_app();
        // Drawn at 720 × 1280 for targets that wait for the source's first picture; the setting
        // changed to 1080 × 1920 meanwhile (it applies when the live stops).
        app.scene_ui.pushed_vertical = Some(Composition { canvas: (720, 1280), layers: Vec::new() });
        app.config.vertical_output.size = CanvasMode::Vertical1080;
        // Released (`release_vertical_held`): no longer held, being started.
        app.stream_ui.vertical_starting = true;
        assert_eq!(app.vertical_canvas(), Some((720, 1280)));
        assert_eq!(app.vertical_encoder_settings().output, (720, 1280));
        app.stream_ui.vertical_starting = false;
        assert_eq!(app.vertical_canvas(), Some((1080, 1920)), "nothing streamed: the settings' size");
    }

    #[test]
    fn only_a_target_sent_the_main_canvas_checks_the_running_encoder() {
        // A live of vertical targets only is sent the vertical encoder, always H.264 for it: what
        // the main encoder runs with (HEVC, VBR) does not hold it up.
        assert!(!sends_main(false, &[TargetCanvas::Vertical, TargetCanvas::Vertical]));
        assert!(sends_main(false, &[TargetCanvas::Vertical, TargetCanvas::Main]));
        assert!(sends_main(true, &[TargetCanvas::Vertical]), "one canvas: the vertical target is sent the main one");
        assert!(!sends_main(false, &[]));
    }

    #[cfg(windows)]
    #[test]
    fn the_vertical_encoder_settings_follow_the_stream() {
        use crate::config::VideoCodec;
        use crate::scene::CanvasMode;
        let mut app = super::super::tests::test_app();
        app.config.stream.keyframe_interval_secs = 3;
        app.config.stream.audio_bitrate_kbps = 160;
        app.config.vertical_output.size = CanvasMode::Vertical720;
        app.config.vertical_output.bitrate_kbps = 4500;
        app.config.fps = 30;
        let s = vertical_settings(&app.config, app.config.vertical_size().unwrap(), 30, true);
        assert_eq!(s.output, (720, 1280));
        assert_eq!(s.fps, 30);
        assert_eq!(s.bitrate, 4_500_000);
        assert!(s.cbr);
        assert_eq!(s.keyframe_secs, 3);
        assert_eq!(s.video.codec, VideoCodec::H264);
        assert_eq!(s.video.encoder, app.config.video_encoder);
        assert_eq!(s.video.adapter, app.config.gpu_adapter);
        assert_eq!(s.audio_bitrate, 160_000);
        assert_eq!(s.audio_tracks, 1, "Track 1 only, with audio inputs");
        assert_eq!(vertical_settings(&app.config, (720, 1280), 30, false).audio_tracks, 0, "none without");
        // The app's own: no session (the settings' fps) and no audio inputs in the test app.
        let s = app.vertical_encoder_settings();
        assert_eq!((s.output, s.fps, s.bitrate, s.audio_tracks), ((720, 1280), 30, 4_500_000, 0));
    }

    #[test]
    fn a_failed_vertical_encoder_leaves_the_landscape_targets() {
        let targets = [(PRIMARY, TargetCanvas::Vertical), (1, TargetCanvas::Main), (2, TargetCanvas::Vertical)];
        let plan = start_targets(false, false, &targets, || Err("no hardware encoder left".to_owned()));
        assert_eq!(plan.now, vec![(1, TargetCanvas::Main)], "the landscape target still starts");
        assert_eq!(plan.failed, vec![PRIMARY, 2], "the main target too, being vertical");
        assert!(plan.waiting.is_empty());
        assert_eq!(plan.error.as_deref(), Some("no hardware encoder left"));
        assert!(!plan.vertical_started());

        // Nothing on the vertical canvas: its encoder is not even tried.
        let plan = start_targets(false, false, &[(PRIMARY, TargetCanvas::Main)], || panic!("no vertical encoder wanted"));
        assert_eq!(plan, TargetStart { now: vec![(PRIMARY, TargetCanvas::Main)], ..Default::default() });
        // The main canvas vertical: every target goes to it, and there is no second encoder.
        let plan = start_targets(true, false, &targets, || panic!("no second canvas"));
        assert_eq!(plan.now, vec![(PRIMARY, TargetCanvas::Main), (1, TargetCanvas::Main), (2, TargetCanvas::Main)]);
        // No picture yet (a session just started): the vertical targets wait, the others start.
        let plan = start_targets(false, true, &targets, || panic!("not tried before there is a canvas"));
        assert_eq!(plan.now, vec![(1, TargetCanvas::Main)]);
        assert_eq!(plan.waiting, vec![PRIMARY, 2]);
        assert_eq!(plan.error, None);
    }

    #[test]
    fn the_vertical_encoder_lives_as_long_as_the_stream() {
        // A stream joins the session a recording runs: the vertical encoder starts on it, once.
        let mut starts = 0;
        let plan = start_targets(false, false, &[(PRIMARY, TargetCanvas::Vertical), (1, TargetCanvas::Main)], || {
            starts += 1;
            Ok(())
        });
        assert_eq!(starts, 1);
        assert_eq!(plan.now, vec![(PRIMARY, TargetCanvas::Vertical), (1, TargetCanvas::Main)]);
        let mut vertical_live = plan.vertical_started();
        assert!(vertical_live);
        // A target retried meanwhile joins the encoder that runs.
        let plan = start_targets(false, false, &[(2, TargetCanvas::Vertical)], || Ok(()));
        assert_eq!(plan.now, vec![(2, TargetCanvas::Vertical)]);
        // The stream stops (the recording goes on): only the vertical encoder stops, once.
        let mut stops = 0;
        end_vertical(&mut vertical_live, || stops += 1);
        assert_eq!((stops, vertical_live), (1, false));
        end_vertical(&mut vertical_live, || stops += 1);
        assert_eq!(stops, 1, "nothing left to stop");
    }

    #[test]
    fn reset_stats_takes_the_counters_of_the_moment() {
        let mut app = super::super::tests::test_app();
        app.stream_ui.baseline = StatsBaseline { encoded: 9, lagged: 9, targets: HashMap::from([(1, (1, 1))]) };
        // Idle: nothing counted, nothing to count from.
        assert_eq!(app.current_counters(), StatsBaseline::default());
        assert!(app.target_rows().is_empty());
    }
}
