//! Screen and window capture: Windows Graphics Capture, and Desktop Duplication for screens and
//! for a window that fills its screen while Windows Graphics Capture sends nothing.

use std::error::Error;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl};
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings, MinimumUpdateIntervalSettings,
    SecondaryWindowSettings, Settings,
};
use windows::System::DispatcherQueueController;
use windows::Win32::Foundation::{CloseHandle, E_INVALIDARG, HWND, LPARAM, RECT, TRUE, WPARAM};
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_UNSUPPORTED;
use windows::Win32::System::Threading::{GetCurrentThreadId, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
use windows::Win32::System::WinRT::{CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT, DispatcherQueueOptions};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EnumChildWindows, GW_HWNDPREV, GW_OWNER, GWL_EXSTYLE, GetClassNameW, GetMessageW, GetWindow, GetWindowLongPtrW,
    GetWindowRect, IsIconic, IsWindow, IsWindowVisible, KillTimer, MSG, PM_REMOVE, PeekMessageW, PostQuitMessage, PostThreadMessageW,
    SetTimer, TranslateMessage, WM_QUIT, WM_TIMER, WS_EX_LAYERED, WS_EX_TRANSPARENT,
};
use windows_capture::d3d11::create_d3d_device;
use windows_future::AsyncActionCompletedHandler;
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromWindow};
use windows::Win32::Graphics::Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D};
use windows::core::{BOOL, Interface};
use windows_capture::window::Window;

use super::compositor::{FRAME_BLEND_MAX_FPS, PreviewRead, Stage};
use super::duplication::{Duplication, OnFrame, Screen, device_for};
use super::encoder::{Encoder, EncoderSettings, Outputs};
use crate::camera::{CameraFrame, Place};
use crate::media::Clock;
use crate::capture::{AudioApp, CanvasSetup, PREVIEW_DEFAULT_WIDTH, PreviewFrame, RecordConfig, SessionOptions, Source, SourceId, VerticalSetup};
use crate::i18n::tr;
use crate::scene::{Composition, MotionBlurMode};

type BoxError = Box<dyn Error + Send + Sync>;
type Size = (u32, u32);

/// Lists capturable monitors and top-level windows (excluding our own).
pub fn list_sources() -> Vec<Source> {
    let mut out = Vec::new();
    for (i, m) in Monitor::enumerate().unwrap_or_default().into_iter().enumerate() {
        let (w, h) = (m.width().unwrap_or(0), m.height().unwrap_or(0));
        let name = m.device_string().unwrap_or_default();
        out.push(Source {
            id: SourceId::Monitor(m.as_raw_hmonitor() as isize),
            label: tr!("Pantalla {} ({}×{}) {}", "Display {} ({}×{}) {}", i + 1, w, h, name).trim_end().to_string(),
        });
    }
    // The main screen first: it is the one picked when no source was saved. Its number stays,
    // so that a saved choice still finds its screen.
    let primary = Monitor::primary().ok().map(|m| SourceId::Monitor(m.as_raw_hmonitor() as isize));
    if let Some(i) = out.iter().position(|s| Some(s.id) == primary) {
        out[..=i].rotate_right(1);
    }
    let own_pid = std::process::id();
    for w in Window::enumerate().unwrap_or_default() {
        let Ok(title) = w.title() else { continue };
        if title.trim().is_empty() || w.process_id().ok() == Some(own_pid) || cloaked(&w) {
            continue;
        }
        // app.rs finds a saved window again by the executable after the last " — ".
        let process = w.process_id().ok().and_then(process_exe).unwrap_or_default();
        out.push(Source { id: SourceId::Window(w.as_raw_hwnd() as isize), label: format!("{title} — {process}") });
    }
    out
}

/// The canvas of a scene without a screen to take its size from: the main screen's, or 1080p.
pub fn default_canvas() -> (u32, u32) {
    Monitor::primary()
        .ok()
        .and_then(|m| Some(((m.width().ok()? & !1).max(2), (m.height().ok()? & !1).max(2))))
        .filter(|&size| crate::scene::encodable(size))
        .unwrap_or((1920, 1080))
}

/// Whether the window is still open.
pub fn window_open(hwnd: isize) -> bool {
    unsafe { IsWindow(Some(HWND(hwnd as *mut _))) }.as_bool()
}

/// Applications with a visible window (one entry per executable), excluding livox.
pub fn list_audio_apps() -> Vec<AudioApp> {
    let own_pid = std::process::id();
    let mut apps: Vec<AudioApp> = Vec::new();
    for w in Window::enumerate().unwrap_or_default() {
        let (Ok(title), Ok(pid)) = (w.title(), w.process_id()) else { continue };
        let Some(exe) = process_exe(pid) else { continue };
        if title.trim().is_empty() || pid == own_pid || cloaked(&w) {
            continue;
        }
        let Some((pid, exe)) = app_process(pid, exe, &children(&w)) else { continue };
        if apps.iter().any(|a| a.exe.eq_ignore_ascii_case(&exe)) {
            continue;
        }
        apps.push(AudioApp { pid, exe, title });
    }
    apps.sort_by_key(|a| a.exe.to_lowercase());
    apps
}

/// The executable's file name of process `pid`, as `game.exe`. Asks only for what any process may
/// be asked: reading its modules is refused for a game behind an anti-cheat and for one run as
/// administrator, which left them out of the audio list.
fn process_exe(pid: u32) -> Option<String> {
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut path = [0u16; 1024];
    let mut len = path.len() as u32;
    let read = unsafe { QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, windows::core::PWSTR(path.as_mut_ptr()), &mut len) };
    let _ = unsafe { CloseHandle(process) };
    read.ok()?;
    let path = std::path::PathBuf::from(String::from_utf16_lossy(&path[..len as usize]));
    Some(path.file_name()?.to_string_lossy().into_owned())
}

/// A window the desktop hides while it is still "visible": a suspended Store app, one on another
/// virtual desktop. Capturing it gives no picture.
fn cloaked(window: &Window) -> bool {
    let mut cloaked = 0u32;
    let hwnd = HWND(window.as_raw_hwnd());
    let read = unsafe { DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&raw mut cloaked).cast(), size_of::<u32>() as u32) };
    read.is_ok() && cloaked != 0
}

/// What a session is set up to make, fixed when it starts.
struct Setup {
    record: Option<RecordConfig>,
    canvas: CanvasSetup,
    fps: u32,
}

/// The vertical canvas beside the main one: its stage, its encoder while a stream uses it, and
/// where that encoder's packets go.
struct VerticalOutputState {
    stage: Arc<Stage>,
    /// The main stage it was made beside: made again beside a new one.
    beside: std::sync::Weak<Stage>,
    encoder: Option<Encoder>,
    outputs: Arc<Mutex<Outputs>>,
}

/// State shared between the capture thread, the audio mixer and the UI.
pub struct Shared {
    pub preview: Mutex<Option<PreviewFrame>>,
    /// Width in screen pixels the preview is drawn at; frames are scaled down to it, not further.
    pub preview_width: AtomicUsize,
    /// Set while the window is not shown (minimized, or covered where the system says so):
    /// nothing would draw the preview, so no preview pictures are made.
    pub preview_hidden: AtomicBool,
    pub frames: AtomicU64,
    /// Drives video and audio timestamps. A pause leaves it running: only the file leaves it out.
    pub clock: Arc<Clock>,
    /// Set once the encoder is pulling samples and the clock has started.
    pub encoder_ready: Arc<AtomicBool>,
    /// Frames (samples per channel) of the mixer's PCM handed on so far: where the next block
    /// starts on the clock, for an encoder that joins later.
    audio_frames: AtomicU64,
    pub encoder: Mutex<Option<Encoder>>,
    /// The recording file and replay buffer; they can be turned on before the encoder exists.
    pub outputs: Arc<Mutex<Outputs>>,
    /// Canvas size and encoded size, known once the encoder exists.
    pub sizes: Mutex<Option<(Size, Size)>>,
    /// The size the recording was set up for, known once the encoder exists.
    pub recorded_area: Mutex<Option<(u32, u32)>>,
    /// The size of the capture's pictures, once one has arrived.
    capture_size: Mutex<Option<Size>>,
    /// The canvas and its compositor, once there is something to draw.
    stage: Mutex<Option<Arc<Stage>>>,
    /// What to draw, for a stage made later too.
    composition: Mutex<Composition>,
    /// The newest webcam picture while there is no stage yet.
    camera: Mutex<Option<CameraFrame>>,
    /// The vertical canvas asked for (`set_vertical`), with what to draw on it: kept until the
    /// main stage exists, and for a vertical stage made again with it.
    vertical_setup: Mutex<Option<VerticalSetup>>,
    /// The vertical canvas, made on the main stage's device. Locked after `vertical_setup`, and
    /// never while `stage` is held.
    vertical: Mutex<Option<VerticalOutputState>>,
    /// The preview shows the vertical canvas (when there is one).
    preview_vertical: AtomicBool,
    setup: Setup,
    repaint: Option<eframe::egui::Context>,
}

impl Shared {
    fn new(repaint: Option<eframe::egui::Context>, setup: Setup, composition: Composition) -> Self {
        Self {
            preview: Mutex::new(None),
            preview_width: AtomicUsize::new(PREVIEW_DEFAULT_WIDTH),
            preview_hidden: AtomicBool::new(false),
            frames: AtomicU64::new(0),
            clock: Arc::new(Clock::new()),
            encoder_ready: Arc::new(AtomicBool::new(false)),
            audio_frames: AtomicU64::new(0),
            encoder: Mutex::new(None),
            outputs: Arc::default(),
            sizes: Mutex::new(None),
            recorded_area: Mutex::new(None),
            capture_size: Mutex::new(None),
            stage: Mutex::new(None),
            composition: Mutex::new(composition),
            camera: Mutex::new(None),
            vertical_setup: Mutex::new(None),
            vertical: Mutex::new(None),
            preview_vertical: AtomicBool::new(false),
            setup,
            repaint,
        }
    }

    /// The stage, made on `device` for a `capture`-sized picture if there is none yet, or made
    /// again while nothing records when the canvas should now be another size (a region chosen).
    fn stage_for(&self, device: &ID3D11Device, capture: Option<Size>) -> Result<Arc<Stage>, String> {
        let stage = self.main_stage_for(device, capture)?;
        // A vertical canvas asked for before there was a main one is made now, beside it. One
        // that cannot be made leaves the main canvas going (starting its encoder says so).
        self.make_vertical(&stage);
        Ok(stage)
    }

    fn main_stage_for(&self, device: &ID3D11Device, capture: Option<Size>) -> Result<Arc<Stage>, String> {
        let composition = self.composition.lock().unwrap().clone();
        let wanted = match (self.setup.canvas, capture) {
            (CanvasSetup::Fixed { size, .. }, _) => size,
            (CanvasSetup::FromSource, Some(size)) => composition.landscape_canvas(size),
            (CanvasSetup::FromSource, None) => default_canvas(),
        };
        let mut stage = self.stage.lock().unwrap();
        if let Some(s) = stage.as_ref()
            && (s.size == wanted || self.encoder.lock().unwrap().is_some())
        {
            return Ok(s.clone());
        }
        // A graphics card chosen in Settings (a laptop's dedicated one, for its encoder): the
        // canvas is drawn there, and capture pictures cross over to it (`Bridge`). One that is no
        // longer there leaves it on the capture's card.
        let chosen = self.setup.record.as_ref().and_then(|r| r.video.adapter).and_then(|luid| super::duplication::device_on(luid).ok());
        let device = match &chosen {
            Some((device, context)) => {
                if let Ok(mt) = context.cast::<ID3D11Multithread>() {
                    let _ = unsafe { mt.SetMultithreadProtected(true) };
                }
                device
            }
            None => device,
        };
        let made = Arc::new(Stage::new(device, wanted)?);
        // A session that records (or streams, or keeps a replay) shows "only while recording"
        // motion blur.
        made.set_output_active(self.setup.record.is_some());
        made.set_composition(composition.on_canvas(wanted));
        if let Some(frame) = self.camera.lock().unwrap().take() {
            made.push_camera(&frame);
        }
        *stage = Some(made.clone());
        Ok(made)
    }

    /// Whether the capture should hand on every picture, not only the recording's frame rate:
    /// Frame Blend motion blur averages the pictures in between.
    fn wants_unthrottled(&self) -> bool {
        self.composition.lock().unwrap().motion_blur().is_some_and(|m| m.mode == MotionBlurMode::FrameBlend && m.active(self.setup.record.is_some()))
    }

    /// The encoder of `stage`'s canvas, made now if the session records and has none yet.
    fn encoder_for(&self, stage: &Arc<Stage>) -> Result<(), String> {
        let Some(rec) = &self.setup.record else { return Ok(()) };
        // Made outside the lock: the mixer and the webcam take it often, and starting the
        // hardware encoder can take a moment.
        if self.encoder.lock().unwrap().is_some() {
            return Ok(());
        }
        let input = stage.size;
        let output = match self.setup.canvas {
            CanvasSetup::Fixed { scale: false, .. } => input,
            _ => rec.resolution.apply(input),
        };
        let fps = self.setup.fps.max(1);
        let created = Encoder::new(
            stage.clone(),
            EncoderSettings {
                output,
                fps,
                bitrate: rec.video_bitrate(output, fps),
                cbr: rec.cbr,
                keyframe_secs: rec.keyframe_secs,
                audio_tracks: if rec.audio { rec.audio_tracks.clamp(1, crate::audio::TRACKS) } else { 0 },
                audio_bitrate: rec.audio_bitrate,
                video: rec.video.clone(),
            },
            self.clock.clone(),
            self.encoder_ready.clone(),
            self.outputs.clone(),
        )?;
        *self.encoder.lock().unwrap() = Some(created);
        *self.sizes.lock().unwrap() = Some((input, output));
        *self.recorded_area.lock().unwrap() = Some(input);
        Ok(())
    }

    /// A webcam picture, for the canvas.
    pub fn push_camera(&self, frame: &CameraFrame) {
        let stage = self.stage.lock().unwrap().clone();
        match stage {
            Some(stage) => stage.push_camera(frame),
            None => *self.camera.lock().unwrap() = Some(CameraFrame { width: frame.width, height: frame.height, bgra: frame.bgra.clone() }),
        }
        if let Some(vertical) = self.vertical_stage() {
            vertical.push_camera(frame);
        }
    }

    /// The camera stopped: its last picture goes at once.
    pub fn clear_camera(&self) {
        *self.camera.lock().unwrap() = None;
        for stage in self.stages() {
            stage.clear_camera();
        }
    }

    /// The capture stopped (another source, or none): its last picture goes from every canvas.
    fn clear_capture(&self) {
        for stage in self.stages() {
            stage.clear_capture();
        }
    }

    /// The main stage and the vertical one, those that exist.
    fn stages(&self) -> Vec<Arc<Stage>> {
        let main = self.stage.lock().unwrap().clone();
        main.into_iter().chain(self.vertical_stage()).collect()
    }

    /// The vertical canvas, while there is one.
    fn vertical_stage(&self) -> Option<Arc<Stage>> {
        self.vertical.lock().unwrap().as_ref().map(|v| v.stage.clone())
    }

    /// Draws a vertical canvas beside the main one from now on (made at once if the main one
    /// exists, else with it), or none: its encoder stops and its stage goes. Asked for again at
    /// another size, it is made again (its encoder stopped); at the same size it only takes the
    /// new composition.
    pub fn set_vertical(&self, setup: Option<VerticalSetup>) {
        let main = self.stage.lock().unwrap().clone();
        let (kept, dropped) = {
            let mut wanted = self.vertical_setup.lock().unwrap();
            let mut vertical = self.vertical.lock().unwrap();
            let kept = match (&setup, vertical.as_ref()) {
                (Some(new), Some(v)) if v.stage.size == new.size => Some((v.stage.clone(), new.composition.clone().on_canvas(new.size))),
                _ => None,
            };
            let dropped = if kept.is_none() { vertical.take() } else { None };
            *wanted = setup;
            (kept, dropped)
        };
        if let Some((stage, composition)) = kept {
            stage.set_composition(composition);
        }
        // Its encoder is stopped outside the locks: the mixer and the capture take them.
        if let Some(old) = dropped {
            Self::stop_encoder_of(old);
        }
        if let Some(main) = main {
            self.make_vertical(&main);
        }
    }

    /// Makes the vertical stage on `main`'s device, showing its pictures, if one is asked for and
    /// there is none yet, or made again if `main` is a new main stage (a region chosen while
    /// nothing records). One whose encoder runs is kept: the main stage is not made again then
    /// in a recording session, and pictures still reach it from another device.
    fn make_vertical(&self, main: &Arc<Stage>) {
        let mut wanted = self.vertical_setup.lock().unwrap();
        let Some(setup) = wanted.as_ref() else { return };
        let mut vertical = self.vertical.lock().unwrap();
        if let Some(v) = vertical.as_ref()
            && (std::ptr::eq(v.beside.as_ptr(), Arc::as_ptr(main)) || v.encoder.is_some())
        {
            return;
        }
        match Stage::new(&main.device, setup.size) {
            Ok(stage) => {
                stage.set_composition(setup.composition.clone().on_canvas(setup.size));
                // The picture of now at once, not black until the screen next changes.
                stage.copy_pictures(main);
                let outputs = vertical.take().map(|v| v.outputs).unwrap_or_default();
                *vertical = Some(VerticalOutputState { stage: Arc::new(stage), beside: Arc::downgrade(main), encoder: None, outputs });
            }
            // Not tried again with every picture: starting its encoder says there is none.
            Err(_) => {
                *wanted = None;
                *vertical = None;
            }
        }
    }

    /// What to draw on the vertical canvas from now on, faded into over `fade` if given.
    fn set_vertical_composition(&self, composition: Composition, fade: Option<Duration>) {
        if let Some(setup) = self.vertical_setup.lock().unwrap().as_mut() {
            setup.composition = composition.clone();
        }
        if let Some(stage) = self.vertical_stage() {
            if let Some(duration) = fade {
                stage.start_fade(duration);
            }
            stage.set_composition(composition.on_canvas(stage.size));
        }
    }

    /// Starts the vertical canvas's encoder, on the session's running clock; one already running
    /// goes on.
    fn start_vertical_encoder(&self, settings: EncoderSettings) -> Result<(), String> {
        if self.vertical_canvas_pending() {
            return Err(self.no_vertical_canvas());
        }
        let found = self.vertical.lock().unwrap().as_ref().map(|v| (v.stage.clone(), v.outputs.clone(), v.encoder.is_some()));
        let (stage, outputs) = match found {
            Some((_, _, true)) => return Ok(()),
            Some((stage, outputs, false)) => (stage, outputs),
            None => return Err(self.no_vertical_canvas()),
        };
        // Made outside the lock, as the main one: starting a hardware encoder can take a moment.
        let encoder = Encoder::new(stage.clone(), settings, self.clock.clone(), self.encoder_ready.clone(), outputs)?;
        let mut vertical = self.vertical.lock().unwrap();
        let remade = match vertical.as_mut() {
            Some(v) if Arc::ptr_eq(&v.stage, &stage) && v.encoder.is_none() => {
                v.encoder = Some(encoder);
                drop(vertical);
                // Motion blur "only while recording" shows on it now.
                stage.set_output_active(true);
                return Ok(());
            }
            // Started meanwhile elsewhere: that one goes on.
            Some(v) if Arc::ptr_eq(&v.stage, &stage) => return Ok(()),
            // Made again meanwhile (another size), or gone.
            other => other.is_some(),
        };
        drop(vertical);
        Err(if remade {
            tr!("el lienzo vertical cambió mientras se iniciaba su codificador", "the vertical canvas changed while its encoder started").to_owned()
        } else {
            self.no_vertical_canvas()
        })
    }

    /// Why there is no vertical canvas to encode: no picture yet to make it beside, or it could
    /// not be made.
    fn no_vertical_canvas(&self) -> String {
        if self.vertical_canvas_pending() {
            tr!("todavía no hay imagen de la fuente", "there is no image from the source yet").to_owned()
        } else {
            tr!("no se pudo crear el lienzo vertical", "the vertical canvas could not be made").to_owned()
        }
    }

    /// Whether a vertical canvas is asked for and waits for the main one (no picture yet), or,
    /// in a session that records, for the main encoder to run: the vertical encoder joins the
    /// clock the main one starts, never starts it (the main encoder's picture would then start
    /// late against its sound).
    fn vertical_canvas_pending(&self) -> bool {
        let main_starting = self.setup.record.is_some() && !(self.encoder_ready.load(Ordering::Acquire) && self.encoder.lock().unwrap().is_some());
        let wanted = self.vertical_setup.lock().unwrap();
        wanted.is_some() && (main_starting || self.vertical.lock().unwrap().is_none())
    }

    /// Stops the vertical canvas's encoder, if it runs; its streams are let go.
    fn stop_vertical_encoder(&self) {
        let stopped = self.vertical.lock().unwrap().as_mut().and_then(|v| v.encoder.take().map(|encoder| (encoder, v.stage.clone(), v.outputs.clone())));
        if let Some((encoder, stage, outputs)) = stopped {
            stage.set_output_active(false);
            let _ = encoder.finish();
            outputs.lock().unwrap().clear_streams();
        }
    }

    fn stop_encoder_of(state: VerticalOutputState) {
        if let Some(encoder) = state.encoder {
            let _ = encoder.finish();
        }
        state.outputs.lock().unwrap().clear_streams();
    }

    /// Where the vertical encoder's packets go, while it runs.
    fn vertical_outputs(&self) -> Option<Arc<Mutex<Outputs>>> {
        self.vertical.lock().unwrap().as_ref().filter(|v| v.encoder.is_some()).map(|v| v.outputs.clone())
    }

    /// The mixer's PCM, a block per track: all of it to the main encoder, Track 1 to the
    /// vertical one.
    /// Each block is timed by where it starts in the mixer's PCM (which follows the clock from
    /// its start), so a vertical encoder joining later has its sound in step with its picture.
    pub fn push_audio(&self, pcm: Vec<Vec<u8>>) {
        let frames = pcm.first().map_or(0, |track| (track.len() / (crate::audio::CHANNELS * 2)) as u64);
        let at = self.audio_frames.fetch_add(frames, Ordering::Relaxed);
        if let Some(track) = pcm.first()
            && let Some(encoder) = self.vertical.lock().unwrap().as_ref().and_then(|v| v.encoder.as_ref())
        {
            encoder.push_audio(at, vec![track.clone()]);
        }
        if let Some(encoder) = self.encoder.lock().unwrap().as_ref() {
            encoder.push_audio(at, pcm);
        }
    }
}

struct Flags {
    shared: Arc<Shared>,
}

/// What is done with each captured picture, whichever way it was captured: it goes to the stage.
struct Sink {
    flags: Flags,
}

/// Windows Graphics Capture's side of a capture.
struct Handler(Sink);

impl GraphicsCaptureApiHandler for Handler {
    type Flags = Flags;
    type Error = BoxError;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self(Sink::new(ctx.flags)))
    }

    fn on_frame_arrived(&mut self, frame: &mut Frame, _control: InternalCaptureControl) -> Result<(), Self::Error> {
        self.0.frame(frame.device(), frame.device_context(), frame.as_raw_texture())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        self.0.ended();
        Ok(())
    }
}

/// Window Capture, on a thread and a graphics device of its own: Windows Graphics Capture of the
/// window, and of the screen the window fills while it fills it. Windows Graphics Capture shows a
/// game in exclusive full screen (an OpenGL game such as Minecraft Java) as one frozen picture,
/// and while it runs, a duplication of that screen keeps being taken away; so it is stopped
/// meanwhile. Both use the same device, so a recording goes on through the same encoder.
struct WindowCapture {
    stop: Arc<AtomicBool>,
    /// The thread's id, to wake its message loop.
    thread_id: u32,
    thread: Option<JoinHandle<Result<(), String>>>,
}

/// What a window capture needs besides the window.
struct WindowOptions {
    fps: u32,
    cursor: bool,
    interval: MinimumUpdateIntervalSettings,
}

impl WindowCapture {
    fn start(window: isize, options: WindowOptions, flags: Flags) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let (started, is_started) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("window-capture".into())
            .spawn({
                let stop = stop.clone();
                move || capture_window(HWND(window as *mut _), &options, Sink::new(flags), &stop, started)
            })
            .map_err(|e| e.to_string())?;
        match is_started.recv() {
            Ok(thread_id) => Ok(Self { stop, thread_id, thread: Some(thread) }),
            Err(_) => match thread.join() {
                Ok(Err(e)) => Err(e),
                // The window closed first: the capture has ended, as when it closes later.
                Ok(Ok(())) => Ok(Self { stop, thread_id: 0, thread: None }),
                Err(_) => Err("window capture crashed".into()),
            },
        }
    }

    fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Stops the thread and returns the error it ended with, if any.
    fn stop(mut self) -> Result<(), String> {
        self.end()
    }

    fn end(&mut self) -> Result<(), String> {
        self.stop.store(true, Ordering::Release);
        let Some(thread) = self.thread.take() else { return Ok(()) };
        // Only while the thread is there: once it ends, its id can be given to another thread.
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM::default(), LPARAM::default()) };
        thread.join().unwrap_or_else(|_| Err("window capture crashed".into()))
    }
}

impl Drop for WindowCapture {
    fn drop(&mut self) {
        let _ = self.end();
    }
}

/// A screen that could not be duplicated on the window capture's device, and until when it is
/// not tried again (never, if this graphics card cannot duplicate it).
type NoDuplication = Option<(isize, Option<Instant>)>;

/// The window capture's thread. Sends its id on `started` once capturing.
fn capture_window(window: HWND, options: &WindowOptions, sink: Sink, stop: &AtomicBool, started: mpsc::Sender<u32>) -> Result<(), String> {
    super::sys::init_com();
    // Windows Graphics Capture hands its pictures over through this thread's dispatcher queue.
    let queue = DispatcherQueueOptions {
        dwSize: size_of::<DispatcherQueueOptions>() as u32,
        threadType: DQTYPE_THREAD_CURRENT,
        apartmentType: DQTAT_COM_NONE,
    };
    let controller = unsafe { CreateDispatcherQueueController(queue) }.map_err(|e| e.to_string())?;
    // On the graphics card of the window's screen, which can duplicate it (a laptop with two).
    let monitor = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) };
    let (device, context) = match device_for(monitor.0 as isize) {
        Ok(d) => d,
        Err(_) => create_d3d_device().map_err(|e| e.to_string())?,
    };
    // The encoder, the screenshot and the window use the device from other threads.
    let _ = unsafe { context.cast::<ID3D11Multithread>().map_err(|e| e.to_string())?.SetMultithreadProtected(true) };
    let thread_id = unsafe { GetCurrentThreadId() };
    let handler = Arc::new(parking_lot::Mutex::new(Handler(sink)));
    // A picture that could not be recorded ends the capture; a duplication that fails does not.
    let unusable = Arc::new(Mutex::new(None));
    let mut on_frame: OnFrame = Box::new({
        let (handler, unusable) = (handler.clone(), unusable.clone());
        move |device: &_, context: &_, texture: &_| {
            let used = handler.lock().0.frame(device, context, texture);
            if let Err(e) = &used {
                *unusable.lock().unwrap() = Some(e.to_string());
            }
            used
        }
    });
    // Looks four times a second whether the window fills its screen.
    let timer = unsafe { SetTimer(None, 0, 250, None) };
    let mut started = Some(started);
    let mut no_duplication: NoDuplication = None;
    let result = loop {
        if stop.load(Ordering::Acquire) {
            break Ok(());
        }
        if let Some(monitor) = fills_screen(window).filter(|&m| may_duplicate(no_duplication, m)) {
            match Screen::open_on(monitor, &device) {
                Ok(screen) => {
                    if let Some(s) = started.take() {
                        let _ = s.send(thread_id);
                    }
                    // Until the window no longer fills it (Alt+Tab, a window again) or it closes.
                    let ran = screen.run(options.fps, options.cursor, stop, &mut || fills_screen(window) == Some(monitor), &mut on_frame);
                    if let Some(e) = unusable.lock().unwrap().take() {
                        break Err(e);
                    }
                    // The screen could not be duplicated after all: the window's capture goes on.
                    if ran.is_err() {
                        no_duplication = Some((monitor, None));
                    }
                    continue;
                }
                // Another graphics card's screen: not again. Anything else (the screen changing
                // mode, a rotated screen) is tried again later.
                Err(e) => {
                    let wait = if e.code() == DXGI_ERROR_UNSUPPORTED { 10 } else { 2 };
                    let again = (e.code() != E_INVALIDARG).then(|| Instant::now() + Duration::from_secs(wait));
                    no_duplication = Some((monitor, again));
                }
            }
        }
        if !window_open(window.0 as isize) {
            handler.lock().0.ended();
            break Ok(());
        }
        let failed = Arc::new(parking_lot::Mutex::new(None));
        let capture = match capture_with_border(window, options, &device, &context, &handler, thread_id, &failed) {
            Ok(c) => c,
            // Closing: it ends as when it closes during the capture.
            Err(_) if !window_open(window.0 as isize) || unsafe { !IsWindowVisible(window).as_bool() } => {
                handler.lock().0.ended();
                break Ok(());
            }
            Err(e) => break Err(e),
        };
        if let Some(s) = started.take() {
            let _ = s.send(thread_id);
        }
        let fills = pump(|| fills_screen(window).is_some_and(|m| may_duplicate(no_duplication, m)));
        // Set when Windows stopped the capture (the window closed) or a picture could not be used.
        let ended = capture.halt_handle().load(Ordering::Relaxed);
        capture.stop_capture();
        if let Some(e) = failed.lock().take() {
            break Err(e.to_string());
        }
        // Stopped by Windows while the window is still open and fills its screen: duplicated.
        if ended && !fills && fills_screen(window).is_none_or(|m| !may_duplicate(no_duplication, m)) {
            break Ok(());
        }
    };
    unsafe {
        let _ = KillTimer(None, timer);
    }
    shut_down(&controller);
    result
}

/// Whether a duplication of `monitor` may be tried.
fn may_duplicate(no_duplication: NoDuplication, monitor: isize) -> bool {
    match no_duplication {
        Some((m, until)) if m == monitor => until.is_some_and(|t| Instant::now() >= t),
        _ => true,
    }
}

/// Starts Windows Graphics Capture of `window` on `device`, without the yellow border where that
/// can be asked for (Windows 11).
fn capture_with_border(
    window: HWND,
    options: &WindowOptions,
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    handler: &Arc<parking_lot::Mutex<Handler>>,
    thread_id: u32,
    failed: &Arc<parking_lot::Mutex<Option<BoxError>>>,
) -> Result<GraphicsCaptureApi, String> {
    let cursor = if options.cursor { CursorCaptureSettings::WithCursor } else { CursorCaptureSettings::WithoutCursor };
    let start = |border| -> Result<GraphicsCaptureApi, String> {
        let item = Window::from_raw_hwnd(window.0).try_into().map_err(|e: windows::core::Error| e.to_string())?;
        let mut capture = GraphicsCaptureApi::new(
            device.clone(),
            context.clone(),
            item,
            handler.clone(),
            cursor,
            border,
            SecondaryWindowSettings::Default,
            options.interval,
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            thread_id,
            failed.clone(),
        )
        .map_err(|e| e.to_string())?;
        capture.start_capture().map_err(|e| e.to_string())?;
        Ok(capture)
    };
    start(DrawBorderSettings::WithoutBorder).or_else(|_| start(DrawBorderSettings::Default))
}

/// Handles the thread's messages until it is told to quit (false: the window closed, a picture
/// could not be used, or the capture is stopped) or, looking on the timer, `fills` says yes twice
/// in a row (true): not while a window grows from the taskbar to full screen.
fn pump(fills: impl Fn() -> bool) -> bool {
    let mut message = MSG::default();
    let mut looks = 0;
    loop {
        match unsafe { GetMessageW(&mut message, None, 0, 0) }.0 {
            -1 | 0 => return false,
            _ if message.message == WM_TIMER && message.hwnd.is_invalid() => {
                looks = if fills() { looks + 1 } else { 0 };
                if looks == 2 {
                    return true;
                }
            }
            _ => unsafe {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            },
        }
    }
}

/// Ends the dispatcher queue: it runs what it still has, on this thread, then quits.
fn shut_down(controller: &DispatcherQueueController) {
    let mut message = MSG::default();
    // A quit already asked for would end the wait below at once.
    while unsafe { PeekMessageW(&mut message, None, WM_QUIT, WM_QUIT, PM_REMOVE) }.as_bool() {}
    let Ok(done) = controller.ShutdownQueueAsync() else { return };
    let quit = AsyncActionCompletedHandler::new(|_, _| {
        unsafe { PostQuitMessage(0) };
        Ok(())
    });
    if done.SetCompleted(&quit).is_ok() {
        while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
            unsafe {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }
}

/// The screen `window` fills, if it covers exactly all of it and nothing else shows there, as a
/// game in full screen: a picture of that screen is then a picture of the window. A maximized
/// window reaches past the screen's edges, so it is not one.
fn fills_screen(window: HWND) -> Option<isize> {
    unsafe {
        if !shown(window) {
            return None;
        }
        let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONULL);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if monitor.is_invalid() || !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        let mut rect = RECT::default();
        GetWindowRect(window, &mut rect).ok()?;
        if rect != info.rcMonitor {
            return None;
        }
        // Every window above it that shows on that screen would be in the picture, except the
        // window's own (its dialogs) and click-through overlays drawn over games (Steam's,
        // Discord's, the graphics card's), which show on the screen too.
        let mut above = GetWindow(window, GW_HWNDPREV);
        while let Ok(other) = above {
            if shown(other) && !owned_by(other, window) && !click_through(other) {
                let mut r = RECT::default();
                if GetWindowRect(other, &mut r).is_ok() && r.left < rect.right && r.right > rect.left && r.top < rect.bottom && r.bottom > rect.top {
                    return None;
                }
            }
            above = GetWindow(other, GW_HWNDPREV);
        }
        Some(monitor.0 as isize)
    }
}

/// Whether a window is drawn on the desktop: visible, not minimized, not hidden by the desktop.
fn shown(window: HWND) -> bool {
    unsafe { IsWindowVisible(window).as_bool() && !IsIconic(window).as_bool() && !cloaked(&Window::from_raw_hwnd(window.0)) }
}

/// Whether `other` belongs to `window` (its owner, or its owner's owner...).
fn owned_by(other: HWND, window: HWND) -> bool {
    let mut owner = unsafe { GetWindow(other, GW_OWNER) };
    for _ in 0..8 {
        match owner {
            Ok(o) if o == window => return true,
            Ok(o) => owner = unsafe { GetWindow(o, GW_OWNER) },
            Err(_) => return false,
        }
    }
    false
}

/// A window that clicks go through, as overlays drawn over games are.
fn click_through(window: HWND) -> bool {
    let style = unsafe { GetWindowLongPtrW(window, GWL_EXSTYLE) } as u32;
    style & WS_EX_TRANSPARENT.0 != 0 && style & WS_EX_LAYERED.0 != 0
}

impl Sink {
    fn new(flags: Flags) -> Self {
        Self { flags }
    }

    /// Hands a captured picture to the stage, making the stage and the encoder with the first one.
    fn frame(&mut self, device: &ID3D11Device, context: &ID3D11DeviceContext, texture: &ID3D11Texture2D) -> Result<(), BoxError> {
        let shared = self.flags.shared.clone();
        shared.frames.fetch_add(1, Ordering::Relaxed);
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        let size = (desc.Width, desc.Height);
        *shared.capture_size.lock().unwrap() = Some(size);
        let stage = shared.stage_for(device, Some(size))?;
        // A picture that could not be copied over (a lost device) is skipped: the next one may be.
        let _ = stage.push_capture(device, context, texture);
        if let Some(vertical) = shared.vertical_stage() {
            let _ = vertical.push_capture(device, context, texture);
        }
        shared.encoder_for(&stage)?;
        Ok(())
    }

    /// The capture ended: the window notices on its next look.
    fn ended(&self) {
        if let Some(ctx) = &self.flags.shared.repaint {
            ctx.request_repaint();
        }
    }
}

/// Sleeps precisely: a high-resolution waitable timer (Windows 10 1803 and later) wakes within a
/// fraction of a millisecond, where `thread::sleep` can overshoot by up to 15.6 ms, which made the
/// preview's frames uneven.
struct PreciseSleep(Option<windows::Win32::Foundation::HANDLE>);

impl PreciseSleep {
    fn new() -> Self {
        use windows::Win32::System::Threading::{CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, TIMER_ALL_ACCESS};
        Self(unsafe { CreateWaitableTimerExW(None, windows::core::PCWSTR::null(), CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0) }.ok())
    }

    fn sleep(&self, time: Duration) {
        use windows::Win32::System::Threading::{INFINITE, SetWaitableTimer, WaitForSingleObject};
        if time.is_zero() {
            return;
        }
        if let Some(timer) = self.0 {
            // Negative: relative, in 100 ns units.
            let due = -((time.as_nanos() / 100).max(1) as i64);
            if unsafe { SetWaitableTimer(timer, &due, 0, None, None, false) }.is_ok() {
                unsafe { WaitForSingleObject(timer, INFINITE) };
                return;
            }
        }
        thread::sleep(time);
    }
}

impl Drop for PreciseSleep {
    fn drop(&mut self) {
        if let Some(timer) = self.0.take() {
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(timer) };
        }
    }
}

/// The next preview's deadline after one due at `deadline` was made at `now`: one interval on,
/// without drifting; from now if the preview fell behind (nothing to show for a while).
fn next_deadline(deadline: Instant, now: Instant, interval: Duration) -> Instant {
    let next = deadline + interval;
    if next < now { now + interval } else { next }
}

/// Makes the preview pictures from the canvas, at most one per `interval`, until `stop`: what the
/// preview shows is what is recorded, layers and all. It waits for the stage to say something
/// changed (a new capture picture, a layer moved…) instead of polling, so it never misses half
/// the frames by waking out of step with the capture, and does nothing while the screen is
/// still. The picture is scaled down on the GPU and read back without stalling it.
fn preview_loop(shared: &Shared, interval: Duration, stop: &AtomicBool) {
    // How long it waits at most before looking at `stop`, the window and the width again.
    const LOOK_AGAIN: Duration = Duration::from_millis(50);
    let sleeper = PreciseSleep::new();
    // The stage, the version of what it draws, and the width of the last preview picture.
    let mut shown: Option<(usize, u64, usize)> = None;
    let mut deadline = Instant::now();
    while !stop.load(Ordering::Acquire) {
        if shared.preview_hidden.load(Ordering::Relaxed) {
            thread::sleep(LOOK_AGAIN);
            continue;
        }
        let main = shared.stage.lock().unwrap().clone();
        let vertical = if shared.preview_vertical.load(Ordering::Relaxed) { shared.vertical_stage() } else { None };
        let Some(stage) = vertical.or(main) else {
            thread::sleep(Duration::from_millis(10));
            continue;
        };
        let ptr = Arc::as_ptr(&stage) as usize;
        let width = shared.preview_width.load(Ordering::Relaxed);
        let fading = stage.fading();
        let version = match shown {
            // The same picture would be made again: wait for a change.
            Some((p, seen, w)) if p == ptr && w == width && !fading => stage.wait_change(seen, LOOK_AGAIN),
            _ => stage.version(),
        };
        // A capture that stopped moving is drawn again sharp, motion blur or not.
        if !fading && shown == Some((ptr, version, width)) && !stage.motion_settle_due() {
            continue;
        }
        let now = Instant::now();
        if now < deadline {
            sleeper.sleep(deadline - now);
        }
        // Hidden (minimized, or turned off) while it waited: nothing to make.
        if stop.load(Ordering::Acquire) || shared.preview_hidden.load(Ordering::Relaxed) {
            continue;
        }
        deadline = next_deadline(deadline, Instant::now(), interval);
        // Changes from now on make the next picture.
        let version = stage.version();
        let queued = {
            let mut comp = stage.lock();
            comp.compose().and_then(|_| comp.queue_preview(width))
        };
        if queued.is_err() {
            continue;
        }
        // Read back once the GPU is done: a few short waits rather than stalling the pipeline,
        // which the capture and the encoder use too.
        let mut picture = None;
        for attempt in 0..20 {
            let wait = attempt == 19;
            match stage.lock().take_preview(wait) {
                Ok(PreviewRead::Ready(rgba, size)) => {
                    picture = Some((rgba, size));
                    break;
                }
                Ok(PreviewRead::Busy) => sleeper.sleep(Duration::from_micros(500)),
                _ => break,
            }
        }
        let Some((rgba, size)) = picture else { continue };
        let mut preview = shared.preview.lock().unwrap();
        let seq = preview.as_ref().map_or(0, |p| p.seq + 1);
        *preview = Some(PreviewFrame { size, rgba, seq });
        drop(preview);
        shown = Some((ptr, version, width));
        if let Some(ctx) = &shared.repaint {
            crate::capture::repaint_for_picture(ctx);
        }
    }
}

/// The thread a session captures on.
enum Control {
    /// Windows Graphics Capture: windows, and screens that cannot be duplicated.
    Wgc(CaptureControl<Handler, BoxError>),
    /// Desktop Duplication: screens, also with a game in exclusive full screen.
    Duplication(Duplication),
    /// Window Capture.
    Window(WindowCapture),
}

impl Control {
    fn is_finished(&self) -> bool {
        match self {
            Self::Wgc(c) => c.is_finished(),
            Self::Duplication(d) => d.is_finished(),
            Self::Window(w) => w.is_finished(),
        }
    }

    /// Stops the thread (if it still runs) and returns the error it ended with, if any.
    fn stop(self) -> Result<(), String> {
        match self {
            Self::Wgc(c) if c.is_finished() => c.wait().map_err(|e| e.to_string()),
            Self::Wgc(c) => c.stop().map_err(|e| e.to_string()),
            Self::Duplication(d) => d.stop(),
            Self::Window(w) => w.stop(),
        }
    }
}

pub struct Session {
    control: Option<Control>,
    pub shared: Arc<Shared>,
    fps: u32,
    cursor: bool,
    /// The capture shown, and whether it was started unthrottled (Frame Blend).
    source: Option<SourceId>,
    unthrottled: bool,
    preview: Option<(Arc<AtomicBool>, JoinHandle<()>)>,
}

impl Session {
    pub fn start(opts: SessionOptions, repaint: Option<eframe::egui::Context>) -> Result<Self, String> {
        let setup = Setup { record: opts.record.clone(), canvas: opts.canvas, fps: opts.fps };
        let shared = Arc::new(Shared::new(repaint, setup, opts.composition.clone()));
        let unthrottled = shared.wants_unthrottled();
        let mut session = Self { control: None, shared, fps: opts.fps, cursor: opts.cursor, source: opts.source, unthrottled, preview: None };
        match opts.source {
            Some(source) => session.control = Some(start_capture(source, opts.fps, opts.cursor, unthrottled, &session.shared)?),
            // Nothing to wait for: the canvas, and the encoder, start now.
            None => session.without_capture()?,
        }
        if opts.preview_fps > 0 {
            let stop = Arc::new(AtomicBool::new(false));
            let interval = Duration::from_secs_f64(1.0 / opts.preview_fps as f64);
            let thread = thread::Builder::new()
                .name("preview".into())
                .spawn({
                    let (shared, stop) = (session.shared.clone(), stop.clone());
                    move || preview_loop(&shared, interval, &stop)
                })
                .map_err(|e| e.to_string())?;
            session.preview = Some((stop, thread));
        }
        Ok(session)
    }

    /// A scene without a screen or window: the stage (and the encoder) on a device of their own.
    fn without_capture(&mut self) -> Result<(), String> {
        let existing = self.shared.stage.lock().unwrap().clone();
        let stage = match existing {
            Some(stage) => stage,
            None => {
                let (device, context) = create_d3d_device().map_err(|e| e.to_string())?;
                let _ = unsafe { context.cast::<ID3D11Multithread>().map_err(|e| e.to_string())?.SetMultithreadProtected(true) };
                self.shared.stage_for(&device, None)?
            }
        };
        self.shared.encoder_for(&stage)
    }

    /// Captures another screen or window (or none) from now on, the canvas, the encoder, the
    /// file, the replay buffer and the stream going on: what changing scenes while recording or
    /// live does. The old capture's last picture goes at once.
    pub fn switch_source(&mut self, source: Option<SourceId>, cursor: bool) -> Result<(), String> {
        if let Some(control) = self.control.take() {
            let _ = control.stop();
        }
        *self.shared.capture_size.lock().unwrap() = None;
        self.shared.clear_capture();
        self.cursor = cursor;
        self.source = source;
        self.unthrottled = self.shared.wants_unthrottled();
        match source {
            Some(source) => {
                self.control = Some(start_capture(source, self.fps, cursor, self.unthrottled, &self.shared)?);
                Ok(())
            }
            None => self.without_capture(),
        }
    }

    /// Whether the capture runs at another rate than the scene now wants (Frame Blend motion blur
    /// turned on or off): `restart_capture` starts it again so.
    pub fn capture_rate_stale(&self) -> bool {
        self.source.is_some() && self.unthrottled != self.shared.wants_unthrottled()
    }

    /// Starts the same capture again, at the rate the scene wants.
    pub fn restart_capture(&mut self) -> Result<(), String> {
        self.switch_source(self.source, self.cursor)
    }

    /// What to draw from now on, faded into over `fade` if given (another scene).
    pub fn set_composition(&self, composition: Composition, fade: Option<Duration>) {
        *self.shared.composition.lock().unwrap() = composition.clone();
        if let Some(stage) = self.shared.stage.lock().unwrap().clone() {
            if let Some(duration) = fade {
                stage.start_fade(duration);
            }
            stage.set_composition(composition.on_canvas(stage.size));
        }
    }

    /// Moves the webcam (dragged on the preview).
    pub fn set_webcam_place(&self, place: Place) {
        for stage in self.shared.stages() {
            stage.set_webcam_place(place);
        }
    }

    /// The camera stopped: its last picture goes.
    pub fn clear_camera(&self) {
        self.shared.clear_camera();
    }

    /// Draws a vertical canvas beside the main one from now on, or none (its encoder stopped).
    pub fn set_vertical(&self, setup: Option<VerticalSetup>) {
        self.shared.set_vertical(setup);
    }

    /// What to draw on the vertical canvas from now on, faded into over `fade` if given.
    pub fn set_vertical_composition(&self, composition: Composition, fade: Option<Duration>) {
        self.shared.set_vertical_composition(composition, fade);
    }

    /// Starts the vertical canvas's encoder on the running clock; `Ok` if it already runs.
    pub fn start_vertical_encoder(&self, settings: EncoderSettings) -> Result<(), String> {
        self.shared.start_vertical_encoder(settings)
    }

    /// Stops the vertical canvas's encoder; its streams are let go.
    pub fn stop_vertical_encoder(&self) {
        self.shared.stop_vertical_encoder();
    }

    /// Whether the vertical canvas asked for waits for the source's first picture: starting its
    /// encoder can only be tried once it does not.
    pub fn vertical_canvas_pending(&self) -> bool {
        self.shared.vertical_canvas_pending()
    }

    /// Where the vertical encoder's packets go (the stream sinks), while it runs.
    pub fn vertical_outputs(&self) -> Option<Arc<Mutex<Outputs>>> {
        self.shared.vertical_outputs()
    }

    /// Whether the preview shows the vertical canvas (when there is one) or the main one.
    pub fn set_preview_vertical(&self, on: bool) {
        self.shared.preview_vertical.store(on, Ordering::Relaxed);
    }

    /// Whether the session's main canvas is vertical (Settings › Video › Canvas as it was when
    /// the session started): a session that encodes keeps its canvas until it stops.
    pub fn main_canvas_vertical(&self) -> bool {
        matches!(self.shared.setup.canvas, CanvasSetup::Fixed { size: (w, h), scale: false } if h > w)
    }

    /// Whether the vertical canvas asked for is still wanted: false once it could not be made
    /// (it is not tried again until asked for again).
    pub fn vertical_asked(&self) -> bool {
        self.shared.vertical_setup.lock().unwrap().is_some()
    }

    /// The canvas size, once the canvas exists.
    pub fn canvas_size(&self) -> Option<(u32, u32)> {
        self.shared.stage.lock().unwrap().as_ref().map(|s| s.size)
    }

    /// The capture's own size, once a picture has arrived.
    pub fn capture_size(&self) -> Option<(u32, u32)> {
        *self.shared.capture_size.lock().unwrap()
    }


    /// The capture thread exited (source closed or handler error); a scene without a capture
    /// never ends so.
    pub fn is_finished(&self) -> bool {
        self.control.as_ref().is_some_and(Control::is_finished)
    }

    /// Size of what the preview shows: the canvas, once there is one.
    pub fn source_size(&self) -> Option<(u32, u32)> {
        self.canvas_size()
    }

    /// The size the recording was set up for, once its encoder exists.
    pub fn recorded_area(&self) -> Option<(u32, u32)> {
        *self.shared.recorded_area.lock().unwrap()
    }

    /// The canvas as RGBA pixels, every layer on it: (width, height, pixels).
    pub fn snapshot(&self) -> Result<(u32, u32, Vec<u8>), String> {
        let stage = self.shared.stage.lock().unwrap().clone();
        let Some(stage) = stage else {
            return Err(tr!("todavía no hay imagen de la fuente", "there is no image from the source yet").into());
        };
        stage.snapshot().map_err(|e| e.to_string())
    }

    /// The preview is made from the canvas on its own clock: it shows a still canvas again by
    /// itself once the window is shown.
    pub fn refresh_preview_if_needed(&self) {}

    /// Stops capturing and hands back the encoder (if recording) so it can be finalized.
    /// The error is whatever made the capture thread exit, if anything.
    pub fn stop(mut self) -> (Option<Encoder>, Option<String>) {
        let mut error = None;
        if let Some(control) = self.control.take()
            && let Err(e) = control.stop()
        {
            error = Some(e);
        }
        self.stop_preview();
        self.shared.stop_vertical_encoder();
        (self.shared.encoder.lock().unwrap().take(), error)
    }

    fn stop_preview(&mut self) {
        if let Some((stop, thread)) = self.preview.take() {
            stop.store(true, Ordering::Release);
            let _ = thread.join();
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(control) = self.control.take() {
            let _ = control.stop();
        }
        self.stop_preview();
        // The mixer may keep `shared` a while longer: the vertical encoder stops with the session.
        self.shared.stop_vertical_encoder();
    }
}

/// Starts capturing `source`. A screen is duplicated, as OBS Studio does: Windows Graphics
/// Capture shows a game in exclusive full screen as one frozen picture. It is used where
/// duplication cannot start.
fn start_capture(source: SourceId, fps: u32, cursor: bool, unthrottled: bool, shared: &Arc<Shared>) -> Result<Control, String> {
    // Frame Blend: every picture the source draws, up to a limit, for the average.
    let (fps, interval) = if unthrottled { (FRAME_BLEND_MAX_FPS.max(fps), MinimumUpdateIntervalSettings::Default) } else { (fps, update_interval(fps)) };
    if let SourceId::Monitor(monitor) = source {
        let mut sink = Sink::new(Flags { shared: shared.clone() });
        let on_frame = Box::new(move |device: &_, context: &_, texture: &_| sink.frame(device, context, texture));
        let repaint = shared.repaint.clone();
        let on_end = Box::new(move || {
            if let Some(ctx) = repaint {
                ctx.request_repaint();
            }
        });
        if let Ok(d) = Duplication::start(monitor, fps, cursor, on_frame, on_end) {
            return Ok(Control::Duplication(d));
        }
    }
    if let SourceId::Window(window) = source {
        let options = WindowOptions { fps, cursor, interval };
        return Ok(Control::Window(WindowCapture::start(window, options, Flags { shared: shared.clone() })?));
    }
    let control = match start_with_border(source, interval, cursor, shared, DrawBorderSettings::WithoutBorder) {
        Ok(c) => c,
        // Borderless capture needs Windows 11; fall back to the default border.
        Err(_) => start_with_border(source, interval, cursor, shared, DrawBorderSettings::Default)?,
    };
    Ok(Control::Wgc(control))
}

/// Windows Graphics Capture of a screen that cannot be duplicated.
fn start_with_border(
    source: SourceId,
    interval: MinimumUpdateIntervalSettings,
    cursor: bool,
    shared: &Arc<Shared>,
    border: DrawBorderSettings,
) -> Result<CaptureControl<Handler, BoxError>, String> {
    let SourceId::Monitor(monitor) = source else { unreachable!("windows are captured by WindowCapture") };
    let cursor = if cursor { CursorCaptureSettings::WithCursor } else { CursorCaptureSettings::WithoutCursor };
    Handler::start_free_threaded(Settings::new(
        Monitor::from_raw_hmonitor(monitor as *mut _),
        cursor,
        border,
        SecondaryWindowSettings::Default,
        interval,
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        Flags { shared: shared.clone() },
    ))
    .map_err(|e| e.to_string())
}

/// Asking for fewer frames saves work, but only Windows 11 24H2 and later can: elsewhere the
/// capture would not start at all.
fn update_interval(fps: u32) -> MinimumUpdateIntervalSettings {
    if min_interval_supported() {
        MinimumUpdateIntervalSettings::Custom(Duration::from_secs_f64(1.0 / fps.max(1) as f64))
    } else {
        MinimumUpdateIntervalSettings::Default
    }
}

/// A child window, as (class, process id, executable).
type Child = (String, u32, String);

/// The process that plays a window's application, as (process id, executable). A Store app's
/// top-level window is a frame of ApplicationFrameHost.exe, whose process plays nothing: the app
/// is the process of the frame's CoreWindow child, which is there while the app is shown.
fn app_process(pid: u32, exe: String, children: &[Child]) -> Option<(u32, String)> {
    if !exe.eq_ignore_ascii_case("ApplicationFrameHost.exe") {
        return Some((pid, exe));
    }
    children.iter().find(|(class, ..)| class == "Windows.UI.Core.CoreWindow").map(|(_, pid, exe)| (*pid, exe.clone()))
}

/// The child windows of `window`.
fn children(window: &Window) -> Vec<Child> {
    unsafe extern "system" fn add(hwnd: HWND, children: LPARAM) -> BOOL {
        let children = unsafe { &mut *(children.0 as *mut Vec<Child>) };
        let mut class = [0u16; 64];
        let len = unsafe { GetClassNameW(hwnd, &mut class) };
        let child = Window::from_raw_hwnd(hwnd.0);
        if let Ok(pid) = child.process_id()
            && let Some(exe) = process_exe(pid)
        {
            children.push((String::from_utf16_lossy(&class[..len.max(0) as usize]), pid, exe));
        }
        TRUE
    }
    let mut out: Vec<Child> = Vec::new();
    let _ = unsafe { EnumChildWindows(Some(HWND(window.as_raw_hwnd())), Some(add), LPARAM(&raw mut out as isize)) };
    out
}

/// Whether the capture can be asked for fewer frames (Windows 11 24H2 and later).
fn min_interval_supported() -> bool {
    super::sys::init_com();
    GraphicsCaptureApi::is_minimum_update_interval_supported().unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;

    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

    use super::*;

    #[test]
    fn the_executable_of_a_process_is_named() {
        let exe = std::env::current_exe().unwrap();
        assert_eq!(process_exe(std::process::id()).as_deref(), exe.file_name().and_then(|n| n.to_str()));
        assert_eq!(process_exe(u32::MAX), None, "no such process");
    }

    fn setup(record: bool, canvas: CanvasSetup) -> Setup {
        let record = record.then(|| RecordConfig {
            quality: crate::config::Quality::Low,
            resolution: crate::config::Resolution::Native,
            stretch_16_9: false,
            audio: false,
            audio_tracks: 1,
            region: None,
            overlay: None,
            bitrate_override: None,
            cbr: false,
            keyframe_secs: 2,
            audio_bitrate: 128_000,
            video: Default::default(),
        });
        Setup { record, canvas, fps: 30 }
    }

    /// A `size` BGRA texture of one colour (given as RGBA).
    fn solid(device: &ID3D11Device, size: Size, [r, g, b, a]: [u8; 4]) -> ID3D11Texture2D {
        use windows::Win32::Graphics::Direct3D11::{D3D11_SUBRESOURCE_DATA, D3D11_USAGE_DEFAULT};
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
        let pixels = [b, g, r, a].repeat((size.0 * size.1) as usize);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0, Height: size.1, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT, ..Default::default()
        };
        let data = D3D11_SUBRESOURCE_DATA { pSysMem: pixels.as_ptr().cast(), SysMemPitch: size.0 * 4, SysMemSlicePitch: 0 };
        let mut texture = None;
        unsafe { device.CreateTexture2D(&desc, Some(&data), Some(&mut texture)) }.unwrap();
        texture.unwrap()
    }

    #[test]
    fn the_preview_shows_the_composed_canvas_and_follows_it() {
        let Ok((device, context)) = create_d3d_device() else {
            return eprintln!("skipped, no D3D11 device");
        };
        let shared = Arc::new(Shared::new(None, setup(false, CanvasSetup::FromSource), Composition::capture_only((1, 1), None, false, None)));
        let mut sink = Sink::new(Flags { shared: shared.clone() });
        let stop = Arc::new(AtomicBool::new(false));
        let preview = thread::spawn({
            let (shared, stop) = (shared.clone(), stop.clone());
            move || preview_loop(&shared, Duration::from_millis(20), &stop)
        });
        let color = || shared.preview.lock().unwrap().as_ref().map(|p| p.rgba[..4].to_vec());
        let wait_for = |want: [u8; 4]| {
            let deadline = Instant::now() + Duration::from_secs(2);
            while color().as_deref() != Some(&want[..]) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            color()
        };
        sink.frame(&device, &context, &solid(&device, (64, 36), [255, 0, 0, 255])).unwrap();
        assert_eq!(wait_for([255, 0, 0, 255]).as_deref(), Some(&[255, 0, 0, 255][..]));
        // Hidden: nothing is made; shown again, the still canvas is shown as it is now.
        shared.preview_hidden.store(true, Ordering::Release);
        sink.frame(&device, &context, &solid(&device, (64, 36), [0, 255, 0, 255])).unwrap();
        thread::sleep(Duration::from_millis(80));
        assert_eq!(color().as_deref(), Some(&[255, 0, 0, 255][..]));
        shared.preview_hidden.store(false, Ordering::Release);
        assert_eq!(wait_for([0, 255, 0, 255]).as_deref(), Some(&[0, 255, 0, 255][..]));
        stop.store(true, Ordering::Release);
        preview.join().unwrap();
        // A landscape canvas has the source's size.
        assert_eq!(shared.stage.lock().unwrap().as_ref().map(|s| s.size), Some((64, 36)));
    }

    #[test]
    fn the_encoder_goes_on_when_the_capture_changes_or_stops() {
        let Ok((device, context)) = create_d3d_device() else {
            return eprintln!("skipped, no D3D11 device");
        };
        let shared = Arc::new(Shared::new(None, setup(true, CanvasSetup::Fixed { size: (320, 568), scale: false }), Composition::capture_only((1, 1), None, false, None)));
        let mut sink = Sink::new(Flags { shared: shared.clone() });
        if let Err(e) = sink.frame(&device, &context, &solid(&device, (640, 360), [0, 0, 255, 255])) {
            return eprintln!("skipped, no encoder here: {e}");
        }
        assert_eq!(*shared.sizes.lock().unwrap(), Some(((320, 568), (320, 568))), "a vertical canvas is its own resolution");
        let encoder = shared.encoder.lock().unwrap().as_ref().map(|e| e as *const Encoder);
        // Another screen of another size, from another device: the same encoder and canvas.
        let (other, other_context) = create_d3d_device().unwrap();
        sink.frame(&other, &other_context, &solid(&other, (1280, 720), [0, 255, 0, 255])).unwrap();
        assert_eq!(shared.encoder.lock().unwrap().as_ref().map(|e| e as *const Encoder), encoder);
        let stage = shared.stage.lock().unwrap().clone().unwrap();
        let (w, h, rgba) = stage.snapshot().unwrap();
        let middle = ((h / 2 * w + w / 2) * 4) as usize;
        assert_eq!(&rgba[middle..middle + 4], &[0, 255, 0, 255], "the new screen is drawn");
        // The capture stops (a scene with none): the canvas goes on, black.
        stage.clear_capture();
        let (_, _, rgba) = stage.snapshot().unwrap();
        assert_eq!(&rgba[middle..middle + 4], &[0, 0, 0, 255]);
        let encoder = shared.encoder.lock().unwrap().take().unwrap();
        let _ = encoder.finish();
    }

    /// The colour at the middle of `stage`'s canvas.
    fn middle(stage: &Stage) -> Vec<u8> {
        let (w, h, rgba) = stage.snapshot().unwrap();
        let at = ((h / 2 * w + w / 2) * 4) as usize;
        rgba[at..at + 4].to_vec()
    }

    #[test]
    fn both_canvases_are_drawn_from_one_capture() {
        let Ok((device, context)) = create_d3d_device() else {
            return eprintln!("skipped, no D3D11 device");
        };
        let composition = Composition::capture_only((1, 1), None, false, None);
        let shared = Arc::new(Shared::new(None, setup(false, CanvasSetup::Fixed { size: (64, 36), scale: false }), composition.clone()));
        // Asked for before the main canvas exists: made with it, on its device.
        shared.set_vertical(Some(VerticalSetup { size: (36, 64), composition }));
        let mut sink = Sink::new(Flags { shared: shared.clone() });
        sink.frame(&device, &context, &solid(&device, (64, 36), [255, 0, 0, 255])).unwrap();
        let main = shared.stage.lock().unwrap().clone().unwrap();
        let vertical = shared.vertical_stage().expect("the vertical canvas is made with the main one");
        assert_eq!(vertical.size, (36, 64));
        assert_eq!(vertical.device.as_raw(), main.device.as_raw(), "on the main canvas's device");
        assert_eq!(middle(&main), [255, 0, 0, 255]);
        assert_eq!(middle(&vertical), [255, 0, 0, 255]);
        // The capture stops (another scene): gone from both.
        shared.clear_capture();
        assert_eq!(middle(&main), [0, 0, 0, 255]);
        assert_eq!(middle(&vertical), [0, 0, 0, 255]);
        // Not wanted any more: the stage goes.
        shared.set_vertical(None);
        assert!(shared.vertical_stage().is_none());
    }

    #[test]
    fn a_vertical_canvas_made_while_capturing_shows_the_picture_of_now() {
        let Ok((device, context)) = create_d3d_device() else {
            return eprintln!("skipped, no D3D11 device");
        };
        let composition = Composition::capture_only((1, 1), None, false, None);
        let shared = Arc::new(Shared::new(None, setup(false, CanvasSetup::Fixed { size: (64, 36), scale: false }), composition.clone()));
        let mut sink = Sink::new(Flags { shared: shared.clone() });
        sink.frame(&device, &context, &solid(&device, (64, 36), [255, 0, 0, 255])).unwrap();
        shared.push_camera(&CameraFrame { width: 4, height: 4, bgra: [0, 255, 0, 255].repeat(16) });
        // Asked for while the screen is still: no other picture comes.
        shared.set_vertical(Some(VerticalSetup { size: (36, 64), composition }));
        let vertical = shared.vertical_stage().unwrap();
        assert_eq!(middle(&vertical), [255, 0, 0, 255]);
        let main = shared.stage.lock().unwrap().clone().unwrap();
        let (main_comp, vertical_comp) = (main.lock().pictures(), vertical.lock().pictures());
        assert!(main_comp.1.is_some() && vertical_comp.1.is_some(), "the webcam picture is on the new canvas too");
    }

    #[test]
    fn the_vertical_canvas_follows_a_main_canvas_made_again() {
        let Ok((device, context)) = create_d3d_device() else {
            return eprintln!("skipped, no D3D11 device");
        };
        let composition = Composition::capture_only((1, 1), None, false, None);
        // Nothing records: the canvas follows the source's size, made again when it changes.
        let shared = Arc::new(Shared::new(None, setup(false, CanvasSetup::FromSource), composition.clone()));
        shared.set_vertical(Some(VerticalSetup { size: (36, 64), composition }));
        let mut sink = Sink::new(Flags { shared: shared.clone() });
        sink.frame(&device, &context, &solid(&device, (64, 36), [255, 0, 0, 255])).unwrap();
        let first = shared.vertical_stage().unwrap();
        // Another screen, of another size, on another device.
        let (other, other_context) = create_d3d_device().unwrap();
        sink.frame(&other, &other_context, &solid(&other, (128, 72), [0, 0, 255, 255])).unwrap();
        let main = shared.stage.lock().unwrap().clone().unwrap();
        assert_eq!(main.size, (128, 72));
        assert_eq!(main.device.as_raw(), other.as_raw());
        let vertical = shared.vertical_stage().unwrap();
        assert!(!Arc::ptr_eq(&vertical, &first), "made again beside the new main canvas");
        assert_eq!(vertical.device.as_raw(), main.device.as_raw());
        assert_eq!(vertical.size, (36, 64));
        assert_eq!(middle(&vertical), [0, 0, 255, 255]);
    }

    #[test]
    fn a_second_encoder_joins_the_running_clock() {
        let Ok((device, context)) = create_d3d_device() else {
            return eprintln!("skipped, no D3D11 device");
        };
        let composition = Composition::capture_only((1, 1), None, false, None);
        let shared = Arc::new(Shared::new(None, setup(true, CanvasSetup::Fixed { size: (320, 180), scale: false }), composition.clone()));
        shared.set_vertical(Some(VerticalSetup { size: (36, 64), composition }));
        let mut sink = Sink::new(Flags { shared: shared.clone() });
        if let Err(e) = sink.frame(&device, &context, &solid(&device, (320, 180), [255, 0, 0, 255])) {
            return eprintln!("skipped, no encoder here: {e}");
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !shared.encoder_ready.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(shared.encoder_ready.load(Ordering::Acquire), "the main encoder did not start");
        thread::sleep(Duration::from_millis(200));
        let before = shared.clock.elapsed();
        let settings = EncoderSettings {
            output: (36, 64),
            fps: 30,
            bitrate: 500_000,
            cbr: true,
            keyframe_secs: 2,
            audio_tracks: 0,
            audio_bitrate: 128_000,
            video: crate::capture::VideoChoice { codec: crate::config::VideoCodec::H264, ..Default::default() },
        };
        shared.start_vertical_encoder(settings).unwrap();
        thread::sleep(Duration::from_millis(300));
        let elapsed = shared.clock.elapsed();
        assert!(elapsed >= before + Duration::from_millis(250), "the clock was restarted: {before:?} then {elapsed:?}");
        // Its first frames can take a while with other tests on the GPU.
        let stats = || shared.vertical.lock().unwrap().as_ref().and_then(|v| v.encoder.as_ref().map(Encoder::stats)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while stats().0 == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let (encoded, lagged) = stats();
        let elapsed = shared.clock.elapsed();
        assert!(encoded > 0, "the vertical encoder made no frame");
        // Its frames start where it joined: the time before is neither encoded nor counted as
        // frames it fell behind on.
        let since_joined = ((elapsed - before).as_secs_f64() * 30.0).ceil() as u64;
        assert!(encoded + lagged <= since_joined + 2, "{encoded} encoded and {lagged} lagged in {since_joined} frames");
        assert!(shared.vertical_outputs().is_some());
        shared.stop_vertical_encoder();
        assert!(shared.vertical_outputs().is_none());
        let encoder = shared.encoder.lock().unwrap().take().unwrap();
        let _ = encoder.finish();
    }

    /// Settings of a small vertical encoder, with `audio_tracks`.
    fn small_vertical(audio_tracks: usize) -> EncoderSettings {
        EncoderSettings {
            output: (36, 64),
            fps: 30,
            bitrate: 500_000,
            cbr: true,
            keyframe_secs: 1,
            audio_tracks,
            audio_bitrate: 128_000,
            video: crate::capture::VideoChoice { codec: crate::config::VideoCodec::H264, ..Default::default() },
        }
    }

    /// Hands `shared` silence the way the mixer does: from when the main encoder started the
    /// clock, as much as the clock says is due, until `stop`.
    fn mix_silence(shared: Arc<Shared>, stop: Arc<AtomicBool>) -> JoinHandle<()> {
        thread::spawn(move || {
            while !shared.encoder_ready.load(Ordering::Acquire) {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                thread::sleep(Duration::from_millis(2));
            }
            let mut produced = 0u64;
            while !stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(10));
                let due = (shared.clock.elapsed().as_secs_f64() * f64::from(crate::audio::SAMPLE_RATE)) as u64;
                let frames = due.saturating_sub(produced);
                if frames > 0 {
                    produced += frames;
                    shared.push_audio(vec![vec![0u8; frames as usize * crate::audio::CHANNELS * 2]]);
                }
            }
        })
    }

    #[test]
    fn the_vertical_stream_has_its_sound_in_step_with_its_picture() {
        let Ok((device, context)) = create_d3d_device() else {
            return eprintln!("skipped, no D3D11 device");
        };
        let composition = Composition::capture_only((1, 1), None, false, None);
        let mut with_audio = setup(true, CanvasSetup::Fixed { size: (320, 180), scale: false });
        with_audio.record.as_mut().unwrap().audio = true;
        let shared = Arc::new(Shared::new(None, with_audio, composition.clone()));
        shared.set_vertical(Some(VerticalSetup { size: (36, 64), composition }));
        let (main_probe, main_sink) = crate::rtmp::StreamSink::for_test();
        shared.outputs.lock().unwrap().add_stream(0, main_sink);
        let mut sink = Sink::new(Flags { shared: shared.clone() });
        if let Err(e) = sink.frame(&device, &context, &solid(&device, (320, 180), [255, 0, 0, 255])) {
            return eprintln!("skipped, no encoder here: {e}");
        }
        let stop = Arc::new(AtomicBool::new(false));
        let mixer = mix_silence(shared.clone(), stop.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !shared.encoder_ready.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(shared.encoder_ready.load(Ordering::Acquire), "the main encoder did not start");
        // The vertical encoder joins a live that has run for a while.
        thread::sleep(Duration::from_millis(700));
        let (vertical_probe, vertical_sink) = crate::rtmp::StreamSink::for_test();
        shared.vertical.lock().unwrap().as_ref().unwrap().outputs.lock().unwrap().add_stream(1, vertical_sink);
        shared.start_vertical_encoder(small_vertical(1)).unwrap();
        thread::sleep(Duration::from_millis(1500));
        stop.store(true, Ordering::Relaxed);
        mixer.join().unwrap();
        shared.stop_vertical_encoder();
        let encoder = shared.encoder.lock().unwrap().take().unwrap();
        let _ = encoder.finish();
        let first = |items: &[(&str, i64)], kinds: &[&str]| items.iter().find(|(k, _)| kinds.contains(k)).map(|&(_, t)| t);
        let ms = |t: i64| t / (crate::media::TICKS_PER_SECOND / 1000);
        for (name, probe) in [("main", &main_probe), ("vertical", &vertical_probe)] {
            let items = probe.items();
            let video = first(&items, &["key", "video"]).unwrap_or_else(|| panic!("{name}: no video"));
            let audio = first(&items, &["audio"]).unwrap_or_else(|| panic!("{name}: no audio"));
            assert!((ms(audio) - ms(video)).abs() <= 50, "{name}: first audio at {} ms, first video at {} ms", ms(audio), ms(video));
        }
    }

    #[test]
    fn the_main_encoder_goes_on_while_the_vertical_one_starts_and_stops() {
        let Ok((device, context)) = create_d3d_device() else {
            return eprintln!("skipped, no D3D11 device");
        };
        let composition = Composition::capture_only((1, 1), None, false, None);
        // The vertical canvas the size of the main one: both can take the same hardware encoder.
        let shared = Arc::new(Shared::new(None, setup(true, CanvasSetup::Fixed { size: (320, 180), scale: false }), composition.clone()));
        shared.set_vertical(Some(VerticalSetup { size: (320, 180), composition }));
        let mut sink = Sink::new(Flags { shared: shared.clone() });
        if let Err(e) = sink.frame(&device, &context, &solid(&device, (320, 180), [255, 0, 0, 255])) {
            return eprintln!("skipped, no encoder here: {e}");
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !shared.encoder_ready.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        let main_stats = || shared.encoder.lock().unwrap().as_ref().unwrap().stats().0;
        thread::sleep(Duration::from_millis(300));
        let settings = EncoderSettings { output: (320, 180), ..small_vertical(0) };
        shared.start_vertical_encoder(settings).unwrap();
        thread::sleep(Duration::from_millis(500));
        let with_vertical = main_stats();
        shared.stop_vertical_encoder();
        thread::sleep(Duration::from_millis(500));
        let after = main_stats();
        let error = shared.outputs.lock().unwrap().encoder_error().map(str::to_owned);
        let encoder = shared.encoder.lock().unwrap().take().unwrap();
        let _ = encoder.finish();
        assert_eq!(error, None, "the main encoder failed");
        // 30 fps: about 24 frames in 800 ms, 15 in the last 500.
        assert!(with_vertical >= 15, "the main encoder stopped when the vertical one started: {with_vertical} frames");
        assert!(after >= with_vertical + 8, "the main encoder stopped with the vertical one: {with_vertical} then {after} frames");
    }

    #[test]
    fn the_vertical_canvas_waits_for_the_main_encoder() {
        let Ok((device, _)) = create_d3d_device() else {
            return eprintln!("skipped, no D3D11 device");
        };
        let composition = Composition::capture_only((1, 1), None, false, None);
        let shared = Arc::new(Shared::new(None, setup(true, CanvasSetup::Fixed { size: (320, 180), scale: false }), composition.clone()));
        shared.set_vertical(Some(VerticalSetup { size: (36, 64), composition }));
        assert!(shared.vertical_canvas_pending());
        // The first picture makes both stages, then the main encoder (`Sink::frame`).
        let stage = shared.stage_for(&device, Some((320, 180))).unwrap();
        assert!(shared.vertical_stage().is_some());
        // The vertical encoder starting now would start the clock before the main one, whose
        // sound and picture would then start apart.
        assert!(shared.vertical_canvas_pending(), "the main encoder does not run yet");
        assert!(shared.start_vertical_encoder(small_vertical(0)).is_err());
        assert!(!shared.encoder_ready.load(Ordering::Acquire), "the clock was started by the vertical encoder");
        if let Err(e) = shared.encoder_for(&stage) {
            return eprintln!("skipped, no encoder here: {e}");
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while shared.vertical_canvas_pending() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!shared.vertical_canvas_pending(), "the main encoder runs: the vertical one can start");
        let encoder = shared.encoder.lock().unwrap().take().unwrap();
        let _ = encoder.finish();
    }

    #[test]
    fn the_preview_keeps_its_pace_without_drifting() {
        let start = Instant::now();
        let interval = Duration::from_millis(33);
        // On time, or a little late: one interval after the last deadline.
        assert_eq!(next_deadline(start, start, interval), start + interval);
        assert_eq!(next_deadline(start, start + Duration::from_millis(5), interval), start + interval);
        // Long idle (a still screen): from now, not a burst to catch up.
        let later = start + Duration::from_secs(2);
        assert_eq!(next_deadline(start, later, interval), later + interval);
    }

    #[test]
    fn a_precise_sleep_does_not_overshoot_by_a_timer_tick() {
        let sleeper = PreciseSleep::new();
        let mut worst = Duration::ZERO;
        for _ in 0..10 {
            let start = Instant::now();
            sleeper.sleep(Duration::from_millis(2));
            worst = worst.max(start.elapsed());
        }
        assert!(worst >= Duration::from_millis(2), "{worst:?}");
        // A timer tick of the default resolution is 15.6 ms.
        assert!(sleeper.0.is_none() || worst < Duration::from_millis(12), "{worst:?}");
    }

    #[test]
    fn the_main_screen_comes_first() {
        let Ok(primary) = Monitor::primary() else {
            return eprintln!("skipped, no screen");
        };
        assert_eq!(list_sources().first().map(|s| s.id), Some(SourceId::Monitor(primary.as_raw_hmonitor() as isize)));
    }

    #[test]
    fn a_store_app_is_the_process_inside_its_frame() {
        // Store apps are drawn inside a frame of ApplicationFrameHost.exe: capturing that process
        // records silence, and every Store app had that one entry.
        let children = [("ApplicationFrameTitleBarWindow".into(), 10, "ApplicationFrameHost.exe".into()), ("Windows.UI.Core.CoreWindow".into(), 20, "CalculatorApp.exe".into())];
        assert_eq!(app_process(10, "ApplicationFrameHost.exe".into(), &children), Some((20, "CalculatorApp.exe".into())));
        // A frame whose app is not shown (suspended) has nothing to capture.
        assert_eq!(app_process(10, "ApplicationFrameHost.exe".into(), &children[..1]), None);
        assert_eq!(app_process(30, "spotify.exe".into(), &[]), Some((30, "spotify.exe".into())));
    }

    #[test]
    fn a_window_fills_its_screen_only_alone_on_it() {
        // Its screen is duplicated instead of the window only then: another window on that screen
        // would be in the recording. Skipped where no window can show on top (a session with no
        // desktop). A full-screen window flashes for a moment.
        use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, SW_HIDE, SW_MINIMIZE, SW_RESTORE, ShowWindow, WINDOW_EX_STYLE, WS_EX_TOOLWINDOW,
            WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
        };
        use windows::Win32::Foundation::POINT;
        use windows::core::w;
        unsafe {
            let monitor = MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY);
            let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            assert!(GetMonitorInfoW(monitor, &mut info).as_bool());
            let m = info.rcMonitor;
            let (w, h) = (m.right - m.left, m.bottom - m.top);
            let popup = |ex: WINDOW_EX_STYLE, owner: Option<HWND>, x, y, w, h| {
                CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW | ex, w!("STATIC"), w!("fills_screen test"), WS_POPUP | WS_VISIBLE, x, y, w, h, owner, None, None, None)
            };
            let Ok(full) = popup(WINDOW_EX_STYLE(0), None, m.left, m.top, w, h) else {
                return eprintln!("skipped, no window can be made here");
            };
            let filled = fills_screen(full);
            if filled.is_none() {
                let _ = DestroyWindow(full);
                return eprintln!("skipped, another window stays on top here");
            }
            // Its own dialog on top is part of it; so is a click-through overlay over it.
            let own = popup(WINDOW_EX_STYLE(0), Some(full), m.left + 10, m.top + 10, 200, 100).unwrap();
            let with_own = fills_screen(full);
            let _ = DestroyWindow(own);
            let overlay = popup(WS_EX_LAYERED | WS_EX_TRANSPARENT, None, m.left + 10, m.top + 10, 200, 100).unwrap();
            let with_overlay = fills_screen(full);
            let _ = DestroyWindow(overlay);
            // Another window on top, even small and in a corner, would be in the picture.
            let other = popup(WINDOW_EX_STYLE(0), None, m.right - 50, m.bottom - 50, 40, 40).unwrap();
            let with_other = fills_screen(full);
            let other_fills = fills_screen(other);
            let _ = DestroyWindow(other);
            // Reaching past the screen: into another one, or a maximized window's borders.
            let wide = popup(WINDOW_EX_STYLE(0), None, m.left - 200, m.top, w + 400, h).unwrap();
            let wide_fills = fills_screen(wide);
            let _ = DestroyWindow(wide);
            let maximized = popup(WINDOW_EX_STYLE(0), None, m.left - 8, m.top - 8, w + 16, h + 16).unwrap();
            let maximized_fills = fills_screen(maximized);
            let _ = DestroyWindow(maximized);
            let _ = ShowWindow(full, SW_MINIMIZE);
            let minimized = fills_screen(full);
            let _ = ShowWindow(full, SW_RESTORE);
            let _ = ShowWindow(full, SW_HIDE);
            let hidden = fills_screen(full);
            let _ = DestroyWindow(full);
            let closed = fills_screen(full);
            let screen = Some(monitor.0 as isize);
            assert_eq!(filled, screen);
            assert_eq!(with_own, screen);
            assert_eq!(with_overlay, screen);
            assert_eq!(with_other, None);
            assert_eq!(other_fills, None);
            assert_eq!(wide_fills, None);
            assert_eq!(maximized_fills, None);
            assert_eq!(minimized, None);
            assert_eq!(hidden, None);
            assert_eq!(closed, None);
        }
    }

    #[test]
    fn a_closed_window_ends_its_capture() {
        // The window then looks for a new window of the same name (a game switching to full
        // screen opens one), or says the source is gone. Skipped where windows cannot be captured.
        use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW, WS_VISIBLE};
        use windows::core::w;
        let window = unsafe {
            CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!("window capture test"), WS_OVERLAPPEDWINDOW | WS_VISIBLE, 40, 40, 320, 200, None, None, None, None)
        };
        let Ok(window) = window else { return eprintln!("skipped, no window can be made here") };
        let options = SessionOptions {
            source: Some(SourceId::Window(window.0 as isize)),
            fps: 30,
            cursor: false,
            preview_fps: 0,
            record: None,
            canvas: CanvasSetup::FromSource,
            composition: Composition::capture_only((1, 1), None, false, None),
        };
        let session = match Session::start(options, None) {
            Ok(s) => s,
            Err(e) => {
                let _ = unsafe { DestroyWindow(window) };
                return eprintln!("skipped, the window cannot be captured here: {e}");
            }
        };
        thread::sleep(Duration::from_millis(300));
        assert!(!session.is_finished(), "the capture ended while its window was open");
        let _ = unsafe { DestroyWindow(window) };
        let deadline = Instant::now() + Duration::from_secs(3);
        while !session.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(session.is_finished(), "the capture went on after its window closed");
        assert_eq!(session.stop().1, None);
    }

    #[test]
    fn asking_windows_survives_another_thread_leaving_com() {
        // Another thread keeps COM running for a while (Media Foundation, audio). Asked from a
        // thread that had not started COM itself, the answer came through that thread's COM;
        // once it ended, Windows unloaded the code behind the cached answer, and asking again
        // ran into unloaded code and crashed the process.
        let (up, is_up) = mpsc::channel();
        let (down, is_down) = mpsc::channel::<()>();
        let keeper = thread::spawn(move || unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
            up.send(()).unwrap();
            is_down.recv().unwrap();
            CoUninitialize();
        });
        is_up.recv().unwrap();
        let asked = thread::spawn(move || {
            let first = min_interval_supported();
            down.send(()).unwrap();
            keeper.join().unwrap();
            assert_eq!(min_interval_supported(), first);
        });
        asked.join().unwrap();
    }
}
