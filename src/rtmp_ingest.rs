//! A local RTMP server for Phone Mirroring: a phone app (Larix Broadcaster, Moblin, PRISM Live,
//! FFmpeg, or LiVox's own `rtmp::StreamClient`) publishes to `rtmp://<this computer>:<port>/live`
//! with a stream key, over Wi-Fi or a USB tethering cable, and what it sends comes out as
//! [`Ingest`] events: H.264 access units in Annex B form and raw AAC frames, ready for the
//! platform decoders (`phone`).
//!
//! Pure Rust, no external program. The chunk stream is read by `rtmp::ChunkReader` with a
//! server's limits (64 KB chunks, 4 MB messages, a bounded number of chunk streams); one phone
//! publishes at a time, and a connection that goes quiet is closed. The FLV tag parsers are plain
//! functions, tested without a network.

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::rtmp::{
    Amf0Value, ChunkLimits, ChunkReader, HANDSHAKE_SIZE, MSG_ACK, MSG_AUDIO, MSG_CMD_AMF0, MSG_CMD_AMF3, MSG_DATA_AMF0, MSG_DATA_AMF3, MSG_SET_CHUNK_SIZE,
    MSG_SET_PEER_BW, MSG_USER_CONTROL, MSG_VIDEO, MSG_WINDOW_ACK_SIZE, RTMP_VERSION, RtmpMessage, amf0_decode_all, amf0_encode_command, write_basic_header,
};

/// RTMP's usual port.
pub const DEFAULT_PORT: u16 = 1935;
/// The application path phones publish to: `rtmp://<ip>:<port>/live`.
pub const APP: &str = "live";
/// The largest chunk a publisher may announce.
pub const MAX_CHUNK_SIZE: usize = 64 * 1024;
/// Connections at once (one publishes; the others are phones retrying, or a scan of the port).
const MAX_CONNECTIONS: usize = 4;
/// A connection that sends nothing for this long is closed (a phone that left the Wi-Fi).
const IDLE_TIMEOUT: Duration = Duration::from_secs(10);
/// The acknowledgement window and peer bandwidth announced to the publisher.
const WINDOW: u32 = 2_500_000;
const OUT_CHUNK_SIZE: usize = 4096;
/// The one message stream a publisher gets (`createStream`).
const STREAM_ID: u32 = 1;
const CSID_CONTROL: u32 = 2;
const CSID_COMMAND: u32 = 3;
const CSID_STATUS: u32 = 5;
/// What the server sends the decoders, at most, before video is dropped until the next keyframe.
pub const EVENT_QUEUE: usize = 512;

// ------------------------------------------------------------------ FLV tags

/// An `AVCDecoderConfigurationRecord` (ISO 14496-15): how long NAL unit lengths are, and the
/// parameter sets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvcConfig {
    pub profile: u8,
    pub level: u8,
    /// 1, 2 or 4 bytes.
    pub nalu_length_size: usize,
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
}

impl AvcConfig {
    /// The parameter sets as an Annex B stream (`00 00 00 01` before each), SPS first.
    pub fn annex_b(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for nalu in self.sps.iter().chain(&self.pps) {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nalu);
        }
        out
    }
}

/// Reads an `AVCDecoderConfigurationRecord`.
pub fn parse_avc_config(data: &[u8]) -> Result<AvcConfig, String> {
    if data.len() < 7 {
        return Err("AVC decoder configuration record is too short".into());
    }
    if data[0] != 1 {
        return Err(format!("unknown AVC configuration version {}", data[0]));
    }
    let nalu_length_size = usize::from(data[4] & 0x03) + 1;
    if nalu_length_size == 3 {
        return Err("AVC NAL unit lengths of 3 bytes are not allowed".into());
    }
    let mut at = 5;
    let sets = |count: usize, at: &mut usize| -> Result<Vec<Vec<u8>>, String> {
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let len = data.get(*at..*at + 2).map(|b| usize::from(u16::from_be_bytes([b[0], b[1]]))).ok_or("AVC parameter set length is cut off")?;
            let set = data.get(*at + 2..*at + 2 + len).ok_or("AVC parameter set is cut off")?;
            if !set.is_empty() {
                out.push(set.to_vec());
            }
            *at += 2 + len;
        }
        Ok(out)
    };
    let sps_count = usize::from(data[at] & 0x1F);
    at += 1;
    let sps = sets(sps_count, &mut at)?;
    let pps_count = usize::from(*data.get(at).ok_or("AVC configuration has no PPS count")?);
    at += 1;
    let pps = sets(pps_count, &mut at)?;
    if sps.is_empty() || pps.is_empty() {
        return Err("AVC configuration without an SPS and a PPS".into());
    }
    Ok(AvcConfig { profile: data[1], level: data[3], nalu_length_size, sps, pps })
}

/// Length-prefixed NAL units (`nalu_length_size` bytes each, big-endian) as an Annex B stream.
pub fn avcc_to_annex_b(data: &[u8], nalu_length_size: usize) -> Result<Vec<u8>, String> {
    if !matches!(nalu_length_size, 1 | 2 | 4) {
        return Err(format!("NAL unit length size {nalu_length_size}"));
    }
    let mut out = Vec::with_capacity(data.len() + 16);
    let mut at = 0;
    while at < data.len() {
        let head = data.get(at..at + nalu_length_size).ok_or("NAL unit length is cut off")?;
        let len = head.iter().fold(0usize, |n, &b| (n << 8) | usize::from(b));
        at += nalu_length_size;
        let nalu = data.get(at..at + len).ok_or("NAL unit is cut off")?;
        if !nalu.is_empty() {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nalu);
        }
        at += len;
    }
    Ok(out)
}

/// What a video tag holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VideoTag {
    Config(AvcConfig),
    /// An access unit in Annex B form; `cts` is the composition time offset in milliseconds.
    Frame { keyframe: bool, cts: i32, annex_b: Vec<u8> },
    EndOfSequence,
    /// A command or information frame: nothing to show.
    Skip,
    /// Another codec than H.264, by name.
    Unsupported(String),
}

/// Reads the body of an FLV video tag (an RTMP video message). `nalu_length_size` is the
/// stream's, from its configuration record; frames before one are an error.
pub fn parse_video_tag(payload: &[u8], nalu_length_size: Option<usize>) -> Result<VideoTag, String> {
    let &b0 = payload.first().ok_or("empty video tag")?;
    // Enhanced RTMP: a FourCC instead of a codec id.
    if b0 & 0x80 != 0 {
        let fourcc = payload.get(1..5).ok_or("enhanced video tag is cut off")?;
        let frame_type = (b0 >> 4) & 0x07;
        if frame_type == 5 {
            return Ok(VideoTag::Skip);
        }
        return match fourcc {
            b"avc1" => {
                let body = &payload[5..];
                match b0 & 0x0F {
                    0 => Ok(VideoTag::Config(parse_avc_config(body)?)),
                    1 => {
                        let cts = body.get(..3).map(cts24).ok_or("video tag is cut off")?;
                        avc_frame(frame_type == 1, cts, &body[3..], nalu_length_size)
                    }
                    3 => avc_frame(frame_type == 1, 0, body, nalu_length_size),
                    2 => Ok(VideoTag::EndOfSequence),
                    _ => Ok(VideoTag::Skip),
                }
            }
            b"hvc1" => Ok(VideoTag::Unsupported("HEVC".into())),
            b"av01" => Ok(VideoTag::Unsupported("AV1".into())),
            b"vp09" => Ok(VideoTag::Unsupported("VP9".into())),
            other => Ok(VideoTag::Unsupported(String::from_utf8_lossy(other).into_owned())),
        };
    }
    let frame_type = b0 >> 4;
    if frame_type == 5 {
        return Ok(VideoTag::Skip);
    }
    match b0 & 0x0F {
        7 => {
            let head = payload.get(..5).ok_or("AVC video tag is cut off")?;
            match head[1] {
                0 => Ok(VideoTag::Config(parse_avc_config(&payload[5..])?)),
                1 => avc_frame(frame_type == 1, cts24(&head[2..5]), &payload[5..], nalu_length_size),
                2 => Ok(VideoTag::EndOfSequence),
                n => Err(format!("unknown AVC packet type {n}")),
            }
        }
        12 => Ok(VideoTag::Unsupported("HEVC".into())),
        2 => Ok(VideoTag::Unsupported("Sorenson H.263".into())),
        3 => Ok(VideoTag::Unsupported("Screen Video".into())),
        4 | 5 => Ok(VideoTag::Unsupported("VP6".into())),
        id => Ok(VideoTag::Unsupported(format!("codec {id}"))),
    }
}

fn avc_frame(keyframe: bool, cts: i32, body: &[u8], nalu_length_size: Option<usize>) -> Result<VideoTag, String> {
    let size = nalu_length_size.ok_or("video frame before its AVC configuration")?;
    let annex_b = avcc_to_annex_b(body, size)?;
    if annex_b.is_empty() {
        return Ok(VideoTag::Skip);
    }
    Ok(VideoTag::Frame { keyframe, cts, annex_b })
}

/// A signed 24-bit big-endian number.
fn cts24(b: &[u8]) -> i32 {
    (i32::from_be_bytes([b[0], b[1], b[2], 0])) >> 8
}

/// An AAC `AudioSpecificConfig` (ISO 14496-3), as far as decoding needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AacConfig {
    /// 2 is AAC-LC, 5 HE-AAC (SBR), 29 HE-AAC v2.
    pub object_type: u8,
    /// The core sample rate (HE-AAC decodes to twice this).
    pub sample_rate: u32,
    pub channels: u16,
    /// The bytes it was read from, as the decoder wants them.
    pub raw: Vec<u8>,
}

const AAC_RATES: [u32; 13] = [96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000, 7_350];

/// Reads an `AudioSpecificConfig`.
pub fn parse_audio_specific_config(data: &[u8]) -> Result<AacConfig, String> {
    let mut bits = Bits { data, at: 0 };
    let mut object_type = bits.take(5)?;
    if object_type == 31 {
        object_type = 32 + bits.take(6)?;
    }
    let index = bits.take(4)?;
    let sample_rate = if index == 15 {
        bits.take(24)?
    } else {
        *AAC_RATES.get(index as usize).ok_or_else(|| format!("AAC sample rate index {index}"))?
    };
    let channels = match bits.take(4)? {
        0 => return Err("AAC channel layout in a program config element is not supported".into()),
        n @ 1..=6 => n as u16,
        7 => 8,
        n => return Err(format!("AAC channel configuration {n}")),
    };
    if object_type == 0 || sample_rate == 0 {
        return Err("invalid AAC configuration".into());
    }
    Ok(AacConfig { object_type: object_type as u8, sample_rate, channels, raw: data.to_vec() })
}

struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn take(&mut self, n: usize) -> Result<u32, String> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = self.data.get(self.at / 8).ok_or("AAC configuration is cut off")?;
            v = (v << 1) | u32::from((byte >> (7 - self.at % 8)) & 1);
            self.at += 1;
        }
        Ok(v)
    }
}

/// What an audio tag holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioTag {
    Config(AacConfig),
    /// A raw AAC access unit.
    Frame(Vec<u8>),
    Unsupported(String),
}

/// Reads the body of an FLV audio tag (an RTMP audio message).
pub fn parse_audio_tag(payload: &[u8]) -> Result<AudioTag, String> {
    let &b0 = payload.first().ok_or("empty audio tag")?;
    match b0 >> 4 {
        10 => {
            let kind = *payload.get(1).ok_or("AAC audio tag is cut off")?;
            match kind {
                0 => Ok(AudioTag::Config(parse_audio_specific_config(&payload[2..])?)),
                1 => Ok(AudioTag::Frame(payload[2..].to_vec())),
                n => Err(format!("unknown AAC packet type {n}")),
            }
        }
        2 | 14 => Ok(AudioTag::Unsupported("MP3".into())),
        11 => Ok(AudioTag::Unsupported("Speex".into())),
        0 | 3 => Ok(AudioTag::Unsupported("PCM".into())),
        9 => Ok(AudioTag::Unsupported("Enhanced RTMP audio".into())),
        n => Ok(AudioTag::Unsupported(format!("sound format {n}"))),
    }
}

// ------------------------------------------------------------------ events

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoFrame {
    pub annex_b: Vec<u8>,
    pub keyframe: bool,
    /// Decode time and presentation time, in milliseconds.
    pub dts_ms: u32,
    pub pts_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioFrame {
    pub data: Vec<u8>,
    pub ms: u32,
}

/// What the server hands on.
#[derive(Clone, Debug, PartialEq)]
pub enum Ingest {
    /// A phone began publishing: where from, and the encoder it says it is (`flashVer`).
    Started { peer: SocketAddr, encoder: Option<String> },
    /// What `onMetaData` said (zero where it said nothing).
    Metadata { width: u32, height: u32, fps: f64 },
    VideoConfig(AvcConfig),
    Video(VideoFrame),
    AudioConfig(AacConfig),
    Audio(AudioFrame),
    /// The phone sends something the receiver cannot decode, by codec name ("HEVC").
    UnsupportedVideo(String),
    UnsupportedAudio(String),
    /// A phone was turned away: a wrong stream key, or another phone already publishing.
    Rejected(String),
    /// Publishing ended; why, when it was not the phone that stopped.
    Ended(Option<String>),
}

// ------------------------------------------------------------------ server

/// Whether `name` (what `publish` was given) and `app` (from `connect`) name `key`. Apps with one
/// field for the whole URL (`rtmp://ip:port/live/key`) may send the key as part of the app and
/// publish with an empty name; a query (`key?token=…`) is not part of the key.
pub fn key_matches(app: &str, name: &str, key: &str) -> bool {
    let strip = |s: &str| s.split('?').next().unwrap_or_default().trim_matches('/').to_owned();
    let name = strip(name);
    let candidate = if name.is_empty() { strip(app).rsplit_once('/').map(|(_, k)| k.to_owned()).unwrap_or_default() } else { name };
    !key.is_empty() && constant_time_eq(candidate.as_bytes(), key.as_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

struct ServerShared {
    key: String,
    stop: AtomicBool,
    /// A connection is publishing.
    publishing: AtomicBool,
    events: SyncSender<Ingest>,
    /// Each open connection, to shut its socket when the server stops (a read waiting on it then
    /// returns at once).
    connections: Mutex<Vec<(u64, TcpStream)>>,
    next_id: AtomicU64,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl ServerShared {
    /// Hands on an event that must not be lost (a start, an end, a configuration), waiting for
    /// room; once the server stops, only if there is room, so stopping never waits on it.
    fn emit(&self, event: Ingest) {
        if self.stop.load(Ordering::Acquire) {
            let _ = self.events.try_send(event);
        } else {
            let _ = self.events.send(event);
        }
    }
}

/// A running RTMP server. Dropping it closes every connection and stops listening.
pub struct RtmpIngestServer {
    addr: SocketAddr,
    shared: Arc<ServerShared>,
    accept: Option<JoinHandle<()>>,
}

impl RtmpIngestServer {
    /// Listens on `bind` (`0.0.0.0:1935` for phones on the network, `127.0.0.1:0` in tests) for a
    /// publisher with `stream_key`, sending what it publishes to `events`.
    pub fn start(bind: SocketAddr, stream_key: &str, events: SyncSender<Ingest>) -> io::Result<Self> {
        let listener = TcpListener::bind(bind)?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let shared = Arc::new(ServerShared {
            key: stream_key.trim().to_owned(),
            stop: AtomicBool::new(false),
            publishing: AtomicBool::new(false),
            events,
            connections: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(1),
            threads: Mutex::new(Vec::new()),
        });
        let accept = thread::Builder::new().name("rtmp-ingest".into()).spawn({
            let shared = shared.clone();
            move || accept_loop(&listener, &shared)
        })?;
        Ok(Self { addr, shared, accept: Some(accept) })
    }

    /// Where it listens (with the port the system chose for port 0).
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Whether a phone is publishing now.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn publishing(&self) -> bool {
        self.shared.publishing.load(Ordering::Acquire)
    }
}

impl Drop for RtmpIngestServer {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        for (_, stream) in self.shared.connections.lock().unwrap().iter() {
            let _ = stream.shutdown(Shutdown::Both);
        }
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
        let threads = std::mem::take(&mut *self.shared.threads.lock().unwrap());
        for t in threads {
            let _ = t.join();
        }
    }
}

fn accept_loop(listener: &TcpListener, shared: &Arc<ServerShared>) {
    while !shared.stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, peer)) => {
                shared.threads.lock().unwrap().retain(|t| !t.is_finished());
                if shared.connections.lock().unwrap().len() >= MAX_CONNECTIONS {
                    let _ = stream.shutdown(Shutdown::Both);
                    continue;
                }
                let id = shared.next_id.fetch_add(1, Ordering::Relaxed);
                let Ok(clone) = stream.try_clone() else { continue };
                shared.connections.lock().unwrap().push((id, clone));
                let spawned = thread::Builder::new().name("rtmp-ingest-conn".into()).spawn({
                    let shared = shared.clone();
                    move || {
                        let mut conn = Connection::new(stream, peer, &shared);
                        let result = conn.run();
                        if conn.publishing {
                            shared.publishing.store(false, Ordering::Release);
                            let why = if shared.stop.load(Ordering::Acquire) { None } else { result.err() };
                            shared.emit(Ingest::Ended(why));
                        }
                        shared.connections.lock().unwrap().retain(|(c, _)| *c != id);
                    }
                });
                match spawned {
                    Ok(t) => shared.threads.lock().unwrap().push(t),
                    Err(_) => shared.connections.lock().unwrap().retain(|(c, _)| *c != id),
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(40)),
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// One phone's connection.
struct Connection<'a> {
    io: TcpStream,
    peer: SocketAddr,
    shared: &'a ServerShared,
    reader: ChunkReader,
    out_chunk_size: usize,
    bytes_in: u64,
    acked: u64,
    /// The acknowledgement window the publisher asked for.
    peer_window: Option<u32>,
    app: String,
    encoder: Option<String>,
    publishing: bool,
    nalu_length_size: Option<usize>,
    /// The decoders fell behind: video is dropped up to the next keyframe.
    dropping: bool,
    told_video: bool,
    told_audio: bool,
    /// Asked to close after the reply just sent (a refused publish).
    closing: bool,
}

impl<'a> Connection<'a> {
    fn new(io: TcpStream, peer: SocketAddr, shared: &'a ServerShared) -> Self {
        Self {
            io,
            peer,
            shared,
            reader: ChunkReader::strict(ChunkLimits { max_chunk_size: MAX_CHUNK_SIZE, max_chunk_streams: 32 }),
            out_chunk_size: 128,
            bytes_in: 0,
            acked: 0,
            peer_window: None,
            app: String::new(),
            encoder: None,
            publishing: false,
            nalu_length_size: None,
            dropping: false,
            told_video: false,
            told_audio: false,
            closing: false,
        }
    }

    fn run(&mut self) -> Result<(), String> {
        // Accepted sockets may inherit the listener's non-blocking mode (Windows does).
        self.io.set_nonblocking(false).map_err(|e| e.to_string())?;
        let _ = self.io.set_nodelay(true);
        self.io.set_read_timeout(Some(IDLE_TIMEOUT)).map_err(|e| e.to_string())?;
        self.io.set_write_timeout(Some(IDLE_TIMEOUT)).map_err(|e| e.to_string())?;
        self.handshake()?;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            if self.shared.stop.load(Ordering::Acquire) {
                return Ok(());
            }
            let n = match self.io.read(&mut buf) {
                Ok(0) => return Err("the phone closed the connection".into()),
                Ok(n) => n,
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => return Err("the phone stopped sending".into()),
                Err(e) => return Err(e.to_string()),
            };
            self.reader.feed(&buf[..n]);
            self.bytes_in += n as u64;
            self.acknowledge()?;
            while let Some(msg) = self.reader.next_message()? {
                self.handle(msg)?;
                if self.closing {
                    let _ = self.io.flush();
                    return Err("refused".into());
                }
            }
        }
    }

    /// The plain RTMP handshake: C0+C1 in, S0+S1+S2 out (S2 echoes C1), C2 in.
    fn handshake(&mut self) -> Result<(), String> {
        let mut c0c1 = vec![0u8; 1 + HANDSHAKE_SIZE];
        self.io.read_exact(&mut c0c1).map_err(|e| format!("handshake: {e}"))?;
        if c0c1[0] != RTMP_VERSION {
            return Err(format!("RTMP version {} is not supported", c0c1[0]));
        }
        let mut out = Vec::with_capacity(1 + 2 * HANDSHAKE_SIZE);
        out.push(RTMP_VERSION);
        let mut s1 = vec![0u8; HANDSHAKE_SIZE];
        fill_random(&mut s1[8..]);
        out.extend_from_slice(&s1);
        out.extend_from_slice(&c0c1[1..]);
        self.io.write_all(&out).map_err(|e| format!("handshake: {e}"))?;
        let mut c2 = vec![0u8; HANDSHAKE_SIZE];
        self.io.read_exact(&mut c2).map_err(|e| format!("handshake: {e}"))?;
        Ok(())
    }

    fn acknowledge(&mut self) -> Result<(), String> {
        let window = u64::from(self.peer_window.unwrap_or(WINDOW));
        if window > 0 && self.bytes_in - self.acked >= window {
            self.acked = self.bytes_in;
            self.send(CSID_CONTROL, MSG_ACK, 0, &(self.bytes_in as u32).to_be_bytes())?;
        }
        Ok(())
    }

    fn send(&mut self, csid: u32, msg_type: u8, stream_id: u32, payload: &[u8]) -> Result<(), String> {
        let mut frame = Vec::with_capacity(payload.len() + 16);
        let mut chunks = payload.chunks(self.out_chunk_size.max(1));
        write_basic_header(&mut frame, 0, csid);
        frame.extend_from_slice(&[0, 0, 0]);
        frame.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
        frame.push(msg_type);
        frame.extend_from_slice(&stream_id.to_le_bytes());
        frame.extend_from_slice(chunks.next().unwrap_or_default());
        for chunk in chunks {
            write_basic_header(&mut frame, 3, csid);
            frame.extend_from_slice(chunk);
        }
        self.io.write_all(&frame).map_err(|e| e.to_string())
    }

    fn command(&mut self, stream_id: u32, values: &[Amf0Value]) -> Result<(), String> {
        let csid = if stream_id == 0 { CSID_COMMAND } else { CSID_STATUS };
        self.send(csid, MSG_CMD_AMF0, stream_id, &amf0_encode_command(values))
    }

    fn status(&mut self, level: &str, code: &str, description: &str) -> Result<(), String> {
        let info = Amf0Value::Object(vec![
            ("level".into(), Amf0Value::String(level.into())),
            ("code".into(), Amf0Value::String(code.into())),
            ("description".into(), Amf0Value::String(description.into())),
        ]);
        self.command(STREAM_ID, &[Amf0Value::String("onStatus".into()), Amf0Value::Number(0.0), Amf0Value::Null, info])
    }

    fn handle(&mut self, msg: RtmpMessage) -> Result<(), String> {
        let p = &msg.payload;
        match msg.msg_type_id {
            MSG_WINDOW_ACK_SIZE if p.len() >= 4 => self.peer_window = Some(u32::from_be_bytes([p[0], p[1], p[2], p[3]])),
            MSG_USER_CONTROL if p.len() >= 6 && u16::from_be_bytes([p[0], p[1]]) == 6 => {
                let mut pong = [0u8; 6];
                pong[..2].copy_from_slice(&7u16.to_be_bytes());
                pong[2..].copy_from_slice(&p[2..6]);
                self.send(CSID_CONTROL, MSG_USER_CONTROL, 0, &pong)?;
            }
            MSG_CMD_AMF0 | MSG_CMD_AMF3 => {
                let body = if msg.msg_type_id == MSG_CMD_AMF3 { p.get(1..).unwrap_or_default() } else { p };
                let values = amf0_decode_all(body)?;
                self.on_command(msg.msg_stream_id, &values)?;
            }
            MSG_DATA_AMF0 | MSG_DATA_AMF3 if self.publishing => {
                let body = if msg.msg_type_id == MSG_DATA_AMF3 { p.get(1..).unwrap_or_default() } else { p };
                if let Ok(values) = amf0_decode_all(body) {
                    self.on_data(&values);
                }
            }
            MSG_VIDEO if self.publishing => self.on_video(&msg),
            MSG_AUDIO if self.publishing => self.on_audio(&msg),
            _ => {}
        }
        Ok(())
    }

    fn on_command(&mut self, stream_id: u32, values: &[Amf0Value]) -> Result<(), String> {
        let name = values.first().and_then(Amf0Value::as_str).unwrap_or_default();
        let txn = values.get(1).and_then(Amf0Value::as_number).unwrap_or(0.0);
        match name {
            "connect" => {
                let obj = values.get(2);
                self.app = obj.and_then(|o| o.get("app")).and_then(Amf0Value::as_str).unwrap_or_default().to_owned();
                self.encoder = obj.and_then(|o| o.get("flashVer")).and_then(Amf0Value::as_str).map(str::to_owned).filter(|s| !s.is_empty());
                let encoding = obj.and_then(|o| o.get("objectEncoding")).and_then(Amf0Value::as_number).unwrap_or(0.0);
                self.send(CSID_CONTROL, MSG_WINDOW_ACK_SIZE, 0, &WINDOW.to_be_bytes())?;
                let mut bw = WINDOW.to_be_bytes().to_vec();
                bw.push(2); // dynamic
                self.send(CSID_CONTROL, MSG_SET_PEER_BW, 0, &bw)?;
                self.send(CSID_CONTROL, MSG_SET_CHUNK_SIZE, 0, &(OUT_CHUNK_SIZE as u32).to_be_bytes())?;
                self.out_chunk_size = OUT_CHUNK_SIZE;
                let props = Amf0Value::Object(vec![
                    ("fmsVer".into(), Amf0Value::String("FMS/3,0,1,123".into())),
                    ("capabilities".into(), Amf0Value::Number(31.0)),
                ]);
                let info = Amf0Value::Object(vec![
                    ("level".into(), Amf0Value::String("status".into())),
                    ("code".into(), Amf0Value::String("NetConnection.Connect.Success".into())),
                    ("description".into(), Amf0Value::String("Connection succeeded.".into())),
                    ("objectEncoding".into(), Amf0Value::Number(encoding)),
                ]);
                self.command(0, &[Amf0Value::String("_result".into()), Amf0Value::Number(txn), props, info])?;
            }
            "createStream" => self.command(0, &[Amf0Value::String("_result".into()), Amf0Value::Number(txn), Amf0Value::Null, Amf0Value::Number(f64::from(STREAM_ID))])?,
            "publish" => {
                let name = values.get(3).and_then(Amf0Value::as_str).unwrap_or_default().to_owned();
                if !key_matches(&self.app, &name, &self.shared.key) {
                    self.shared.emit(Ingest::Rejected(format!("wrong stream key from {}", self.peer.ip())));
                    self.status("error", "NetStream.Publish.BadName", "Wrong stream key.")?;
                    self.closing = true;
                } else if self.publishing || self.shared.publishing.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() {
                    self.shared.emit(Ingest::Rejected(format!("another phone is already mirroring ({} refused)", self.peer.ip())));
                    self.status("error", "NetStream.Publish.BadName", "Another phone is already mirroring.")?;
                    self.closing = true;
                } else {
                    self.publishing = true;
                    self.nalu_length_size = None;
                    (self.dropping, self.told_video, self.told_audio) = (false, false, false);
                    // Stream Begin.
                    let mut begin = 0u16.to_be_bytes().to_vec();
                    begin.extend_from_slice(&STREAM_ID.to_be_bytes());
                    self.send(CSID_CONTROL, MSG_USER_CONTROL, 0, &begin)?;
                    self.status("status", "NetStream.Publish.Start", "Publishing.")?;
                    self.shared.emit(Ingest::Started { peer: self.peer, encoder: self.encoder.clone() });
                }
            }
            "FCUnpublish" | "deleteStream" | "closeStream" => {
                if self.publishing {
                    self.publishing = false;
                    self.shared.publishing.store(false, Ordering::Release);
                    self.shared.emit(Ingest::Ended(None));
                }
                if txn > 0.0 {
                    self.command(stream_id, &[Amf0Value::String("_result".into()), Amf0Value::Number(txn), Amf0Value::Null, Amf0Value::Undefined])?;
                }
            }
            "play" => {
                self.status("error", "NetStream.Play.Failed", "This server only receives.")?;
                self.closing = true;
            }
            // releaseStream, FCPublish, _checkbw, getStreamLength…: answered so a client waiting
            // on its transaction goes on.
            _ if txn > 0.0 => self.command(0, &[Amf0Value::String("_result".into()), Amf0Value::Number(txn), Amf0Value::Null, Amf0Value::Undefined])?,
            _ => {}
        }
        Ok(())
    }

    fn on_data(&mut self, values: &[Amf0Value]) {
        let mut rest = values.iter();
        let meta = loop {
            match rest.next() {
                Some(Amf0Value::String(s)) if s == "@setDataFrame" || s == "onMetaData" => continue,
                Some(v @ (Amf0Value::Object(_) | Amf0Value::EcmaArray(_))) => break v,
                _ => return,
            }
        };
        let number = |key: &str| meta.get(key).and_then(Amf0Value::as_number).filter(|n| n.is_finite() && *n >= 0.0).unwrap_or(0.0);
        let (width, height, fps) = (number("width").min(16_384.0) as u32, number("height").min(16_384.0) as u32, number("framerate").min(1000.0));
        self.shared.emit(Ingest::Metadata { width, height, fps });
    }

    fn on_video(&mut self, msg: &RtmpMessage) {
        match parse_video_tag(&msg.payload, self.nalu_length_size) {
            Ok(VideoTag::Config(config)) => {
                self.nalu_length_size = Some(config.nalu_length_size);
                self.shared.emit(Ingest::VideoConfig(config));
            }
            Ok(VideoTag::Frame { keyframe, cts, annex_b }) => {
                if self.dropping && !keyframe {
                    return;
                }
                let frame = VideoFrame { annex_b, keyframe, dts_ms: msg.timestamp, pts_ms: i64::from(msg.timestamp) + i64::from(cts) };
                match self.shared.events.try_send(Ingest::Video(frame)) {
                    Ok(()) => self.dropping = false,
                    Err(TrySendError::Full(_)) => self.dropping = true,
                    Err(TrySendError::Disconnected(_)) => {}
                }
            }
            Ok(VideoTag::Unsupported(codec)) => {
                if !std::mem::replace(&mut self.told_video, true) {
                    self.shared.emit(Ingest::UnsupportedVideo(codec));
                }
            }
            // A damaged frame is left out; the next keyframe puts the picture right.
            Ok(VideoTag::EndOfSequence | VideoTag::Skip) | Err(_) => {}
        }
    }

    fn on_audio(&mut self, msg: &RtmpMessage) {
        match parse_audio_tag(&msg.payload) {
            Ok(AudioTag::Config(config)) => {
                self.shared.emit(Ingest::AudioConfig(config));
            }
            Ok(AudioTag::Frame(data)) if !data.is_empty() => {
                let _ = self.shared.events.try_send(Ingest::Audio(AudioFrame { data, ms: msg.timestamp }));
            }
            Ok(AudioTag::Unsupported(codec)) => {
                if !std::mem::replace(&mut self.told_audio, true) {
                    self.shared.emit(Ingest::UnsupportedAudio(codec));
                }
            }
            Ok(AudioTag::Frame(_)) | Err(_) => {}
        }
    }
}

/// Bytes nobody needs to guess (the handshake's S1).
fn fill_random(out: &mut [u8]) {
    let mut seed = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0x2545_F491_4F6C_DD1D, |d| d.as_nanos() as u64) | 1;
    for chunk in out.chunks_mut(8) {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let n = chunk.len();
        chunk.copy_from_slice(&seed.to_le_bytes()[..n]);
    }
}

// ------------------------------------------------------------------ Tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{Packet, TICKS_PER_SECOND};
    use crate::rtmp::{StreamClient, StreamConnectionState, StreamMeta, parse_rtmp_url};
    use std::sync::mpsc::{self, Receiver};
    use std::time::Instant;

    const SPS: &[u8] = &[0x67, 0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50];
    const PPS: &[u8] = &[0x68, 0xEB, 0xE3, 0xCB];

    fn record(sps: &[u8], pps: &[u8], length_size: u8) -> Vec<u8> {
        let mut r = vec![1, sps[1], sps[2], sps[3], 0xFC | (length_size - 1), 0xE1];
        r.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        r.extend_from_slice(sps);
        r.push(1);
        r.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        r.extend_from_slice(pps);
        r
    }

    #[test]
    fn an_avc_configuration_record_gives_annex_b_parameter_sets() {
        let config = parse_avc_config(&record(SPS, PPS, 4)).unwrap();
        assert_eq!(config.nalu_length_size, 4);
        assert_eq!((config.profile, config.level), (0x64, 0x1F));
        assert_eq!(config.sps, vec![SPS.to_vec()]);
        let mut expected = vec![0, 0, 0, 1];
        expected.extend_from_slice(SPS);
        expected.extend_from_slice(&[0, 0, 0, 1]);
        expected.extend_from_slice(PPS);
        assert_eq!(config.annex_b(), expected);
        assert_eq!(parse_avc_config(&record(SPS, PPS, 2)).unwrap().nalu_length_size, 2);
    }

    #[test]
    fn a_broken_avc_configuration_record_is_refused() {
        let good = record(SPS, PPS, 4);
        for cut in [0, 3, 6, 9, good.len() - 1] {
            assert!(parse_avc_config(&good[..cut]).is_err(), "cut at {cut}");
        }
        let mut version = good.clone();
        version[0] = 2;
        assert!(parse_avc_config(&version).is_err());
        let mut three = good.clone();
        three[4] = 0xFE;
        assert!(parse_avc_config(&three).is_err(), "3-byte lengths");
        let mut no_pps = good[..8 + SPS.len()].to_vec();
        no_pps.push(0);
        assert!(parse_avc_config(&no_pps).is_err());
    }

    #[test]
    fn length_prefixed_nal_units_become_annex_b() {
        let avcc = [0, 0, 0, 3, 0x65, 0xAA, 0xBB, 0, 0, 0, 2, 0x06, 0x01];
        assert_eq!(avcc_to_annex_b(&avcc, 4).unwrap(), vec![0, 0, 0, 1, 0x65, 0xAA, 0xBB, 0, 0, 0, 1, 0x06, 0x01]);
        assert_eq!(avcc_to_annex_b(&[0, 2, 0x41, 0x9A], 2).unwrap(), vec![0, 0, 0, 1, 0x41, 0x9A]);
        assert_eq!(avcc_to_annex_b(&[1, 0x41], 1).unwrap(), vec![0, 0, 0, 1, 0x41]);
        assert!(avcc_to_annex_b(&avcc[..6], 4).is_err(), "a cut-off unit");
        assert!(avcc_to_annex_b(&[0, 0, 0], 4).is_err(), "a cut-off length");
        assert!(avcc_to_annex_b(&avcc, 3).is_err());
        assert_eq!(avcc_to_annex_b(&[], 4).unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn video_tags_are_told_apart() {
        let mut seq = vec![0x17, 0, 0, 0, 0];
        seq.extend(record(SPS, PPS, 4));
        assert!(matches!(parse_video_tag(&seq, None).unwrap(), VideoTag::Config(c) if c.nalu_length_size == 4));
        let key = [0x17, 1, 0, 0, 0x21, 0, 0, 0, 2, 0x65, 0x88];
        assert_eq!(parse_video_tag(&key, Some(4)).unwrap(), VideoTag::Frame { keyframe: true, cts: 0x21, annex_b: vec![0, 0, 0, 1, 0x65, 0x88] });
        let inter = [0x27, 1, 0xFF, 0xFF, 0xFE, 0, 0, 0, 1, 0x41];
        assert!(matches!(parse_video_tag(&inter, Some(4)).unwrap(), VideoTag::Frame { keyframe: false, cts: -2, .. }));
        assert!(parse_video_tag(&inter, None).is_err(), "a frame before its configuration");
        assert_eq!(parse_video_tag(&[0x1C, 0, 0, 0, 0], None).unwrap(), VideoTag::Unsupported("HEVC".into()));
        let mut enhanced = vec![0x90];
        enhanced.extend_from_slice(b"hvc1");
        assert_eq!(parse_video_tag(&enhanced, None).unwrap(), VideoTag::Unsupported("HEVC".into()));
        assert_eq!(parse_video_tag(&[0x17, 2, 0, 0, 0], Some(4)).unwrap(), VideoTag::EndOfSequence);
        assert_eq!(parse_video_tag(&[0x57, 0], None).unwrap(), VideoTag::Skip);
        assert!(parse_video_tag(&[], None).is_err());
        assert!(parse_video_tag(&[0x17, 1], Some(4)).is_err());
    }

    #[test]
    fn audio_specific_configs_are_read() {
        let stereo48 = parse_audio_specific_config(&[0x11, 0x90]).unwrap();
        assert_eq!((stereo48.object_type, stereo48.sample_rate, stereo48.channels), (2, 48_000, 2));
        let mono44 = parse_audio_specific_config(&[0x12, 0x08]).unwrap();
        assert_eq!((mono44.object_type, mono44.sample_rate, mono44.channels), (2, 44_100, 1));
        assert_eq!(mono44.raw, vec![0x12, 0x08]);
        assert!(parse_audio_specific_config(&[]).is_err());
        assert!(parse_audio_specific_config(&[0x11]).is_err(), "cut off");
        assert!(parse_audio_specific_config(&[0x16, 0x90]).is_err(), "sample rate index 13");
        assert!(parse_audio_specific_config(&[0x11, 0x80]).is_err(), "channels from a PCE");
        assert!(parse_audio_specific_config(&[0x07, 0x90]).is_err(), "object type 0");
    }

    #[test]
    fn audio_tags_are_told_apart() {
        assert!(matches!(parse_audio_tag(&[0xAF, 0, 0x11, 0x90]).unwrap(), AudioTag::Config(c) if c.sample_rate == 48_000));
        assert_eq!(parse_audio_tag(&[0xAF, 1, 0x21, 0x10]).unwrap(), AudioTag::Frame(vec![0x21, 0x10]));
        assert_eq!(parse_audio_tag(&[0x2F, 0xFF]).unwrap(), AudioTag::Unsupported("MP3".into()));
        assert!(parse_audio_tag(&[0xAF]).is_err());
        assert!(parse_audio_tag(&[0xAF, 7]).is_err());
    }

    #[test]
    fn the_stream_key_is_matched_from_either_field() {
        assert!(key_matches("live", "mirror", "mirror"));
        assert!(key_matches("live", "mirror?token=1", "mirror"));
        assert!(key_matches("live/mirror", "", "mirror"), "the key in the URL's path");
        assert!(!key_matches("live", "Mirror", "mirror"));
        assert!(!key_matches("live", "", "mirror"));
        assert!(!key_matches("live", "mirro", "mirror"));
        assert!(!key_matches("live", "", ""), "an empty key accepts nothing");
    }

    // ---------------------------------------------------------------- over TCP

    fn server(key: &str) -> (RtmpIngestServer, Receiver<Ingest>) {
        let (tx, rx) = mpsc::sync_channel(EVENT_QUEUE);
        let server = RtmpIngestServer::start("127.0.0.1:0".parse().unwrap(), key, tx).unwrap();
        (server, rx)
    }

    fn meta(has_audio: bool) -> StreamMeta {
        StreamMeta { width: 640, height: 360, fps: 30, video_kbps: 1000, audio_kbps: 128, has_audio }
    }

    fn wait_state(client: &StreamClient, what: impl Fn(&StreamConnectionState) -> bool) -> StreamConnectionState {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let state = client.status().state;
            if what(&state) || Instant::now() > deadline {
                return state;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn next_event(rx: &Receiver<Ingest>, what: impl Fn(&Ingest) -> bool) -> Ingest {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let event = rx.recv_timeout(left).expect("the expected event did not come");
            if what(&event) {
                return event;
            }
        }
    }

    fn annex_b(nalus: &[&[u8]]) -> Vec<u8> {
        nalus.iter().flat_map(|n| [&[0u8, 0, 0, 1][..], n].concat()).collect()
    }

    /// LiVox's own RTMP client publishes to the server: handshake, connect, createStream and
    /// publish succeed, and the metadata, the AVC configuration, the frames and the AAC audio come
    /// out as events, the NAL units back in Annex B form.
    #[test]
    fn livox_own_client_publishes_to_the_server() {
        let (server, rx) = server("mirror");
        let port = server.local_addr().port();
        let target = parse_rtmp_url(&format!("rtmp://127.0.0.1:{port}/live"), "mirror").unwrap();
        let (client, mut sink) = StreamClient::start(target, meta(true), false, None);
        assert_eq!(wait_state(&client, |s| *s == StreamConnectionState::Live), StreamConnectionState::Live);
        assert!(matches!(next_event(&rx, |e| matches!(e, Ingest::Started { .. })), Ingest::Started { peer, .. } if peer.ip().is_loopback()));
        assert!(server.publishing());

        sink.push_audio_codec_data(vec![0x12, 0x08]);
        let idr: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x33];
        let p: &[u8] = &[0x41, 0x9A, 0x02];
        sink.push_video(Packet { data: annex_b(&[SPS, PPS, idr]).into(), time: 0, duration: TICKS_PER_SECOND / 30, key: true });
        sink.push_video(Packet { data: annex_b(&[p]).into(), time: TICKS_PER_SECOND / 30, duration: TICKS_PER_SECOND / 30, key: false });
        sink.push_audio(Packet { data: vec![0x21u8, 0x10, 0x04].into(), time: TICKS_PER_SECOND / 10, duration: 0, key: true });

        assert_eq!(next_event(&rx, |e| matches!(e, Ingest::Metadata { .. })), Ingest::Metadata { width: 640, height: 360, fps: 30.0 });
        let Ingest::VideoConfig(config) = next_event(&rx, |e| matches!(e, Ingest::VideoConfig(_))) else { unreachable!() };
        assert_eq!((config.sps, config.pps), (vec![SPS.to_vec()], vec![PPS.to_vec()]));
        let Ingest::AudioConfig(aac) = next_event(&rx, |e| matches!(e, Ingest::AudioConfig(_))) else { unreachable!() };
        assert_eq!((aac.sample_rate, aac.channels), (44_100, 1));
        let Ingest::Video(key) = next_event(&rx, |e| matches!(e, Ingest::Video(_))) else { unreachable!() };
        assert!(key.keyframe);
        assert_eq!(key.annex_b, annex_b(&[idr]), "parameter sets go in the configuration, not the frame");
        let Ingest::Video(next) = next_event(&rx, |e| matches!(e, Ingest::Video(_))) else { unreachable!() };
        assert_eq!((next.keyframe, next.dts_ms, next.annex_b), (false, 33, annex_b(&[p])));
        assert_eq!(next_event(&rx, |e| matches!(e, Ingest::Audio(_))), Ingest::Audio(AudioFrame { data: vec![0x21, 0x10, 0x04], ms: 100 }));

        client.stop();
        assert_eq!(next_event(&rx, |e| matches!(e, Ingest::Ended(_))), Ingest::Ended(None), "FCUnpublish ends it cleanly");
        drop(server);
    }

    #[test]
    fn a_wrong_stream_key_is_refused_with_bad_name() {
        let (server, rx) = server("secret");
        let port = server.local_addr().port();
        let target = parse_rtmp_url(&format!("rtmp://127.0.0.1:{port}/live"), "guess").unwrap();
        let (client, _sink) = StreamClient::start(target, meta(false), false, None);
        let state = wait_state(&client, |s| matches!(s, StreamConnectionState::Failed(_)));
        assert!(matches!(&state, StreamConnectionState::Failed(why) if why.contains("BadName")), "{state:?}");
        assert!(matches!(next_event(&rx, |e| matches!(e, Ingest::Rejected(_))), Ingest::Rejected(why) if why.contains("wrong stream key")));
        assert!(!server.publishing());
    }

    #[test]
    fn the_key_may_be_part_of_the_url() {
        let (server, rx) = server("k3y");
        let port = server.local_addr().port();
        // One field for the whole URL: app "live/k3y"; the client still names a stream, the key.
        let target = parse_rtmp_url(&format!("rtmp://127.0.0.1:{port}/live/k3y"), "k3y").unwrap();
        let (client, _sink) = StreamClient::start(target, meta(false), false, None);
        assert_eq!(wait_state(&client, |s| *s == StreamConnectionState::Live), StreamConnectionState::Live);
        next_event(&rx, |e| matches!(e, Ingest::Started { .. }));
    }

    #[test]
    fn one_phone_publishes_at_a_time() {
        let (server, rx) = server("mirror");
        let url = format!("rtmp://127.0.0.1:{}/live", server.local_addr().port());
        let (first, _a) = StreamClient::start(parse_rtmp_url(&url, "mirror").unwrap(), meta(false), false, None);
        assert_eq!(wait_state(&first, |s| *s == StreamConnectionState::Live), StreamConnectionState::Live);
        let (second, _b) = StreamClient::start(parse_rtmp_url(&url, "mirror").unwrap(), meta(false), false, None);
        let state = wait_state(&second, |s| matches!(s, StreamConnectionState::Failed(_)));
        assert!(matches!(state, StreamConnectionState::Failed(_)), "{state:?}");
        assert!(matches!(next_event(&rx, |e| matches!(e, Ingest::Rejected(_))), Ingest::Rejected(why) if why.contains("already")));
        assert_eq!(first.status().state, StreamConnectionState::Live, "the first goes on");
        drop(first);
        drop(server);
    }

    /// A publisher written by hand, for what LiVox's client never sends.
    struct Raw {
        s: TcpStream,
        reader: ChunkReader,
        chunk: usize,
    }

    impl Raw {
        fn connect(addr: SocketAddr) -> Self {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut c0c1 = vec![3u8];
            c0c1.extend(std::iter::repeat_n(7u8, HANDSHAKE_SIZE));
            s.write_all(&c0c1).unwrap();
            let mut s0s1s2 = vec![0u8; 1 + 2 * HANDSHAKE_SIZE];
            s.read_exact(&mut s0s1s2).unwrap();
            assert_eq!(s0s1s2[0], 3);
            assert_eq!(&s0s1s2[1 + HANDSHAKE_SIZE..], &c0c1[1..], "S2 echoes C1");
            s.write_all(&s0s1s2[1..1 + HANDSHAKE_SIZE]).unwrap();
            Self { s, reader: ChunkReader::new(), chunk: 128 }
        }

        /// One message, in chunks of the size last announced.
        fn send(&mut self, csid: u32, msg_type: u8, stream_id: u32, payload: &[u8]) {
            let mut out = Vec::new();
            write_basic_header(&mut out, 0, csid);
            out.extend_from_slice(&[0, 0, 0]);
            out.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
            out.push(msg_type);
            out.extend_from_slice(&stream_id.to_le_bytes());
            for (i, chunk) in payload.chunks(self.chunk).enumerate() {
                if i > 0 {
                    write_basic_header(&mut out, 3, csid);
                }
                out.extend_from_slice(chunk);
            }
            self.s.write_all(&out).unwrap();
            if msg_type == MSG_SET_CHUNK_SIZE {
                self.chunk = u32::from_be_bytes(payload[..4].try_into().unwrap()) as usize;
            }
        }

        fn command(&mut self, stream_id: u32, values: &[Amf0Value]) {
            self.send(3, MSG_CMD_AMF0, stream_id, &amf0_encode_command(values));
        }

        /// The next command from the server whose name is `name`.
        fn expect(&mut self, name: &str) -> Vec<Amf0Value> {
            let mut buf = [0u8; 8192];
            loop {
                while let Some(msg) = self.reader.next_message().unwrap() {
                    if msg.msg_type_id == MSG_CMD_AMF0 {
                        let values = amf0_decode_all(&msg.payload).unwrap();
                        if values.first().and_then(Amf0Value::as_str) == Some(name) {
                            return values;
                        }
                    }
                }
                let n = self.s.read(&mut buf).unwrap();
                assert!(n > 0, "closed while waiting for {name}");
                self.reader.feed(&buf[..n]);
            }
        }

        /// connect, createStream and publish with `key`: the code of the onStatus answer.
        fn publish(&mut self, key: &str) -> String {
            let connect = Amf0Value::Object(vec![("app".into(), Amf0Value::String("live".into())), ("flashVer".into(), Amf0Value::String("Larix/1.0".into()))]);
            self.command(0, &[Amf0Value::String("connect".into()), Amf0Value::Number(1.0), connect]);
            let result = self.expect("_result");
            assert_eq!(result[3].get("code").and_then(Amf0Value::as_str), Some("NetConnection.Connect.Success"));
            self.command(0, &[Amf0Value::String("FCPublish".into()), Amf0Value::Number(2.0), Amf0Value::Null, Amf0Value::String(key.into())]);
            assert_eq!(self.expect("_result")[1], Amf0Value::Number(2.0), "FCPublish answered, the connection kept");
            self.command(0, &[Amf0Value::String("createStream".into()), Amf0Value::Number(3.0), Amf0Value::Null]);
            let created = self.expect("_result");
            assert_eq!((&created[1], &created[3]), (&Amf0Value::Number(3.0), &Amf0Value::Number(1.0)), "stream id 1");
            self.command(1, &[Amf0Value::String("publish".into()), Amf0Value::Number(4.0), Amf0Value::Null, Amf0Value::String(key.into()), Amf0Value::String("live".into())]);
            let status = self.expect("onStatus");
            status[3].get("code").and_then(Amf0Value::as_str).unwrap().to_owned()
        }

        /// Whether the server hung up (rather than only staying quiet).
        fn closed(&mut self) -> bool {
            let mut rest = Vec::new();
            match self.s.read_to_end(&mut rest) {
                Ok(_) => true,
                Err(e) => !matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut),
            }
        }
    }

    #[test]
    fn a_hand_written_publisher_goes_through_connect_create_stream_and_publish() {
        let (server, rx) = server("mirror");
        let mut raw = Raw::connect(server.local_addr());
        assert_eq!(raw.publish("mirror"), "NetStream.Publish.Start");
        assert!(matches!(next_event(&rx, |e| matches!(e, Ingest::Started { .. })), Ingest::Started { encoder: Some(e), .. } if e == "Larix/1.0"));
        // Larger chunks, as phone apps set them, still read whole.
        raw.send(2, MSG_SET_CHUNK_SIZE, 0, &4096u32.to_be_bytes());
        let mut seq = vec![0x17, 0, 0, 0, 0];
        seq.extend(record(SPS, PPS, 4));
        raw.send(6, MSG_VIDEO, 1, &seq);
        let mut big = vec![0x17, 1, 0, 0, 0];
        let nalu: Vec<u8> = std::iter::once(0x65).chain((0..3000u32).map(|i| (i % 251) as u8 | 1)).collect();
        big.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
        big.extend_from_slice(&nalu);
        raw.send(6, MSG_VIDEO, 1, &big);
        next_event(&rx, |e| matches!(e, Ingest::VideoConfig(_)));
        let Ingest::Video(frame) = next_event(&rx, |e| matches!(e, Ingest::Video(_))) else { unreachable!() };
        assert_eq!(frame.annex_b, annex_b(&[&nalu]));
        raw.command(0, &[Amf0Value::String("deleteStream".into()), Amf0Value::Number(0.0), Amf0Value::Null, Amf0Value::Number(1.0)]);
        assert_eq!(next_event(&rx, |e| matches!(e, Ingest::Ended(_))), Ingest::Ended(None));
        assert!(!server.publishing());
    }

    #[test]
    fn a_hand_written_publisher_with_a_wrong_key_is_closed() {
        let (server, rx) = server("mirror");
        let mut raw = Raw::connect(server.local_addr());
        assert_eq!(raw.publish("nope"), "NetStream.Publish.BadName");
        assert!(raw.closed());
        next_event(&rx, |e| matches!(e, Ingest::Rejected(_)));
    }

    #[test]
    fn a_chunk_size_past_64_kb_closes_the_connection() {
        let (server, _rx) = server("mirror");
        let mut raw = Raw::connect(server.local_addr());
        raw.send(2, MSG_SET_CHUNK_SIZE, 0, &(1u32 << 20).to_be_bytes());
        assert!(raw.closed());
        // The server goes on taking phones.
        let mut again = Raw::connect(server.local_addr());
        assert_eq!(again.publish("mirror"), "NetStream.Publish.Start");
    }

    #[test]
    fn an_hevc_phone_is_told_to_switch_to_h264() {
        let (server, rx) = server("mirror");
        let mut raw = Raw::connect(server.local_addr());
        assert_eq!(raw.publish("mirror"), "NetStream.Publish.Start");
        raw.send(6, MSG_VIDEO, 1, &[0x1C, 0, 0, 0, 0]);
        let mut enhanced = vec![0x90];
        enhanced.extend_from_slice(b"hvc1");
        raw.send(6, MSG_VIDEO, 1, &enhanced);
        raw.send(4, MSG_AUDIO, 1, &[0x2F, 0xFF, 0xFB]);
        assert_eq!(next_event(&rx, |e| matches!(e, Ingest::UnsupportedVideo(_))), Ingest::UnsupportedVideo("HEVC".into()));
        assert_eq!(next_event(&rx, |e| matches!(e, Ingest::UnsupportedAudio(_))), Ingest::UnsupportedAudio("MP3".into()));
        assert!(rx.try_iter().all(|e| !matches!(e, Ingest::UnsupportedVideo(_))), "said once");
    }
}
