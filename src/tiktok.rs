//! TikTok LIVE: sign in in a Chromium browser (Edge, Chrome, Brave, Vivaldi, Opera or
//! Chromium, `LoginBrowser`), then ask TikTok for a stream key.
//!
//! TikTok has no public API for stream keys and its web requests are signed in the
//! browser. The login window is therefore a real browser window with its own profile
//! (`%APPDATA%\livox\tiktok-edge`, `tiktok-chrome`, `tiktok-brave`…), driven over the
//! DevTools protocol: the app waits
//! for the account's `sessionid` cookie, then runs the same `webcast/room/create` request
//! the LIVE Centre makes, from the TikTok page itself so that the browser's cookies,
//! origin and TLS session are the ones TikTok expects.
//!
//! The LIVE topics (categories) and game tags a room can be created in are TikTok's own lists:
//! Webcast hands them out without a session (`CatalogJob`, a plain HTTPS request), and they are
//! kept in `tiktok-categories.json` next to the settings so Settings shows them at once. While a
//! room created here is live, its viewer count is read the same way (`ViewerWatch`).
//!
//! The browser work is Windows-only; the app still builds elsewhere with a stub that
//! reports the feature as unavailable.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The browser the TikTok login runs in. Any Chromium browser works: it is driven over the
/// DevTools protocol, with a LiVox profile of its own (not the user's everyday profile).
/// Firefox has no such protocol any more, so it is not offered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LoginBrowser {
    /// The first one installed, in the order of `INSTALLABLE` (Edge first, as before).
    #[default]
    Auto,
    Edge,
    Chrome,
    Brave,
    Vivaldi,
    Opera,
    Chromium,
}

impl LoginBrowser {
    /// Every browser that can be chosen, in the order Automatic looks for them.
    pub const INSTALLABLE: [Self; 6] = [Self::Edge, Self::Chrome, Self::Brave, Self::Vivaldi, Self::Opera, Self::Chromium];

    /// Its own name (Automatic is named by the UI, in the user's language).
    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Edge => "Microsoft Edge",
            Self::Chrome => "Google Chrome",
            Self::Brave => "Brave",
            Self::Vivaldi => "Vivaldi",
            Self::Opera => "Opera",
            Self::Chromium => "Chromium",
        }
    }

    /// Where its installer puts the executable: under Program Files, or the user's AppData for a
    /// per-user install.
    fn candidates(self) -> Vec<PathBuf> {
        const SYSTEM_FIRST: &[&str] = &["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"];
        let places: &[(&[&str], &[&str])] = match self {
            Self::Auto => &[],
            Self::Edge => &[(&["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"], &["Microsoft", "Edge", "Application", "msedge.exe"])],
            Self::Chrome => &[(SYSTEM_FIRST, &["Google", "Chrome", "Application", "chrome.exe"])],
            Self::Brave => &[(SYSTEM_FIRST, &["BraveSoftware", "Brave-Browser", "Application", "brave.exe"])],
            Self::Vivaldi => &[(&["LOCALAPPDATA", "ProgramFiles", "ProgramFiles(x86)"], &["Vivaldi", "Application", "vivaldi.exe"])],
            Self::Opera => &[
                (&["LOCALAPPDATA", "ProgramFiles"], &["Programs", "Opera", "opera.exe"]),
                (&["LOCALAPPDATA", "ProgramFiles"], &["Programs", "Opera GX", "opera.exe"]),
                (&["ProgramFiles"], &["Opera", "opera.exe"]),
            ],
            Self::Chromium => &[(&["LOCALAPPDATA", "ProgramFiles", "ProgramFiles(x86)"], &["Chromium", "Application", "chrome.exe"])],
        };
        places
            .iter()
            .flat_map(|(roots, rest)| {
                roots.iter().filter_map(std::env::var_os).map(move |root| rest.iter().fold(PathBuf::from(root), |path, part| path.join(part)))
            })
            .collect()
    }

    /// Its executable, if it is installed.
    pub fn path(self) -> Option<PathBuf> {
        self.candidates().into_iter().find(|path| path.is_file())
    }

    /// The browser to open and its executable: the one chosen or, with Automatic, the first
    /// one installed.
    pub fn resolve(self) -> Option<(Self, PathBuf)> {
        match self {
            Self::Auto => Self::INSTALLABLE.into_iter().find_map(|b| b.path().map(|p| (b, p))),
            browser => browser.path().map(|p| (browser, p)),
        }
    }

    /// The browsers found on this machine, looked up once per run: the UI asks every frame, and
    /// the disk is not checked each time. (A launch uses `resolve`, which looks again.)
    fn installed() -> &'static [(Self, PathBuf)] {
        static INSTALLED: std::sync::OnceLock<Vec<(LoginBrowser, PathBuf)>> = std::sync::OnceLock::new();
        INSTALLED.get_or_init(|| Self::INSTALLABLE.into_iter().filter_map(|b| b.path().map(|p| (b, p))).collect())
    }

    /// `path().is_some()` from the once-per-run lookup, for the UI.
    pub fn is_installed(self) -> bool {
        Self::installed().iter().any(|(b, _)| *b == self)
    }

    /// `resolve()` from the once-per-run lookup, for the UI.
    pub fn resolve_cached(self) -> Option<Self> {
        match self {
            Self::Auto => Self::installed().first().map(|(b, _)| *b),
            browser => browser.is_installed().then_some(browser),
        }
    }

    /// The name to show for the window that opens: Automatic names the browser it picks.
    pub fn shown_name(self) -> &'static str {
        self.resolve_cached().unwrap_or(if self == Self::Auto { Self::Edge } else { self }).name()
    }

    /// The LiVox profile folder it signs in with, one per browser: a profile one browser
    /// wrote is not safe to open in another. Edge keeps the folder name older LiVox data used, so
    /// that data stays valid.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn profile_folder(self) -> &'static str {
        match self {
            Self::Auto | Self::Edge => "tiktok-edge",
            Self::Chrome => "tiktok-chrome",
            Self::Brave => "tiktok-brave",
            Self::Vivaldi => "tiktok-vivaldi",
            Self::Opera => "tiktok-opera",
            Self::Chromium => "tiktok-chromium",
        }
    }
}

/// What the live room is created with: its title and, if chosen, the LIVE topic and game, and
/// the browser to sign in with.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoomRequest {
    pub title: String,
    pub hashtag_id: Option<u64>,
    pub game_tag_id: Option<u64>,
    pub browser: LoginBrowser,
}

impl RoomRequest {
    pub fn from_config(stream: &crate::config::StreamConfig) -> Self {
        let title = stream.tiktok_title.trim();
        Self {
            title: if title.is_empty() { "Live".to_owned() } else { title.to_owned() },
            hashtag_id: stream.tiktok_hashtag_id,
            game_tag_id: stream.tiktok_game_tag_id,
            browser: stream.tiktok_browser,
        }
    }

    /// The form fields of `webcast/room/create`, in order: the title, then the topic and the
    /// game when chosen.
    pub fn form(&self) -> Vec<(String, String)> {
        let title = self.title.trim();
        let mut form = vec![("title".to_owned(), if title.is_empty() { "Live".to_owned() } else { title.to_owned() })];
        if let Some(id) = self.hashtag_id {
            form.push(("hashtag_id".to_owned(), id.to_string()));
        }
        if let Some(id) = self.game_tag_id {
            form.push(("game_tag_id".to_owned(), id.to_string()));
        }
        form
    }
}

/// A LIVE topic (category) as TikTok lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TikTokCategory {
    pub id: u64,
    pub title: String,
}

/// A game a LIVE can be listed under, as TikTok lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TikTokGameTag {
    pub id: u64,
    pub name: String,
}

/// TikTok's lists of topics and games, as last read, and when (seconds since 1970).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TikTokCatalog {
    pub topics: Vec<TikTokCategory>,
    pub games: Vec<TikTokGameTag>,
    pub fetched_at_unix: u64,
}

impl TikTokCatalog {
    /// `tiktok-categories.json` next to the settings (in `%APPDATA%\livox`, or by a portable copy).
    pub fn cache_path() -> Option<PathBuf> {
        Some(crate::config::path()?.with_file_name("tiktok-categories.json"))
    }

    /// The cached lists; empty without a cache (or with one that cannot be read).
    pub fn load() -> Self {
        Self::cache_path().map(|p| Self::load_from(&p)).unwrap_or_default()
    }

    pub fn load_from(path: &Path) -> Self {
        std::fs::read_to_string(path).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = Self::cache_path().ok_or_else(|| std::io::Error::other("no settings folder"))?;
        self.save_to(&path)
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let json = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        std::fs::write(path, json)
    }

    pub fn is_empty(&self) -> bool {
        self.topics.is_empty() && self.games.is_empty()
    }

    /// Adds what a TikTok answer (JSON, from `url`) lists: topics and games, each once by id.
    /// TikTok's answer to `CATALOG_URL`. The topics are the list TikTok keeps for LIVEs sent from
    /// another app (`third_party_hashtag`), which is how LiVox streams; failing that, the LIVE
    /// Studio list, then the general one. The games are `game_tag_list`.
    pub fn from_hashtag_list(body: &str) -> Result<Self, String> {
        let value: Value = serde_json::from_str(body).map_err(|_| not_json(body))?;
        let code = value.get("status_code").and_then(Value::as_i64).unwrap_or(-1);
        if code != 0 {
            return Err(format!("TikTok did not send the lists (code {code})."));
        }
        let data = value.get("data").unwrap_or(&Value::Null);
        let list = |key: &str| data.get(key).and_then(Value::as_array).filter(|l| !l.is_empty());
        let mut catalog = Self::default();
        let topics = list("third_party_hashtag").or_else(|| list("live_studio_hashtag")).or_else(|| list("hashtag"));
        for topic in topics.into_iter().flatten() {
            let id = topic.get("id").and_then(id_of);
            let title = topic.get("title").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty());
            if let (Some(id), Some(title)) = (id, title)
                && !catalog.topics.iter().any(|t| t.id == id)
            {
                catalog.topics.push(TikTokCategory { id, title: title.to_owned() });
            }
        }
        for game in list("game_tag_list").into_iter().flatten() {
            let id = game.get("id").and_then(id_of);
            let name = ["show_name", "full_name", "short_name"]
                .iter()
                .find_map(|k| game.get(*k).and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty()));
            if let (Some(id), Some(name)) = (id, name)
                && !catalog.games.iter().any(|g| g.id == id)
            {
                catalog.games.push(TikTokGameTag { id, name: name.to_owned() });
            }
        }
        if catalog.is_empty() {
            return Err("TikTok sent no LIVE topics or games.".to_owned());
        }
        catalog.fetched_at_unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        Ok(catalog)
    }

    /// Games whose name has `filter` in it (case not minding), in TikTok's order.
    pub fn games_matching<'a>(&'a self, filter: &'a str) -> impl Iterator<Item = &'a TikTokGameTag> + 'a {
        let filter = filter.trim().to_lowercase();
        self.games.iter().filter(move |g| filter.is_empty() || g.name.to_lowercase().contains(&filter))
    }
}

/// A positive id from a JSON number or a string of digits.
fn id_of(value: &Value) -> Option<u64> {
    match value {
        Value::Number(n) => n.as_u64(),
        Value::String(s) if !s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit()) => s.parse().ok(),
        _ => None,
    }
    .filter(|id| *id > 0)
}

/// What reading TikTok's lists came to.
#[derive(Debug)]
pub enum CatalogEvent {
    Loaded(TikTokCatalog),
    Failed(String),
}

/// TikTok's lists of LIVE topics and games, which Webcast gives without a session.
const CATALOG_URL: &str = "https://webcast.tiktok.com/webcast/room/hashtag/list/?aid=8311&app_language=en-US&webcast_language=en-US";

/// Reads TikTok's LIVE topics and games, on a thread of its own. Dropping it drops the answer.
pub struct CatalogJob {
    pub rx: Receiver<CatalogEvent>,
}

impl CatalogJob {
    pub fn start(ctx: eframe::egui::Context) -> Self {
        let (tx, rx) = mpsc::channel();
        let _ = std::thread::Builder::new().name("tiktok-categories".into()).spawn(move || {
            let event = match crate::platform::sys::http_get(CATALOG_URL).and_then(|body| TikTokCatalog::from_hashtag_list(&body)) {
                Ok(catalog) => CatalogEvent::Loaded(catalog),
                Err(e) => CatalogEvent::Failed(e),
            };
            let _ = tx.send(event);
            ctx.request_repaint();
        });
        Self { rx }
    }
}

/// The start of an answer that is not JSON, for an error message.
fn not_json(body: &str) -> String {
    let start: String = body.chars().take(120).collect();
    format!("TikTok answered with something other than JSON: {start}")
}

/// A live room's details, which Webcast gives without a session.
const ROOM_INFO: &str = "https://webcast.tiktok.com/webcast/room/info/?aid=8311&room_id=";
/// How often the viewer count is asked for.
pub const VIEWERS_EVERY: Duration = Duration::from_secs(20);
/// A count older than this is not shown: TikTok stopped answering.
const VIEWERS_STALE: Duration = Duration::from_secs(60);

/// What TikTok says about a room.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoomState {
    /// On air, with this many people watching now.
    Live { viewers: u64 },
    /// Not on air (yet, or any more).
    NotLive,
}

/// TikTok's answer to `ROOM_INFO`: `status` 2 is a room on air, `user_count` the people in it.
pub fn parse_room_info(body: &str) -> Result<RoomState, String> {
    let value: Value = serde_json::from_str(body).map_err(|_| not_json(body))?;
    let code = value.get("status_code").and_then(Value::as_i64).unwrap_or(-1);
    if code != 0 {
        return Err(format!("TikTok did not send the room (code {code})."));
    }
    let data = value.get("data").unwrap_or(&Value::Null);
    Ok(match data.get("status").and_then(Value::as_i64) {
        Some(2) => RoomState::Live { viewers: data.get("user_count").and_then(Value::as_u64).unwrap_or(0) },
        _ => RoomState::NotLive,
    })
}

/// The last answer about a room, and when it came.
type ViewerAnswer = Option<(Instant, Result<RoomState, String>)>;

/// The count to show from `answer` at `now`: none while it is unknown, failed, old, or the room
/// is not on air.
fn shown_viewers(answer: &ViewerAnswer, now: Instant) -> Option<u64> {
    match answer {
        Some((at, Ok(RoomState::Live { viewers }))) if now.saturating_duration_since(*at) < VIEWERS_STALE => Some(*viewers),
        _ => None,
    }
}

/// Asks TikTok for a room's viewer count every `VIEWERS_EVERY`, on a thread of its own, until
/// it is dropped.
pub struct ViewerWatch {
    latest: Arc<Mutex<ViewerAnswer>>,
    cancel: Arc<AtomicBool>,
}

impl ViewerWatch {
    pub fn start(room_id: String, ctx: eframe::egui::Context) -> Self {
        let latest = Arc::new(Mutex::new(None));
        let cancel = Arc::new(AtomicBool::new(false));
        let (slot, stop) = (latest.clone(), cancel.clone());
        let _ = std::thread::Builder::new().name("tiktok-viewers".into()).spawn(move || {
            let url = format!("{ROOM_INFO}{room_id}");
            while !stop.load(Ordering::Relaxed) {
                let answer = crate::platform::sys::http_get(&url).and_then(|body| parse_room_info(&body));
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), answer));
                ctx.request_repaint();
                let next = Instant::now() + VIEWERS_EVERY;
                while Instant::now() < next && !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        });
        Self { latest, cancel }
    }

    /// The people watching now, if TikTok said so in the last minute.
    pub fn viewers(&self) -> Option<u64> {
        shown_viewers(&self.latest.lock().unwrap_or_else(|e| e.into_inner()), Instant::now())
    }
}

impl Drop for ViewerWatch {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// How far the login has got, for the settings page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Opening,
    WaitingForLogin,
    CreatingRoom,
}

/// What TikTok answered with: the RTMP server and the stream key (split from the push URL).
#[derive(Clone, Debug)]
pub struct Room {
    pub server: String,
    pub key: String,
    pub share_url: Option<String>,
    /// TikTok's id of the room (`id_str`), for its viewer count.
    pub id: Option<String>,
}

#[derive(Debug)]
pub enum Event {
    Stage(Stage),
    Ready(Room),
    Failed(String),
}

/// A login in progress. Dropping it cancels the work and closes the browser window.
pub struct Job {
    pub rx: Receiver<Event>,
    cancel: Arc<AtomicBool>,
    child: Arc<Mutex<Option<std::process::Child>>>,
}

impl Job {
    pub fn start(request: RoomRequest, ctx: eframe::egui::Context) -> Self {
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let child = Arc::new(Mutex::new(None));
        let worker = Worker {
            tx,
            ctx,
            cancel: cancel.clone(),
        };
        #[cfg(windows)]
        {
            let child_for_worker = child.clone();
            let _ = std::thread::Builder::new().name("tiktok-login".into()).spawn(move || {
                let result = run_session(&worker, &request, &child_for_worker);
                if let Err(error) = result
                    && !worker.cancel.load(Ordering::Relaxed)
                {
                    worker.emit(Event::Failed(error));
                }
                worker.ctx.request_repaint();
            });
        }
        #[cfg(not(windows))]
        {
            let _ = &request;
            worker.emit(Event::Failed(
                "TikTok login is available on Windows only.".to_owned(),
            ));
        }
        Self { rx, cancel, child }
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Drop for Job {
    /// The user closed Settings, started a new login, or closed the app: do not leave a
    /// browser window behind.
    fn drop(&mut self) {
        self.cancel();
        kill_child(&self.child);
    }
}

/// What closing the room reported: TikTok accepted it, or why it did not.
#[derive(Debug)]
pub enum EndEvent {
    Ended,
    Failed(String),
}

/// Closes the TikTok room the stream was publishing to. TikTok keeps a room listed, with a
/// frozen frame and its chat, after the ingest disappears; this asks TikTok to end it now.
pub struct EndJob {
    pub rx: Receiver<EndEvent>,
    cancel: Arc<AtomicBool>,
    child: Arc<Mutex<Option<std::process::Child>>>,
}

impl EndJob {
    /// `browser` must be the one the room was created with: its profile holds the session.
    pub fn start(browser: LoginBrowser, ctx: eframe::egui::Context) -> Self {
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let child = Arc::new(Mutex::new(None));
        let worker = Worker {
            tx,
            ctx,
            cancel: cancel.clone(),
        };
        #[cfg(windows)]
        {
            let child_for_worker = child.clone();
            let _ = std::thread::Builder::new().name("tiktok-end".into()).spawn(move || {
                match end_room(&worker, browser, &child_for_worker) {
                    Ok(()) => worker.emit(EndEvent::Ended),
                    Err(error) if !worker.cancelled() => worker.emit(EndEvent::Failed(error)),
                    Err(_) => {}
                }
                worker.ctx.request_repaint();
            });
        }
        #[cfg(not(windows))]
        {
            let _ = browser;
            worker.emit(EndEvent::Failed(
                "TikTok is available on Windows only.".to_owned(),
            ));
        }
        Self { rx, cancel, child }
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Drop for EndJob {
    /// Closing the app while the room is being ended: do not leave the browser behind.
    fn drop(&mut self) {
        self.cancel();
        kill_child(&self.child);
    }
}

fn kill_child(child: &Mutex<Option<std::process::Child>>) {
    if let Ok(mut slot) = child.lock()
        && let Some(mut child) = slot.take()
    {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Sends an event and wakes the UI, which may be idle while the browser is used.
struct Worker<T> {
    tx: mpsc::Sender<T>,
    ctx: eframe::egui::Context,
    cancel: Arc<AtomicBool>,
}

impl<T> Worker<T> {
    fn emit(&self, event: T) {
        let _ = self.tx.send(event);
        self.ctx.request_repaint();
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

impl Worker<Event> {
    fn stage(&self, stage: Stage) {
        self.emit(Event::Stage(stage));
    }
}

#[cfg(windows)]
mod win {
    use std::fs;
    use std::net::TcpStream;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};
    use tungstenite::Message;
    use tungstenite::stream::MaybeTlsStream;

    use super::{EndEvent, Event, LoginBrowser, Room, RoomRequest, Stage, Worker};

    const EDGE_LOGIN: &str = "https://www.tiktok.com/login";
    const ROOM_CREATE: &str = "https://webcast.tiktok.com/webcast/room/create/?aid=8311&device_platform=web_pc&app_language=en-US&webcast_language=en-US&version_code=180800";
    /// The request TikTok LIVE Studio sends when its stream ends. It is account-scoped (no
    /// `room_id`) and answers `status_code: 0` when there is no live to close, so it is safe
    /// to call after every stop.
    const ROOM_FINISH: &str = "https://webcast.tiktok.com/webcast/room/finish_abnormal/?aid=8311&app_name=tiktok_live_studio&channel=studio&device_platform=windows&live_mode=6";
    const EDGE_HOME: &str = "https://www.tiktok.com/";
    pub(super) fn run_session(
        worker: &Worker<Event>,
        request: &RoomRequest,
        child: &Arc<Mutex<Option<Child>>>,
    ) -> Result<(), String> {
        worker.stage(Stage::Opening);
        let (browser, exe) = find_browser(request.browser)?;
        let profile = profile_dir(browser)?;
        let port = open_browser(worker, browser, &exe, &profile, child, EDGE_LOGIN)?;
        let ws_url = page_socket(port)?;
        let mut cdp = Cdp::connect(&ws_url, worker.cancel.clone())?;
        let result = workflow(&mut cdp, worker, request);

        // Graceful shutdown flushes the browser profile, so the next login is remembered.
        let _ = cdp.call("Browser.close", json!({}), Duration::from_secs(4));
        drop(cdp);
        stop_child(child);
        result
    }

    pub(super) fn end_room(
        worker: &Worker<EndEvent>,
        browser: LoginBrowser,
        child: &Arc<Mutex<Option<Child>>>,
    ) -> Result<(), String> {
        let (browser, exe) = find_browser(browser)?;
        let profile = profile_dir(browser)?;
        // The profile still holds the account's cookies, so this is the same session that
        // created the room.
        let port = open_browser(worker, browser, &exe, &profile, child, EDGE_HOME)?;
        let ws_url = page_socket(port)?;
        let mut cdp = Cdp::connect(&ws_url, worker.cancel.clone())?;
        let result = end_request(&mut cdp);

        let _ = cdp.call("Browser.close", json!({}), Duration::from_secs(4));
        drop(cdp);
        stop_child(child);
        result
    }

    /// Runs the LIVE Studio "stream ended" request from the TikTok page, so it carries the
    /// browser's cookies and origin the way TikTok expects.
    fn end_request(cdp: &mut Cdp) -> Result<(), String> {
        let origin = eval_string(cdp, "location.origin")?;
        if origin != "https://www.tiktok.com" {
            cdp.call(
                "Page.navigate",
                json!({ "url": EDGE_HOME }),
                Duration::from_secs(20),
            )?;
        }
        wait_for_page(cdp, Duration::from_secs(20))?;

        let script = format!(
            r#"(async () => {{
                try {{
                    const response = await fetch({finish:?}, {{
                        method: "POST",
                        credentials: "include"
                    }});
                    return await response.text();
                }} catch (error) {{
                    return "ERROR:" + String(error);
                }}
            }})()"#,
            finish = ROOM_FINISH,
        );

        let value = cdp.call(
            "Runtime.evaluate",
            json!({ "expression": script, "awaitPromise": true, "returnByValue": true }),
            Duration::from_secs(40),
        )?;
        let body = value
            .get("result")
            .and_then(|r| r.get("value"))
            .and_then(Value::as_str)
            .ok_or_else(|| "TikTok did not answer the end request.".to_owned())?;
        if let Some(error) = body.strip_prefix("ERROR:") {
            return Err(format!("TikTok request failed: {}", error.trim()));
        }
        parse_end(body)
    }

    fn workflow(cdp: &mut Cdp, worker: &Worker<Event>, request: &RoomRequest) -> Result<(), String> {
        worker.stage(Stage::WaitingForLogin);
        let deadline = Instant::now() + Duration::from_secs(20 * 60);
        loop {
            if worker.cancelled() {
                return Err("Login cancelled.".into());
            }
            if Instant::now() > deadline {
                return Err("TikTok login timed out.".into());
            }
            if !page_alive(cdp)? {
                return Err("The TikTok login window was closed.".into());
            }
            // TikTok can set `sessionid` before the account is through the sign-in (a second
            // step, a consent page); the room request is what proves the session, so it is
            // asked again rather than ending the wait on a cookie alone.
            if logged_in(cdp)? {
                worker.stage(Stage::CreatingRoom);
                if let Some(room) = create_room(cdp, request)? {
                    worker.emit(Event::Ready(room));
                    return Ok(());
                }
                worker.stage(Stage::WaitingForLogin);
            }
            std::thread::sleep(Duration::from_millis(1200));
        }
    }

    /// Runs TikTok's own room request inside the login page, so the cookies, the origin and
    /// the TLS session are the browser's. `Ok(None)`: the session is not accepted yet.
    fn create_room(cdp: &mut Cdp, request: &RoomRequest) -> Result<Option<Room>, String> {
        let origin = eval_string(cdp, "location.origin")?;
        if origin != "https://www.tiktok.com" {
            cdp.call(
                "Page.navigate",
                json!({ "url": "https://www.tiktok.com/" }),
                Duration::from_secs(20),
            )?;
            wait_for_page(cdp, Duration::from_secs(20))?;
        }

        // The title, and the LIVE topic and game when chosen (TikTok's own ids).
        let form = serde_json::to_string(&request.form()).map_err(|e| e.to_string())?;
        let script = format!(
            r#"(async () => {{
                try {{
                    const response = await fetch({room:?}, {{
                        method: "POST",
                        credentials: "include",
                        headers: {{ "content-type": "application/x-www-form-urlencoded" }},
                        body: new URLSearchParams({form}).toString()
                    }});
                    return await response.text();
                }} catch (error) {{
                    return "ERROR:" + String(error);
                }}
            }})()"#,
            room = ROOM_CREATE,
            form = form,
        );

        let value = cdp.call(
            "Runtime.evaluate",
            json!({ "expression": script, "awaitPromise": true, "returnByValue": true }),
            Duration::from_secs(50),
        )?;
        let body = value
            .get("result")
            .and_then(|r| r.get("value"))
            .and_then(Value::as_str)
            .ok_or_else(|| "TikTok did not answer the live-room request.".to_owned())?;
        if let Some(error) = body.strip_prefix("ERROR:") {
            return Err(format!("TikTok request failed: {}", error.trim()));
        }
        if serde_json::from_str::<Value>(body)
            .ok()
            .and_then(|value| value.get("status_code").and_then(Value::as_i64))
            == Some(20003)
        {
            return Ok(None);
        }

        parse_room(body).map(Some)
    }

    /// The account's session cookie, which TikTok sets only after a real login.
    fn logged_in(cdp: &mut Cdp) -> Result<bool, String> {
        let cookies = cdp.call("Storage.getCookies", json!({}), Duration::from_secs(12))?;
        let found = cookies
            .get("cookies")
            .and_then(Value::as_array)
            .is_some_and(|cookies| {
                cookies.iter().any(|cookie| {
                    cookie.get("name").and_then(Value::as_str) == Some("sessionid")
                        && cookie
                            .get("value")
                            .and_then(Value::as_str)
                            .is_some_and(|value| value.len() > 8)
                })
            });
        Ok(found)
    }

    /// Whether the browser's app window still exists (the user may close it while deciding).
    fn page_alive(cdp: &mut Cdp) -> Result<bool, String> {
        let list = cdp.call("Target.getTargets", json!({}), Duration::from_secs(8))?;
        Ok(list
            .get("targetInfos")
            .and_then(Value::as_array)
            .is_some_and(|targets| {
                targets.iter().any(|target| {
                    target.get("type").and_then(Value::as_str) == Some("page")
                        && !target
                            .get("url")
                            .and_then(Value::as_str)
                            .is_some_and(|url| url.starts_with("devtools:"))
                })
            }))
    }

    fn eval_string(cdp: &mut Cdp, expression: &str) -> Result<String, String> {
        let value = cdp.call(
            "Runtime.evaluate",
            json!({ "expression": expression, "returnByValue": true }),
            Duration::from_secs(10),
        )?;
        Ok(value
            .get("result")
            .and_then(|r| r.get("value"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned())
    }

    fn wait_for_page(cdp: &mut Cdp, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if eval_string(cdp, "document.readyState").is_ok_and(|state| state == "complete") {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        Err("TikTok did not load in time.".into())
    }

    fn parse_room(body: &str) -> Result<Room, String> {
        let value: Value = serde_json::from_str(body)
            .map_err(|_| format!("TikTok answered with something other than JSON: {}", short(body)))?;
        let code = value.get("status_code").and_then(Value::as_i64).unwrap_or(-1);
        if code != 0 {
            let data = value.get("data");
            let message = data
                .and_then(|d| d.get("message").or_else(|| d.get("prompts")))
                .and_then(Value::as_str)
                .or_else(|| value.get("status_msg").and_then(Value::as_str))
                .or_else(|| value.get("message").and_then(Value::as_str))
                .unwrap_or("no reason given");
            return Err(if code == 20003 {
                "TikTok did not accept the session. Log in again.".to_owned()
            } else {
                format!("TikTok refused the live room (code {code}): {message}")
            });
        }
        let data = value.get("data").unwrap_or(&Value::Null);
        let mut found = RtmpFields::default();
        walk(value.get("data").unwrap_or(&value), &mut found);
        let (server, key) = found.split().ok_or_else(|| {
            format!(
                "TikTok created a room but returned no RTMP server/key: {}",
                short(body)
            )
        })?;
        Ok(Room {
            server,
            key,
            share_url: data
                .get("share_url")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .map(str::to_owned),
            id: data.get("id_str").and_then(super::id_of).map(|id| id.to_string()),
        })
    }

    /// TikTok answered the end request. `status_code: 0` means the room is closed (or was
    /// already gone); anything else is reported with TikTok's own reason.
    fn parse_end(body: &str) -> Result<(), String> {
        let value: Value = serde_json::from_str(body)
            .map_err(|_| format!("TikTok answered with something other than JSON: {}", short(body)))?;
        let code = value.get("status_code").and_then(Value::as_i64).unwrap_or(-1);
        // 0: the room was closed. 30001: there is no live room, which is the state the
        // caller wanted anyway (the live was ended from the phone, or already timed out).
        if code == 0 || code == 30001 {
            return Ok(());
        }
        let data = value.get("data");
        let message = data
            .and_then(|d| d.get("message").or_else(|| d.get("prompts")))
            .and_then(Value::as_str)
            .or_else(|| value.get("status_msg").and_then(Value::as_str))
            .or_else(|| value.get("message").and_then(Value::as_str))
            .unwrap_or("no reason given");
        Err(if code == 20003 {
            "TikTok did not accept the session, so the LIVE will only end when TikTok times it out. Sign in again before the next stream.".to_owned()
        } else {
            format!("TikTok did not end the LIVE (code {code}): {message}")
        })
    }

    fn short(body: &str) -> String {
        let body = body.trim();
        body.chars().take(240).collect()
    }

    #[derive(Default)]
    struct RtmpFields {
        stream_url: Option<String>,
        push_url: Option<String>,
        stream_key: Option<String>,
    }

    impl RtmpFields {
        fn split(self) -> Option<(String, String)> {
            if let Some(key) = self.stream_key.clone()
                && let Some(server) = self.stream_url.clone().or_else(|| self.push_url.clone()) {
                    return Some((server, key));
                }
            if let Some(url) = self.stream_url.clone().or_else(|| self.push_url.clone()) {
                return split_push_url(&url);
            }
            None
        }
    }

    fn walk(value: &Value, found: &mut RtmpFields) {
        match value {
            Value::Object(map) => {
                for (name, value) in map {
                    if let Value::String(text) = value {
                        let name = name.to_ascii_lowercase().replace('_', "");
                        let is_url = text.starts_with("rtmp://") || text.starts_with("rtmps://");
                        if is_url {
                            if (name == "streamurl" || name == "rtmpurl") && found.stream_url.is_none() {
                                found.stream_url = Some(text.clone());
                            } else if (name == "pushurl" || name == "rtmppushurl") && found.push_url.is_none() {
                                found.push_url = Some(text.clone());
                            }
                        }
                        if (name == "streamkey" || name == "streamkeys") && found.stream_key.is_none() && !text.is_empty() {
                            found.stream_key = Some(text.clone());
                        }
                    }
                    walk(value, found);
                }
            }
            Value::Array(items) => {
                for item in items {
                    walk(item, found);
                }
            }
            _ => {}
        }
    }

    fn split_push_url(url: &str) -> Option<(String, String)> {
        // `stream_key=` (or `key=`) in the query wins over the last path segment.
        for name in ["stream_key", "key", "streamKey"] {
            if let Some(start) = url.find(&format!("{name}=")) {
                let rest = &url[start + name.len() + 1..];
                let end = rest.find('&').unwrap_or(rest.len());
                let key = &rest[..end];
                if !key.is_empty() {
                    let mut server = url.to_owned();
                    server.replace_range(start..start + name.len() + 1 + end, "");
                    server = server
                        .replace("?&", "?")
                        .trim_end_matches(['?', '&'])
                        .to_owned();
                    return Some((server, key.to_owned()));
                }
            }
        }
        let query = url.find('?').unwrap_or(url.len());
        let path_end = url[..query].rfind('/')?;
        // The stream name keeps the query: TikTok's push URLs carry `?expire=…&sign=…` there
        // and the ingest expects them on the name, not on the application path.
        let key = &url[path_end + 1..];
        let name = &url[path_end + 1..query];
        if name.len() < 6 || !name.bytes().any(|b| b.is_ascii_digit() || b == b'-' || b == b'_') {
            return None;
        }
        Some((url[..path_end].to_owned(), key.to_owned()))
    }

    fn profile_dir(browser: LoginBrowser) -> Result<PathBuf, String> {
        let dir = dirs::config_dir()
            .ok_or_else(|| "No application data folder.".to_owned())?
            .join("livox")
            .join(browser.profile_folder());
        fs::create_dir_all(&dir).map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
        Ok(dir)
    }

    /// Microsoft Edge's executable, where its installer puts it (also used by the browser source).
    pub(crate) fn edge_path() -> Option<PathBuf> {
        LoginBrowser::Edge.path()
    }

    /// The browser chosen (or the one Automatic picks) and its executable, or why there is none.
    fn find_browser(browser: LoginBrowser) -> Result<(LoginBrowser, PathBuf), String> {
        browser.resolve().ok_or_else(|| match browser {
            LoginBrowser::Auto => {
                "No supported browser was found. Install Microsoft Edge, Google Chrome, Brave, Vivaldi, Opera or Chromium and try again."
                    .to_owned()
            }
            browser => format!(
                "{} was not found. Install it, or choose another browser in Settings › Stream.",
                browser.name()
            ),
        })
    }

    fn open_browser<T>(
        worker: &Worker<T>,
        browser: LoginBrowser,
        exe: &Path,
        profile: &Path,
        child_slot: &Arc<Mutex<Option<Child>>>,
        start: &str,
    ) -> Result<u16, String> {
        let port_file = profile.join("DevToolsActivePort");
        // A browser this profile already has open (a previous run, or a window the user
        // left) is reused when it still answers; otherwise its stale port file is dropped.
        if let Some(port) = read_live_port(&port_file) {
            return Ok(port);
        }
        let _ = fs::remove_file(&port_file);

        match launch(worker, browser, exe, profile, child_slot, start) {
            Ok(port) => return Ok(port),
            Err(LaunchError::Cancelled) => return Err("Login cancelled.".into()),
            Err(LaunchError::HandedOff) => {}
            Err(LaunchError::Other(error)) => return Err(error),
        }

        // The browser handed the URL to a copy already using this profile and exited; that
        // copy was not started with a DevTools port, so nothing can be driven through it. The
        // profile belongs to LiVox: close that copy and start the browser again.
        close_profile_browsers(exe, profile);
        std::thread::sleep(Duration::from_millis(900));
        let _ = fs::remove_file(&port_file);
        match launch(worker, browser, exe, profile, child_slot, start) {
            Ok(port) => Ok(port),
            Err(LaunchError::Cancelled) => Err("Login cancelled.".into()),
            Err(LaunchError::HandedOff) => Err(format!(
                "{} would not open a window LiVox can control. Close any TikTok window it opened and try again.",
                browser.name()
            )),
            Err(LaunchError::Other(error)) => Err(error),
        }
    }

    enum LaunchError {
        Cancelled,
        /// The process exited at once without a port: the browser passed the URL to a copy
        /// that already had the profile open.
        HandedOff,
        Other(String),
    }

    fn launch<T>(
        worker: &Worker<T>,
        browser: LoginBrowser,
        exe: &Path,
        profile: &Path,
        child_slot: &Arc<Mutex<Option<Child>>>,
        start: &str,
    ) -> Result<u16, LaunchError> {
        let name = browser.name();
        let mut command = Command::new(exe);
        command
            // Start Menu / Explorer sets `__COMPAT_LAYER` (e.g. `DetectorsAppHealth`), which makes
            // the browser relaunch a child and exit the first process before
            // `DevToolsActivePort` appears.
            .env_remove("__COMPAT_LAYER")
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg("--remote-debugging-port=0")
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-extensions")
            .arg("--disable-background-mode")
            .arg("--disable-sync")
            // Edge's own panels; other browsers ignore features they do not know.
            .arg("--disable-features=msEdgeSidebarV2,msFeedback")
            .arg("--window-size=620,860")
            .arg(format!("--app={start}"));
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // The app has no console; this only keeps a console window from flashing.
            command.creation_flags(0x0800_0000);
        }
        command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        let child = command
            .spawn()
            .map_err(|e| LaunchError::Other(format!("Could not open {name}: {e}")))?;
        *child_slot.lock().unwrap() = Some(child);

        let port_file = profile.join("DevToolsActivePort");
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut exited: Option<Instant> = None;
        let mut exit_status = String::new();
        loop {
            if worker.cancelled() {
                return Err(LaunchError::Cancelled);
            }
            if let Some(port) = read_live_port(&port_file) {
                return Ok(port);
            }
            if exited.is_none()
                && let Some(status) = child_slot
                    .lock()
                    .unwrap()
                    .as_mut()
                    .and_then(|child| child.try_wait().ok().flatten())
            {
                exit_status = status.to_string();
                exited = Some(Instant::now());
            }
            // A launcher that exits while its browser keeps starting still writes the port
            // a moment later; only an exit with no port at all is a handoff.
            if exited.is_some_and(|at| at.elapsed() > Duration::from_millis(1800)) {
                return Err(LaunchError::HandedOff);
            }
            if Instant::now() > deadline {
                return Err(LaunchError::Other(if exit_status.is_empty() {
                    format!("{name} did not open its debug port in time.")
                } else {
                    format!("{name} ended before its debug port opened ({exit_status}).")
                }));
            }
            std::thread::sleep(Duration::from_millis(150));
        }
    }

    /// Closes the browser processes using LiVox's own TikTok profile. They are started by
    /// this app, and one that cannot be reached over DevTools blocks the profile from a usable
    /// one. Only processes of the browser's own executable name (`msedge.exe`, `brave.exe`…)
    /// whose command line names this profile are closed.
    fn close_profile_browsers(exe: &Path, profile: &Path) -> bool {
        let Some(exe_name) = exe.file_name() else { return false };
        // Both values come in through the environment, never pasted into the script.
        let script = "$p = $env:LIVOX_BROWSER_PROFILE; $n = $env:LIVOX_BROWSER_EXE; Get-CimInstance Win32_Process | Where-Object { $_.Name -eq $n -and $_.CommandLine -like \"*$p*\" } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }";
        let mut command = Command::new("powershell.exe");
        command
            .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", script])
            .env("LIVOX_BROWSER_PROFILE", profile)
            .env("LIVOX_BROWSER_EXE", exe_name)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000);
        }
        command.status().is_ok_and(|status| status.success())
    }

    fn read_live_port(port_file: &Path) -> Option<u16> {
        let text = fs::read_to_string(port_file).ok()?;
        let port: u16 = text.lines().next()?.trim().parse().ok()?;
        // A dead port must not hold the caller for the HTTP client's timeout; a browser that
        // published its port is listening within milliseconds.
        let addr = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
        TcpStream::connect_timeout(&addr, Duration::from_millis(500)).ok()?;
        let url = format!("http://127.0.0.1:{port}/json/version");
        crate::platform::sys::http_get(&url).ok()?;
        Some(port)
    }

    fn stop_child(child_slot: &Arc<Mutex<Option<Child>>>) {
        if let Ok(mut slot) = child_slot.lock()
            && let Some(mut child) = slot.take()
        {
            for _ in 0..50 {
                if child.try_wait().ok().flatten().is_some() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn page_socket(port: u16) -> Result<String, String> {
        let list = crate::platform::sys::http_get(&format!("http://127.0.0.1:{port}/json/list"))?;
        let targets: Vec<Value> = serde_json::from_str(&list).map_err(|e| e.to_string())?;
        let page = |value: &&Value| value.get("type").and_then(Value::as_str) == Some("page");
        let target = targets
            .iter()
            .filter(page)
            // The app window opened on TikTok; a devtools tab or a blank page is not it.
            .find(|target| {
                target
                    .get("url")
                    .and_then(Value::as_str)
                    .is_some_and(|url| url.starts_with("https://www.tiktok.com") || url.starts_with("https://livecenter.tiktok.com"))
            })
            .or_else(|| targets.iter().rfind(page))
            .ok_or_else(|| "The browser opened no page for the login.".to_owned())?;
        target
            .get("webSocketDebuggerUrl")
            .and_then(Value::as_str)
            .filter(|url| url.starts_with("ws://"))
            .map(str::to_owned)
            .ok_or_else(|| "The browser did not expose its debug connection.".to_owned())
    }

    struct Cdp {
        socket: tungstenite::WebSocket<MaybeTlsStream<TcpStream>>,
        next_id: i64,
        cancel: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Cdp {
        fn connect(url: &str, cancel: Arc<std::sync::atomic::AtomicBool>) -> Result<Self, String> {
            let (socket, _response) =
                tungstenite::connect(url).map_err(|e| format!("Could not reach the browser: {e}"))?;
            if let MaybeTlsStream::Plain(stream) = socket.get_ref() {
                let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
            }
            Ok(Self { socket, next_id: 1, cancel })
        }

        fn call(
            &mut self,
            method: &str,
            params: Value,
            timeout: Duration,
        ) -> Result<Value, String> {
            let id = self.next_id;
            self.next_id += 1;
            let message = json!({ "id": id, "method": method, "params": params });
            self.socket
                .send(Message::text(message.to_string()))
                .map_err(|e| format!("Browser connection failed: {e}"))?;
            let deadline = Instant::now() + timeout;
            loop {
                if self.cancel.load(Ordering::Relaxed) {
                    return Err("Login cancelled.".into());
                }
                if Instant::now() > deadline {
                    return Err(format!("The browser did not answer {method} in time."));
                }
                match self.socket.read() {
                    Ok(Message::Text(text)) => {
                        let Ok(value) = serde_json::from_str::<Value>(text.as_str()) else {
                            continue;
                        };
                        if value.get("id").and_then(Value::as_i64) != Some(id) {
                            continue;
                        }
                        if let Some(error) = value.get("error") {
                            return Err(format!("The browser rejected {method}: {error}"));
                        }
                        return Ok(value.get("result").cloned().unwrap_or(Value::Null));
                    }
                    Ok(Message::Ping(data)) => {
                        let _ = self.socket.send(Message::Pong(data));
                    }
                    Ok(Message::Close(_)) => {
                        return Err("The TikTok login window was closed.".into());
                    }
                    Ok(_) => {}
                    Err(tungstenite::Error::Io(error))
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(error) => return Err(format!("Browser connection failed: {error}")),
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::{parse_end, parse_room, split_push_url};

        #[test]
        fn splits_the_push_url_into_server_and_key() {
            let (server, key) = split_push_url(
                "rtmps://push-rtmp-l1-va.tiktoklive.com/game/0f1e2d3c4b5a69788796?expire=1796900000&sign=ab12cd34",
            )
            .unwrap();
            assert_eq!(server, "rtmps://push-rtmp-l1-va.tiktoklive.com/game");
            // The query stays on the name: the ingest checks the signature there.
            assert_eq!(key, "0f1e2d3c4b5a69788796?expire=1796900000&sign=ab12cd34");
        }

        #[test]
        fn takes_a_named_stream_key_out_of_the_url() {
            let (server, key) =
                split_push_url("rtmps://host.example/app?stream_key=k3y-abcdef&x=1").unwrap();
            assert_eq!(key, "k3y-abcdef");
            assert_eq!(server, "rtmps://host.example/app?x=1");
        }

        #[test]
        fn rejects_a_url_without_a_plausible_key() {
            assert!(split_push_url("rtmps://host.example/game").is_none());
            assert!(split_push_url("rtmps://host.example/game/").is_none());
        }

        #[test]
        fn reads_the_room_tiktok_creates() {
            let body = r#"{"data":{"id_str":"7400000000000000000","share_url":"https://www.tiktok.com/@someone/live","stream_url":{"rtmp_push_url":"rtmps://push-rtmp-l1-va.tiktoklive.com/game/0f1e2d3c4b5a6978?expire=1796900000&sign=ab12cd34"}},"extra":{"now":1796887159270},"status_code":0}"#;
            let room = parse_room(body).unwrap();
            assert_eq!(room.server, "rtmps://push-rtmp-l1-va.tiktoklive.com/game");
            assert_eq!(room.key, "0f1e2d3c4b5a6978?expire=1796900000&sign=ab12cd34");
            assert_eq!(room.share_url.as_deref(), Some("https://www.tiktok.com/@someone/live"));
            assert_eq!(room.id.as_deref(), Some("7400000000000000000"), "kept for the viewer count");
        }

        #[test]
        fn reads_a_room_that_returns_the_key_separately() {
            let body = r#"{"data":{"stream_url":"rtmps://host.example/game","stream_key":"abcdef12345"},"status_code":0}"#;
            let room = parse_room(body).unwrap();
            assert_eq!(room.server, "rtmps://host.example/game");
            assert_eq!(room.key, "abcdef12345");
        }

        #[test]
        fn names_the_reason_a_room_was_refused() {
            let body = r#"{"data":{"message":"User doesn't login","prompts":"Please login first"},"status_code":20003}"#;
            let error = parse_room(body).unwrap_err();
            assert!(error.contains("Log in again"), "{error}");

            let body = r#"{"data":{"message":"room creation is not allowed"},"status_code":4003202}"#;
            let error = parse_room(body).unwrap_err();
            assert!(error.contains("4003202") && error.contains("not allowed"), "{error}");
        }

        #[test]
        fn tiktok_s_own_code_and_message_are_shown_when_a_topic_or_game_is_refused() {
            let body = r#"{"data":{},"status_code":4003110,"status_msg":"hashtag is not available"}"#;
            let error = parse_room(body).unwrap_err();
            assert!(error.contains("4003110") && error.contains("hashtag is not available"), "{error}");
        }

        #[test]
        fn says_so_when_the_answer_is_not_json() {
            let error = parse_room("<html>bad gateway</html>").unwrap_err();
            assert!(error.contains("bad gateway"), "{error}");
        }

        #[test]
        fn a_zero_status_means_the_room_is_closed() {
            // What TikTok answered through the real profile on the first call.
            let body = r#"{"data":{},"extra":{"now":1796933188202},"status_code":0}"#;
            assert!(parse_end(body).is_ok());
        }

        #[test]
        fn a_room_that_no_longer_exists_counts_as_closed() {
            let body = r#"{"data":{},"status_code":30001,"status_msg":"room doesn't exist"}"#;
            assert!(parse_end(body).is_ok());
        }

        #[test]
        fn names_the_reason_the_live_did_not_end() {
            let body = r#"{"status_code":10013,"status_msg":"Url does not match"}"#;
            let error = parse_end(body).unwrap_err();
            assert!(error.contains("10013") && error.contains("Url does not match"), "{error}");
        }

        #[test]
        fn says_the_session_was_not_accepted_when_ending() {
            let body = r#"{"data":{"message":"User doesn't login","prompts":"Please login first"},"status_code":20003}"#;
            let error = parse_end(body).unwrap_err();
            assert!(error.contains("Sign in again"), "{error}");
        }

        #[test]
        #[ignore = "opens Microsoft Edge with the livox profile, run by hand"]
        fn the_signed_in_profile_accepts_the_room_end_request() {
            let job = crate::tiktok::EndJob::start(crate::tiktok::LoginBrowser::Auto, eframe::egui::Context::default());
            let event = job
                .rx
                .recv_timeout(std::time::Duration::from_secs(90))
                .expect("the room-end worker did not answer");
            assert!(
                matches!(event, crate::tiktok::EndEvent::Ended),
                "TikTok did not end the room: {event:?}"
            );
        }

        #[test]
        #[ignore = "opens Microsoft Edge and creates a live room, run by hand"]
        fn the_login_worker_reaches_a_room_from_the_signed_in_profile() {
            use std::time::{Duration, Instant};

            let job = crate::tiktok::Job::start(crate::tiktok::RoomRequest { title: "probe".into(), ..Default::default() }, eframe::egui::Context::default());
            let deadline = Instant::now() + Duration::from_secs(120);
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                match job.rx.recv_timeout(left) {
                    Ok(crate::tiktok::Event::Stage(stage)) => println!("stage {stage:?}"),
                    Ok(crate::tiktok::Event::Ready(room)) => {
                        println!("ready server={} key={}", room.server, room.key);
                        break;
                    }
                    Ok(crate::tiktok::Event::Failed(error)) => panic!("login failed: {error}"),
                    Err(error) => panic!("no event from the login worker: {error}"),
                }
            }
            drop(job);
            // The room was created for this probe only: close it again.
            let end = crate::tiktok::EndJob::start(crate::tiktok::LoginBrowser::Auto, eframe::egui::Context::default());
            let _ = end.rx.recv_timeout(Duration::from_secs(90));
        }
    }
}

#[cfg(windows)]
use win::{end_room, run_session};
#[cfg(windows)]
pub(crate) use win::edge_path;

#[cfg(test)]
mod catalog_tests {
    use super::*;

    /// The shape `CATALOG_URL` answers in (December 2026), cut down.
    const HASHTAG_LIST: &str = r#"{"data":{
        "game_hashtag":{"id":5,"title":"Gaming"},
        "hashtag":[{"id":0,"title":"None"},{"id":7,"title":"Music"},{"id":6,"title":"Daily Life"}],
        "live_studio_hashtag":[{"id":5,"title":"Gaming"},{"id":6,"title":"Daily Life"}],
        "third_party_hashtag":[{"id":5,"title":"Gaming"},{"id":44,"title":"Shopping"},{"id":"45","title":"Education"},{"id":5,"title":"Gaming again"},{"title":"no id"}],
        "game_tag_list":[
            {"id":106,"show_name":"Mobile Legends: Bang Bang","full_name":"Mobile Legends: Bang Bang","short_name":"MLBB","hashtag_list":[{"id":5,"title":"Gaming"}]},
            {"id":2001,"show_name":"","full_name":"Grand Theft Auto V"},
            {"id":"2002","show_name":"Grand Theft Auto: Vice City"},
            {"show_name":"no id"}
        ]},"extra":{"now":1797735314292},"status_code":0}"#;

    #[test]
    fn the_lists_are_read_from_tiktok_s_answer() {
        let catalog = TikTokCatalog::from_hashtag_list(HASHTAG_LIST).unwrap();
        let topics: Vec<(u64, &str)> = catalog.topics.iter().map(|t| (t.id, t.title.as_str())).collect();
        assert_eq!(topics, [(5, "Gaming"), (44, "Shopping"), (45, "Education")], "the list for LIVEs sent from another app, once each");
        let games: Vec<(u64, &str)> = catalog.games.iter().map(|g| (g.id, g.name.as_str())).collect();
        assert_eq!(games, [(106, "Mobile Legends: Bang Bang"), (2001, "Grand Theft Auto V"), (2002, "Grand Theft Auto: Vice City")]);
        assert!(catalog.fetched_at_unix > 0);
        assert_eq!(catalog.games_matching("  grand THEFT ").count(), 2);
        assert_eq!(catalog.games_matching("").count(), 3);
    }

    #[test]
    fn without_the_third_party_list_the_studio_then_the_general_list_is_used() {
        let studio = r#"{"data":{"live_studio_hashtag":[{"id":6,"title":"Daily Life"}],"hashtag":[{"id":7,"title":"Music"}]},"status_code":0}"#;
        assert_eq!(TikTokCatalog::from_hashtag_list(studio).unwrap().topics, [TikTokCategory { id: 6, title: "Daily Life".into() }]);
        let general = r#"{"data":{"third_party_hashtag":[],"hashtag":[{"id":0,"title":"None"},{"id":7,"title":"Music"}]},"status_code":0}"#;
        assert_eq!(TikTokCatalog::from_hashtag_list(general).unwrap().topics, [TikTokCategory { id: 7, title: "Music".into() }]);
    }

    #[test]
    fn an_answer_without_lists_is_an_error() {
        assert!(TikTokCatalog::from_hashtag_list("<html>blocked</html>").unwrap_err().contains("other than JSON"));
        assert!(TikTokCatalog::from_hashtag_list(r#"{"data":{},"status_code":10011}"#).unwrap_err().contains("10011"));
        assert!(TikTokCatalog::from_hashtag_list(r#"{"data":{},"status_code":0}"#).is_err());
    }

    #[test]
    fn the_viewer_count_is_read_while_the_room_is_on_air() {
        let live = r#"{"data":{"id_str":"7721176136004160269","status":2,"user_count":128,"stats":{"total_user":5000}},"status_code":0}"#;
        assert_eq!(parse_room_info(live), Ok(RoomState::Live { viewers: 128 }));
        let ended = r#"{"data":{"status":4,"user_count":12},"status_code":0}"#;
        assert_eq!(parse_room_info(ended), Ok(RoomState::NotLive));
        assert!(parse_room_info(r#"{"data":{"message":"Request params error"},"status_code":10011}"#).unwrap_err().contains("10011"));
        assert!(parse_room_info("").is_err());
    }

    #[test]
    fn only_a_recent_count_of_a_room_on_air_is_shown() {
        let now = Instant::now();
        let at = |ago: u64, state: Result<RoomState, String>| Some((now - Duration::from_secs(ago), state));
        assert_eq!(shown_viewers(&None, now), None, "not asked yet");
        assert_eq!(shown_viewers(&at(5, Ok(RoomState::Live { viewers: 128 })), now), Some(128));
        assert_eq!(shown_viewers(&at(5, Ok(RoomState::Live { viewers: 0 })), now), Some(0));
        assert_eq!(shown_viewers(&at(5, Ok(RoomState::NotLive)), now), None);
        assert_eq!(shown_viewers(&at(5, Err("offline".into())), now), None, "no old number after a failure");
        assert_eq!(shown_viewers(&at(61, Ok(RoomState::Live { viewers: 128 })), now), None, "too old");
    }

    #[test]
    #[ignore = "asks TikTok over the internet, run by hand"]
    fn tiktok_sends_the_lists_and_a_room_s_state_without_a_session() {
        let job = CatalogJob::start(eframe::egui::Context::default());
        match job.rx.recv_timeout(Duration::from_secs(30)).expect("no answer") {
            CatalogEvent::Loaded(catalog) => {
                println!("{} topics, {} games", catalog.topics.len(), catalog.games.len());
                assert!(catalog.topics.iter().any(|t| t.title == "Gaming"));
                assert!(catalog.games_matching("grand theft auto").count() > 0);
            }
            CatalogEvent::Failed(error) => panic!("{error}"),
        }
        // A room of TikTok's own account, live or not: the answer must be understood either way.
        let body = crate::platform::sys::http_get(&format!("{ROOM_INFO}7721176136004160269")).unwrap();
        println!("room: {:?}", parse_room_info(&body));
        assert!(parse_room_info(&body).is_ok());
    }

    #[test]
    fn the_catalog_is_cached_and_read_back() {
        let path = std::env::temp_dir().join(format!("livox-tiktok-{}.json", std::process::id()));
        let catalog = TikTokCatalog {
            topics: vec![TikTokCategory { id: 5, title: "Gaming".into() }],
            games: vec![TikTokGameTag { id: 1001, name: "Roblox".into() }],
            fetched_at_unix: 1_796_000_000,
        };
        catalog.save_to(&path).unwrap();
        assert_eq!(TikTokCatalog::load_from(&path), catalog);
        std::fs::write(&path, "not json").unwrap();
        assert!(TikTokCatalog::load_from(&path).is_empty(), "a damaged cache is no cache");
        let _ = std::fs::remove_file(&path);
        assert!(TikTokCatalog::load_from(&path).is_empty());
    }

    #[test]
    fn the_room_is_created_with_the_topic_and_game_only_when_chosen() {
        let request = RoomRequest { title: "  ".into(), hashtag_id: None, game_tag_id: None, browser: LoginBrowser::Auto };
        assert_eq!(request.form(), [("title".to_owned(), "Live".to_owned())]);
        let request = RoomRequest { title: "Push rank".into(), hashtag_id: Some(5), game_tag_id: Some(1001), browser: LoginBrowser::Auto };
        let form = request.form();
        assert_eq!(form, [("title".into(), "Push rank".into()), ("hashtag_id".into(), "5".into()), ("game_tag_id".into(), "1001".into())]);
        // As the page gets it: pairs URLSearchParams takes.
        assert_eq!(serde_json::to_string(&form).unwrap(), r#"[["title","Push rank"],["hashtag_id","5"],["game_tag_id","1001"]]"#);
        let config = crate::config::StreamConfig { tiktok_title: "X".into(), tiktok_hashtag_id: Some(5), ..Default::default() };
        assert_eq!(RoomRequest::from_config(&config), RoomRequest { title: "X".into(), hashtag_id: Some(5), game_tag_id: None, browser: LoginBrowser::Auto });
    }
}
