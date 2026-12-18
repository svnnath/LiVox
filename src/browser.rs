//! Browser Source: a web page drawn as a layer with its background clear, for alerts and widgets
//! (Saweria, Sociabuzz, StreamElements, Streamlabs, TikFinity) or a local HTML file.
//!
//! No browser is bundled. Each layer runs the Microsoft Edge already on Windows (Chrome if Edge is
//! missing) headless, with a profile of its own (`%APPDATA%\livox\browser-overlays\<id>`),
//! driven over the DevTools protocol (`tungstenite`): the page's background is made transparent,
//! custom CSS added, and its pictures come as PNG screencast frames, decoded into `Bitmap`s that
//! the compositor draws like an image layer. A page that does not change sends no frame, so a
//! widget waiting for an alert costs next to nothing.
//!
//! The browser is started inside a Windows Job Object that kills it when its last handle closes:
//! when the layer goes, and when LiVox exits or crashes, no `msedge.exe` is left behind.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::i18n::tr;
use crate::overlay::Bitmap;
use crate::scene::BrowserItem;

pub const MIN_WIDTH: u32 = 64;
pub const MAX_WIDTH: u32 = 3840;
pub const MIN_HEIGHT: u32 = 64;
pub const MAX_HEIGHT: u32 = 2160;
pub const MAX_FPS: u32 = 30;

/// A page's size and rate within what the source takes.
pub fn clamp_dimensions(width: u32, height: u32, fps: u32) -> (u32, u32, u32) {
    (width.clamp(MIN_WIDTH, MAX_WIDTH), height.clamp(MIN_HEIGHT, MAX_HEIGHT), fps.clamp(1, MAX_FPS))
}

/// The address to open, if it is one a browser source may open: a web page (`https://`,
/// `http://`) or a local file (`file://`). Anything else (`javascript:`, `edge://`, `chrome://`,
/// `data:`…) is refused.
pub fn validate_url(url: &str) -> Result<String, String> {
    let url = url.trim();
    if url.is_empty() {
        return Err(tr!("Escribe la dirección de la página (https://…).", "Enter the page address (https://…).").to_owned());
    }
    let lower = url.to_ascii_lowercase();
    let rest = ["https://", "http://", "file://"].iter().find_map(|scheme| lower.strip_prefix(scheme));
    match rest {
        Some(rest) if !rest.trim_matches('/').is_empty() && !url.chars().any(char::is_control) => Ok(url.to_owned()),
        _ => Err(tr!(
            "Dirección no admitida: solo https://, http:// o file://",
            "Unsupported address: only https://, http:// or file:// pages"
        )
        .to_owned()),
    }
}

/// Standard base64 (padding optional), as DevTools sends pictures: a table lookup per character,
/// fast enough for a few megabytes a second.
pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    const INVALID: u8 = 0xFF;
    static TABLE: std::sync::LazyLock<[u8; 256]> = std::sync::LazyLock::new(|| {
        let mut table = [INVALID; 256];
        for (i, &c) in b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/".iter().enumerate() {
            table[c as usize] = i as u8;
        }
        table
    });
    let bytes = text.trim_end().trim_end_matches('=').as_bytes();
    if bytes.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3 + 3);
    for chunk in bytes.chunks(4) {
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            let v = TABLE[c as usize];
            if v == INVALID {
                return None;
            }
            n |= u32::from(v) << (18 - 6 * i);
        }
        out.extend_from_slice(&n.to_be_bytes()[1..chunk.len()]);
    }
    Some(out)
}

/// A screencast frame (base64 PNG) as a picture, its transparency kept.
pub fn decode_frame(data: &str) -> Result<Bitmap, String> {
    let png = base64_decode(data).ok_or_else(|| tr!("imagen del navegador dañada", "damaged picture from the browser").to_owned())?;
    crate::overlay::decode_png(std::io::Cursor::new(png))
}

/// What every page gets, as in OBS: a clear background, no margin, no scroll bars.
const BASE_CSS: &str = "body { background-color: rgba(0, 0, 0, 0); margin: 0px auto; overflow: hidden; }";

/// JavaScript adding the base style and `css` to the page (once, when its document is ready).
pub fn css_script(css: &str) -> String {
    let style = serde_json::Value::String(format!("{BASE_CSS}\n{css}")).to_string();
    format!(
        "(function(){{var css={style};function add(){{if(document.getElementById('livox-css'))return;var s=document.createElement('style');s.id='livox-css';s.textContent=css;(document.head||document.documentElement).appendChild(s);}}if(document.readyState==='loading'){{document.addEventListener('DOMContentLoaded',add);}}else{{add();}}}})();"
    )
}

/// A page of the browser, as its DevTools `/json/list` lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub struct PageTarget {
    pub id: String,
    pub url: String,
    /// Its DevTools connection (`ws://…`).
    pub socket: String,
}

/// The browser's own pages, never the layer's.
const INTERNAL_PAGES: [&str; 8] = ["devtools://", "chrome-extension://", "extension://", "edge://", "chrome://", "chrome-untrusted://", "edge-untrusted://", "about:devtools"];

/// The page to show the layer in, from `/json/list`: `previous` (the one shown so far) if it is
/// still there, else a blank page, else any other page of the layer. Workers, iframes, background
/// and extension pages, DevTools and the browser's own `edge://` pages are passed over.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn pick_page_target(list: &str, previous: Option<&str>) -> Option<PageTarget> {
    let targets: Vec<serde_json::Value> = serde_json::from_str(list).ok()?;
    let text = |t: &serde_json::Value, key: &str| t.get(key).and_then(serde_json::Value::as_str).unwrap_or_default().to_owned();
    targets
        .iter()
        .filter(|t| t.get("type").and_then(serde_json::Value::as_str) == Some("page"))
        .map(|t| PageTarget { id: text(t, "id"), url: text(t, "url"), socket: text(t, "webSocketDebuggerUrl") })
        .filter(|t| t.socket.starts_with("ws://") && !t.id.is_empty())
        .filter(|t| {
            let url = t.url.to_ascii_lowercase();
            !INTERNAL_PAGES.iter().any(|internal| url.starts_with(internal))
        })
        .min_by_key(|t| match () {
            () if previous == Some(t.id.as_str()) => 0,
            () if t.url == "about:blank" || t.url.is_empty() => 1,
            () => 2,
        })
}

/// Whether a DevTools error says the connection's page is not there just now: between two
/// documents after a redirect to another site, or its renderer swapped (cross-origin isolation),
/// as in `{"code":-32000,"message":"Not attached to an active page"}`. Such a command is tried
/// again, or the page attached again; other errors (`-32000` is also "Cannot navigate to invalid
/// URL") are not.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn is_detached(error: &str) -> bool {
    const DETACHED: [&str; 6] = [
        "not attached to an active page",
        "no target with given id",
        "session with given id not found",
        "target closed",
        "inspected target navigated or closed",
        "target detached",
    ];
    let error = error.to_ascii_lowercase();
    DETACHED.iter().any(|phrase| error.contains(phrase))
}

/// The browser's user agent without its headless mark (`HeadlessChrome/…`, `HeadlessEdg/…`),
/// as the same browser in a window sends it; `None` if it has none.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn normal_user_agent(user_agent: &str) -> Option<String> {
    let user_agent = user_agent.trim();
    if !user_agent.contains("Headless") {
        return None;
    }
    let normal = user_agent.replace("HeadlessChrome", "Chrome").replace("HeadlessEdg", "Edg").replace("Headless", "");
    Some(normal.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// Whether a DevTools event is a new document in the page itself, not in one of its frames.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn is_main_frame_navigation(event: &serde_json::Value) -> bool {
    event.get("method").and_then(serde_json::Value::as_str) == Some("Page.frameNavigated")
        && event.pointer("/params/frame").is_some_and(|frame| frame.get("parentId").is_none_or(serde_json::Value::is_null))
}

/// How long after the last screencast frame (once every frame has been acknowledged) to take one
/// `Page.captureScreenshot`. Chromium's `Page.startScreencast` can drop the final paint when an
/// alert hides itself right after an animation; one settle snapshot guarantees the cleared frame
/// reaches the canvas while costing nothing while the page stays idle.
#[cfg_attr(not(windows), allow(dead_code))]
const SETTLE_DELAY: Duration = Duration::from_millis(350);

/// Pacing for `Page.screencastFrameAck` and the single settle snapshot after an animation stops.
#[cfg_attr(not(windows), allow(dead_code))]
struct ScreencastFlow {
    interval: Duration,
    last_ack: Option<Instant>,
    /// Every frame Chromium sends must be acknowledged, or its in-flight window fills up and
    /// `Page.startScreencast` stops sending frames permanently.
    pending_acks: VecDeque<i64>,
    need_settle: bool,
    quiet_since: Option<Instant>,
    settle_id: Option<i64>,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl ScreencastFlow {
    fn new(fps: u32) -> Self {
        Self {
            interval: Duration::from_secs_f64(1.0 / f64::from(fps.max(1))),
            last_ack: None,
            pending_acks: VecDeque::new(),
            need_settle: false,
            quiet_since: None,
            settle_id: None,
        }
    }

    fn on_frame(&mut self, session_id: Option<i64>) {
        if let Some(id) = session_id {
            self.pending_acks.push_back(id);
        }
        self.need_settle = true;
        self.quiet_since = None;
    }

    fn next_ack(&mut self, now: Instant) -> Option<i64> {
        if self.pending_acks.is_empty() {
            return None;
        }
        if self.last_ack.is_none_or(|at| now.duration_since(at) >= self.interval) {
            self.last_ack = Some(now);
            return self.pending_acks.pop_front();
        }
        None
    }

    fn should_settle(&mut self, now: Instant) -> bool {
        if !self.need_settle || self.settle_id.is_some() || !self.pending_acks.is_empty() {
            self.quiet_since = None;
            return false;
        }
        let since = *self.quiet_since.get_or_insert(now);
        now.duration_since(since) >= SETTLE_DELAY
    }

    fn settle_sent(&mut self, id: i64) {
        self.settle_id = Some(id);
        self.need_settle = false;
        self.quiet_since = None;
    }

    /// Returns `Some(true)` if `id` is our settle snapshot and no newer screencast frame arrived
    /// while it was in flight; `Some(false)` if it is now stale; `None` for other commands.
    fn on_answer(&mut self, id: i64) -> Option<bool> {
        if self.settle_id == Some(id) {
            self.settle_id = None;
            Some(!self.need_settle)
        } else {
            None
        }
    }

    fn reset(&mut self) {
        self.pending_acks.clear();
        self.need_settle = false;
        self.quiet_since = None;
        self.settle_id = None;
    }
}

/// How a browser layer is doing, for its properties and the Sources dock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Loading,
    Active,
    Error(String),
}

/// What a layer's worker shares with the window.
struct Shared {
    stop: AtomicBool,
    frame: Mutex<Option<Arc<Bitmap>>>,
    status: Mutex<Status>,
}

impl Shared {
    fn set_status(&self, status: Status) {
        *self.status.lock().unwrap() = status;
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }
}

/// One layer's browser. Dropping it closes the browser (its thread ends within a moment, and
/// with it the job that holds the browser's processes).
struct Worker {
    item: BrowserItem,
    shared: Arc<Shared>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
    }
}

/// The browsers of the browser layers that should run, by layer id.
#[derive(Default)]
pub struct BrowserSources {
    workers: HashMap<u64, Worker>,
}

impl BrowserSources {
    /// Runs a browser for each of `wanted` (layer id, settings), started again when its settings
    /// change or Refresh is pressed; the others are closed.
    pub fn sync(&mut self, wanted: &[(u64, BrowserItem)], ctx: &eframe::egui::Context) {
        self.workers.retain(|id, worker| wanted.iter().any(|(w, item)| w == id && *item == worker.item));
        for (id, item) in wanted {
            if self.workers.contains_key(id) {
                continue;
            }
            let shared = Arc::new(Shared { stop: AtomicBool::new(false), frame: Mutex::new(None), status: Mutex::new(Status::Loading) });
            start(*id, item.clone(), shared.clone(), ctx.clone());
            self.workers.insert(*id, Worker { item: item.clone(), shared });
        }
    }

    /// The layer's last picture.
    pub fn bitmap(&self, id: u64) -> Option<Arc<Bitmap>> {
        self.workers.get(&id).and_then(|w| w.shared.frame.lock().unwrap().clone())
    }

    /// How the layer's browser is doing; `None` while none runs (hidden, say).
    pub fn status(&self, id: u64) -> Option<Status> {
        self.workers.get(&id).map(|w| w.shared.status.lock().unwrap().clone())
    }

    /// The layers whose browser runs.
    #[cfg(test)]
    pub fn running(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = self.workers.keys().copied().collect();
        ids.sort_unstable();
        ids
    }
}

/// Only Windows has the browser source for now.
#[cfg(not(windows))]
fn start(_id: u64, _item: BrowserItem, shared: Arc<Shared>, _ctx: eframe::egui::Context) {
    shared.set_status(Status::Error(unavailable().to_owned()));
}

/// Why there is no browser source here.
#[cfg_attr(windows, allow(dead_code))]
pub fn unavailable() -> &'static str {
    tr!("La fuente de navegador por ahora solo está disponible en Windows.", "Browser Source is currently only available on Windows.")
}

#[cfg(windows)]
fn start(id: u64, item: BrowserItem, shared: Arc<Shared>, ctx: eframe::egui::Context) {
    // In tests no browser is started: they look at which layers would run one.
    if cfg!(test) {
        return;
    }
    let _ = std::thread::Builder::new().name(format!("browser-{id}")).spawn(move || win::run(id, &item, &shared, &ctx));
}

#[cfg(windows)]
mod win {
    use std::collections::VecDeque;
    use std::net::TcpStream;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};
    use tungstenite::Message;
    use tungstenite::stream::MaybeTlsStream;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_TIMEOUT};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
        QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
    };
    use windows::Win32::System::Threading::{
        CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
        PROCESS_INFORMATION, ResumeThread, STARTUPINFOW, TerminateProcess, WaitForSingleObject,
    };
    use windows::core::{PCWSTR, PWSTR};

    use super::{
        BrowserItem, PageTarget, ScreencastFlow, Shared, Status, css_script, decode_frame,
        is_detached, is_main_frame_navigation, normal_user_agent, pick_page_target, validate_url,
    };
    use crate::i18n::tr;

    /// Why a browser session ended: worth starting it again, or not (no browser installed).
    enum End {
        Retry(String),
        Fatal(String),
        /// The connection lost its page (a redirect, a swap of renderer): attach again. Never
        /// leaves `session`.
        Detached(String),
    }

    /// Runs the layer's browser until the layer no longer wants it, starting it again if it
    /// crashes or the page's connection drops.
    pub(super) fn run(id: u64, item: &BrowserItem, shared: &Arc<Shared>, ctx: &eframe::egui::Context) {
        let url = match validate_url(&item.url) {
            Ok(url) => url,
            Err(e) => return shared.set_status(Status::Error(e)),
        };
        // Settings typed into Properties change at every key: a browser starts only once they
        // have stayed the same for a moment (a newer worker replaces this one before that).
        let settled = Instant::now() + Duration::from_millis(700);
        while Instant::now() < settled {
            if shared.stopped() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        while !shared.stopped() {
            shared.set_status(Status::Loading);
            match session(id, item, &url, shared, ctx) {
                Ok(()) => return,
                Err(End::Fatal(e)) => {
                    shared.set_status(Status::Error(e));
                    ctx.request_repaint();
                    return;
                }
                Err(End::Retry(e) | End::Detached(e)) => {
                    shared.set_status(Status::Error(e));
                    ctx.request_repaint();
                }
            }
            let until = Instant::now() + Duration::from_secs(5);
            while Instant::now() < until && !shared.stopped() {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }

    /// Microsoft Edge, as the TikTok login finds it, or Chrome when Edge is missing.
    fn browser_path() -> Option<PathBuf> {
        crate::tiktok::edge_path().or_else(|| {
            ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
                .iter()
                .filter_map(std::env::var_os)
                .map(|base| PathBuf::from(base).join("Google").join("Chrome").join("Application").join("chrome.exe"))
                .find(|p| p.is_file())
        })
    }

    fn profile_dir(id: u64) -> Result<PathBuf, String> {
        let dir = dirs::config_dir().ok_or_else(|| "no application data folder".to_owned())?.join("livox").join("browser-overlays").join(id.to_string());
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        Ok(dir)
    }

    /// The command line: a headless browser with a profile of its own, its DevTools port picked by
    /// the system, opening a blank page the page asked for is then loaded into.
    fn command_line(exe: &Path, profile: &Path, item: &BrowserItem) -> String {
        let quote = |s: &str| format!("\"{}\"", s.replace('"', ""));
        let mut args = vec![
            quote(&exe.display().to_string()),
            "--headless=new".to_owned(),
            "--remote-debugging-port=0".to_owned(),
            format!("--user-data-dir={}", quote(&profile.display().to_string())),
            "--disable-extensions".to_owned(),
            "--no-first-run".to_owned(),
            "--no-default-browser-check".to_owned(),
            "--disable-sync".to_owned(),
            // The browser's own traffic (updates, Safe Browsing lists, field trials), not the
            // page's: its WebSockets, server-sent events and web fonts are untouched.
            "--disable-background-networking".to_owned(),
            // No `navigator.webdriver`, which widgets with bot protection refuse to run under.
            "--disable-blink-features=AutomationControlled".to_owned(),
            "--disable-background-timer-throttling".to_owned(),
            "--disable-renderer-backgrounding".to_owned(),
            "--disable-backgrounding-occluded-windows".to_owned(),
            "--hide-scrollbars".to_owned(),
            "--autoplay-policy=no-user-gesture-required".to_owned(),
            format!("--window-size={},{}", item.width, item.height),
        ];
        if item.mute_audio {
            args.push("--mute-audio".to_owned());
        }
        args.push("about:blank".to_owned());
        args.join(" ")
    }

    /// Builds a `CREATE_UNICODE_ENVIRONMENT` block from `vars` without `__COMPAT_LAYER`.
    /// Windows Explorer / Start Menu injects `__COMPAT_LAYER=DetectorsAppHealth` (and similar
    /// shims); Edge and Chrome strip it by relaunching a child process and exiting the first one
    /// with code 0.
    fn env_without_compat_layer<I, K, V>(vars: I) -> Vec<u16>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<std::ffi::OsStr>,
        V: AsRef<std::ffi::OsStr>,
    {
        use std::os::windows::ffi::OsStrExt;

        let mut entries: Vec<(std::ffi::OsString, std::ffi::OsString)> = vars
            .into_iter()
            .filter_map(|(k, v)| {
                let key = k.as_ref().to_string_lossy();
                if key.is_empty() || key.contains(['=', '\0']) || key.eq_ignore_ascii_case("__COMPAT_LAYER") {
                    return None;
                }
                let val = v.as_ref();
                if val.encode_wide().any(|u| u == 0) {
                    return None;
                }
                Some((k.as_ref().to_os_string(), val.to_os_string()))
            })
            .collect();
        entries.sort_by_key(|(a, _)| a.to_string_lossy().to_uppercase());

        let mut block = Vec::new();
        for (k, v) in entries {
            block.extend(k.encode_wide());
            block.push(u16::from(b'='));
            block.extend(v.encode_wide());
            block.push(0);
        }
        if block.is_empty() {
            block.push(0);
        }
        block.push(0);
        block
    }

    /// A process started inside a job that kills it, and everything it starts, when the job's
    /// last handle closes: dropped, or LiVox gone (even killed), the browser goes.
    struct Job {
        job: HANDLE,
        process: HANDLE,
    }

    // The handles are only used from the thread that owns the job, or closed by it.
    unsafe impl Send for Job {}

    impl Job {
        fn spawn(command_line: &str) -> Result<Self, String> {
            unsafe {
                let job = CreateJobObjectW(None, PCWSTR::null()).map_err(|e| e.to_string())?;
                let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let set = SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const core::ffi::c_void,
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if let Err(e) = set {
                    let _ = CloseHandle(job);
                    return Err(e.to_string());
                }
                let startup = STARTUPINFOW { cb: size_of::<STARTUPINFOW>() as u32, ..Default::default() };
                let mut process = PROCESS_INFORMATION::default();
                let mut line: Vec<u16> = command_line.encode_utf16().chain([0]).collect();
                let env_block = env_without_compat_layer(std::env::vars_os());
                // Suspended until it is in the job, so nothing it starts escapes it.
                let created = CreateProcessW(
                    PCWSTR::null(),
                    Some(PWSTR(line.as_mut_ptr())),
                    None,
                    None,
                    false,
                    CREATE_SUSPENDED | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
                    Some(env_block.as_ptr() as *const core::ffi::c_void),
                    PCWSTR::null(),
                    &startup,
                    &mut process,
                );
                if let Err(e) = created {
                    let _ = CloseHandle(job);
                    return Err(e.to_string());
                }
                if let Err(e) = AssignProcessToJobObject(job, process.hProcess) {
                    let _ = TerminateProcess(process.hProcess, 1);
                    let _ = CloseHandle(process.hThread);
                    let _ = CloseHandle(process.hProcess);
                    let _ = CloseHandle(job);
                    return Err(e.to_string());
                }
                ResumeThread(process.hThread);
                let _ = CloseHandle(process.hThread);
                Ok(Self { job, process: process.hProcess })
            }
        }

        /// Whether any process in the job is still running (not only the first one: Edge or
        /// Chrome may relaunch a child inside the same job and exit the initial process).
        fn alive(&self) -> bool {
            unsafe {
                let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
                let queried = QueryInformationJobObject(
                    Some(self.job),
                    JobObjectBasicAccountingInformation,
                    &mut accounting as *mut _ as *mut core::ffi::c_void,
                    size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    None,
                );
                if queried.is_ok() {
                    return accounting.ActiveProcesses > 0;
                }
                WaitForSingleObject(self.process, 0) == WAIT_TIMEOUT
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            unsafe {
                let _ = TerminateJobObject(self.job, 0);
                let _ = CloseHandle(self.process);
                let _ = CloseHandle(self.job);
            }
        }
    }

    /// How many times a session attaches again to its page (after a redirect or a swap of the
    /// page's renderer) before the browser is started again; counted afresh after a calm spell.
    const MAX_REATTACH: u32 = 5;
    /// How many times `Page.startScreencast` is tried while the page is between two documents.
    const SCREENCAST_ATTEMPTS: u32 = 5;
    /// How long a page is waited for after `Page.navigate`: a widget kept open by a stream (SSE,
    /// WebSocket) may never fire its load event.
    const LOAD_WAIT: Duration = Duration::from_millis(4500);

    /// Waits `time`, looking at `stop` meanwhile; false if the layer was stopped.
    fn pause(shared: &Shared, time: Duration) -> bool {
        let until = Instant::now() + time;
        while Instant::now() < until {
            if shared.stopped() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        !shared.stopped()
    }

    /// A CDP error as an `End`: one saying the page is not attached (its document changed under
    /// it) asks for the page to be attached again, the rest for the browser to be started again.
    fn ended(error: String) -> End {
        if is_detached(&error) { End::Detached(error) } else { End::Retry(error) }
    }

    /// One run of the browser, until the layer no longer wants it (`Ok`) or it fails.
    fn session(id: u64, item: &BrowserItem, url: &str, shared: &Shared, ctx: &eframe::egui::Context) -> Result<(), End> {
        let exe = browser_path().ok_or_else(|| {
            End::Fatal(tr!("No se encontró Microsoft Edge (ni Chrome). Instálalo para usar la fuente de navegador.", "Microsoft Edge (or Chrome) was not found. Install it to use the Browser Source.").to_owned())
        })?;
        let profile = profile_dir(id).map_err(End::Fatal)?;
        let port_file = profile.join("DevToolsActivePort");
        let _ = std::fs::remove_file(&port_file);
        let job = Job::spawn(&command_line(&exe, &profile, item)).map_err(|e| End::Fatal(tr!("No se pudo abrir el navegador: {}", "Could not open the browser: {}", e)))?;

        let deadline = Instant::now() + Duration::from_secs(20);
        let port = loop {
            if shared.stopped() {
                return Ok(());
            }
            if let Some(port) = std::fs::read_to_string(&port_file).ok().and_then(|t| t.lines().next()?.trim().parse::<u16>().ok()) {
                break port;
            }
            if !job.alive() || Instant::now() > deadline {
                return Err(End::Retry(tr!("El navegador no respondió.", "The browser did not respond.").to_owned()));
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        // The browser's own user agent, without "Headless" in it: some widgets refuse a headless one.
        let user_agent = crate::platform::sys::http_get(&format!("http://127.0.0.1:{port}/json/version"))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|version| version.get("User-Agent").and_then(Value::as_str).and_then(normal_user_agent));
        let Some(mut target) = page_target(port, shared, None)? else { return Ok(()) };
        let mut cdp = Cdp::connect(&target.socket).map_err(End::Retry)?;
        let mut navigate = true;
        let mut reattached = 0;
        let result = loop {
            let attached = Instant::now();
            match drive(&mut cdp, item, url, navigate, user_agent.as_deref(), shared, ctx, &job) {
                // The page changed under the connection (a redirect to another site, a renderer
                // swap): the page as the browser now lists it is attached again, as it is.
                Err(End::Detached(e)) => {
                    if attached.elapsed() > Duration::from_secs(30) {
                        reattached = 0;
                    }
                    reattached += 1;
                    if reattached > MAX_REATTACH || !job.alive() {
                        break Err(End::Retry(e));
                    }
                    if !pause(shared, Duration::from_millis(300) * reattached) {
                        break Ok(());
                    }
                    match page_target(port, shared, Some(&target.id)) {
                        Ok(Some(found)) => match Cdp::connect(&found.socket) {
                            Ok(connection) => {
                                // Loaded already, unless it is (still or again) a blank page.
                                navigate = found.url == "about:blank";
                                (target, cdp) = (found, connection);
                            }
                            Err(e) => break Err(End::Retry(e)),
                        },
                        Ok(None) => break Ok(()),
                        Err(e) => break Err(e),
                    }
                }
                other => break other,
            }
        };
        // Asked to close; the job ends whatever is left of it when dropped.
        let _ = cdp.send("Browser.close", json!({}));
        drop(job);
        result
    }

    /// The browser's page to show the layer in (`None` if stopped meanwhile): `previous` if it is
    /// still there, else a blank page, never one of the browser's own (DevTools, extensions). If
    /// the browser shows none for a while, a blank one is asked for.
    fn page_target(port: u16, shared: &Shared, previous: Option<&str>) -> Result<Option<PageTarget>, End> {
        let start = Instant::now();
        let mut asked_for_one = false;
        loop {
            if shared.stopped() {
                return Ok(None);
            }
            let list = crate::platform::sys::http_get(&format!("http://127.0.0.1:{port}/json/list"));
            if let Some(found) = list.ok().and_then(|text| pick_page_target(&text, previous)) {
                return Ok(Some(found));
            }
            if !asked_for_one && start.elapsed() > Duration::from_secs(4) {
                asked_for_one = true;
                new_blank_page(port);
            }
            if start.elapsed() > Duration::from_secs(10) {
                return Err(End::Retry(tr!("El navegador no respondió.", "The browser did not respond.").to_owned()));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Opens a blank page through the browser's own DevTools connection.
    fn new_blank_page(port: u16) {
        let socket = crate::platform::sys::http_get(&format!("http://127.0.0.1:{port}/json/version"))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|v| v.get("webSocketDebuggerUrl").and_then(Value::as_str).filter(|u| u.starts_with("ws://")).map(str::to_owned));
        if let Some(mut browser) = socket.and_then(|s| Cdp::connect(&s).ok()) {
            let _ = browser.call("Target.createTarget", json!({ "url": "about:blank" }));
        }
    }

    /// The page's size and clear background: set again after each new document, as a redirect
    /// to another site may start the page over in a new renderer.
    fn apply_look(cdp: &mut Cdp, item: &BrowserItem) -> Result<(), End> {
        cdp.call("Emulation.setDeviceMetricsOverride", json!({ "width": item.width, "height": item.height, "deviceScaleFactor": 1, "mobile": false })).map_err(ended)?;
        cdp.call("Emulation.setDefaultBackgroundColorOverride", json!({ "color": { "r": 0, "g": 0, "b": 0, "a": 0 } })).map_err(ended)?;
        Ok(())
    }

    /// The same, sent from the screencast loop without waiting for the answers.
    fn send_look(cdp: &mut Cdp, item: &BrowserItem, script: &str) -> Result<(), End> {
        cdp.send("Emulation.setDeviceMetricsOverride", json!({ "width": item.width, "height": item.height, "deviceScaleFactor": 1, "mobile": false })).map_err(End::Retry)?;
        cdp.send("Emulation.setDefaultBackgroundColorOverride", json!({ "color": { "r": 0, "g": 0, "b": 0, "a": 0 } })).map_err(End::Retry)?;
        cdp.send("Runtime.evaluate", json!({ "expression": script })).map_err(End::Retry)?;
        cdp.send("Page.bringToFront", json!({})).map_err(End::Retry)?;
        Ok(())
    }

    /// Waits for the page just asked for to load, `LOAD_WAIT` at most; false if stopped.
    fn wait_for_load(cdp: &mut Cdp, shared: &Shared) -> Result<bool, End> {
        let deadline = Instant::now() + LOAD_WAIT;
        while Instant::now() < deadline {
            if shared.stopped() {
                return Ok(false);
            }
            let Some(event) = cdp.next_event().map_err(End::Retry)? else { continue };
            match event.get("method").and_then(Value::as_str) {
                Some("Page.loadEventFired") => break,
                Some("Inspector.targetCrashed") => return Err(End::Retry(tr!("El navegador se cerró.", "The browser closed.").to_owned())),
                Some("Inspector.detached" | "Target.detachedFromTarget") => return Err(End::Detached("Inspector.detached".to_owned())),
                _ => {}
            }
        }
        Ok(true)
    }

    /// Starts the screencast, trying again while the page is between two documents (CDP's
    /// `-32000 Not attached to an active page`); after that, the page is attached again.
    fn start_screencast(cdp: &mut Cdp, item: &BrowserItem, shared: &Shared) -> Result<(), End> {
        let params = json!({ "format": "png", "maxWidth": item.width, "maxHeight": item.height, "everyNthFrame": 1 });
        let mut attempt = 1;
        loop {
            match cdp.call("Page.startScreencast", params.clone()) {
                Ok(_) => return Ok(()),
                Err(e) if is_detached(&e) && attempt < SCREENCAST_ATTEMPTS => {
                    if !pause(shared, Duration::from_millis(250) * attempt) {
                        return Ok(());
                    }
                    let _ = cdp.call("Page.bringToFront", json!({}));
                    attempt += 1;
                }
                Err(e) => return Err(ended(e)),
            }
        }
    }

    /// Sets the page up (its user agent, size, a clear background, the style), loads it if
    /// `navigate`, then turns its screencast frames into pictures, at most `fps` a second (a
    /// frame is acknowledged, and the next one sent, no sooner). A new document in the page (a
    /// redirect, a reload) gets the same set-up and the screencast started again.
    #[allow(clippy::too_many_arguments)]
    fn drive(cdp: &mut Cdp, item: &BrowserItem, url: &str, navigate: bool, user_agent: Option<&str>, shared: &Shared, ctx: &eframe::egui::Context, job: &Job) -> Result<(), End> {
        let script = css_script(&item.css);
        cdp.call("Page.enable", json!({})).map_err(ended)?;
        // For `Inspector.detached` and `Inspector.targetCrashed`.
        let _ = cdp.call("Inspector.enable", json!({}));
        if let Some(user_agent) = user_agent {
            cdp.call("Emulation.setUserAgentOverride", json!({ "userAgent": user_agent })).map_err(ended)?;
        }
        // A page that checks it has the focus (or is shown) behaves as in a window in front.
        let _ = cdp.call("Emulation.setFocusEmulationEnabled", json!({ "enabled": true }));
        apply_look(cdp, item)?;
        cdp.call("Page.addScriptToEvaluateOnNewDocument", json!({ "source": script })).map_err(ended)?;
        if navigate {
            let navigated = cdp.call("Page.navigate", json!({ "url": url })).map_err(ended)?;
            if let Some(error) = navigated.get("errorText").and_then(Value::as_str).filter(|e| !e.is_empty()) {
                return Err(End::Retry(tr!("No se pudo cargar la página: {}", "Could not load the page: {}", error)));
            }
            if !wait_for_load(cdp, shared)? {
                return Ok(());
            }
            // The page may now be in another renderer than the blank one was.
            apply_look(cdp, item)?;
        }
        // Into the page now too, for one whose document was made before the script was set.
        let _ = cdp.call("Runtime.evaluate", json!({ "expression": script }));
        let _ = cdp.call("Page.bringToFront", json!({}));
        start_screencast(cdp, item, shared)?;

        let mut flow = ScreencastFlow::new(item.fps);
        // The screencast started again after a new document: when, the command's id, and how
        // many times in a row the page was not attached.
        let mut restart_at: Option<Instant> = None;
        let mut restart_id: Option<i64> = None;
        let mut restart_failures = 0;
        loop {
            if shared.stopped() {
                return Ok(());
            }
            if !job.alive() {
                return Err(End::Retry(tr!("El navegador se cerró.", "The browser closed.").to_owned()));
            }
            let now = Instant::now();
            if let Some(session) = flow.next_ack(now) {
                cdp.send("Page.screencastFrameAck", json!({ "sessionId": session })).map_err(End::Retry)?;
            }
            if restart_at.is_none() && restart_id.is_none() && flow.should_settle(now) {
                let id = cdp.send("Page.captureScreenshot", json!({ "format": "png", "fromSurface": true })).map_err(End::Retry)?;
                flow.settle_sent(id);
            }
            if restart_at.is_some_and(|at| now >= at) {
                restart_at = None;
                flow.reset();
                let params = json!({ "format": "png", "maxWidth": item.width, "maxHeight": item.height, "everyNthFrame": 1 });
                restart_id = Some(cdp.send("Page.startScreencast", params).map_err(End::Retry)?);
            }
            let Some(event) = cdp.next_event().map_err(End::Retry)? else { continue };
            // An answer: settle snapshot, screencast restart, or a failed command.
            if let Some(id) = event.get("id").and_then(Value::as_i64) {
                let error = event.get("error").map(Value::to_string);
                if let Some(apply) = flow.on_answer(id) {
                    if let Some(e) = error {
                        if is_detached(&e) && restart_id.is_none() {
                            restart_at.get_or_insert(Instant::now() + Duration::from_millis(300));
                        }
                    } else if apply
                        && let Some(data) = event.pointer("/result/data").and_then(Value::as_str)
                        && let Ok(bitmap) = decode_frame(data)
                    {
                        *shared.frame.lock().unwrap() = Some(Arc::new(bitmap));
                        shared.set_status(Status::Active);
                        ctx.request_repaint();
                    }
                    continue;
                }
                if id == restart_id.unwrap_or(-1) {
                    restart_id = None;
                    match error {
                        None => restart_failures = 0,
                        Some(e) if is_detached(&e) => {
                            restart_failures += 1;
                            if restart_failures >= SCREENCAST_ATTEMPTS {
                                return Err(End::Detached(format!("Page.startScreencast: {e}")));
                            }
                            restart_at = Some(Instant::now() + Duration::from_millis(300) * restart_failures);
                        }
                        Some(e) => return Err(End::Retry(format!("Page.startScreencast: {e}"))),
                    }
                } else if error.is_some_and(|e| is_detached(&e)) && restart_id.is_none() {
                    // A command sent while the page changed documents: the screencast with it.
                    restart_at.get_or_insert(Instant::now() + Duration::from_millis(300));
                }
                continue;
            }
            match event.get("method").and_then(Value::as_str) {
                Some("Page.screencastFrame") => {
                    let params = event.get("params").cloned().unwrap_or(Value::Null);
                    flow.on_frame(params.get("sessionId").and_then(Value::as_i64));
                    restart_failures = 0;
                    if let Some(data) = params.get("data").and_then(Value::as_str) {
                        match decode_frame(data) {
                            Ok(bitmap) => {
                                *shared.frame.lock().unwrap() = Some(Arc::new(bitmap));
                                shared.set_status(Status::Active);
                                ctx.request_repaint();
                            }
                            Err(e) => shared.set_status(Status::Error(e)),
                        }
                    }
                }
                // A new document in the page (a redirect, a reload, a widget moving itself): its
                // size, clear background and style again, and the screencast started again.
                Some("Page.frameNavigated") if is_main_frame_navigation(&event) => {
                    send_look(cdp, item, &script)?;
                    restart_at = Some(Instant::now());
                }
                Some("Page.loadEventFired") => {
                    cdp.send("Runtime.evaluate", json!({ "expression": script })).map_err(End::Retry)?;
                }
                Some("Inspector.targetCrashed") => {
                    return Err(End::Retry(tr!("El navegador se cerró.", "The browser closed.").to_owned()));
                }
                // The connection lost its page (replaced after a swap): attached again.
                Some("Inspector.detached" | "Target.detachedFromTarget") => {
                    return Err(End::Detached("Inspector.detached".to_owned()));
                }
                _ => {}
            }
        }
    }

    /// A DevTools protocol connection.
    struct Cdp {
        socket: tungstenite::WebSocket<MaybeTlsStream<TcpStream>>,
        next_id: i64,
        /// Events that came while an answer was waited for, given out next.
        backlog: VecDeque<Value>,
    }

    impl Cdp {
        /// Events kept while an answer is waited for, at most.
        const BACKLOG: usize = 256;

        fn connect(url: &str) -> Result<Self, String> {
            let (socket, _) = tungstenite::connect(url).map_err(|e| tr!("No se pudo conectar con el navegador: {}", "Could not connect to the browser: {}", e))?;
            if let MaybeTlsStream::Plain(stream) = socket.get_ref() {
                let _ = stream.set_read_timeout(Some(Duration::from_millis(15)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
            }
            Ok(Self { socket, next_id: 1, backlog: VecDeque::new() })
        }

        /// Sends a command without waiting for its answer; returns its id.
        fn send(&mut self, method: &str, params: Value) -> Result<i64, String> {
            let id = self.next_id;
            self.next_id += 1;
            let message = json!({ "id": id, "method": method, "params": params });
            self.socket.send(Message::text(message.to_string())).map_err(|e| e.to_string())?;
            Ok(id)
        }

        /// Sends a command and waits for its answer. Events meanwhile are kept for
        /// `next_event` (a screencast frame among them is still acknowledged); other answers
        /// are dropped.
        fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
            let id = self.send(method, params)?;
            let deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < deadline {
                let Some(message) = self.read()? else { continue };
                if message.get("id").and_then(Value::as_i64) == Some(id) {
                    if let Some(error) = message.get("error") {
                        return Err(format!("{method}: {error}"));
                    }
                    return Ok(message.get("result").cloned().unwrap_or(Value::Null));
                }
                if message.get("method").is_some() {
                    if self.backlog.len() >= Self::BACKLOG {
                        self.backlog.pop_front();
                    }
                    self.backlog.push_back(message);
                }
            }
            Err(format!("{method}: no answer"))
        }

        /// The next message, or `None` if none came within the read timeout.
        fn next_event(&mut self) -> Result<Option<Value>, String> {
            match self.backlog.pop_front() {
                Some(event) => Ok(Some(event)),
                None => self.read(),
            }
        }

        /// The next message from the socket.
        fn read(&mut self) -> Result<Option<Value>, String> {
            match self.socket.read() {
                Ok(Message::Text(text)) => Ok(serde_json::from_str(text.as_str()).ok()),
                Ok(Message::Ping(data)) => {
                    let _ = self.socket.send(Message::Pong(data));
                    Ok(None)
                }
                Ok(Message::Close(_)) => Err(tr!("El navegador se cerró.", "The browser closed.").to_owned()),
                Ok(_) => Ok(None),
                Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => Ok(None),
                Err(e) => Err(e.to_string()),
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_browser_starts_headless_with_its_own_profile_and_muted_when_asked() {
            let item = BrowserItem { width: 640, height: 360, mute_audio: true, ..BrowserItem::default() };
            let line = command_line(Path::new(r"C:\Edge\msedge.exe"), Path::new(r"C:\Users\u\AppData\Roaming\livox\browser-overlays\7"), &item);
            for arg in [
                "--headless=new",
                "--remote-debugging-port=0",
                "--disable-extensions",
                "--no-first-run",
                "--autoplay-policy=no-user-gesture-required",
                "--disable-blink-features=AutomationControlled",
                "--mute-audio",
                "--window-size=640,360",
            ] {
                assert!(line.contains(arg), "{arg} missing from {line}");
            }
            assert!(line.starts_with("\"C:\\Edge\\msedge.exe\""), "{line}");
            assert!(line.contains(r#"--user-data-dir="C:\Users\u\AppData\Roaming\livox\browser-overlays\7""#), "{line}");
            let loud = command_line(Path::new("msedge.exe"), Path::new("p"), &BrowserItem::default());
            assert!(!loud.contains("--mute-audio"), "alerts are heard by default");
        }

        /// With a real browser: `LIVOX_BROWSER_URL=https://… cargo test -- --ignored live_page`
        /// (example.com when unset); a frame must come within 40 seconds.
        #[test]
        #[ignore = "starts Microsoft Edge and opens a web page"]
        fn live_page_sends_frames() {
            let url = std::env::var("LIVOX_BROWSER_URL").unwrap_or_else(|_| "https://example.com/".to_owned());
            let item = BrowserItem { url, ..BrowserItem::default() };
            let shared = Arc::new(Shared { stop: std::sync::atomic::AtomicBool::new(false), frame: std::sync::Mutex::new(None), status: std::sync::Mutex::new(Status::Loading) });
            let ctx = eframe::egui::Context::default();
            let (worker_shared, worker_item) = (shared.clone(), item.clone());
            let id = 900_000 + u64::from(std::process::id());
            let worker = std::thread::spawn(move || run(id, &worker_item, &worker_shared, &ctx));
            let deadline = Instant::now() + Duration::from_secs(40);
            let mut statuses = Vec::new();
            while Instant::now() < deadline && shared.frame.lock().unwrap().is_none() {
                let status = shared.status.lock().unwrap().clone();
                if statuses.last() != Some(&status) {
                    eprintln!("{status:?}");
                    statuses.push(status);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let frame = shared.frame.lock().unwrap().clone();
            shared.stop.store(true, std::sync::atomic::Ordering::Release);
            let _ = worker.join();
            let frame = frame.unwrap_or_else(|| panic!("no frame; statuses: {statuses:?}"));
            eprintln!("frame {}×{}", frame.width, frame.height);
            assert_eq!((frame.width, frame.height), (item.width, item.height));
            if let Some(dir) = dirs::config_dir() {
                let _ = std::fs::remove_dir_all(dir.join("livox").join("browser-overlays").join(id.to_string()));
            }
        }

        /// With a real browser: an animated alert that hides itself must clear back to transparent
        /// rather than freezing on its last animated frame.
        #[test]
        #[ignore = "starts Microsoft Edge and runs an animated alert page"]
        fn live_alert_clears_when_hidden() {
            let html_path = std::env::temp_dir().join(format!("livox-alert-{}.html", std::process::id()));
            std::fs::write(
                &html_path,
                r#"<!doctype html><html><body style="margin:0;background:transparent;">
<div id="box" style="width:300px;height:200px;background:#00ff88;font:40px sans-serif;">ALERT</div>
<script>
const box = document.getElementById('box');
const start = performance.now();
let n = 0;
function tick(now) {
  n++;
  if (now - start < 1500) {
    box.textContent = 'ALERT ' + n;
    box.style.background = `hsl(${(n * 9) % 360}, 85%, 50%)`;
    requestAnimationFrame(tick);
  } else {
    box.style.display = 'none';
  }
}
requestAnimationFrame(tick);
</script></body></html>"#,
            )
            .expect("write alert html");
            let url = format!("file:///{}", html_path.display().to_string().replace('\\', "/"));
            let item = BrowserItem { url, fps: 20, ..BrowserItem::default() };
            let shared = Arc::new(Shared {
                stop: std::sync::atomic::AtomicBool::new(false),
                frame: std::sync::Mutex::new(None),
                status: std::sync::Mutex::new(Status::Loading),
            });
            let ctx = eframe::egui::Context::default();
            let (worker_shared, worker_item) = (shared.clone(), item.clone());
            let id = 950_000 + u64::from(std::process::id());
            let worker = std::thread::spawn(move || run(id, &worker_item, &worker_shared, &ctx));

            let opaque_pixels = |b: &crate::overlay::Bitmap| b.rgba.as_chunks::<4>().0.iter().filter(|p| p[3] > 0).count();
            let deadline = Instant::now() + Duration::from_secs(20);
            let (mut saw_alert, mut cleared) = (false, false);
            let mut last_opaque = usize::MAX;
            while Instant::now() < deadline {
                if let Some(frame) = shared.frame.lock().unwrap().clone() {
                    last_opaque = opaque_pixels(&frame);
                    if last_opaque > 10_000 {
                        saw_alert = true;
                    } else if saw_alert && last_opaque == 0 {
                        cleared = true;
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            shared.stop.store(true, std::sync::atomic::Ordering::Release);
            let _ = worker.join();
            let _ = std::fs::remove_file(&html_path);
            if let Some(dir) = dirs::config_dir() {
                let _ = std::fs::remove_dir_all(dir.join("livox").join("browser-overlays").join(id.to_string()));
            }
            eprintln!("saw_alert={saw_alert} cleared={cleared} last_opaque={last_opaque}");
            assert!(saw_alert, "alert never appeared on screen");
            assert!(cleared, "alert stayed stuck with {last_opaque} opaque pixels after hiding");
        }

        #[test]
        fn a_process_in_the_job_ends_when_the_job_is_dropped() {
            // A process that would otherwise wait for a minute.
            let job = Job::spawn("cmd.exe /c ping -n 60 127.0.0.1 > nul").expect("cmd starts");
            assert!(job.alive());
            let process = job.process;
            // Kept open past the job, to see how it ended.
            let mut copy = HANDLE::default();
            unsafe {
                use windows::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle};
                use windows::Win32::System::Threading::GetCurrentProcess;
                DuplicateHandle(GetCurrentProcess(), process, GetCurrentProcess(), &mut copy, 0, false, DUPLICATE_SAME_ACCESS).unwrap();
            }
            drop(job);
            let ended = unsafe { WaitForSingleObject(copy, 5000) } != WAIT_TIMEOUT;
            unsafe {
                let _ = CloseHandle(copy);
            }
            assert!(ended, "the job left its process running");
        }

        #[test]
        fn compat_layer_is_stripped_from_the_browsers_environment() {
            let block = env_without_compat_layer([
                ("PATH", r"C:\Windows\System32"),
                ("__COMPAT_LAYER", "DetectorsAppHealth"),
                ("__compat_layer", "HIGHDPIAWARE"),
                ("APPDATA", r"C:\Users\u\AppData\Roaming"),
            ]);
            assert!(block.ends_with(&[0, 0]), "environment block must end with double NUL");
            let entries: Vec<String> = block[..block.len() - 1]
                .split(|&u| u == 0)
                .filter(|s| !s.is_empty())
                .map(String::from_utf16_lossy)
                .collect();
            assert_eq!(entries, [r"APPDATA=C:\Users\u\AppData\Roaming", r"PATH=C:\Windows\System32"]);
            let empty = env_without_compat_layer([("__COMPAT_LAYER", "DetectorsAppHealth")]);
            assert_eq!(empty, [0, 0]);
        }

        #[test]
        fn a_job_stays_alive_when_its_first_process_hands_off_to_a_child() {
            // The initial cmd.exe exits as soon as `start /b` spawns ping inside the same job.
            let job = Job::spawn(r#"cmd.exe /c start "" /b ping -n 60 127.0.0.1 > nul"#).expect("cmd starts");
            let first_exited = unsafe { WaitForSingleObject(job.process, 5000) } != WAIT_TIMEOUT;
            assert!(first_exited, "initial cmd.exe should exit right after spawning ping");
            assert!(job.alive(), "job must stay alive while the child process is still running");
            drop(job);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_pages_and_local_files_are_opened() {
        for ok in ["https://saweria.co/widgets/alert?streamKey=abc", "http://localhost:8080/overlay", "file:///C:/overlays/alert.html", "  HTTPS://Sociabuzz.com/x  "] {
            assert_eq!(validate_url(ok).as_deref(), Ok(ok.trim()), "{ok}");
        }
        for bad in ["", "   ", "javascript:alert(1)", "edge://settings", "chrome://flags", "data:text/html,hi", "about:blank", "https://", "ftp://x/y", "saweria.co/widget", "https://a\nb"] {
            assert!(validate_url(bad).is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn sizes_and_rates_are_kept_within_range() {
        assert_eq!(clamp_dimensions(800, 600, 20), (800, 600, 20));
        assert_eq!(clamp_dimensions(0, 0, 0), (MIN_WIDTH, MIN_HEIGHT, 1));
        assert_eq!(clamp_dimensions(10_000, 9_000, 240), (MAX_WIDTH, MAX_HEIGHT, MAX_FPS));
        let item = BrowserItem { width: 1, height: 99_999, fps: 99, ..BrowserItem::default() }.clamped();
        assert_eq!((item.width, item.height, item.fps), (64, 2160, 30));
        let d = BrowserItem::default();
        assert_eq!((d.width, d.height, d.fps, d.mute_audio, d.shutdown_when_hidden), (800, 600, 20, false, true));
    }

    #[test]
    fn base64_is_decoded_with_or_without_padding() {
        assert_eq!(base64_decode("aGVsbG8=").as_deref(), Some(&b"hello"[..]));
        assert_eq!(base64_decode("aGVsbG8").as_deref(), Some(&b"hello"[..]));
        assert_eq!(base64_decode("").as_deref(), Some(&b""[..]));
        assert_eq!(base64_decode("AAEC/w==").as_deref(), Some(&[0u8, 1, 2, 255][..]));
        assert_eq!(base64_decode("a$bc"), None);
        assert_eq!(base64_decode("abcde"), None);
    }

    fn base64_encode(data: &[u8]) -> String {
        const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in data.chunks(3) {
            let n = chunk.iter().enumerate().fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
            for i in 0..=chunk.len() {
                out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
            }
            out.push_str(&"=".repeat(3 - chunk.len()));
        }
        out
    }

    #[test]
    fn a_transparent_frame_keeps_its_alpha() {
        // 2×1: a half-transparent red pixel and a fully clear one, as a page with a clear background.
        let data = [255, 0, 0, 128, 0, 0, 0, 0];
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, 2, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.write_header().unwrap().write_image_data(&data).unwrap();
        let first = decode_frame(&base64_encode(&png)).unwrap();
        assert_eq!((first.width, first.height), (2, 1));
        assert_eq!(first.pixel(0, 0), [255, 0, 0, 128]);
        assert_eq!(first.pixel(1, 0), [0, 0, 0, 0]);
        let second = decode_frame(&base64_encode(&png)).unwrap();
        assert!(second.id > first.id, "each frame a new picture for the compositor");
        assert!(decode_frame("not base64!").is_err());
        assert!(decode_frame(&base64_encode(b"not a png")).is_err());
    }

    #[test]
    fn the_style_script_carries_the_custom_css_safely() {
        let script = css_script("body { color: red; } /* \"quoted\" </script> */");
        assert!(script.contains("rgba(0, 0, 0, 0)"), "a clear background always");
        assert!(script.contains(r#"color: red; } /* \"quoted\" </script> */"#), "{script}");
        assert!(script.contains("livox-css"));
    }

    #[test]
    fn the_layer_is_shown_in_a_page_of_its_own_never_in_one_of_the_browsers() {
        let list = r#"[
            {"id": "SW", "type": "service_worker", "url": "https://widgets.indofinity.com/sw.js", "webSocketDebuggerUrl": "ws://127.0.0.1:9/devtools/page/SW"},
            {"id": "EXT", "type": "page", "url": "chrome-extension://abc/background.html", "webSocketDebuggerUrl": "ws://127.0.0.1:9/devtools/page/EXT"},
            {"id": "BG", "type": "background_page", "url": "about:blank", "webSocketDebuggerUrl": "ws://127.0.0.1:9/devtools/page/BG"},
            {"id": "DT", "type": "page", "url": "devtools://devtools/bundled/inspector.html", "webSocketDebuggerUrl": "ws://127.0.0.1:9/devtools/page/DT"},
            {"id": "EDGE", "type": "page", "url": "edge://newtab/", "webSocketDebuggerUrl": "ws://127.0.0.1:9/devtools/page/EDGE"},
            {"id": "FRAME", "type": "iframe", "url": "https://fugitech.example/frame", "webSocketDebuggerUrl": "ws://127.0.0.1:9/devtools/page/FRAME"},
            {"id": "W", "type": "page", "url": "https://widgets.indofinity.com/widget/alert?id=1", "webSocketDebuggerUrl": "ws://127.0.0.1:9/devtools/page/W"},
            {"id": "BLANK", "type": "page", "url": "about:blank", "webSocketDebuggerUrl": "ws://127.0.0.1:9/devtools/page/BLANK"},
            {"id": "NOSOCKET", "type": "page", "url": "about:blank"}
        ]"#;
        // At the start: the blank page, which the widget is then loaded into.
        let first = pick_page_target(list, None).unwrap();
        assert_eq!((first.id.as_str(), first.socket.as_str()), ("BLANK", "ws://127.0.0.1:9/devtools/page/BLANK"));
        // Attached again: the page shown so far, if it is still there.
        assert_eq!(pick_page_target(list, Some("W")).unwrap().id, "W");
        assert_eq!(pick_page_target(list, Some("GONE")).unwrap().id, "BLANK");
        // Without a blank one, the layer's own page (redirected, say).
        let redirected = r#"[{"id": "EXT", "type": "page", "url": "chrome-extension://x/y", "webSocketDebuggerUrl": "ws://a"},
            {"id": "W2", "type": "page", "url": "https://www.tikfinity.com/widget/x", "webSocketDebuggerUrl": "ws://127.0.0.1:9/devtools/page/W2"}]"#;
        assert_eq!(pick_page_target(redirected, Some("W")).unwrap().id, "W2");
        // Nothing usable, or not a list.
        assert_eq!(pick_page_target(r#"[{"id": "EXT", "type": "page", "url": "chrome-extension://x/y", "webSocketDebuggerUrl": "ws://a"}]"#, None), None);
        assert_eq!(pick_page_target("[]", None), None);
        assert_eq!(pick_page_target("<html>not json</html>", None), None);
    }

    #[test]
    fn a_page_between_two_documents_is_attached_again_other_errors_are_not() {
        // As Edge answered for widgets.indofinity.com.
        assert!(is_detached(r#"Page.startScreencast: {"code":-32000,"message":"Not attached to an active page"}"#));
        assert!(is_detached(r#"{"code":-32000,"message":"No target with given id found"}"#));
        assert!(is_detached(r#"Runtime.evaluate: {"code":-32001,"message":"Session with given id not found."}"#));
        assert!(is_detached("Inspected target navigated or closed"));
        for other in [
            r#"Page.navigate: {"code":-32000,"message":"Cannot navigate to invalid URL"}"#,
            r#"{"code":-32601,"message":"'Page.foo' wasn't found"}"#,
            "Page.startScreencast: no answer",
            "",
        ] {
            assert!(!is_detached(other), "{other}");
        }
    }

    #[test]
    fn the_user_agent_loses_its_headless_mark() {
        let edge = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/143.0.0.0 Safari/537.36 Edg/143.0.0.0";
        assert_eq!(
            normal_user_agent(edge).as_deref(),
            Some("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36 Edg/143.0.0.0")
        );
        let headless_edg = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36 HeadlessEdg/143.0.0.0";
        assert_eq!(normal_user_agent(headless_edg).as_deref(), Some("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36 Edg/143.0.0.0"));
        let cleaned = normal_user_agent(edge).unwrap();
        assert!(!cleaned.contains("Headless"));
        // Already a normal one: left alone.
        assert_eq!(normal_user_agent("Mozilla/5.0 (Windows NT 10.0) Chrome/143.0.0.0 Safari/537.36 Edg/143.0.0.0"), None);
    }

    #[test]
    fn only_a_new_document_in_the_page_itself_restarts_the_screencast() {
        let main = serde_json::json!({ "method": "Page.frameNavigated", "params": { "frame": { "id": "F", "url": "https://widgets.indofinity.com/x" } } });
        let child = serde_json::json!({ "method": "Page.frameNavigated", "params": { "frame": { "id": "C", "parentId": "F", "url": "https://ads.example/" } } });
        let loaded = serde_json::json!({ "method": "Page.loadEventFired", "params": {} });
        assert!(is_main_frame_navigation(&main));
        assert!(!is_main_frame_navigation(&child));
        assert!(!is_main_frame_navigation(&loaded));
    }

    #[test]
    fn a_browser_runs_for_each_layer_wanted_and_starts_again_on_refresh() {
        let ctx = eframe::egui::Context::default();
        let mut sources = BrowserSources::default();
        let item = BrowserItem { url: "https://example.com".into(), ..BrowserItem::default() };
        sources.sync(&[(1, item.clone()), (2, item.clone())], &ctx);
        assert_eq!(sources.running(), [1, 2]);
        let first = sources.workers[&1].shared.clone();
        // Refresh: the same layer, a new browser; the old one is told to close.
        let refreshed = BrowserItem { reload_seq: 1, ..item.clone() };
        sources.sync(&[(1, refreshed), (2, item.clone())], &ctx);
        assert!(first.stopped());
        assert!(!Arc::ptr_eq(&first, &sources.workers[&1].shared));
        // Hidden (no longer wanted): closed.
        let second = sources.workers[&2].shared.clone();
        sources.sync(&[], &ctx);
        assert!(second.stopped() && sources.running().is_empty());
        assert_eq!(sources.status(2), None);
        assert!(sources.bitmap(1).is_none());
    }

    #[test]
    fn every_in_flight_screencast_frame_is_acknowledged_and_settled_once_idle() {
        let mut flow = ScreencastFlow::new(20);
        let t0 = Instant::now();
        // Three frames arrive in a single burst (as Chromium sends up to 3 in-flight frames).
        flow.on_frame(Some(1));
        flow.on_frame(Some(2));
        flow.on_frame(Some(3));
        // Paced one per 50 ms interval, none dropped.
        assert_eq!(flow.next_ack(t0), Some(1));
        assert_eq!(flow.next_ack(t0 + Duration::from_millis(20)), None);
        assert_eq!(flow.next_ack(t0 + Duration::from_millis(50)), Some(2));
        assert_eq!(flow.next_ack(t0 + Duration::from_millis(100)), Some(3));
        assert_eq!(flow.next_ack(t0 + Duration::from_millis(150)), None);
        // Once all frames are acked and the page stays quiet for SETTLE_DELAY, one settle shot runs.
        let quiet = t0 + Duration::from_millis(150);
        assert!(!flow.should_settle(quiet));
        assert!(!flow.should_settle(quiet + SETTLE_DELAY - Duration::from_millis(1)));
        assert!(flow.should_settle(quiet + SETTLE_DELAY));
        flow.settle_sent(42);
        // No second settle shot while idle.
        assert!(!flow.should_settle(quiet + SETTLE_DELAY * 3));
        assert_eq!(flow.on_answer(42), Some(true));
        assert!(!flow.should_settle(quiet + SETTLE_DELAY * 4));
    }

    #[test]
    fn a_settle_snapshot_overtaken_by_a_live_frame_is_discarded() {
        let mut flow = ScreencastFlow::new(20);
        let t0 = Instant::now();
        flow.on_frame(Some(1));
        assert_eq!(flow.next_ack(t0), Some(1));
        assert!(!flow.should_settle(t0));
        assert!(flow.should_settle(t0 + SETTLE_DELAY));
        flow.settle_sent(7);
        // A new alert frame arrives before the settle screenshot answers.
        flow.on_frame(Some(2));
        assert_eq!(flow.on_answer(7), Some(false), "stale screenshot must not overwrite a live frame");
        assert_eq!(flow.next_ack(t0 + SETTLE_DELAY + Duration::from_millis(60)), Some(2));
        let quiet = t0 + SETTLE_DELAY + Duration::from_millis(60);
        assert!(!flow.should_settle(quiet));
        assert!(flow.should_settle(quiet + SETTLE_DELAY));
    }
}
