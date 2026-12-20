//! Hardware video encoder (H.264, or HEVC / AV1 for recordings) producing constant-frame-rate MP4.
//!
//! Windows Graphics Capture only delivers frames when the screen changes, so the capture side
//! (and the webcam, images and texts) just update the layers of the stage's compositor
//! (`compositor::Stage`). Like OBS's video thread, a producer thread composes the canvas and
//! converts it to NV12 at the output size every 1/fps of recording time and queues it; the
//! capture can change meanwhile (another scene) without the encoder noticing; the hardware encoder of the same GPU takes frames from the queue, and the
//! encoded packets are written to the MP4 (see `mf`). Pausing leaves the time out of the file
//! only (see `media::Outputs`), so the replay buffer goes on.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D11::{D3D11_QUERY_DESC, D3D11_QUERY_EVENT, ID3D11Device, ID3D11DeviceContext, ID3D11Query};
use windows::Win32::Media::MediaFoundation::IMFMediaType;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::core::BOOL;

use crate::i18n::tr;
use crate::media::{self, Clock, Muxer, Packet, Stream, TICKS_PER_SECOND};
use super::compositor::Stage;
use super::mf::{Aac, Converter, Media, Mp4, VideoEncoder, VideoEvent};
pub use super::mf::list_hardware_encoders_early;

/// Queued NV12 frames (200 ms at 60 fps, about 3 MB each at 1080p). If the encoder falls
/// further behind, the oldest queued frame is dropped and counted as lagged.
const FRAME_TEXTURES: usize = 12;
/// Frames kept out of reuse after the encoder takes them: it reads them on another GPU engine
/// and does not report when it is done.
const IN_FLIGHT: usize = 4;
/// How long stopping waits for the encoding threads: draining the encoder takes well under a
/// second.
const STOP_WAIT: Duration = Duration::from_secs(10);

pub struct EncoderSettings {
    /// The encoded size (the canvas is the stage's).
    pub output: (u32, u32),
    pub fps: u32,
    pub bitrate: u32,
    pub cbr: bool,
    pub keyframe_secs: u32,
    /// Audio tracks, each with its own AAC encoder: none without audio, one usually, up to four
    /// with multi-track recording.
    pub audio_tracks: usize,
    pub audio_bitrate: u32,
    /// The codec and the encoder (a stream needs H.264).
    pub video: crate::capture::VideoChoice,
}

/// COM pointer used from several threads; D3D11 devices are free-threaded and the
/// immediate context is multithread-protected (see `compositor::Compositor::new`).
#[derive(Clone)]
pub struct Com<T>(pub T);
unsafe impl<T> Send for Com<T> {}
unsafe impl<T> Sync for Com<T> {}

pub type Outputs = media::Outputs<Com<Mp4>>;
pub type PendingFile = media::PendingFile<Com<Mp4>>;

/// The MP4 writer of Media Foundation, for the shared outputs (`media`).
impl Muxer for Com<Mp4> {
    type Format = Com<IMFMediaType>;

    fn create(path: &Path, video: &Self::Format, audio: &[Self::Format], start: i64) -> Result<Self, String> {
        // Replays are saved from a thread of their own.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let audio: Vec<IMFMediaType> = audio.iter().map(|a| a.0.clone()).collect();
        Mp4::create(path, &video.0, &audio, start).map(Com).map_err(|e| e.to_string())
    }

    fn write(&self, stream: Stream, packet: &Packet) -> Result<(), String> {
        self.0.write(stream, packet).map_err(|e| e.to_string())
    }

    fn finish(self) -> Result<(), String> {
        self.0.finish().map_err(|e| e.to_string())
    }

    fn video_codec_data(format: &Self::Format) -> Option<Vec<u8>> {
        super::mf::video_codec_data(&format.0)
    }

    fn audio_codec_data(format: &Self::Format) -> Option<Vec<u8>> {
        super::mf::audio_codec_data(&format.0)
    }
}

/// The picture being recorded: the stage's canvas, and its conversion to NV12.
struct Canvas {
    stage: Arc<Stage>,
    context: Com<ID3D11DeviceContext>,
    converter: Com<Converter>,
    /// Signals when the GPU has finished a conversion.
    converted: Com<ID3D11Query>,
}

impl Canvas {
    /// Composes the canvas (if anything changed), converts it into NV12 frame `slot` and waits
    /// until the GPU has done it: the
    /// hardware encoder reads the frame on another GPU engine, without waiting for this
    /// context, so handing it over earlier showed up as half-drawn frames. A GPU that cannot
    /// convert fails the recording: its frames would be empty (green).
    fn snapshot(&self, slot: usize) -> windows::core::Result<()> {
        let ctx = &self.context.0;
        unsafe {
            self.stage.compose_then(|| -> windows::core::Result<()> {
                self.converter.0.convert(slot)?;
                ctx.End(&self.converted.0);
                ctx.Flush();
                Ok(())
            })??;
            for _ in 0..50 {
                let mut done = BOOL(0);
                let data = Some((&raw mut done).cast());
                if ctx.GetData(&self.converted.0, data, size_of::<BOOL>() as u32, 0).is_ok() && done.as_bool() {
                    break;
                }
                thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(())
    }
}

struct Inner {
    canvas: Canvas,
    clock: Arc<Clock>,
    /// Set when the encoder is running; the clock starts then.
    started: Arc<AtomicBool>,
    /// Frames handed to the encoder.
    encoded: AtomicU64,
    /// Frame slots skipped because the machine or the encoder fell behind real time.
    lagged: AtomicU64,
    stop: AtomicBool,
    fps: u64,
    queue: Mutex<FrameQueue>,
    queued: Condvar,
    output: Arc<Mutex<Outputs>>,
}

pub struct Encoder {
    inner: Arc<Inner>,
    /// The mixer's blocks, one per track, with where they start in the mixer's PCM.
    audio_tx: Option<Sender<(u64, Vec<Vec<u8>>)>>,
    threads: Vec<JoinHandle<()>>,
    /// Name of the H.264 encoder in use, for diagnostics.
    encoder_name: String,
    /// Dropped last, after everything that uses Media Foundation.
    _media: Media,
}

impl Encoder {
    /// Creates the encoder of the `stage`'s canvas and starts `clock` (setting `started`); from
    /// then on the clock drives both video and audio.
    pub fn new(
        stage: Arc<Stage>,
        s: EncoderSettings,
        clock: Arc<Clock>,
        started: Arc<AtomicBool>,
        outputs: Arc<Mutex<Outputs>>,
    ) -> Result<Self, String> {
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let media = Media::start().map_err(|e| e.to_string())?;
        Self::create(stage, s, clock, started, outputs, media)
    }

    fn create(
        stage: Arc<Stage>,
        s: EncoderSettings,
        clock: Arc<Clock>,
        started: Arc<AtomicBool>,
        outputs: Arc<Mutex<Outputs>>,
        media: Media,
    ) -> Result<Self, String> {
        let device = &stage.device.clone();
        let fps = s.fps.max(1);
        let codec = s.video.codec;
        let h264 = VideoEncoder::new(device, codec, &s.video.encoder, s.output, fps, s.bitrate, s.cbr, s.keyframe_secs)
            .map_err(|e| tr!("no se pudo iniciar el codificador {}: {}", "could not start the {} encoder: {}", codec.label(), e))?;
        let encoder_name = h264.name.clone();
        // FLV over RTMP carries H.264 only: an HEVC or AV1 session feeds no stream.
        outputs.lock().unwrap().set_streamable(codec.streamable());
        let aacs = (0..s.audio_tracks.min(crate::audio::TRACKS)).map(|_| Aac::new(s.audio_bitrate).map_err(|e| e.to_string())).collect::<Result<Vec<_>, _>>()?;
        let audio_formats = aacs.iter().map(|aac| aac.output_type().map(Com).map_err(|e| e.to_string())).collect::<Result<Vec<_>, _>>()?;
        outputs.lock().unwrap().set_audio_formats(audio_formats);
        let canvas = create_canvas(device, stage, s.output).map_err(|e| e.to_string())?;
        let inner = Arc::new(Inner {
            canvas,
            clock,
            started,
            encoded: AtomicU64::new(0),
            lagged: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            fps: fps as u64,
            queue: Mutex::new(FrameQueue::default()),
            queued: Condvar::new(),
            output: outputs,
        });

        let mut threads: Vec<JoinHandle<()>> = Vec::new();
        // A thread that cannot be started stops those already running, which would otherwise
        // hold the hardware encoder and the GPU device for good.
        let spawn = |threads: &mut Vec<JoinHandle<()>>, name: &str, work: Box<dyn FnOnce() + Send>| {
            match thread::Builder::new().name(name.into()).spawn(work) {
                Ok(t) => {
                    threads.push(t);
                    Ok(())
                }
                Err(e) => {
                    inner.stop.store(true, Ordering::Release);
                    inner.queued.notify_all();
                    for t in threads.drain(..) {
                        let _ = t.join();
                    }
                    Err(e.to_string())
                }
            }
        };
        let h264 = Com(h264);
        spawn(&mut threads, "video-encoder", Box::new({
            let inner = inner.clone();
            move || encode_video(&inner, h264)
        }))?;
        spawn(&mut threads, "video-frames", Box::new({
            let inner = inner.clone();
            move || produce_frames(&inner)
        }))?;
        let (audio_tx, audio_rx) = mpsc::channel();
        let has_audio = !aacs.is_empty();
        if has_audio {
            let aacs = Com(aacs);
            spawn(&mut threads, "audio-encoder", Box::new({
                let inner = inner.clone();
                move || encode_audio(&inner, aacs, audio_rx)
            }))?;
        }

        Ok(Self {
            inner,
            audio_tx: has_audio.then_some(audio_tx),
            threads,
            encoder_name,
            _media: media,
        })
    }

    pub fn name(&self) -> &str {
        &self.encoder_name
    }

    /// The mixer's PCM, a block per track (Track 1 first), starting `at` frames (samples per
    /// channel) into the mixer's PCM: its time on the clock. An encoder that joined a running
    /// session (the vertical canvas's) gets its first block well past 0, and its sound is timed
    /// with its picture from there.
    pub fn push_audio(&self, at: u64, pcm: Vec<Vec<u8>>) {
        if let Some(tx) = &self.audio_tx {
            let _ = tx.send((at, pcm));
        }
    }

    /// (frames encoded, frame slots skipped because the machine fell behind).
    pub fn stats(&self) -> (u64, u64) {
        (self.inner.encoded.load(Ordering::Relaxed), self.inner.lagged.load(Ordering::Relaxed))
    }

    /// Ends both streams; what was being recorded still has to be finished.
    pub fn finish(mut self) -> Option<PendingFile> {
        self.stop_threads();
        self.inner.output.lock().unwrap().take_file()
    }

    fn stop_threads(&mut self) {
        self.audio_tx = None;
        self.inner.stop.store(true, Ordering::Release);
        self.inner.queued.notify_all();
        // A hardware encoder that stops answering (a hung driver) would keep its thread waiting
        // for good, and with it the end of the recording and LiVox's exit. After a while it is
        // left behind, and the file is finished with what was written.
        let deadline = Instant::now() + STOP_WAIT;
        while self.threads.iter().any(|t| !t.is_finished()) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        for t in self.threads.drain(..).filter(JoinHandle::is_finished) {
            let _ = t.join();
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        if !self.threads.is_empty() {
            self.stop_threads();
            if let Some(file) = self.inner.output.lock().unwrap().take_file() {
                let _ = file.finish();
            }
        }
    }
}

fn create_canvas(device: &ID3D11Device, stage: Arc<Stage>, output: (u32, u32)) -> windows::core::Result<Canvas> {
    let mut converted = None;
    unsafe { device.CreateQuery(&D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 }, Some(&mut converted))? };
    let converter = {
        let comp = stage.lock();
        Converter::new(device, comp.canvas(), stage.size, output, FRAME_TEXTURES)?
    };
    Ok(Canvas {
        stage,
        context: Com(unsafe { device.GetImmediateContext()? }),
        converter: Com(converter),
        converted: Com(converted.expect("CreateQuery returned no query")),
    })
}

/// The video thread: every 1/fps of recording time, converts the canvas into the queue.
fn produce_frames(inner: &Inner) {
    let fps = inner.fps;
    let mut n = 0u64;
    let mut first = true;
    while !inner.stop.load(Ordering::Acquire) {
        let now = inner.clock.elapsed();
        let due = Duration::from_nanos(n * 1_000_000_000 / fps);
        if !inner.started.load(Ordering::Acquire) || now < due {
            thread::sleep(due.saturating_sub(now).clamp(Duration::from_millis(1), Duration::from_millis(5)));
            continue;
        }
        // Descheduled for more than a frame: skip ahead rather than drift from real time. An
        // encoder joining a running clock starts at its frame: the time before is not lag.
        let current = (now.as_nanos() * fps as u128 / 1_000_000_000) as u64;
        if current > n + 1 {
            if !first {
                inner.lagged.fetch_add(current - n, Ordering::Relaxed);
            }
            n = current;
        }
        first = false;
        let (slot, dropped) = inner.queue.lock().unwrap().free_slot();
        inner.lagged.fetch_add(dropped, Ordering::Relaxed);
        if let Err(e) = inner.canvas.snapshot(slot) {
            let what = tr!("la GPU no pudo convertir la imagen", "the GPU could not convert the picture");
            inner.output.lock().unwrap().record_error(format!("{what}: {e}"));
            break;
        }
        inner.queue.lock().unwrap().frames.push_back((n, slot));
        inner.queued.notify_one();
        n += 1;
    }
    inner.queued.notify_all();
}

/// Frames waiting for the encoder, and which NV12 slot each one is in.
#[derive(Default)]
struct FrameQueue {
    /// (frame number, NV12 slot), oldest first.
    frames: VecDeque<(u64, usize)>,
    /// Slots of the last `IN_FLIGHT` frames the encoder took: it may still be reading them.
    taken: VecDeque<usize>,
    next: usize,
}

impl FrameQueue {
    /// A slot no queued or in-flight frame uses, dropping the oldest queued frames if the encoder
    /// is that far behind; also how many were dropped. At most `FRAME_TEXTURES - IN_FLIGHT - 1`
    /// frames stay queued, so with the in-flight ones a slot is always free.
    fn free_slot(&mut self) -> (usize, u64) {
        let mut dropped = 0;
        while self.frames.len() >= FRAME_TEXTURES - IN_FLIGHT {
            self.frames.pop_front();
            dropped += 1;
        }
        loop {
            let slot = self.next;
            self.next = (slot + 1) % FRAME_TEXTURES;
            if !self.taken.contains(&slot) && !self.frames.iter().any(|&(_, s)| s == slot) {
                return (slot, dropped);
            }
        }
    }

    /// The oldest queued frame, for the encoder.
    fn take(&mut self) -> Option<(u64, usize)> {
        let frame = self.frames.pop_front()?;
        self.taken.push_back(frame.1);
        if self.taken.len() > IN_FLIGHT {
            self.taken.pop_front();
        }
        Some(frame)
    }
}

/// The next queued frame; once stopped and empty, `None`.
fn next_frame(inner: &Inner) -> Option<(u64, usize)> {
    let mut queue = inner.queue.lock().unwrap();
    loop {
        if let Some(frame) = queue.take() {
            return Some(frame);
        }
        if inner.stop.load(Ordering::Acquire) {
            return None;
        }
        queue = inner.queued.wait_timeout(queue, Duration::from_millis(20)).unwrap().0;
    }
}

/// Feeds queued frames to the hardware encoder and passes its packets on.
fn encode_video(inner: &Inner, h264: Com<VideoEncoder>) {
    let h264 = h264.0;
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    // Time starts now, so encoder start-up is not counted as lag; an encoder joining a session
    // whose clock already runs (the vertical canvas's) keeps it, or the others' timestamps would
    // jump back. Of two starting together, only one starts it.
    inner.clock.start_once(&inner.started);
    let fps = inner.fps as i64;
    let mut draining = false;
    loop {
        let event = match h264.next_event() {
            Ok(event) => event,
            Err(e) => {
                inner.output.lock().unwrap().record_error(e.to_string());
                break;
            }
        };
        match event {
            VideoEvent::NeedInput if !draining => match next_frame(inner) {
                Some((n, slot)) => {
                    if inner.output.lock().unwrap().take_keyframe_request() {
                        h264.force_keyframe();
                    }
                    let texture = inner.canvas.converter.0.texture(slot);
                    // The encoder would not ask again: stop, keeping what was encoded.
                    if let Err(e) = h264.push(texture, n as i64 * TICKS_PER_SECOND / fps, TICKS_PER_SECOND / fps) {
                        inner.output.lock().unwrap().record_error(e.to_string());
                        break;
                    }
                    inner.encoded.fetch_add(1, Ordering::Relaxed);
                }
                None => {
                    draining = true;
                    if h264.drain().is_err() {
                        break;
                    }
                }
            },
            VideoEvent::HaveOutput => match h264.pull() {
                Ok(Some(packet)) => inner.output.lock().unwrap().video(packet, || h264.output_type().map(Com).map_err(|e| e.to_string())),
                Ok(None) => {}
                // Asking again would fail the same way, forever on the software encoder.
                Err(e) => {
                    inner.output.lock().unwrap().record_error(e.to_string());
                    break;
                }
            },
            VideoEvent::Drained => break,
            _ => {}
        }
    }
}

/// Encodes the mixer's PCM to AAC, each track with its own encoder, until the encoder is
/// finished. The tracks of a block are encoded together, so they reach the file in step.
fn encode_audio(inner: &Inner, aacs: Com<Vec<Aac>>, rx: Receiver<(u64, Vec<Vec<u8>>)>) {
    let mut aacs = aacs.0;
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    for (at, blocks) in rx {
        for (track, (aac, pcm)) in aacs.iter_mut().zip(&blocks).enumerate() {
            aac.seek(at);
            match aac.encode(pcm) {
                Ok(packets) => inner.output.lock().unwrap().audio(track, packets),
                Err(e) => {
                    inner.output.lock().unwrap().record_error(e.to_string());
                }
            }
        }
    }
    for (track, aac) in aacs.iter_mut().enumerate() {
        if let Ok(packets) = aac.drain() {
            inner.output.lock().unwrap().audio(track, packets);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slot_is_never_reused_while_queued_or_in_flight() {
        // The encoder falls behind for 20 frames (the queue fills and drops), then catches up.
        let mut queue = FrameQueue::default();
        let mut taken: Vec<usize> = Vec::new();
        for n in 0..2000u64 {
            let (slot, _) = queue.free_slot();
            assert!(!queue.frames.iter().any(|&(_, s)| s == slot), "frame {n}: slot {slot} is queued");
            let in_flight = &taken[taken.len().saturating_sub(IN_FLIGHT)..];
            assert!(!in_flight.contains(&slot), "frame {n}: slot {slot} is still being read");
            queue.frames.push_back((n, slot));
            for _ in 0..if n / 20 % 2 == 0 { 0 } else { 1 + n % 2 } {
                if let Some((_, s)) = queue.take() {
                    taken.push(s);
                }
            }
        }
    }
}
