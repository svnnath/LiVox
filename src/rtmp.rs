//! Pure-Rust RTMP / RTMPS (TLS via Windows SChannel) live-streaming client and FLV muxer.
//!
//! Converts Media Foundation's H.264 Annex B video packets and raw AAC-LC audio packets into
//! FLV tags and streams them over RTMP/RTMPS without requiring FFmpeg or OpenSSL.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::media::{Packet, TICKS_PER_SECOND};

pub(crate) const RTMP_VERSION: u8 = 3;
pub(crate) const HANDSHAKE_SIZE: usize = 1536;
const DEFAULT_CHUNK_SIZE: usize = 128;
const OUT_CHUNK_SIZE: usize = 4096;
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const QUEUE_CAPACITY: usize = 180;
/// How often a live stream looks at what the server sent (pings, acknowledgements, onStatus).
const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// The most a single RTMP message from the server may be; more is a broken or hostile peer.
pub(crate) const MAX_IN_MESSAGE: u32 = 4 * 1024 * 1024;
/// While frames are being dropped, a keyframe is asked for at most this often, and only once the
/// queue has drained to half: asking at every dropped frame made a storm of IDR frames, each
/// bigger than the frames it replaced, which kept the queue full.
const KEYFRAME_REQUEST_COOLDOWN: Duration = Duration::from_secs(2);

pub(crate) const MSG_SET_CHUNK_SIZE: u8 = 1;
const MSG_ABORT: u8 = 2;
pub(crate) const MSG_ACK: u8 = 3;
pub(crate) const MSG_USER_CONTROL: u8 = 4;
pub(crate) const MSG_WINDOW_ACK_SIZE: u8 = 5;
pub(crate) const MSG_SET_PEER_BW: u8 = 6;
pub(crate) const MSG_AUDIO: u8 = 8;
pub(crate) const MSG_VIDEO: u8 = 9;
/// AMF3 data and commands: an AMF0 body after one leading byte (sent by some mobile encoders).
pub(crate) const MSG_DATA_AMF3: u8 = 15;
pub(crate) const MSG_CMD_AMF3: u8 = 17;
pub(crate) const MSG_DATA_AMF0: u8 = 18;
pub(crate) const MSG_CMD_AMF0: u8 = 20;

const CSID_CONTROL: u32 = 2;
const CSID_COMMAND: u32 = 3;
const CSID_AUDIO: u32 = 4;
const CSID_DATA: u32 = 5;
const CSID_VIDEO: u32 = 6;
const CSID_PUBLISH: u32 = 8;

/// Parsed RTMP/RTMPS ingest destination.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RtmpTarget {
    pub tls: bool,
    pub host: String,
    pub port: u16,
    pub app: String,
    pub tc_url: String,
    pub stream_key: String,
}

/// Parses an ingest server URL (`rtmp://` or `rtmps://`) and stream key.
pub fn parse_rtmp_url(server_url: &str, stream_key: &str) -> Result<RtmpTarget, String> {
    let server = server_url.trim();
    let key = stream_key.trim();
    if server.is_empty() {
        return Err("Server URL cannot be empty.".into());
    }
    if key.is_empty() {
        return Err("Stream Key cannot be empty.".into());
    }

    let (tls, scheme, rest) = if let Some(r) = server.strip_prefix("rtmps://") {
        (true, "rtmps", r)
    } else if let Some(r) = server.strip_prefix("rtmp://") {
        (false, "rtmp", r)
    } else {
        return Err("Server URL must start with rtmp:// or rtmps://".into());
    };

    let default_port = if tls { 443 } else { 1935 };
    let (authority, raw_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx + 1..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err("Server URL is missing a hostname.".into());
    }

    let (host, port, host_header) = parse_authority(authority, default_port)?;

    // Preserve query string if present on app, trimming stray slashes around path.
    let (path_only, query) = match raw_path.split_once('?') {
        Some((p, q)) => (p.trim_matches('/'), Some(q)),
        None => (raw_path.trim_matches('/'), None),
    };
    if path_only.is_empty() {
        return Err("Server URL is missing an application path (for example /live2 or /app).".into());
    }

    let app = match query {
        Some(q) if !q.is_empty() => format!("{path_only}?{q}"),
        _ => path_only.to_owned(),
    };
    let tc_url = format!("{scheme}://{host_header}/{app}");

    Ok(RtmpTarget {
        tls,
        host,
        port,
        app,
        tc_url,
        stream_key: key.to_owned(),
    })
}

fn parse_authority(authority: &str, default_port: u16) -> Result<(String, u16, String), String> {
    if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']').ok_or_else(|| "Invalid IPv6 host in Server URL.".to_owned())?;
        let host = &rest[..end];
        let after = &rest[end + 1..];
        let port = if after.is_empty() {
            default_port
        } else if let Some(p) = after.strip_prefix(':') {
            p.parse::<u16>().map_err(|_| "Invalid port in Server URL.".to_owned())?
        } else {
            return Err("Invalid host/port syntax in Server URL.".into());
        };
        if host.is_empty() {
            return Err("Server URL is missing a hostname.".into());
        }
        let header = if port == default_port { format!("[{host}]") } else { format!("[{host}]:{port}") };
        return Ok((host.to_owned(), port, header));
    }

    match authority.rsplit_once(':') {
        Some((host, port_str)) if !host.is_empty() => {
            let port = port_str.parse::<u16>().map_err(|_| "Invalid port in Server URL.".to_owned())?;
            let header = if port == default_port { host.to_owned() } else { format!("{host}:{port}") };
            Ok((host.to_owned(), port, header))
        }
        _ => Ok((authority.to_owned(), default_port, authority.to_owned())),
    }
}

// ------------------------------------------------------------------ Stream metadata & status

/// Video/audio parameters published in `onMetaData` and sequence headers.
#[derive(Clone, Debug)]
pub struct StreamMeta {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub video_kbps: u32,
    pub audio_kbps: u32,
    pub has_audio: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamConnectionState {
    Connecting,
    Live,
    Reconnecting(u32),
    Failed(String),
    Stopped,
}

/// How long with no bytes sent before a live stream counts as stalled.
const STALL_AFTER: Duration = Duration::from_secs(3);
/// The span the bitrate is averaged over.
const METER_WINDOW: Duration = Duration::from_secs(2);

/// What a live stream is doing, told apart so `0 kb/s` is never shown for a stream that is only starting or stalled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamHealth {
    /// Connected, nothing sent yet.
    Starting,
    /// Bytes are going out, at this many kb/s.
    Flowing(u32),
    /// Nothing sent for this long.
    Stalled(Duration),
}

#[derive(Clone, Debug)]
pub struct StreamStatus {
    pub state: StreamConnectionState,
    pub live_since: Option<Instant>,
    pub bitrate_kbps: u32,
    /// When the last tag was written to the socket in this session.
    pub last_sent: Option<Instant>,
    pub dropped_frames: u64,
    pub sent_frames: u64,
}

impl Default for StreamStatus {
    fn default() -> Self {
        Self {
            state: StreamConnectionState::Stopped,
            live_since: None,
            bitrate_kbps: 0,
            last_sent: None,
            dropped_frames: 0,
            sent_frames: 0,
        }
    }
}

impl StreamStatus {
    /// `None` unless live; otherwise whether bytes have started, are flowing, or have stopped.
    pub fn health(&self, now: Instant) -> Option<StreamHealth> {
        if self.state != StreamConnectionState::Live {
            return None;
        }
        let Some(last) = self.last_sent else {
            return Some(StreamHealth::Starting);
        };
        let age = now.saturating_duration_since(last);
        // An empty meter window (rate 0) is a stall too: the meter empties after 2 s, before `STALL_AFTER`.
        Some(if age >= STALL_AFTER || self.bitrate_kbps == 0 { StreamHealth::Stalled(age) } else { StreamHealth::Flowing(self.bitrate_kbps) })
    }
}

enum StreamItem {
    VideoCodecData(Vec<u8>),
    AudioCodecData(Vec<u8>),
    Video(Packet),
    Audio(Packet),
    Stop,
}

struct SharedStatus {
    state: Mutex<StreamConnectionState>,
    live_since: Mutex<Option<Instant>>,
    meter: Mutex<BitrateMeter>,
    last_sent: Mutex<Option<Instant>>,
    dropped_frames: AtomicU64,
    sent_frames: AtomicU64,
    keyframe_wanted: AtomicBool,
    /// Items in the queue to the worker: raised before each send, lowered as the worker takes one.
    queued: AtomicUsize,
}

impl SharedStatus {
    fn new() -> Self {
        Self {
            state: Mutex::new(StreamConnectionState::Connecting),
            live_since: Mutex::new(None),
            meter: Mutex::new(BitrateMeter::new()),
            last_sent: Mutex::new(None),
            dropped_frames: AtomicU64::new(0),
            sent_frames: AtomicU64::new(0),
            keyframe_wanted: AtomicBool::new(true),
            queued: AtomicUsize::new(0),
        }
    }

    /// The worker took an item from the queue.
    fn dequeued(&self) {
        let _ = self.queued.try_update(Ordering::AcqRel, Ordering::Acquire, |n| Some(n.saturating_sub(1)));
    }

    fn set_state(&self, state: StreamConnectionState) {
        if matches!(state, StreamConnectionState::Live) {
            let mut since = self.live_since.lock().unwrap();
            if since.is_none() {
                *since = Some(Instant::now());
            }
        }
        *self.state.lock().unwrap() = state;
    }

    /// A tag of `bytes` was written to the socket.
    fn record_sent(&self, bytes: usize) {
        let now = Instant::now();
        self.meter.lock().unwrap().record(now, bytes);
        *self.last_sent.lock().unwrap() = Some(now);
    }

    /// A new session: forget the old one's rate and last-sent time.
    fn reset_rate(&self) {
        *self.meter.lock().unwrap() = BitrateMeter::new();
        *self.last_sent.lock().unwrap() = None;
    }

    fn snapshot(&self) -> StreamStatus {
        let now = Instant::now();
        StreamStatus {
            state: self.state.lock().unwrap().clone(),
            live_since: *self.live_since.lock().unwrap(),
            bitrate_kbps: self.meter.lock().unwrap().kbps(now),
            last_sent: *self.last_sent.lock().unwrap(),
            dropped_frames: self.dropped_frames.load(Ordering::Relaxed),
            sent_frames: self.sent_frames.load(Ordering::Relaxed),
        }
    }
}

/// What to do with video while the queue to the worker is congested. Once a frame is dropped the
/// frames after it cannot be decoded until the next keyframe, so everything up to it is dropped
/// too; a keyframe is asked for only once the queue has room again, and not more often than
/// `KEYFRAME_REQUEST_COOLDOWN`.
#[derive(Debug, Default)]
struct Congestion {
    dropping_until_keyframe: bool,
    last_request: Option<Instant>,
}

impl Congestion {
    /// A video packet (`key` if a keyframe) with `queued` items waiting; `send` tries to queue it.
    /// Returns whether it was queued and whether to ask the encoder for a keyframe.
    fn video(&mut self, key: bool, queued: usize, now: Instant, send: impl FnOnce() -> bool) -> (bool, bool) {
        if self.dropping_until_keyframe && !key {
            return (false, self.request(queued, now));
        }
        if send() {
            if key {
                self.dropping_until_keyframe = false;
            }
            return (true, false);
        }
        self.dropping_until_keyframe = true;
        (false, self.request(queued, now))
    }

    fn request(&mut self, queued: usize, now: Instant) -> bool {
        let drained = queued <= QUEUE_CAPACITY / 2;
        let cooled = self.last_request.is_none_or(|at| now.duration_since(at) >= KEYFRAME_REQUEST_COOLDOWN);
        let ask = drained && cooled;
        if ask {
            self.last_request = Some(now);
        }
        ask
    }
}

/// Sender half held by `media::Outputs` to feed encoded packets without blocking the encoder.
pub struct StreamSink {
    tx: SyncSender<StreamItem>,
    shared: Arc<SharedStatus>,
    video_codec_sent: bool,
    audio_codec_sent: bool,
    congestion: Congestion,
}

impl StreamSink {
    /// Queues `item` for the worker, keeping count of what waits.
    fn send(&self, item: StreamItem) -> bool {
        self.shared.queued.fetch_add(1, Ordering::AcqRel);
        let sent = self.tx.try_send(item).is_ok();
        if !sent {
            self.shared.dequeued();
        }
        sent
    }

    pub fn push_video_codec_data(&mut self, data: Vec<u8>) {
        if !self.video_codec_sent && !data.is_empty() {
            self.video_codec_sent = true;
            self.send(StreamItem::VideoCodecData(data));
        }
    }

    pub fn push_audio_codec_data(&mut self, data: Vec<u8>) {
        if !self.audio_codec_sent && !data.is_empty() {
            self.audio_codec_sent = true;
            self.send(StreamItem::AudioCodecData(data));
        }
    }

    pub fn push_video(&mut self, packet: Packet) {
        let queued = self.shared.queued.load(Ordering::Acquire);
        let key = packet.key;
        let (tx, shared) = (&self.tx, &self.shared);
        let (sent, ask) = self.congestion.video(key, queued, Instant::now(), || {
            shared.queued.fetch_add(1, Ordering::AcqRel);
            let sent = tx.try_send(StreamItem::Video(packet)).is_ok();
            if !sent {
                shared.dequeued();
            }
            sent
        });
        if !sent {
            self.shared.dropped_frames.fetch_add(1, Ordering::Relaxed);
        }
        if ask {
            self.shared.keyframe_wanted.store(true, Ordering::Release);
        }
    }

    pub fn push_audio(&self, packet: Packet) {
        self.send(StreamItem::Audio(packet));
    }

    pub fn take_keyframe_request(&self) -> bool {
        self.shared.keyframe_wanted.swap(false, Ordering::AcqRel)
    }
}

/// What a test sink was sent, read without a server.
#[cfg(test)]
pub struct SinkProbe(std::sync::mpsc::Receiver<StreamItem>);

#[cfg(test)]
impl SinkProbe {
    /// The audio packets queued so far.
    pub fn audio_packets(&self) -> usize {
        self.0.try_iter().filter(|item| matches!(item, StreamItem::Audio(_))).count()
    }

    /// Everything queued so far, as (kind, time): "vcodec", "acodec", "video", "key", "audio".
    pub fn items(&self) -> Vec<(&'static str, i64)> {
        self.0
            .try_iter()
            .filter_map(|item| match item {
                StreamItem::VideoCodecData(_) => Some(("vcodec", 0)),
                StreamItem::AudioCodecData(_) => Some(("acodec", 0)),
                StreamItem::Video(p) => Some((if p.key { "key" } else { "video" }, p.time)),
                StreamItem::Audio(p) => Some(("audio", p.time)),
                StreamItem::Stop => None,
            })
            .collect()
    }
}

#[cfg(test)]
impl StreamSink {
    /// A sink whose packets are only queued, for tests of what reaches the stream.
    pub fn for_test() -> (SinkProbe, Self) {
        let (tx, rx) = mpsc::sync_channel(4096);
        let sink = Self { tx, shared: Arc::new(SharedStatus::new()), video_codec_sent: false, audio_codec_sent: false, congestion: Congestion::default() };
        (SinkProbe(rx), sink)
    }
}

/// Handle to a running RTMP/RTMPS broadcast worker. Dropping stops the stream cleanly.
pub struct StreamClient {
    tx: SyncSender<StreamItem>,
    stop: Arc<AtomicBool>,
    shared: Arc<SharedStatus>,
    worker: Option<JoinHandle<()>>,
}

impl StreamClient {
    pub fn start(
        target: RtmpTarget,
        meta: StreamMeta,
        auto_reconnect: bool,
        repaint: Option<eframe::egui::Context>,
    ) -> (Self, StreamSink) {
        let (tx, rx) = mpsc::sync_channel(QUEUE_CAPACITY);
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(SharedStatus::new());

        let sink = StreamSink {
            tx: tx.clone(),
            shared: shared.clone(),
            video_codec_sent: false,
            audio_codec_sent: false,
            congestion: Congestion::default(),
        };

        let worker = {
            let stop = stop.clone();
            let shared = shared.clone();
            thread::Builder::new()
                .name("rtmp-streamer".into())
                .spawn(move || run_worker(target, meta, auto_reconnect, rx, stop, shared, repaint))
                .expect("spawn rtmp-streamer thread")
        };

        (
            Self {
                tx,
                stop,
                shared,
                worker: Some(worker),
            },
            sink,
        )
    }

    /// A target that could not start, shown as failed with `reason`: no connection is made.
    pub fn failed(reason: String) -> Self {
        let (tx, _) = mpsc::sync_channel(1);
        let shared = Arc::new(SharedStatus::new());
        shared.set_state(StreamConnectionState::Failed(reason));
        Self { tx, stop: Arc::new(AtomicBool::new(true)), shared, worker: None }
    }

    pub fn status(&self) -> StreamStatus {
        self.shared.snapshot()
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.tx.try_send(StreamItem::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for StreamClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ------------------------------------------------------------------ Background worker

struct BitrateMeter {
    samples: VecDeque<(Instant, usize)>,
    total_bytes: usize,
}

impl BitrateMeter {
    fn new() -> Self {
        Self {
            samples: VecDeque::new(),
            total_bytes: 0,
        }
    }

    fn prune(&mut self, now: Instant) {
        while let Some(&(t, b)) = self.samples.front() {
            if now.saturating_duration_since(t) <= METER_WINDOW {
                break;
            }
            self.total_bytes = self.total_bytes.saturating_sub(b);
            self.samples.pop_front();
        }
    }

    fn record(&mut self, now: Instant, bytes: usize) {
        self.samples.push_back((now, bytes));
        self.total_bytes += bytes;
        self.prune(now);
    }

    /// kb/s over the last `METER_WINDOW`; 0 when nothing was recorded in it.
    fn kbps(&mut self, now: Instant) -> u32 {
        self.prune(now);
        let Some(&(first, _)) = self.samples.front() else { return 0 };
        let span = now.saturating_duration_since(first).as_secs_f64().max(0.25);
        ((self.total_bytes as f64 * 8.0) / span / 1000.0).round() as u32
    }
}

fn run_worker(
    target: RtmpTarget,
    meta: StreamMeta,
    auto_reconnect: bool,
    rx: Receiver<StreamItem>,
    stop: Arc<AtomicBool>,
    shared: Arc<SharedStatus>,
    repaint: Option<eframe::egui::Context>,
) {
    let mut cached_avc_seq: Option<Vec<u8>> = None;
    let mut cached_aac_seq: Option<Vec<u8>> = meta.has_audio.then(|| pack_flv_aac_seq_header(&[]));
    let mut attempt: u32 = 0;

    loop {
        if stop.load(Ordering::Acquire) {
            shared.set_state(StreamConnectionState::Stopped);
            break;
        }

        if attempt == 0 {
            shared.set_state(StreamConnectionState::Connecting);
        } else {
            shared.set_state(StreamConnectionState::Reconnecting(attempt));
        }
        if let Some(ctx) = &repaint {
            ctx.request_repaint();
        }

        shared.reset_rate();
        match RtmpSession::connect(&target, &meta) {
            Ok(mut session) => {
                attempt = 0;
                shared.reset_rate();
                shared.keyframe_wanted.store(true, Ordering::Release);
                shared.set_state(StreamConnectionState::Live);
                if let Some(ctx) = &repaint {
                    ctx.request_repaint();
                }

                let err = stream_loop(
                    &mut session,
                    &meta,
                    &rx,
                    &stop,
                    &shared,
                    &mut cached_avc_seq,
                    &mut cached_aac_seq,
                );
                shared.reset_rate();

                if stop.load(Ordering::Acquire) {
                    let _ = session.close(&target.stream_key);
                    shared.set_state(StreamConnectionState::Stopped);
                    if let Some(ctx) = &repaint {
                        ctx.request_repaint();
                    }
                    break;
                }

                match err {
                    // Refused by the server while live (a key revoked, a stream taken down):
                    // reconnecting would only be refused again.
                    Err(StreamError::Fatal(reason)) => {
                        shared.set_state(StreamConnectionState::Failed(reason));
                        if let Some(ctx) = &repaint {
                            ctx.request_repaint();
                        }
                        break;
                    }
                    Err(StreamError::Network(reason)) => {
                        if !auto_reconnect {
                            shared.set_state(StreamConnectionState::Failed(reason));
                            if let Some(ctx) = &repaint {
                                ctx.request_repaint();
                            }
                            break;
                        }
                        attempt = 1;
                        // Not Live while backing off: the bar must not say Starting for a lost connection.
                        shared.set_state(StreamConnectionState::Reconnecting(attempt));
                        if let Some(ctx) = &repaint {
                            ctx.request_repaint();
                        }
                    }
                    Ok(()) => {}
                }
            }
            Err(ConnectError::Rejected(msg)) => {
                shared.set_state(StreamConnectionState::Failed(msg));
                if let Some(ctx) = &repaint {
                    ctx.request_repaint();
                }
                break;
            }
            Err(ConnectError::Io(msg)) => {
                if stop.load(Ordering::Acquire) {
                    shared.set_state(StreamConnectionState::Stopped);
                    break;
                }
                if !auto_reconnect {
                    shared.set_state(StreamConnectionState::Failed(msg));
                    if let Some(ctx) = &repaint {
                        ctx.request_repaint();
                    }
                    break;
                }
                attempt = attempt.saturating_add(1);
            }
        }

        let backoff_secs = match attempt {
            0..=1 => 2,
            2 => 4,
            3 => 6,
            _ => 10,
        };
        let deadline = Instant::now() + Duration::from_secs(backoff_secs);
        while Instant::now() < deadline {
            if stop.load(Ordering::Acquire) {
                shared.set_state(StreamConnectionState::Stopped);
                if let Some(ctx) = &repaint {
                    ctx.request_repaint();
                }
                return;
            }
            // Drain queue items while waiting so codec headers are cached and queue stays fresh.
            while let Ok(item) = rx.try_recv() {
                shared.dequeued();
                match item {
                    StreamItem::VideoCodecData(data) => {
                        if let Some(tag) = avc_seq_from_codec_blob(&data) {
                            cached_avc_seq = Some(tag);
                        }
                    }
                    StreamItem::AudioCodecData(asc) => {
                        cached_aac_seq = Some(pack_flv_aac_seq_header(&asc));
                    }
                    StreamItem::Stop => {
                        shared.set_state(StreamConnectionState::Stopped);
                        return;
                    }
                    StreamItem::Video(_) | StreamItem::Audio(_) => {}
                }
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Why a live stream ended: the connection, which reconnecting may fix, or the server refusing
/// the stream, which it will not.
#[derive(Debug, PartialEq, Eq)]
enum StreamError {
    Network(String),
    Fatal(String),
}

fn net(e: impl std::fmt::Display) -> StreamError {
    StreamError::Network(e.to_string())
}

/// Whether an onStatus / _error code means the server refuses the stream itself.
fn is_fatal_status(code: &str) -> bool {
    ["Rejected", "Unauthorized", "BadName", "Denied", "Forbidden", "BadAuth", "AuthFailed"].iter().any(|bad| code.contains(bad))
}

/// What a command from the server while live means for the stream: `None` to go on.
fn classify_live_message(msg: &RtmpMessage) -> Option<StreamError> {
    if msg.msg_type_id != MSG_CMD_AMF0 {
        return None;
    }
    let vals = amf0_decode_all(&msg.payload).ok()?;
    let name = vals.first().and_then(Amf0Value::as_str)?;
    match name {
        "close" => Some(StreamError::Network("The RTMP server closed the connection.".into())),
        "onStatus" | "_error" => {
            let field = |key: &str| vals.iter().skip(2).find_map(|v| v.get(key).and_then(Amf0Value::as_str)).unwrap_or("").to_owned();
            let (code, level) = (field("code"), field("level"));
            let desc = extract_status_description(&vals).unwrap_or_else(|| code.clone());
            if is_fatal_status(&code) {
                Some(StreamError::Fatal(format!("Stream rejected ({code}): {desc}")))
            } else if name == "_error" || level == "error" || code.contains("Failed") || code.contains("Closed") || code.contains("UnpublishNotify") {
                Some(StreamError::Network(format!("RTMP server: {desc}")))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn stream_loop(
    session: &mut RtmpSession,
    meta: &StreamMeta,
    rx: &Receiver<StreamItem>,
    stop: &AtomicBool,
    shared: &Arc<SharedStatus>,
    cached_avc_seq: &mut Option<Vec<u8>>,
    cached_aac_seq: &mut Option<Vec<u8>>,
) -> Result<(), StreamError> {
    let mut base_time: Option<i64> = None;
    let mut headers_sent = false;
    let mut last_video_ts: u32 = 0;
    let mut last_audio_ts: u32 = 0;
    let mut last_poll = Instant::now();

    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        // On this thread, between sends: a TLS stream cannot be read and written from two.
        if last_poll.elapsed() >= POLL_INTERVAL {
            last_poll = Instant::now();
            for msg in session.poll_incoming().map_err(StreamError::Network)? {
                if let Some(err) = classify_live_message(&msg) {
                    return Err(err);
                }
            }
        }
        let item = match rx.recv_timeout(POLL_INTERVAL) {
            Ok(item) => item,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
        };
        shared.dequeued();

        match item {
            StreamItem::Stop => return Ok(()),
            StreamItem::VideoCodecData(blob) => {
                if let Some(tag) = avc_seq_from_codec_blob(&blob) {
                    *cached_avc_seq = Some(tag);
                }
            }
            StreamItem::AudioCodecData(asc) => {
                *cached_aac_seq = Some(pack_flv_aac_seq_header(&asc));
            }
            StreamItem::Video(pkt) => {
                let nalus = split_annex_b_nalus(&pkt.data);
                if let Some(seq) = avc_seq_from_nalus(&nalus) {
                    *cached_avc_seq = Some(seq);
                }
                if base_time.is_none() {
                    if !pkt.key {
                        continue;
                    }
                    let Some(avc_seq) = cached_avc_seq.as_ref() else {
                        // Still wait for a keyframe carrying SPS/PPS or codec blob.
                        continue;
                    };
                    base_time = Some(pkt.time);
                    if !headers_sent {
                        session.send_metadata(meta).map_err(net)?;
                        session.send_video(0, avc_seq).map_err(net)?;
                        if meta.has_audio
                            && let Some(aac_seq) = cached_aac_seq.as_ref()
                        {
                            session.send_audio(0, aac_seq).map_err(net)?;
                        }
                        headers_sent = true;
                    }
                }
                let Some(start) = base_time else { continue };
                let ts = ((pkt.time - start).max(0) / (TICKS_PER_SECOND / 1000)) as u32;
                let ts = ts.max(last_video_ts);
                last_video_ts = ts;

                if let Some(tag) = pack_flv_avc_frame(&nalus, pkt.key) {
                    session.send_video(ts, &tag).map_err(net)?;
                    shared.sent_frames.fetch_add(1, Ordering::Relaxed);
                    shared.record_sent(tag.len());
                }
            }
            StreamItem::Audio(pkt) => {
                if !meta.has_audio || !headers_sent {
                    continue;
                }
                let Some(start) = base_time else { continue };
                if pkt.time < start {
                    continue;
                }
                let ts = ((pkt.time - start) / (TICKS_PER_SECOND / 1000)) as u32;
                let ts = ts.max(last_audio_ts);
                last_audio_ts = ts;

                let tag = pack_flv_aac_frame(&pkt.data);
                session.send_audio(ts, &tag).map_err(net)?;
                shared.record_sent(tag.len());
            }
        }
    }
}

// ------------------------------------------------------------------ Transport (TCP / SChannel TLS)

enum RtmpTransport {
    Tcp(TcpStream),
    #[cfg(windows)]
    Tls(Box<schannel::tls_stream::TlsStream<TcpStream>>),
}

impl RtmpTransport {
    fn connect(target: &RtmpTarget) -> Result<Self, String> {
        let addrs: Vec<SocketAddr> = (target.host.as_str(), target.port)
            .to_socket_addrs()
            .map_err(|e| format!("DNS resolution failed for {}: {e}", target.host))?
            .collect();
        if addrs.is_empty() {
            return Err(format!("No addresses resolved for {}", target.host));
        }
        let mut last_err = None;
        let mut tcp = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, IO_TIMEOUT) {
                Ok(stream) => {
                    tcp = Some(stream);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let tcp = tcp.ok_or_else(|| {
            format!(
                "Could not connect to {}:{}: {}",
                target.host,
                target.port,
                last_err.map_or_else(|| "timeout".into(), |e| e.to_string())
            )
        })?;
        let _ = tcp.set_nodelay(true);
        let _ = tcp.set_read_timeout(Some(IO_TIMEOUT));
        let _ = tcp.set_write_timeout(Some(IO_TIMEOUT));

        if !target.tls {
            return Ok(Self::Tcp(tcp));
        }

        #[cfg(windows)]
        {
            let cred = schannel::schannel_cred::SchannelCred::builder()
                .acquire(schannel::schannel_cred::Direction::Outbound)
                .map_err(|e| format!("TLS credentials failed: {e}"))?;
            let mut builder = schannel::tls_stream::Builder::new();
            builder.domain(&target.host);
            let tls_stream = match builder.connect(cred, tcp) {
                Ok(s) => s,
                Err(schannel::tls_stream::HandshakeError::Interrupted(mut mid)) => loop {
                    match mid.handshake() {
                        Ok(s) => break s,
                        Err(schannel::tls_stream::HandshakeError::Interrupted(next)) => mid = next,
                        Err(schannel::tls_stream::HandshakeError::Failure(e)) => {
                            return Err(format!("TLS handshake failed for {}: {e}", target.host));
                        }
                    }
                },
                Err(schannel::tls_stream::HandshakeError::Failure(e)) => {
                    return Err(format!("TLS handshake failed for {}: {e}", target.host));
                }
            };
            Ok(Self::Tls(Box::new(tls_stream)))
        }
        #[cfg(not(windows))]
        {
            let _ = tcp;
            Err("RTMPS is only supported on Windows in this build.".into())
        }
    }
}

/// A non-blocking read that found nothing yet.
fn would_block(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
}

impl RtmpTransport {
    /// Reads what has already arrived, without waiting for more: `None` if nothing has,
    /// `Some(0)` if the server closed the connection.
    ///
    /// The socket goes non-blocking only for the read itself and is blocking again before any
    /// write, so writes are never cut short. Over TLS, SChannel keeps the bytes of a record that
    /// has only partly arrived in its own buffer when the socket says "would block", and goes on
    /// from there at the next poll; whole records already decrypted are taken without touching
    /// the socket. Partial RTMP chunks wait in `ChunkReader` the same way, so neither the TLS
    /// state nor the chunk state is ever left half-updated. (No read timeouts: Winsock leaves a
    /// socket whose receive timed out in an undefined state.)
    fn read_available(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        let result = match self {
            Self::Tcp(s) => {
                s.set_nonblocking(true)?;
                let read = s.read(buf);
                s.set_nonblocking(false)?;
                read
            }
            #[cfg(windows)]
            Self::Tls(s) => {
                if s.get_buf().is_empty() {
                    s.get_ref().set_nonblocking(true)?;
                    let read = s.read(buf);
                    s.get_ref().set_nonblocking(false)?;
                    read
                } else {
                    // Decrypted already: no socket read at all.
                    s.read(buf)
                }
            }
        };
        match result {
            Ok(n) => Ok(Some(n)),
            Err(e) if would_block(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

impl Read for RtmpTransport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            #[cfg(windows)]
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for RtmpTransport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            #[cfg(windows)]
            Self::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            #[cfg(windows)]
            Self::Tls(s) => s.flush(),
        }
    }
}

// ------------------------------------------------------------------ RTMP protocol session

enum ConnectError {
    Io(String),
    Rejected(String),
}

#[derive(Default)]
struct InChunkState {
    timestamp: u32,
    timestamp_delta: u32,
    msg_len: u32,
    msg_type_id: u8,
    msg_stream_id: u32,
    extended_ts: bool,
    buf: Vec<u8>,
}

pub(crate) struct RtmpMessage {
    pub msg_type_id: u8,
    /// The message's timestamp, in milliseconds (wrapping at 32 bits).
    pub timestamp: u32,
    pub msg_stream_id: u32,
    pub payload: Vec<u8>,
}

/// What a `ChunkReader` refuses from its peer, beyond the 4 MB a message may be.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ChunkLimits {
    /// A larger Set Chunk Size is an error rather than clamped.
    pub max_chunk_size: usize,
    /// Chunk streams in use at once.
    pub max_chunk_streams: usize,
}

/// Incremental RTMP chunk-stream parser: bytes go in as they arrive, whole messages come out. A
/// chunk is taken only once all of its bytes are there, so a read that stopped partway (a poll,
/// a timeout) never leaves the per-chunk-stream state half-updated.
pub(crate) struct ChunkReader {
    buf: Vec<u8>,
    /// Where the next chunk starts in `buf`.
    pos: usize,
    chunk_size: usize,
    chunks: HashMap<u32, InChunkState>,
    /// A server's limits on what a publisher may send; `None` for the client.
    limits: Option<ChunkLimits>,
}

impl ChunkReader {
    pub(crate) fn new() -> Self {
        Self { buf: Vec::new(), pos: 0, chunk_size: DEFAULT_CHUNK_SIZE, chunks: HashMap::new(), limits: None }
    }

    /// A reader that refuses what goes past `limits` (for a server reading a publisher).
    pub(crate) fn strict(limits: ChunkLimits) -> Self {
        Self { limits: Some(limits), ..Self::new() }
    }

    pub(crate) fn feed(&mut self, data: &[u8]) {
        if self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        } else if self.pos >= 64 * 1024 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        self.buf.extend_from_slice(data);
    }

    /// The next whole message, `None` until all of it has arrived. Set Chunk Size and Abort are
    /// applied here, as the chunks after them depend on them.
    pub(crate) fn next_message(&mut self) -> Result<Option<RtmpMessage>, String> {
        while let Some(done) = self.next_chunk()? {
            let Some(msg) = done else { continue };
            match msg.msg_type_id {
                MSG_SET_CHUNK_SIZE if msg.payload.len() >= 4 => {
                    let size = u32::from_be_bytes([msg.payload[0] & 0x7F, msg.payload[1], msg.payload[2], msg.payload[3]]) as usize;
                    if let Some(limits) = self.limits
                        && !(1..=limits.max_chunk_size).contains(&size)
                    {
                        return Err(format!("RTMP chunk size {size} is outside 1 to {} bytes.", limits.max_chunk_size));
                    }
                    self.chunk_size = size.clamp(1, MAX_IN_MESSAGE as usize);
                }
                MSG_ABORT if msg.payload.len() >= 4 => {
                    let csid = u32::from_be_bytes([msg.payload[0], msg.payload[1], msg.payload[2], msg.payload[3]]);
                    if let Some(state) = self.chunks.get_mut(&csid) {
                        state.buf.clear();
                    }
                }
                _ => return Ok(Some(msg)),
            }
        }
        Ok(None)
    }

    /// Takes one whole chunk: `None` if not all of it has arrived, `Some(Some(_))` if it
    /// completed a message.
    fn next_chunk(&mut self) -> Result<Option<Option<RtmpMessage>>, String> {
        let data = &self.buf[self.pos..];
        let Some(&b0) = data.first() else { return Ok(None) };
        let fmt = b0 >> 6;
        let (csid, mut at) = match b0 & 0x3F {
            0 => match data.get(1) {
                Some(&b1) => (64 + u32::from(b1), 2),
                None => return Ok(None),
            },
            1 => match (data.get(1), data.get(2)) {
                (Some(&b1), Some(&b2)) => (64 + u32::from(b1) + (u32::from(b2) << 8), 3),
                _ => return Ok(None),
            },
            id => (u32::from(id), 1),
        };
        let hdr_len = [11, 7, 3, 0][fmt as usize];
        let Some(hdr_bytes) = data.get(at..at + hdr_len) else { return Ok(None) };
        let mut hdr = [0u8; 11];
        hdr[..hdr_len].copy_from_slice(hdr_bytes);
        at += hdr_len;
        let prev = self.chunks.get(&csid);
        let raw_ts = if hdr_len >= 3 { u32::from_be_bytes([0, hdr[0], hdr[1], hdr[2]]) } else { 0 };
        let needs_ext = if fmt == 3 { prev.is_some_and(|s| s.extended_ts) } else { raw_ts == 0x00FF_FFFF };
        let ext_ts = if needs_ext {
            let Some(b) = data.get(at..at + 4) else { return Ok(None) };
            at += 4;
            Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
        } else {
            None
        };
        // Types 0 and 1 start a new message; 2 and 3 go on with the one this stream has.
        let (msg_len, have) = if fmt <= 1 {
            (u32::from_be_bytes([0, hdr[3], hdr[4], hdr[5]]), 0)
        } else {
            prev.map_or((0, 0), |s| (s.msg_len, s.buf.len()))
        };
        if msg_len > MAX_IN_MESSAGE {
            return Err(format!("RTMP message of {msg_len} bytes from the server is too large."));
        }
        let take = (msg_len as usize).saturating_sub(have).min(self.chunk_size);
        if data.len() < at + take {
            return Ok(None);
        }
        if let Some(limits) = self.limits
            && !self.chunks.contains_key(&csid)
            && self.chunks.len() >= limits.max_chunk_streams
        {
            return Err(format!("More than {} RTMP chunk streams at once.", limits.max_chunk_streams));
        }
        // The whole chunk is here: only now is any state changed.
        let start = self.pos + at;
        self.pos = start + take;
        let state = self.chunks.entry(csid).or_default();
        match fmt {
            0 => {
                state.extended_ts = ext_ts.is_some();
                state.timestamp = ext_ts.unwrap_or(raw_ts);
                state.timestamp_delta = 0;
                state.msg_len = msg_len;
                state.msg_type_id = hdr[6];
                state.msg_stream_id = u32::from_le_bytes([hdr[7], hdr[8], hdr[9], hdr[10]]);
                state.buf.clear();
            }
            1 => {
                state.extended_ts = ext_ts.is_some();
                state.timestamp_delta = ext_ts.unwrap_or(raw_ts);
                state.timestamp = state.timestamp.wrapping_add(state.timestamp_delta);
                state.msg_len = msg_len;
                state.msg_type_id = hdr[6];
                state.buf.clear();
            }
            2 => {
                state.extended_ts = ext_ts.is_some();
                state.timestamp_delta = ext_ts.unwrap_or(raw_ts);
                state.timestamp = state.timestamp.wrapping_add(state.timestamp_delta);
            }
            _ => {
                if state.buf.is_empty() {
                    state.timestamp = state.timestamp.wrapping_add(state.timestamp_delta);
                }
            }
        }
        state.buf.extend_from_slice(&self.buf[start..start + take]);
        if state.buf.len() >= state.msg_len as usize {
            let payload = std::mem::take(&mut state.buf);
            return Ok(Some(Some(RtmpMessage { msg_type_id: state.msg_type_id, timestamp: state.timestamp, msg_stream_id: state.msg_stream_id, payload })));
        }
        Ok(Some(None))
    }
}

struct RtmpSession {
    io: RtmpTransport,
    out_chunk_size: usize,
    reader: ChunkReader,
    stream_id: u32,
    /// Bytes received since the handshake, and when they were last acknowledged.
    bytes_in: u64,
    acked: u64,
    /// The acknowledgement window the server asked for (Window Acknowledgement Size).
    window_ack: Option<u32>,
}

impl RtmpSession {
    fn connect(target: &RtmpTarget, meta: &StreamMeta) -> Result<Self, ConnectError> {
        let mut io = RtmpTransport::connect(target).map_err(ConnectError::Io)?;
        handshake(&mut io).map_err(ConnectError::Io)?;

        let mut session = Self {
            io,
            out_chunk_size: DEFAULT_CHUNK_SIZE,
            reader: ChunkReader::new(),
            stream_id: 1,
            bytes_in: 0,
            acked: 0,
            window_ack: None,
        };

        // Increase outbound chunk size to 4096 bytes.
        session
            .send_chunked(CSID_CONTROL, 0, MSG_SET_CHUNK_SIZE, 0, &(OUT_CHUNK_SIZE as u32).to_be_bytes())
            .map_err(|e| ConnectError::Io(format!("SetChunkSize failed: {e}")))?;
        session.out_chunk_size = OUT_CHUNK_SIZE;

        // 1. connect (txn 1)
        let connect_obj = Amf0Value::Object(vec![
            ("app".into(), Amf0Value::String(target.app.clone())),
            ("type".into(), Amf0Value::String("nonprivate".into())),
            ("flashVer".into(), Amf0Value::String("FMLE/3.0 (compatible; FMSc/1.0)".into())),
            ("tcUrl".into(), Amf0Value::String(target.tc_url.clone())),
            ("fpad".into(), Amf0Value::Boolean(false)),
            ("capabilities".into(), Amf0Value::Number(15.0)),
            ("audioCodecs".into(), Amf0Value::Number(if meta.has_audio { 1024.0 } else { 0.0 })),
            ("videoCodecs".into(), Amf0Value::Number(128.0)),
            ("videoFunction".into(), Amf0Value::Number(1.0)),
        ]);
        let payload = amf0_encode_command(&[
            Amf0Value::String("connect".into()),
            Amf0Value::Number(1.0),
            connect_obj,
        ]);
        session
            .send_chunked(CSID_COMMAND, 0, MSG_CMD_AMF0, 0, &payload)
            .map_err(|e| ConnectError::Io(format!("RTMP connect write failed: {e}")))?;
        session.wait_for_result(1.0)?;

        // 2. releaseStream (txn 2) & FCPublish (txn 3) — best-effort compatibility commands.
        let release = amf0_encode_command(&[
            Amf0Value::String("releaseStream".into()),
            Amf0Value::Number(2.0),
            Amf0Value::Null,
            Amf0Value::String(target.stream_key.clone()),
        ]);
        session
            .send_chunked(CSID_COMMAND, 0, MSG_CMD_AMF0, 0, &release)
            .map_err(|e| ConnectError::Io(e.to_string()))?;

        let fcpublish = amf0_encode_command(&[
            Amf0Value::String("FCPublish".into()),
            Amf0Value::Number(3.0),
            Amf0Value::Null,
            Amf0Value::String(target.stream_key.clone()),
        ]);
        session
            .send_chunked(CSID_COMMAND, 0, MSG_CMD_AMF0, 0, &fcpublish)
            .map_err(|e| ConnectError::Io(e.to_string()))?;

        // 3. createStream (txn 4)
        let create = amf0_encode_command(&[
            Amf0Value::String("createStream".into()),
            Amf0Value::Number(4.0),
            Amf0Value::Null,
        ]);
        session
            .send_chunked(CSID_COMMAND, 0, MSG_CMD_AMF0, 0, &create)
            .map_err(|e| ConnectError::Io(e.to_string()))?;
        let resp = session.wait_for_result(4.0)?;
        if let Some(id) = resp.get(3).and_then(Amf0Value::as_number)
            && id >= 1.0
        {
            session.stream_id = id as u32;
        }

        // 4. publish (txn 5)
        let publish = amf0_encode_command(&[
            Amf0Value::String("publish".into()),
            Amf0Value::Number(5.0),
            Amf0Value::Null,
            Amf0Value::String(target.stream_key.clone()),
            Amf0Value::String("live".into()),
        ]);
        session
            .send_chunked(CSID_PUBLISH, 0, MSG_CMD_AMF0, session.stream_id, &publish)
            .map_err(|e| ConnectError::Io(e.to_string()))?;
        session.wait_for_publish_start()?;

        Ok(session)
    }

    fn send_metadata(&mut self, meta: &StreamMeta) -> io::Result<()> {
        let props = Amf0Value::EcmaArray(vec![
            ("width".into(), Amf0Value::Number(f64::from(meta.width))),
            ("height".into(), Amf0Value::Number(f64::from(meta.height))),
            ("framerate".into(), Amf0Value::Number(f64::from(meta.fps))),
            ("videodatarate".into(), Amf0Value::Number(f64::from(meta.video_kbps))),
            ("videocodecid".into(), Amf0Value::Number(7.0)),
            ("audiodatarate".into(), Amf0Value::Number(if meta.has_audio { f64::from(meta.audio_kbps) } else { 0.0 })),
            ("audiosamplerate".into(), Amf0Value::Number(48000.0)),
            ("audiosamplesize".into(), Amf0Value::Number(16.0)),
            ("stereo".into(), Amf0Value::Boolean(meta.has_audio)),
            ("audiocodecid".into(), Amf0Value::Number(if meta.has_audio { 10.0 } else { 0.0 })),
            ("encoder".into(), Amf0Value::String("livox".into())),
        ]);
        let payload = amf0_encode_command(&[
            Amf0Value::String("@setDataFrame".into()),
            Amf0Value::String("onMetaData".into()),
            props,
        ]);
        self.send_chunked(CSID_DATA, 0, MSG_DATA_AMF0, self.stream_id, &payload)
    }

    fn send_video(&mut self, timestamp_ms: u32, flv_payload: &[u8]) -> io::Result<()> {
        self.send_chunked(CSID_VIDEO, timestamp_ms, MSG_VIDEO, self.stream_id, flv_payload)
    }

    fn send_audio(&mut self, timestamp_ms: u32, flv_payload: &[u8]) -> io::Result<()> {
        self.send_chunked(CSID_AUDIO, timestamp_ms, MSG_AUDIO, self.stream_id, flv_payload)
    }

    fn close(mut self, stream_key: &str) -> io::Result<()> {
        let fcunpub = amf0_encode_command(&[
            Amf0Value::String("FCUnpublish".into()),
            Amf0Value::Number(0.0),
            Amf0Value::Null,
            Amf0Value::String(stream_key.to_owned()),
        ]);
        let _ = self.send_chunked(CSID_COMMAND, 0, MSG_CMD_AMF0, 0, &fcunpub);
        let del = amf0_encode_command(&[
            Amf0Value::String("deleteStream".into()),
            Amf0Value::Number(0.0),
            Amf0Value::Null,
            Amf0Value::Number(f64::from(self.stream_id)),
        ]);
        let _ = self.send_chunked(CSID_COMMAND, 0, MSG_CMD_AMF0, 0, &del);
        self.io.flush()
    }

    fn send_chunked(&mut self, csid: u32, timestamp: u32, msg_type: u8, stream_id: u32, payload: &[u8]) -> io::Result<()> {
        let ext_ts = timestamp >= 0x00FF_FFFF;
        let ts24 = if ext_ts { 0x00FF_FFFF } else { timestamp };
        let msg_len = payload.len() as u32;
        let mut frame = Vec::with_capacity(payload.len() + 32);

        let mut offset = 0;
        let mut first = true;
        while offset < payload.len() || (first && payload.is_empty()) {
            let end = (offset + self.out_chunk_size).min(payload.len());
            if first {
                write_basic_header(&mut frame, 0, csid);
                frame.extend_from_slice(&ts24.to_be_bytes()[1..4]);
                frame.extend_from_slice(&msg_len.to_be_bytes()[1..4]);
                frame.push(msg_type);
                frame.extend_from_slice(&stream_id.to_le_bytes());
                if ext_ts {
                    frame.extend_from_slice(&timestamp.to_be_bytes());
                }
                first = false;
            } else {
                write_basic_header(&mut frame, 3, csid);
                if ext_ts {
                    frame.extend_from_slice(&timestamp.to_be_bytes());
                }
            }
            frame.extend_from_slice(&payload[offset..end]);
            offset = end;
            if payload.is_empty() {
                break;
            }
        }
        self.io.write_all(&frame)?;
        if msg_type == MSG_CMD_AMF0 || msg_type == MSG_SET_CHUNK_SIZE || msg_type == MSG_DATA_AMF0 {
            self.io.flush()?;
        }
        Ok(())
    }

    fn wait_for_result(&mut self, expected_txn: f64) -> Result<Vec<Amf0Value>, ConnectError> {
        for _ in 0..64 {
            let msg = self.read_message().map_err(ConnectError::Io)?;
            if msg.msg_type_id != MSG_CMD_AMF0 {
                continue;
            }
            let vals = amf0_decode_all(&msg.payload).map_err(ConnectError::Io)?;
            let name = vals.first().and_then(Amf0Value::as_str).unwrap_or("");
            let txn = vals.get(1).and_then(Amf0Value::as_number).unwrap_or(-1.0);
            if name == "_result" && (txn - expected_txn).abs() < 0.001 {
                return Ok(vals);
            }
            if name == "_error" && ((txn - expected_txn).abs() < 0.001 || txn == 0.0) {
                let desc = extract_status_description(&vals).unwrap_or_else(|| "RTMP server rejected request".into());
                return Err(ConnectError::Rejected(desc));
            }
        }
        Err(ConnectError::Io("Timed out waiting for RTMP server response.".into()))
    }

    fn wait_for_publish_start(&mut self) -> Result<(), ConnectError> {
        for _ in 0..64 {
            let msg = self.read_message().map_err(ConnectError::Io)?;
            if msg.msg_type_id != MSG_CMD_AMF0 {
                continue;
            }
            let vals = amf0_decode_all(&msg.payload).map_err(ConnectError::Io)?;
            let name = vals.first().and_then(Amf0Value::as_str).unwrap_or("");
            if name == "_error" {
                let desc = extract_status_description(&vals).unwrap_or_else(|| "Publish failed".into());
                return Err(ConnectError::Rejected(desc));
            }
            if name == "onStatus" {
                let code = vals.get(3).and_then(|v| v.get("code")).and_then(Amf0Value::as_str).unwrap_or("");
                if code == "NetStream.Publish.Start" {
                    return Ok(());
                }
                if code.contains("BadName") || code.contains("Failed") || code.contains("Rejected") || code.contains("Unauthorized") {
                    let desc = extract_status_description(&vals).unwrap_or_else(|| code.to_owned());
                    return Err(ConnectError::Rejected(format!("Stream rejected ({code}): {desc}")));
                }
            }
        }
        Err(ConnectError::Io("Timed out waiting for NetStream.Publish.Start.".into()))
    }

    /// The next message from the server other than protocol control, waiting for it (up to
    /// `IO_TIMEOUT` per read). Used while connecting.
    fn read_message(&mut self) -> Result<RtmpMessage, String> {
        let mut buf = [0u8; 16 * 1024];
        loop {
            while let Some(msg) = self.reader.next_message()? {
                if let Some(msg) = self.handle_control(msg) {
                    return Ok(msg);
                }
            }
            let n = self.io.read(&mut buf).map_err(|e| format!("RTMP read failed: {e}"))?;
            if n == 0 {
                return Err("RTMP read failed: the server closed the connection.".into());
            }
            self.received(&buf[..n]);
        }
    }

    /// Reads whatever the server has sent so far without waiting for more, answering pings and
    /// acknowledging what was received; returns the other messages (commands such as onStatus).
    fn poll_incoming(&mut self) -> Result<Vec<RtmpMessage>, String> {
        let mut buf = [0u8; 16 * 1024];
        // Bounded, so a server that never stops talking cannot hold up the video.
        for _ in 0..8 {
            match self.io.read_available(&mut buf) {
                Ok(None) => break,
                Ok(Some(0)) => return Err("The RTMP server closed the connection.".into()),
                Ok(Some(n)) => self.received(&buf[..n]),
                Err(e) => return Err(format!("RTMP read failed: {e}")),
            }
        }
        let mut out = Vec::new();
        while let Some(msg) = self.reader.next_message()? {
            out.extend(self.handle_control(msg));
        }
        Ok(out)
    }

    /// Bytes from the server: parsed, and acknowledged once a whole window has come in.
    fn received(&mut self, data: &[u8]) {
        self.reader.feed(data);
        self.bytes_in += data.len() as u64;
        self.acknowledge();
    }

    /// Sends an Acknowledgement once a whole window has come in since the last one.
    fn acknowledge(&mut self) {
        if let Some(window) = self.window_ack
            && window > 0
            && self.bytes_in - self.acked >= u64::from(window)
        {
            self.acked = self.bytes_in;
            // The sequence number is the byte count, wrapping at 32 bits.
            let _ = self.send_chunked(CSID_CONTROL, 0, MSG_ACK, 0, &(self.bytes_in as u32).to_be_bytes());
        }
    }

    /// Answers protocol control messages; returns the message if it is something else.
    fn handle_control(&mut self, msg: RtmpMessage) -> Option<RtmpMessage> {
        let payload = &msg.payload;
        match msg.msg_type_id {
            MSG_ACK | MSG_SET_PEER_BW => None,
            MSG_WINDOW_ACK_SIZE if payload.len() >= 4 => {
                let window = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                self.window_ack = Some(window);
                let _ = self.send_chunked(CSID_CONTROL, 0, MSG_WINDOW_ACK_SIZE, 0, &payload[..4]);
                // What came in before the window was known counts towards it.
                self.acknowledge();
                None
            }
            MSG_USER_CONTROL => {
                if payload.len() >= 6 && u16::from_be_bytes([payload[0], payload[1]]) == 6 {
                    // PingRequest -> PingResponse (event 7 + same 4-byte timestamp)
                    let mut pong = [0u8; 6];
                    pong[0..2].copy_from_slice(&7u16.to_be_bytes());
                    pong[2..6].copy_from_slice(&payload[2..6]);
                    let _ = self.send_chunked(CSID_CONTROL, 0, MSG_USER_CONTROL, 0, &pong);
                    let _ = self.io.flush();
                }
                None
            }
            _ => Some(msg),
        }
    }
}

pub(crate) fn write_basic_header(out: &mut Vec<u8>, fmt: u8, csid: u32) {
    if csid < 64 {
        out.push((fmt << 6) | (csid as u8));
    } else if csid < 320 {
        out.push(fmt << 6);
        out.push((csid - 64) as u8);
    } else {
        out.push((fmt << 6) | 1);
        let adj = csid - 64;
        out.push((adj & 0xFF) as u8);
        out.push(((adj >> 8) & 0xFF) as u8);
    }
}

fn handshake(io: &mut RtmpTransport) -> Result<(), String> {
    let mut c0c1 = vec![0u8; 1 + HANDSHAKE_SIZE];
    c0c1[0] = RTMP_VERSION;
    // Bytes 1..9 are timestamp(0) and zero(0); fill 9.. with pseudo-random bytes.
    let mut seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0x9E37_79B9_7F4A_7C15, |d| d.as_nanos() as u64)
        ^ 0x517C_C1B7_2722_0A95;
    for chunk in c0c1[9..].chunks_mut(8) {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let bytes = seed.to_le_bytes();
        let n = chunk.len();
        chunk.copy_from_slice(&bytes[..n]);
    }
    io.write_all(&c0c1).map_err(|e| format!("Handshake C0/C1 write failed: {e}"))?;
    io.flush().map_err(|e| format!("Handshake flush failed: {e}"))?;

    let s0 = read_u8(io)?;
    if s0 != RTMP_VERSION {
        return Err(format!("Unsupported RTMP server version: {s0}"));
    }
    let mut s1 = vec![0u8; HANDSHAKE_SIZE];
    read_exact_buf(io, &mut s1)?;
    let mut s2 = vec![0u8; HANDSHAKE_SIZE];
    read_exact_buf(io, &mut s2)?;

    io.write_all(&s1).map_err(|e| format!("Handshake C2 write failed: {e}"))?;
    io.flush().map_err(|e| format!("Handshake C2 flush failed: {e}"))?;
    Ok(())
}

fn read_u8(io: &mut impl Read) -> Result<u8, String> {
    let mut b = [0u8; 1];
    read_exact_buf(io, &mut b)?;
    Ok(b[0])
}

fn read_exact_buf(io: &mut impl Read, buf: &mut [u8]) -> Result<(), String> {
    io.read_exact(buf).map_err(|e| format!("RTMP read failed: {e}"))
}

fn extract_status_description(vals: &[Amf0Value]) -> Option<String> {
    for val in vals.iter().skip(2) {
        if let Some(desc) = val.get("description").and_then(Amf0Value::as_str)
            && !desc.is_empty()
        {
            return Some(desc.to_owned());
        }
        if let Some(code) = val.get("code").and_then(Amf0Value::as_str)
            && !code.is_empty()
        {
            return Some(code.to_owned());
        }
    }
    None
}

// ------------------------------------------------------------------ AMF0 Codec

#[derive(Clone, Debug, PartialEq)]
pub enum Amf0Value {
    Number(f64),
    Boolean(bool),
    String(String),
    Object(Vec<(String, Amf0Value)>),
    Null,
    Undefined,
    EcmaArray(Vec<(String, Amf0Value)>),
    StrictArray(Vec<Amf0Value>),
}

impl Amf0Value {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_number(&self) -> Option<f64> {
        match self {
            Self::Number(n) => Some(*n),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&Amf0Value> {
        match self {
            Self::Object(entries) | Self::EcmaArray(entries) => {
                entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
            }
            _ => None,
        }
    }
}

pub fn amf0_encode_command(values: &[Amf0Value]) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    for v in values {
        amf0_encode_value(v, &mut out);
    }
    out
}

pub fn amf0_encode_value(val: &Amf0Value, out: &mut Vec<u8>) {
    match val {
        Amf0Value::Number(n) => {
            out.push(0x00);
            out.extend_from_slice(&n.to_be_bytes());
        }
        Amf0Value::Boolean(b) => {
            out.push(0x01);
            out.push(u8::from(*b));
        }
        Amf0Value::String(s) => {
            out.push(0x02);
            encode_amf0_str(s, out);
        }
        Amf0Value::Object(entries) => {
            out.push(0x03);
            for (k, v) in entries {
                encode_amf0_str(k, out);
                amf0_encode_value(v, out);
            }
            out.extend_from_slice(&[0x00, 0x00, 0x09]);
        }
        Amf0Value::Null => out.push(0x05),
        Amf0Value::Undefined => out.push(0x06),
        Amf0Value::EcmaArray(entries) => {
            out.push(0x08);
            out.extend_from_slice(&(entries.len() as u32).to_be_bytes());
            for (k, v) in entries {
                encode_amf0_str(k, out);
                amf0_encode_value(v, out);
            }
            out.extend_from_slice(&[0x00, 0x00, 0x09]);
        }
        Amf0Value::StrictArray(items) => {
            out.push(0x0A);
            out.extend_from_slice(&(items.len() as u32).to_be_bytes());
            for item in items {
                amf0_encode_value(item, out);
            }
        }
    }
}

fn encode_amf0_str(s: &str, out: &mut Vec<u8>) {
    let bytes = s.as_bytes();
    let len = bytes.len().min(u16::MAX as usize) as u16;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&bytes[..len as usize]);
}

pub fn amf0_decode_all(mut data: &[u8]) -> Result<Vec<Amf0Value>, String> {
    let mut values = Vec::new();
    while !data.is_empty() {
        values.push(decode_amf0_value(&mut data)?);
    }
    Ok(values)
}

fn decode_amf0_value(data: &mut &[u8]) -> Result<Amf0Value, String> {
    let marker = take_u8(data)?;
    match marker {
        0x00 => {
            let bytes = take_bytes(data, 8)?;
            Ok(Amf0Value::Number(f64::from_be_bytes(bytes.try_into().unwrap())))
        }
        0x01 => Ok(Amf0Value::Boolean(take_u8(data)? != 0)),
        0x02 => Ok(Amf0Value::String(decode_amf0_str(data)?)),
        0x03 => Ok(Amf0Value::Object(decode_amf0_entries(data)?)),
        0x05 => Ok(Amf0Value::Null),
        0x06 => Ok(Amf0Value::Undefined),
        0x08 => {
            let _ = take_bytes(data, 4)?;
            Ok(Amf0Value::EcmaArray(decode_amf0_entries(data)?))
        }
        0x0A => {
            let count = u32::from_be_bytes(take_bytes(data, 4)?.try_into().unwrap()) as usize;
            let mut items = Vec::with_capacity(count.min(1024));
            for _ in 0..count {
                items.push(decode_amf0_value(data)?);
            }
            Ok(Amf0Value::StrictArray(items))
        }
        0x0C => {
            let len = u32::from_be_bytes(take_bytes(data, 4)?.try_into().unwrap()) as usize;
            let bytes = take_bytes(data, len)?;
            Ok(Amf0Value::String(String::from_utf8_lossy(bytes).into_owned()))
        }
        other => Err(format!("Unsupported AMF0 marker: 0x{other:02X}")),
    }
}

fn decode_amf0_entries(data: &mut &[u8]) -> Result<Vec<(String, Amf0Value)>, String> {
    let mut entries = Vec::new();
    while !data.is_empty() {
        if data.len() >= 3 && data[0] == 0 && data[1] == 0 && data[2] == 0x09 {
            *data = &data[3..];
            break;
        }
        let key = decode_amf0_str(data)?;
        let val = decode_amf0_value(data)?;
        entries.push((key, val));
    }
    Ok(entries)
}

fn decode_amf0_str(data: &mut &[u8]) -> Result<String, String> {
    let len = u16::from_be_bytes(take_bytes(data, 2)?.try_into().unwrap()) as usize;
    let bytes = take_bytes(data, len)?;
    Ok(String::from_utf8_lossy(bytes).into_owned())
}

fn take_u8(data: &mut &[u8]) -> Result<u8, String> {
    let (&b, rest) = data.split_first().ok_or_else(|| "Unexpected end of AMF0 data".to_owned())?;
    *data = rest;
    Ok(b)
}

fn take_bytes<'a>(data: &mut &'a [u8], n: usize) -> Result<&'a [u8], String> {
    if data.len() < n {
        return Err("Unexpected end of AMF0 data".into());
    }
    let (head, tail) = data.split_at(n);
    *data = tail;
    Ok(head)
}

// ------------------------------------------------------------------ H.264 & AAC FLV Packaging

/// Splits an H.264 Annex B byte stream (`00 00 01` or `00 00 00 01` start codes) into NAL units.
pub fn split_annex_b_nalus(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            }
            if i + 3 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }

    let mut nalus = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let (_, payload_start) = starts[idx];
        let payload_end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            data.len()
        };
        if payload_start < payload_end {
            nalus.push(&data[payload_start..payload_end]);
        }
    }
    nalus
}

/// Builds an ISO 14496-15 `AVCDecoderConfigurationRecord` from one SPS and one PPS NALU.
pub fn build_avc_decoder_config(sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    if sps.len() < 4 || pps.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(11 + sps.len() + pps.len());
    out.push(1); // configurationVersion
    out.push(sps[1]); // AVCProfileIndication
    out.push(sps[2]); // profile_compatibility
    out.push(sps[3]); // AVCLevelIndication
    out.push(0xFF); // 4-byte NAL length minus 1 (0b111111_11)
    out.push(0xE1); // 1 SPS
    out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    out.extend_from_slice(sps);
    out.push(1); // 1 PPS
    out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    out.extend_from_slice(pps);
    Some(out)
}

/// Packs an FLV AVC sequence header video tag body (`0x17 0x00 00 00 00` + `AVCDecoderConfigurationRecord`).
pub fn pack_flv_avc_seq_header(sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    let config = build_avc_decoder_config(sps, pps)?;
    let mut out = Vec::with_capacity(5 + config.len());
    out.extend_from_slice(&[0x17, 0x00, 0x00, 0x00, 0x00]);
    out.extend_from_slice(&config);
    Some(out)
}

fn avc_seq_from_nalus(nalus: &[&[u8]]) -> Option<Vec<u8>> {
    let sps = nalus.iter().find(|n| !n.is_empty() && (n[0] & 0x1F) == 7)?;
    let pps = nalus.iter().find(|n| !n.is_empty() && (n[0] & 0x1F) == 8)?;
    pack_flv_avc_seq_header(sps, pps)
}

fn avc_seq_from_codec_blob(blob: &[u8]) -> Option<Vec<u8>> {
    let nalus = split_annex_b_nalus(blob);
    if let Some(seq) = avc_seq_from_nalus(&nalus) {
        return Some(seq);
    }
    // Some Media Foundation drivers already provide an AVCDecoderConfigurationRecord directly.
    if blob.len() >= 7 && blob[0] == 1 {
        let mut out = Vec::with_capacity(5 + blob.len());
        out.extend_from_slice(&[0x17, 0x00, 0x00, 0x00, 0x00]);
        out.extend_from_slice(blob);
        return Some(out);
    }
    None
}

/// Packs an FLV AVC NALU frame tag (`0x17/0x27 0x01 00 00 00` + 4-byte length-prefixed NALUs).
/// Drops SPS (7), PPS (8), and AUD (9) NALUs from frame payload.
pub fn pack_flv_avc_frame(nalus: &[&[u8]], keyframe: bool) -> Option<Vec<u8>> {
    let filtered: Vec<&[u8]> = nalus
        .iter()
        .copied()
        .filter(|n| !n.is_empty() && !matches!(n[0] & 0x1F, 7..=9))
        .collect();
    if filtered.is_empty() {
        return None;
    }
    let payload_len: usize = filtered.iter().map(|n| 4 + n.len()).sum();
    let mut out = Vec::with_capacity(5 + payload_len);
    out.push(if keyframe { 0x17 } else { 0x27 });
    out.push(0x01); // AVC NALU
    out.extend_from_slice(&[0x00, 0x00, 0x00]); // composition time = 0
    for nalu in filtered {
        out.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
        out.extend_from_slice(nalu);
    }
    Some(out)
}

/// Packs an FLV AAC sequence header audio tag (`0xAF 0x00` + `AudioSpecificConfig`).
/// Falls back to 48 kHz stereo AAC-LC (`[0x11, 0x90]`) when `asc` is empty.
pub fn pack_flv_aac_seq_header(asc: &[u8]) -> Vec<u8> {
    let asc = if asc.is_empty() { &[0x11u8, 0x90u8][..] } else { asc };
    let mut out = Vec::with_capacity(2 + asc.len());
    out.extend_from_slice(&[0xAF, 0x00]);
    out.extend_from_slice(asc);
    out
}

/// Packs an FLV raw AAC frame audio tag (`0xAF 0x01` + raw AAC access unit).
pub fn pack_flv_aac_frame(raw_aac: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + raw_aac.len());
    out.extend_from_slice(&[0xAF, 0x01]);
    out.extend_from_slice(raw_aac);
    out
}

// ------------------------------------------------------------------ Tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn parses_rtmp_and_rtmps_urls() {
        let yt = parse_rtmp_url("rtmps://a.rtmps.youtube.com/live2", "abcd-1234").unwrap();
        assert!(yt.tls);
        assert_eq!(yt.host, "a.rtmps.youtube.com");
        assert_eq!(yt.port, 443);
        assert_eq!(yt.app, "live2");
        assert_eq!(yt.tc_url, "rtmps://a.rtmps.youtube.com/live2");
        assert_eq!(yt.stream_key, "abcd-1234");

        let tw = parse_rtmp_url("rtmp://live.twitch.tv/app/", "live_123_xyz").unwrap();
        assert!(!tw.tls);
        assert_eq!(tw.host, "live.twitch.tv");
        assert_eq!(tw.port, 1935);
        assert_eq!(tw.app, "app");
        assert_eq!(tw.tc_url, "rtmp://live.twitch.tv/app");

        let custom = parse_rtmp_url("rtmp://127.0.0.1:19350/live/sub?token=1", "k").unwrap();
        assert_eq!(custom.port, 19350);
        assert_eq!(custom.app, "live/sub?token=1");
        assert_eq!(custom.tc_url, "rtmp://127.0.0.1:19350/live/sub?token=1");

        assert!(parse_rtmp_url("http://example.com/live", "k").is_err());
        assert!(parse_rtmp_url("rtmp://example.com/", "k").is_err());
        assert!(parse_rtmp_url("rtmp://example.com/live", "   ").is_err());
    }

    #[test]
    fn amf0_roundtrip_works() {
        let vals = vec![
            Amf0Value::String("connect".into()),
            Amf0Value::Number(1.0),
            Amf0Value::Object(vec![
                ("app".into(), Amf0Value::String("live2".into())),
                ("fpad".into(), Amf0Value::Boolean(false)),
            ]),
            Amf0Value::Null,
            Amf0Value::EcmaArray(vec![("width".into(), Amf0Value::Number(1920.0))]),
        ];
        let encoded = amf0_encode_command(&vals);
        let decoded = amf0_decode_all(&encoded).unwrap();
        assert_eq!(decoded, vals);
    }

    #[test]
    fn annex_b_to_avcc_and_flv_tags() {
        let sps = [0x67, 0x64, 0x00, 0x2A, 0xAC];
        let pps = [0x68, 0xEE, 0x3C, 0x80];
        let idr = [0x65, 0x88, 0x84, 0x21];
        let mut annex_b = Vec::new();
        annex_b.extend_from_slice(&[0, 0, 0, 1]);
        annex_b.extend_from_slice(&[0x09, 0xF0]); // AUD should be stripped from frame
        annex_b.extend_from_slice(&[0, 0, 1]);
        annex_b.extend_from_slice(&sps);
        annex_b.extend_from_slice(&[0, 0, 0, 1]);
        annex_b.extend_from_slice(&pps);
        annex_b.extend_from_slice(&[0, 0, 1]);
        annex_b.extend_from_slice(&idr);

        let nalus = split_annex_b_nalus(&annex_b);
        assert_eq!(nalus.len(), 4);

        let seq = avc_seq_from_nalus(&nalus).unwrap();
        assert_eq!(&seq[..5], &[0x17, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(seq[5], 1); // configurationVersion
        assert_eq!(seq[6], 0x64); // High profile
        assert_eq!(seq[8], 0x2A); // Level 4.2

        let frame = pack_flv_avc_frame(&nalus, true).unwrap();
        assert_eq!(
            frame,
            vec![
                0x17, 0x01, 0x00, 0x00, 0x00, // keyframe + AVC NALU + cts 0
                0x00, 0x00, 0x00, 0x04, // length = 4
                0x65, 0x88, 0x84, 0x21, // IDR payload
            ]
        );

        let aac_seq = pack_flv_aac_seq_header(&[]);
        assert_eq!(aac_seq, vec![0xAF, 0x00, 0x11, 0x90]);
        let aac_pkt = pack_flv_aac_frame(&[0x21, 0x10]);
        assert_eq!(aac_pkt, vec![0xAF, 0x01, 0x21, 0x10]);
    }

    #[derive(Debug)]
    struct ServerMsg {
        msg_type: u8,
        timestamp: u32,
        payload: Vec<u8>,
    }

    fn read_server_msg(
        stream: &mut TcpStream,
        in_chunk: &mut usize,
        chunks: &mut HashMap<u32, InChunkState>,
    ) -> io::Result<ServerMsg> {
        loop {
            let mut b0 = [0u8; 1];
            stream.read_exact(&mut b0)?;
            let fmt = b0[0] >> 6;
            let csid = u32::from(b0[0] & 0x3F);
            let mut hdr = [0u8; 11];
            let hdr_len = match fmt {
                0 => 11,
                1 => 7,
                2 => 3,
                _ => 0,
            };
            if hdr_len > 0 {
                stream.read_exact(&mut hdr[..hdr_len])?;
            }
            let raw_ts = if hdr_len >= 3 { u32::from_be_bytes([0, hdr[0], hdr[1], hdr[2]]) } else { 0 };
            let state = chunks.entry(csid).or_default();
            if fmt == 0 {
                state.timestamp = raw_ts;
                state.msg_len = u32::from_be_bytes([0, hdr[3], hdr[4], hdr[5]]);
                state.msg_type_id = hdr[6];
            }
            let remaining = (state.msg_len as usize).saturating_sub(state.buf.len());
            let to_read = remaining.min(*in_chunk);
            let old = state.buf.len();
            state.buf.resize(old + to_read, 0);
            stream.read_exact(&mut state.buf[old..])?;
            if state.buf.len() >= state.msg_len as usize {
                let payload = std::mem::take(&mut state.buf);
                if state.msg_type_id == MSG_SET_CHUNK_SIZE && payload.len() >= 4 {
                    *in_chunk = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
                    continue;
                }
                return Ok(ServerMsg {
                    msg_type: state.msg_type_id,
                    timestamp: state.timestamp,
                    payload,
                });
            }
        }
    }

    fn write_server_cmd(stream: &mut TcpStream, csid: u32, msid: u32, vals: &[Amf0Value]) -> io::Result<()> {
        let payload = amf0_encode_command(vals);
        let mut out = Vec::new();
        write_basic_header(&mut out, 0, csid);
        out.extend_from_slice(&[0, 0, 0]);
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..4]);
        out.push(MSG_CMD_AMF0);
        out.extend_from_slice(&msid.to_le_bytes());
        out.extend_from_slice(&payload);
        stream.write_all(&out)?;
        stream.flush()
    }

    #[test]
    fn rtmp_loopback_end_to_end() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_thread = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

            // Handshake
            let mut c0c1 = [0u8; 1 + HANDSHAKE_SIZE];
            sock.read_exact(&mut c0c1).unwrap();
            assert_eq!(c0c1[0], 3);
            let s1 = vec![0xAAu8; HANDSHAKE_SIZE];
            sock.write_all(&[3]).unwrap();
            sock.write_all(&s1).unwrap();
            sock.write_all(&c0c1[1..]).unwrap();
            sock.flush().unwrap();
            let mut c2 = vec![0u8; HANDSHAKE_SIZE];
            sock.read_exact(&mut c2).unwrap();
            assert_eq!(c2, s1);

            let mut in_chunk = DEFAULT_CHUNK_SIZE;
            let mut chunks = HashMap::new();
            let mut recorded = Vec::new();
            let mut saw_unpublish = false;

            while let Ok(msg) = read_server_msg(&mut sock, &mut in_chunk, &mut chunks) {
                if msg.msg_type == MSG_CMD_AMF0 {
                    let vals = amf0_decode_all(&msg.payload).unwrap();
                    let cmd = vals[0].as_str().unwrap().to_owned();
                    let txn = vals[1].as_number().unwrap();
                    match cmd.as_str() {
                        "connect" => {
                            write_server_cmd(
                                &mut sock,
                                3,
                                0,
                                &[
                                    Amf0Value::String("_result".into()),
                                    Amf0Value::Number(txn),
                                    Amf0Value::Null,
                                    Amf0Value::Object(vec![("code".into(), Amf0Value::String("NetConnection.Connect.Success".into()))]),
                                ],
                            )
                            .unwrap();
                        }
                        "createStream" => {
                            write_server_cmd(
                                &mut sock,
                                3,
                                0,
                                &[Amf0Value::String("_result".into()), Amf0Value::Number(txn), Amf0Value::Null, Amf0Value::Number(1.0)],
                            )
                            .unwrap();
                        }
                        "publish" => {
                            assert_eq!(vals[3].as_str(), Some("my-secret-key"));
                            write_server_cmd(
                                &mut sock,
                                5,
                                1,
                                &[
                                    Amf0Value::String("onStatus".into()),
                                    Amf0Value::Number(0.0),
                                    Amf0Value::Null,
                                    Amf0Value::Object(vec![("code".into(), Amf0Value::String("NetStream.Publish.Start".into()))]),
                                ],
                            )
                            .unwrap();
                        }
                        "FCUnpublish" => saw_unpublish = true,
                        "deleteStream" => break,
                        _ => {}
                    }
                } else {
                    recorded.push(msg);
                }
            }
            (recorded, saw_unpublish)
        });

        let target = parse_rtmp_url(&format!("rtmp://127.0.0.1:{port}/live"), "my-secret-key").unwrap();
        let meta = StreamMeta {
            width: 1280,
            height: 720,
            fps: 60,
            video_kbps: 4500,
            audio_kbps: 160,
            has_audio: true,
        };
        let (client, mut sink) = StreamClient::start(target, meta, false, None);

        // Wait until live.
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if client.status().state == StreamConnectionState::Live {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(client.status().state, StreamConnectionState::Live);

        sink.push_audio_codec_data(vec![0x11, 0x90]);
        let mut idr = Vec::new();
        idr.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xAC]);
        idr.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80]);
        idr.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]);
        sink.push_video(Packet {
            data: idr.into(),
            time: 1_000_000,
            duration: 166_666,
            key: true,
        });
        sink.push_audio(Packet {
            data: vec![0x21, 0x10, 0x04].into(),
            time: 1_200_000, // +20 ms
            duration: 213_333,
            key: true,
        });
        sink.push_video(Packet {
            data: vec![0, 0, 0, 1, 0x41, 0x9A, 0x22].into(),
            time: 1_330_000, // +33 ms
            duration: 166_666,
            key: false,
        });

        thread::sleep(Duration::from_millis(120));
        client.stop();

        let (recorded, saw_unpublish) = server_thread.join().unwrap();
        assert!(saw_unpublish);
        // Expected order: onMetaData (18), AVC seq (9, ts=0), AAC seq (8, ts=0), IDR (9, ts=0), AAC (8, ts=20), P-frame (9, ts=33)
        assert_eq!(recorded.len(), 6);
        assert_eq!(recorded[0].msg_type, MSG_DATA_AMF0);
        assert_eq!(recorded[1].msg_type, MSG_VIDEO);
        assert_eq!(recorded[1].payload[0..2], [0x17, 0x00]);
        assert_eq!(recorded[2].msg_type, MSG_AUDIO);
        assert_eq!(recorded[2].payload, vec![0xAF, 0x00, 0x11, 0x90]);
        assert_eq!(recorded[3].msg_type, MSG_VIDEO);
        assert_eq!(recorded[3].timestamp, 0);
        assert_eq!(recorded[3].payload[0..2], [0x17, 0x01]);
        assert_eq!(recorded[4].msg_type, MSG_AUDIO);
        assert_eq!(recorded[4].timestamp, 20);
        assert_eq!(recorded[4].payload, vec![0xAF, 0x01, 0x21, 0x10, 0x04]);
        assert_eq!(recorded[5].msg_type, MSG_VIDEO);
        assert_eq!(recorded[5].timestamp, 33);
        assert_eq!(recorded[5].payload[0..2], [0x27, 0x01]);
    }

    /// Accepts one publisher on `listener` and answers its handshake, connect, createStream and
    /// publish; returns the socket, live, with its chunk reading state.
    fn accept_publisher(listener: &TcpListener) -> (TcpStream, usize, HashMap<u32, InChunkState>) {
        let (mut sock, _) = listener.accept().unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut c0c1 = [0u8; 1 + HANDSHAKE_SIZE];
        sock.read_exact(&mut c0c1).unwrap();
        let s1 = vec![0xAAu8; HANDSHAKE_SIZE];
        sock.write_all(&[3]).unwrap();
        sock.write_all(&s1).unwrap();
        sock.write_all(&c0c1[1..]).unwrap();
        let mut c2 = vec![0u8; HANDSHAKE_SIZE];
        sock.read_exact(&mut c2).unwrap();
        let (mut in_chunk, mut chunks) = (DEFAULT_CHUNK_SIZE, HashMap::new());
        loop {
            let msg = read_server_msg(&mut sock, &mut in_chunk, &mut chunks).unwrap();
            if msg.msg_type != MSG_CMD_AMF0 {
                continue;
            }
            let vals = amf0_decode_all(&msg.payload).unwrap();
            let txn = vals[1].as_number().unwrap();
            match vals[0].as_str().unwrap() {
                "connect" => write_server_cmd(&mut sock, 3, 0, &[Amf0Value::String("_result".into()), Amf0Value::Number(txn), Amf0Value::Null, Amf0Value::Null]).unwrap(),
                "createStream" => write_server_cmd(&mut sock, 3, 0, &[Amf0Value::String("_result".into()), Amf0Value::Number(txn), Amf0Value::Null, Amf0Value::Number(1.0)]).unwrap(),
                "publish" => {
                    write_server_cmd(&mut sock, 5, 1, &status("NetStream.Publish.Start", "status")).unwrap();
                    return (sock, in_chunk, chunks);
                }
                _ => {}
            }
        }
    }

    fn status(code: &str, level: &str) -> Vec<Amf0Value> {
        vec![
            Amf0Value::String("onStatus".into()),
            Amf0Value::Number(0.0),
            Amf0Value::Null,
            Amf0Value::Object(vec![("level".into(), Amf0Value::String(level.into())), ("code".into(), Amf0Value::String(code.into()))]),
        ]
    }

    /// A protocol control message as a server writes it (one type 0 chunk on chunk stream 2).
    fn control_chunk(msg_type: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0x02, 0, 0, 0];
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..4]);
        out.push(msg_type);
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.extend_from_slice(payload);
        out
    }

    fn test_meta() -> StreamMeta {
        StreamMeta { width: 1280, height: 720, fps: 30, video_kbps: 2500, audio_kbps: 128, has_audio: false }
    }

    fn wait_for(client: &StreamClient, what: impl Fn(&StreamConnectionState) -> bool) -> StreamConnectionState {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let state = client.status().state;
            if what(&state) || Instant::now() > deadline {
                return state;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn the_chunk_reader_waits_for_whole_chunks() {
        // A 300-byte command in 128-byte chunks (type 0, then type 3 continuations), after a Set
        // Chunk Size that only applies to the chunks after it.
        let mut bytes = control_chunk(MSG_SET_CHUNK_SIZE, &200u32.to_be_bytes());
        let payload: Vec<u8> = (0..300).map(|i| i as u8).collect();
        bytes.extend_from_slice(&[0x03, 0, 0, 10, 0, 1, 0x2C, MSG_CMD_AMF0, 0, 0, 0, 0]);
        bytes.extend_from_slice(&payload[..200]);
        bytes.push(0xC3);
        bytes.extend_from_slice(&payload[200..]);
        bytes.extend(control_chunk(MSG_USER_CONTROL, &[0, 6, 0, 0, 0, 42]));
        let mut reader = ChunkReader::new();
        let mut got = Vec::new();
        // Byte by byte, as a poll that finds a few bytes at a time would see them.
        for (i, b) in bytes.iter().enumerate() {
            reader.feed(&[*b]);
            while let Some(msg) = reader.next_message().unwrap() {
                got.push((i, msg.msg_type_id, msg.payload));
            }
        }
        assert_eq!(reader.chunk_size, 200);
        assert_eq!(got.len(), 2, "{:?}", got.iter().map(|g| (g.0, g.1)).collect::<Vec<_>>());
        assert_eq!((got[0].1, &got[0].2), (MSG_CMD_AMF0, &payload));
        assert_eq!(got[0].0, 16 + 12 + 300, "complete only with its last byte");
        assert_eq!((got[1].0, got[1].1, &got[1].2[..]), (bytes.len() - 1, MSG_USER_CONTROL, &[0, 6, 0, 0, 0, 42][..]));
        // A message larger than anything a server sends is refused, not allocated.
        let mut huge = ChunkReader::new();
        huge.feed(&[0x03, 0, 0, 0, 0x7F, 0xFF, 0xFF, MSG_CMD_AMF0, 0, 0, 0, 0]);
        assert!(huge.next_message().is_err());
    }

    #[test]
    fn pings_and_acknowledgements_are_answered_while_live() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut sock, mut in_chunk, mut chunks) = accept_publisher(&listener);
            // Live now, and the client sends nothing: only a poll of the socket answers these.
            thread::sleep(Duration::from_millis(200));
            let mut out = control_chunk(MSG_WINDOW_ACK_SIZE, &64u32.to_be_bytes());
            out.extend(control_chunk(MSG_USER_CONTROL, &[0, 6, 0x12, 0x34, 0x56, 0x78]));
            // Enough more bytes to fill the 64-byte window.
            out.extend(control_chunk(MSG_SET_PEER_BW, &[0, 0, 0x10, 0, 2]));
            out.extend(control_chunk(MSG_SET_PEER_BW, &[0, 0, 0x10, 0, 2]));
            out.extend(control_chunk(MSG_SET_PEER_BW, &[0, 0, 0x10, 0, 2]));
            sock.write_all(&out).unwrap();
            let (mut pong, mut ack) = (None, None);
            while pong.is_none() || ack.is_none() {
                let Ok(msg) = read_server_msg(&mut sock, &mut in_chunk, &mut chunks) else { break };
                match msg.msg_type {
                    MSG_USER_CONTROL => pong = Some(msg.payload),
                    MSG_ACK => ack = Some(u32::from_be_bytes(msg.payload[..4].try_into().unwrap())),
                    _ => {}
                }
            }
            (pong, ack)
        });
        let target = parse_rtmp_url(&format!("rtmp://127.0.0.1:{port}/live"), "k").unwrap();
        let (client, _sink) = StreamClient::start(target, test_meta(), false, None);
        let (pong, ack) = server.join().unwrap();
        assert_eq!(pong, Some(vec![0, 7, 0x12, 0x34, 0x56, 0x78]), "PingResponse with the same timestamp");
        assert!(ack.is_some_and(|n| n >= 64), "acknowledged after a window: {ack:?}");
        assert_eq!(client.status().state, StreamConnectionState::Live);
        client.stop();
    }

    #[test]
    fn bitrate_falls_and_stalls_when_nothing_is_sent() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let done = Arc::new(AtomicBool::new(false));
        let server_done = done.clone();
        // Reads and discards everything the client sends, so its writes never block.
        let server = thread::spawn(move || {
            let (mut sock, ..) = accept_publisher(&listener);
            sock.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
            let mut buf = [0u8; 16 * 1024];
            while !server_done.load(Ordering::Acquire) {
                match sock.read(&mut buf) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                    Err(_) => break,
                }
            }
        });
        let target = parse_rtmp_url(&format!("rtmp://127.0.0.1:{port}/live"), "k").unwrap();
        let (client, mut sink) = StreamClient::start(target, test_meta(), false, None);

        // One keyframe carrying SPS/PPS, then 29 more frames: 30 frames over 1 s.
        let tick = TICKS_PER_SECOND / 30;
        let mut keyframe = vec![0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0xAC, 0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80, 0, 0, 0, 1, 0x65];
        keyframe.extend(std::iter::repeat_n(0x88, 4000));
        let mut p_frame = vec![0, 0, 0, 1, 0x41];
        p_frame.extend(std::iter::repeat_n(0x9A, 1000));
        let started = Instant::now();
        let mut during = 0;
        for n in 0..30i64 {
            let (data, key) = if n == 0 { (keyframe.clone(), true) } else { (p_frame.clone(), false) };
            sink.push_video(Packet { data: data.into(), time: n * tick, duration: tick, key });
            thread::sleep((started + Duration::from_millis(n as u64 * 1000 / 30)).saturating_duration_since(Instant::now()));
            during = during.max(client.status().bitrate_kbps);
        }
        assert!(during > 0, "the rate shows while frames are sent");

        // Time from the worker's last write, not from the push: a loaded machine may write late.
        thread::sleep(Duration::from_millis(400));
        let last_sent = client.status().last_sent.expect("bytes were sent");
        thread::sleep((last_sent + Duration::from_millis(2500)).saturating_duration_since(Instant::now()));
        let at_2_5 = client.status();
        thread::sleep((last_sent + Duration::from_millis(3500)).saturating_duration_since(Instant::now()));
        let at_3_5 = client.status();

        assert_eq!(at_2_5.last_sent, Some(last_sent), "nothing more was sent");
        assert_eq!(at_2_5.bitrate_kbps, 0, "nothing was sent for 2.5 s: the rate must have fallen");
        assert!(matches!(at_2_5.health(Instant::now()), Some(StreamHealth::Stalled(_))), "0 kb/s is stalled, not flowing");
        assert!(matches!(at_3_5.health(Instant::now()), Some(StreamHealth::Stalled(_))), "nothing was sent for 3.5 s");

        done.store(true, Ordering::Release);
        client.stop();
        server.join().unwrap();
    }

    #[test]
    fn meter_reads_zero_after_the_window() {
        let t0 = Instant::now();
        let mut meter = BitrateMeter::new();
        meter.record(t0, 50_000);
        assert!(meter.kbps(t0 + Duration::from_secs(1)) > 0);
        assert_eq!(meter.kbps(t0 + Duration::from_millis(2100)), 0);
    }

    #[test]
    fn health_is_starting_until_the_first_byte() {
        let live = StreamStatus { state: StreamConnectionState::Live, last_sent: None, ..StreamStatus::default() };
        assert_eq!(live.health(Instant::now()), Some(StreamHealth::Starting));
        let stopped = StreamStatus { state: StreamConnectionState::Stopped, ..live };
        assert_eq!(stopped.health(Instant::now()), None);
    }

    #[test]
    fn health_turns_stalled_after_three_seconds() {
        let now = Instant::now();
        let at = |age: Duration| StreamStatus { state: StreamConnectionState::Live, last_sent: Some(now - age), bitrate_kbps: 100, ..StreamStatus::default() };
        assert!(matches!(at(Duration::from_secs(3)).health(now), Some(StreamHealth::Stalled(_))));
        assert!(matches!(at(Duration::from_millis(2900)).health(now), Some(StreamHealth::Flowing(100))));
    }

    #[test]
    fn a_zero_rate_is_stalled_even_before_three_seconds() {
        let now = Instant::now();
        let at = |age: Duration, kbps| StreamStatus { state: StreamConnectionState::Live, last_sent: Some(now - age), bitrate_kbps: kbps, ..StreamStatus::default() };
        assert!(matches!(at(Duration::from_millis(2500), 0).health(now), Some(StreamHealth::Stalled(_))));
        assert!(matches!(at(Duration::from_secs(1), 250).health(now), Some(StreamHealth::Flowing(250))));
    }

    #[test]
    fn a_reconnect_clears_the_meter() {
        let shared = SharedStatus::new();
        shared.record_sent(10_000);
        assert!(shared.snapshot().bitrate_kbps > 0);
        assert!(shared.snapshot().last_sent.is_some());
        shared.reset_rate();
        let snap = shared.snapshot();
        assert_eq!((snap.bitrate_kbps, snap.last_sent), (0, None));
    }

    #[test]
    fn a_stream_rejected_while_live_fails_without_reconnecting() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut sock, ..) = accept_publisher(&listener);
            thread::sleep(Duration::from_millis(150));
            write_server_cmd(&mut sock, 5, 1, &status("NetStream.Publish.Rejected", "error")).unwrap();
            thread::sleep(Duration::from_millis(500));
        });
        let target = parse_rtmp_url(&format!("rtmp://127.0.0.1:{port}/live"), "k").unwrap();
        // Even with reconnecting on: the server would only refuse again.
        let (client, _sink) = StreamClient::start(target, test_meta(), true, None);
        let state = wait_for(&client, |s| matches!(s, StreamConnectionState::Failed(_) | StreamConnectionState::Reconnecting(_)));
        assert!(matches!(&state, StreamConnectionState::Failed(e) if e.contains("Rejected")), "{state:?}");
        server.join().unwrap();
        client.stop();
    }

    #[test]
    fn a_connection_closed_by_the_server_while_live_reconnects() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut sock, ..) = accept_publisher(&listener);
            thread::sleep(Duration::from_millis(150));
            write_server_cmd(&mut sock, 3, 0, &[Amf0Value::String("close".into()), Amf0Value::Number(0.0), Amf0Value::Null]).unwrap();
            thread::sleep(Duration::from_millis(300));
        });
        let target = parse_rtmp_url(&format!("rtmp://127.0.0.1:{port}/live"), "k").unwrap();
        let started = Instant::now();
        let (client, _sink) = StreamClient::start(target, test_meta(), true, None);
        let state = wait_for(&client, |s| matches!(s, StreamConnectionState::Failed(_) | StreamConnectionState::Reconnecting(_)));
        assert!(matches!(state, StreamConnectionState::Reconnecting(_)), "{state:?}");
        assert!(started.elapsed() < Duration::from_millis(1500), "Reconnecting shows at once, not after the 2 s backoff: {:?}", started.elapsed());
        server.join().unwrap();
        client.stop();
    }

    #[test]
    fn live_status_codes_are_told_apart() {
        let msg = |vals: Vec<Amf0Value>| RtmpMessage { msg_type_id: MSG_CMD_AMF0, timestamp: 0, msg_stream_id: 0, payload: amf0_encode_command(&vals) };
        assert!(matches!(classify_live_message(&msg(status("NetStream.Publish.BadName", "error"))), Some(StreamError::Fatal(_))));
        assert!(matches!(classify_live_message(&msg(status("NetConnection.Connect.Rejected", "error"))), Some(StreamError::Fatal(_))));
        assert!(matches!(classify_live_message(&msg(status("NetStream.Publish.Failed", "error"))), Some(StreamError::Network(_))));
        assert!(matches!(classify_live_message(&msg(status("NetStream.Unpublish.Success", "error"))), Some(StreamError::Network(_))));
        assert_eq!(classify_live_message(&msg(status("NetStream.Publish.Start", "status"))), None);
        assert_eq!(classify_live_message(&msg(status("NetStream.Data.Start", "status"))), None);
        assert_eq!(classify_live_message(&RtmpMessage { msg_type_id: MSG_AUDIO, timestamp: 0, msg_stream_id: 0, payload: vec![1, 2] }), None);
    }

    #[test]
    fn a_congested_queue_drops_until_the_next_keyframe() {
        let mut c = Congestion::default();
        let t0 = Instant::now();
        // The queue is full: the frame is dropped and so is every frame up to the next keyframe,
        // without trying to queue them.
        assert_eq!(c.video(false, QUEUE_CAPACITY, t0, || false), (false, false), "no request while the queue is still full");
        assert_eq!(c.video(false, QUEUE_CAPACITY / 2, t0, || unreachable!("a P-frame after a drop is never queued")), (false, true));
        // Asked once: dropping more frames within the cooldown asks for no more keyframes.
        for n in 1..60 {
            let at = t0 + Duration::from_millis(n * 16);
            assert_eq!(c.video(false, 10, at, || unreachable!()), (false, false), "frame {n}");
        }
        // A keyframe that still finds the queue full is dropped too; after the cooldown, one more request.
        assert_eq!(c.video(true, QUEUE_CAPACITY, t0 + Duration::from_secs(1), || false), (false, false));
        assert_eq!(c.video(false, 0, t0 + KEYFRAME_REQUEST_COOLDOWN, || unreachable!()), (false, true));
        // The keyframe that gets in ends the drop; the frames after it are queued again.
        assert_eq!(c.video(true, 0, t0 + Duration::from_secs(3), || true), (true, false));
        assert_eq!(c.video(false, 0, t0 + Duration::from_secs(3), || true), (true, false));
        assert!(!c.dropping_until_keyframe);
    }

    #[test]
    fn a_full_queue_does_not_storm_the_encoder_with_keyframe_requests() {
        let (tx, rx) = mpsc::sync_channel(2);
        let shared = Arc::new(SharedStatus::new());
        shared.keyframe_wanted.store(false, Ordering::Release);
        let mut sink = StreamSink { tx, shared: shared.clone(), video_codec_sent: false, audio_codec_sent: false, congestion: Congestion::default() };
        let frame = |key| Packet { data: vec![0, 0, 0, 1, 0x41].into(), time: 0, duration: 0, key };
        let mut requests = 0;
        for n in 0..120 {
            sink.push_video(frame(n == 0));
            requests += usize::from(sink.take_keyframe_request());
        }
        // Two frames fit, 118 were dropped, and at most one keyframe was asked for.
        assert_eq!(shared.dropped_frames.load(Ordering::Relaxed), 118);
        assert!(requests <= 1, "{requests} keyframe requests");
        assert_eq!(shared.queued.load(Ordering::Relaxed), 2);
        drop(rx);
    }
}
