//! What every platform's encoder shares: the recording clock, encoded packets, and where they
//! go (the recording file and the replay buffer). The platform supplies the `Muxer` that
//! writes MP4 files.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::i18n::tr;

/// Packet times are in 100 ns units, like Media Foundation's.
pub const TICKS_PER_SECOND: i64 = 10_000_000;

/// One encoded video frame or block of audio.
#[derive(Clone, Debug)]
pub struct Packet {
    /// Shared, so the replay buffer is copied without copying what was encoded.
    pub data: Arc<[u8]>,
    /// 100 ns units since the recording clock started.
    pub time: i64,
    pub duration: i64,
    /// A video keyframe (playback can start here); always true for audio.
    pub key: bool,
}

/// Which stream of a file a packet belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    Video,
    /// An audio track, from 0 (Track 1, the stream's and the one players play).
    Audio(usize),
}

/// Writes already encoded packets into an MP4 file.
pub trait Muxer: Sized + Send {
    /// How an encoded stream is described to the muxer (codec, size, codec data...).
    type Format: Clone + Send;

    /// Creates the file with a video stream and one stream per `audio` track (none to four);
    /// packet times are shifted so it starts at `start` (a video keyframe).
    fn create(path: &Path, video: &Self::Format, audio: &[Self::Format], start: i64) -> Result<Self, String>;
    /// Writes a packet; audio from before the file's start is skipped.
    fn write(&self, stream: Stream, packet: &Packet) -> Result<(), String>;
    fn finish(self) -> Result<(), String>;

    fn video_codec_data(_format: &Self::Format) -> Option<Vec<u8>> {
        None
    }

    fn audio_codec_data(_format: &Self::Format) -> Option<Vec<u8>> {
        None
    }
}

/// The encoding clock: video and audio times are taken from it. It never pauses: pausing the
/// recording takes the time out of the file only (`Outputs::set_file_paused`), so the replay
/// buffer goes on.
pub struct Clock(Mutex<ClockState>);

struct ClockState {
    start: Instant,
    /// The time last read, and the time the computer slept since the start.
    last: Duration,
    asleep: Duration,
    /// How far tests moved the clock on: an `Instant` can't go back before the computer started.
    #[cfg(test)]
    ahead: Duration,
}

impl ClockState {
    fn new() -> Self {
        Self {
            start: Instant::now(),
            last: Duration::ZERO,
            asleep: Duration::ZERO,
            #[cfg(test)]
            ahead: Duration::ZERO,
        }
    }

    fn now(&self) -> Duration {
        let now = self.start.elapsed();
        #[cfg(test)]
        let now = now + self.ahead;
        now.saturating_sub(self.asleep)
    }
}

/// A jump of the clock at least this long is the computer having slept, and is left out: the
/// encoder and the mixer read the clock every few milliseconds while it is awake. Windows' clock
/// counts the time asleep, and making up for it filled the recording with hours of silence and
/// allocated them at once; Linux's clock already stops.
const SLEEP_GAP: Duration = Duration::from_secs(5);

impl Clock {
    pub fn new() -> Self {
        Self(Mutex::new(ClockState::new()))
    }

    #[cfg_attr(windows, allow(dead_code))]
    pub fn restart(&self) {
        *self.0.lock().unwrap() = ClockState::new();
    }

    /// Restarts the clock and sets `started`, unless `started` is set already: of two encoders
    /// starting together (the main canvas's and the vertical one's), only one restarts it, and
    /// whoever sees `started` set reads the restarted clock. True if this call restarted it.
    pub fn start_once(&self, started: &AtomicBool) -> bool {
        let mut clock = self.0.lock().unwrap();
        if started.load(Ordering::Acquire) {
            return false;
        }
        *clock = ClockState::new();
        started.store(true, Ordering::Release);
        true
    }

    /// Time since the last restart, sleeps of the computer left out.
    pub fn elapsed(&self) -> Duration {
        let mut clock = self.0.lock().unwrap();
        let now = clock.now();
        if now >= clock.last + SLEEP_GAP {
            let asleep = now - clock.last;
            clock.asleep += asleep;
        } else {
            clock.last = clock.last.max(now);
        }
        clock.last
    }

    /// Moves the clock on by `by`, as time passing (or the computer sleeping) would.
    #[cfg(test)]
    pub fn move_on(&self, by: Duration) {
        self.0.lock().unwrap().ahead += by;
    }
}

/// Where encoded packets go: the recording file and the replay buffer, each optional. Shared
/// with the app, which turns them on and off while the encoder runs.
pub struct Outputs<M: Muxer> {
    /// The recording asked for, and its file once a keyframe has arrived.
    path: Option<PathBuf>,
    file: Option<Paced<M>>,
    /// Audio not yet in the file, with its track: from the last second, or since the recording
    /// was asked for.
    pending_audio: VecDeque<(usize, Packet)>,
    replay: Option<Ring>,
    /// The live stream targets, by id (0 the primary one): every one is sent the same packets,
    /// shared rather than copied (one encode, several destinations).
    streams: Vec<(u64, crate::rtmp::StreamSink)>,
    /// Holds what goes to the streams for a while (anti stream-sniping), when set.
    delay: Option<DelayQueue>,
    video_format: Option<M::Format>,
    /// One per audio track, Track 1 first; only Track 1 is streamed (FLV has one audio track).
    audio_formats: Vec<M::Format>,
    /// The encoder should make its next frame a keyframe, for a recording to start on.
    keyframe_wanted: bool,
    /// Why the recording failed, and why the encoder did (which outlives the recording).
    error: Option<String>,
    encoder_error: Option<String>,
    /// While paused nothing reaches the file, which goes on at the first keyframe after (`resuming`),
    /// its times moved back by the pause; the replay buffer keeps everything.
    paused: bool,
    resuming: bool,
    /// Time taken out of the file by pauses, where the last pause began and ended (its video), the
    /// file's first time and the end of its last video packet (encoder times).
    skipped: i64,
    paused_from: i64,
    resumed_at: i64,
    file_start: i64,
    file_end: i64,
    /// The recording is cut into parts at most this long (100 ns units, pauses left out) or this
    /// big (bytes): `SplitMode::limits`.
    split_ticks: Option<i64>,
    split_bytes: Option<u64>,
    /// The part being written: its number (1 the first file), where it began (encoder time), the
    /// pause time taken out before it, and the bytes written to it.
    part: u32,
    part_start: i64,
    part_skipped: i64,
    part_bytes: u64,
    /// The part is full: the file moves on to the next part at the next keyframe, asked for.
    split_due: bool,
    /// Audio held while a split waits for its keyframe: what comes before the keyframe goes to the
    /// old part, the rest to the new one, so the parts join without a gap or an overlap.
    held_audio: VecDeque<(usize, Packet)>,
    /// The part before this one and where it ends (the keyframe the next began at): it still takes
    /// the audio of its last moments, which comes after their video.
    closing: Option<(PendingFile<M>, i64)>,
    /// Parts no longer written to, for the app to finish in the background (`take_done_parts`).
    done_parts: Vec<PendingFile<M>>,
    /// Whether the video can be streamed: FLV over RTMP carries H.264 only, so an encoder making
    /// HEVC or AV1 (for a recording) says so, and no stream target is fed from it.
    streamable: bool,
}

impl<M: Muxer> Default for Outputs<M> {
    fn default() -> Self {
        Self {
            path: None,
            file: None,
            pending_audio: VecDeque::new(),
            replay: None,
            streams: Vec::new(),
            delay: None,
            video_format: None,
            audio_formats: Vec::new(),
            keyframe_wanted: false,
            error: None,
            encoder_error: None,
            paused: false,
            resuming: false,
            skipped: 0,
            paused_from: 0,
            resumed_at: 0,
            file_start: 0,
            file_end: 0,
            split_ticks: None,
            split_bytes: None,
            part: 1,
            part_start: 0,
            part_skipped: 0,
            part_bytes: 0,
            split_due: false,
            held_audio: VecDeque::new(),
            closing: None,
            done_parts: Vec::new(),
            streamable: true,
        }
    }
}

impl<M: Muxer> Outputs<M> {
    /// Cuts recordings started from now on into parts (`SplitMode::limits`), or not.
    pub fn set_split(&mut self, mode: crate::config::SplitMode) {
        (self.split_ticks, self.split_bytes) = mode.limits();
    }

    /// Whether the encoder's video can go to a live stream (H.264); set by the encoder.
    pub fn set_streamable(&mut self, streamable: bool) {
        self.streamable = streamable;
        if !streamable {
            self.clear_streams();
        }
    }

    /// The file being written to: the latest part of a recording cut into parts.
    pub fn current_path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The number of the part being written (1 for a recording not cut).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn part(&self) -> u32 {
        self.part
    }

    /// The parts of the recording no longer written to: each must still be finished (which can
    /// take a moment, so not on the encoder's thread).
    pub fn take_done_parts(&mut self) -> Vec<PendingFile<M>> {
        std::mem::take(&mut self.done_parts)
    }

    /// Starts recording to `path` at the next keyframe, which is asked for right away.
    pub fn start_file(&mut self, path: PathBuf) {
        (self.path, self.file, self.keyframe_wanted) = (Some(path), None, true);
        (self.part, self.part_start, self.part_skipped, self.part_bytes, self.split_due) = (1, 0, 0, 0, false);
        self.held_audio.clear();
        if let Some((closing, _)) = self.closing.take() {
            self.done_parts.push(closing);
        }
        // A failed encoder makes no frame for it.
        self.error = self.encoder_error.clone();
        (self.paused, self.resuming, self.skipped, self.paused_from, self.resumed_at) = (false, false, 0, 0, 0);
    }

    /// Pauses or resumes the recording (not the replay buffer).
    pub fn set_file_paused(&mut self, paused: bool) {
        if self.path.is_none() || paused == self.paused {
            return;
        }
        self.paused = paused;
        if paused {
            // Paused again before the file went on: that resume is called off, or the keyframe
            // it waited for would take the first pause out a second time.
            self.paused_from = self.file_end;
            self.resuming = false;
            self.pending_audio.clear();
        } else {
            // The file goes on at a keyframe, asked for now; audio from then on waits for it.
            (self.resuming, self.keyframe_wanted) = (true, true);
            self.pending_audio.clear();
        }
    }

    pub fn file_paused(&self) -> bool {
        self.paused
    }

    /// How long the file is so far, pauses left out.
    pub fn recorded(&self) -> Duration {
        let ticks = if self.file.is_some() { self.file_end - self.file_start - self.skipped } else { 0 };
        Duration::from_nanos(ticks.max(0) as u64 * 100)
    }

    /// The recording asked for has failed (its file could not be created or written, or the
    /// encoder failed): it should be stopped, and finishing it reports why.
    pub fn failed(&self) -> bool {
        self.path.is_some() && self.error.is_some()
    }

    /// Stops recording; the returned file must still be finished (it can take a moment), with
    /// the parts before it not finished yet.
    pub fn take_file(&mut self) -> Option<PendingFile<M>> {
        // Audio held for a split that will not come now goes where it was going.
        for (track, audio) in std::mem::take(&mut self.held_audio) {
            self.write_file(Stream::Audio(track), &audio);
        }
        let path = self.path.take()?;
        (self.paused, self.resuming, self.split_due) = (false, false, false);
        let mut earlier = std::mem::take(&mut self.done_parts);
        earlier.extend(self.closing.take().map(|(part, _)| part));
        Some(PendingFile { path, file: self.file.take(), error: self.error.take(), earlier })
    }

    /// The part is full: from the keyframe at `at` the recording goes on in the next part (its
    /// path from the first one's: `name_part02.mp4`…). The audio held meanwhile is shared out
    /// at that keyframe; the old part takes what comes late of its last moments (`closing`).
    fn next_part(&mut self, at: i64) {
        let (Some(path), Some(video)) = (&self.path, &self.video_format) else { return };
        let next = part_path(path, self.part + 1);
        let file = match Paced::create(&next, video, &self.audio_formats, at - self.skipped) {
            Ok(file) => file,
            Err(e) => {
                // The recording goes on in the part it is in, rather than stopping.
                self.split_due = false;
                (self.split_ticks, self.split_bytes) = (None, None);
                self.error.get_or_insert(e);
                return;
            }
        };
        let old_path = std::mem::replace(self.path.as_mut().expect("checked"), next);
        let old = PendingFile { path: old_path, file: self.file.replace(file), error: None, earlier: Vec::new() };
        if let Some((closing, _)) = self.closing.replace((old, at)) {
            self.done_parts.push(closing);
        }
        (self.part, self.part_start, self.part_skipped, self.part_bytes, self.split_due) = (self.part + 1, at, self.skipped, 0, false);
        for (track, audio) in std::mem::take(&mut self.held_audio) {
            if audio.time < at {
                self.write_closing(Stream::Audio(track), &audio);
            } else {
                self.write_file(Stream::Audio(track), &audio);
            }
        }
    }

    /// Writes to the part before this one (audio of its last moments).
    fn write_closing(&mut self, stream: Stream, packet: &Packet) {
        let Some((part, _)) = &mut self.closing else { return };
        let Some(file) = &part.file else { return };
        if let Err(e) = write_shifted(file, stream, packet, self.skipped, self.paused_from, self.resumed_at) {
            part.error.get_or_insert(e);
        }
    }

    /// Whether the part being written has reached its length or size.
    fn part_full(&self) -> bool {
        let length = self.file_end - self.part_start - (self.skipped - self.part_skipped);
        // A millisecond of leeway: frame times are rounded (1/30 s is no whole number of ticks).
        self.split_ticks.is_some_and(|t| length + TICKS_PER_SECOND / 1000 >= t) || self.split_bytes.is_some_and(|b| self.part_bytes >= b)
    }

    /// Keeps the last `seconds` of encoded video and audio in memory, or stops doing so.
    pub fn set_replay(&mut self, seconds: Option<u32>) {
        self.replay = seconds.map(|s| Ring::new(s as i64 * TICKS_PER_SECOND));
    }

    /// Starts forwarding encoded packets to the stream target `id` (replacing one with that id),
    /// requesting a keyframe right away. A target joining a live already running gets the codec
    /// headers now, so it can start at the next keyframe.
    pub fn add_stream(&mut self, id: u64, mut sink: crate::rtmp::StreamSink) -> bool {
        // HEVC or AV1 in FLV would reach no viewer (and could upset the server).
        if !self.streamable {
            return false;
        }
        if let Some(video) = &self.video_format
            && let Some(data) = M::video_codec_data(video)
        {
            sink.push_video_codec_data(data);
        }
        if let Some(audio) = self.audio_formats.first()
            && let Some(data) = M::audio_codec_data(audio)
        {
            sink.push_audio_codec_data(data);
        }
        self.streams.retain(|(other, _)| *other != id);
        self.streams.push((id, sink));
        self.keyframe_wanted = true;
        true
    }

    /// Starts forwarding to the stream target `id` (`add_stream`), held `delay` seconds behind
    /// when it is the only one: the delay went with the last target that left (`remove_stream`),
    /// and is set again for a target retried after. One joining others keeps the delay they have.
    pub fn join_stream(&mut self, id: u64, sink: crate::rtmp::StreamSink, delay: Option<u32>) -> bool {
        if self.streams.iter().all(|(other, _)| *other == id) {
            self.set_stream_delay(delay);
        }
        self.add_stream(id, sink)
    }

    /// Stops forwarding to the stream target `id`; the others go on.
    pub fn remove_stream(&mut self, id: u64) {
        self.streams.retain(|(other, _)| *other != id);
        if self.streams.is_empty() {
            self.delay = None;
        }
    }

    /// Stops forwarding to every stream target, and drops what the delay still held.
    pub fn clear_streams(&mut self) {
        self.streams.clear();
        self.delay = None;
    }

    /// How many audio tracks the encoder makes (none without audio).
    pub fn audio_tracks(&self) -> usize {
        self.audio_formats.len()
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn has_streams(&self) -> bool {
        !self.streams.is_empty()
    }

    /// The ids of the stream targets being fed.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn stream_ids(&self) -> Vec<u64> {
        self.streams.iter().map(|(id, _)| *id).collect()
    }

    /// Holds the streams `seconds` behind (anti stream-sniping), or not at all. Set before the
    /// first target is added: changing it drops what was held.
    pub fn set_stream_delay(&mut self, seconds: Option<u32>) {
        self.delay = seconds.filter(|s| *s > 0).map(DelayQueue::new);
    }

    /// What the stream delay holds, if there is one.
    pub fn delay_status(&self) -> Option<DelayStatus> {
        self.delay.as_ref().map(DelayQueue::status)
    }

    /// Stop Streaming with a delay: nothing new joins it, and what it holds is still sent, at its
    /// pace. False if it holds nothing (the streams can stop at once).
    pub fn start_delay_flush(&mut self) -> bool {
        match &mut self.delay {
            Some(delay) if !delay.is_empty() => {
                delay.start_flush();
                true
            }
            _ => false,
        }
    }

    /// Whether the delay is being flushed.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn delay_flushing(&self) -> bool {
        self.delay.as_ref().is_some_and(|d| d.flushing)
    }

    /// The flush is over: everything held has been sent.
    pub fn delay_flushed(&self) -> bool {
        self.delay.as_ref().is_none_or(|d| d.flushing && d.is_empty())
    }

    /// Drops what the delay holds (Discard Delay & Stop Now).
    pub fn discard_delay(&mut self) {
        if let Some(delay) = &mut self.delay {
            delay.clear();
        }
    }

    /// Sends what the delay lets go by `now` (encoder clock, 100 ns units): the pace of a flush
    /// once the encoder no longer adds to it.
    pub fn pump_delay(&mut self, now: i64) {
        let Some(delay) = &mut self.delay else { return };
        let released = delay.advance(now);
        self.fan_out(released);
    }

    /// Sends packets let go by the delay (or not delayed) to every stream target.
    fn fan_out(&mut self, items: Vec<Delayed>) {
        for item in items {
            match item {
                Delayed::Video(packet) => {
                    for (_, sink) in &mut self.streams {
                        sink.push_video(packet.clone());
                    }
                }
                Delayed::Audio(packet) => {
                    for (_, sink) in &self.streams {
                        sink.push_audio(packet.clone());
                    }
                }
            }
        }
    }

    /// A packet for the streams: through the delay when there is one.
    fn send_to_streams(&mut self, item: Delayed) {
        if self.streams.is_empty() {
            return;
        }
        let released = match &mut self.delay {
            Some(delay) => delay.push(item),
            None => vec![item],
        };
        self.fan_out(released);
    }

    /// A copy of the replay buffer, to be saved.
    pub fn replay(&self) -> Result<Replay<M>, String> {
        let empty = || tr!("el búfer de repetición todavía está vacío", "the replay buffer is still empty").to_owned();
        let ring = self.replay.as_ref().filter(|r| !r.video.is_empty()).ok_or_else(empty)?;
        let video_format = self.video_format.clone().ok_or_else(empty)?;
        Ok(Replay {
            video_format,
            audio_formats: self.audio_formats.clone(),
            video: ring.video.iter().cloned().collect(),
            audio: ring.audio.iter().cloned().collect(),
        })
    }

    /// Set by the encoder before any audio packet: one format per audio track, Track 1 first
    /// (none without audio).
    pub fn set_audio_formats(&mut self, formats: Vec<M::Format>) {
        if let Some(data) = formats.first().and_then(M::audio_codec_data) {
            for (_, sink) in &mut self.streams {
                sink.push_audio_codec_data(data.clone());
            }
        }
        self.audio_formats = formats;
    }

    pub fn take_keyframe_request(&mut self) -> bool {
        // Every target's request is taken, not only the first one's.
        let from_streams = self.streams.iter().fold(false, |any, (_, sink)| sink.take_keyframe_request() | any);
        std::mem::take(&mut self.keyframe_wanted) || from_streams
    }

    /// A video packet from the encoder; `video_format` is asked for at the first keyframe,
    /// when the encoder knows its codec data.
    pub fn video(&mut self, packet: Packet, video_format: impl FnOnce() -> Result<M::Format, String>) {
        if packet.key && self.video_format.is_none() {
            match video_format() {
                Ok(format) => self.video_format = Some(format),
                Err(e) => {
                    self.error.get_or_insert(e);
                }
            }
        }
        // A file that could not be created is not tried again at every keyframe.
        if let (Some(path), None, None, true, false, Some(video)) =
            (&self.path, &self.file, &self.error, packet.key, self.paused, &self.video_format)
        {
            match Paced::create(path, video, &self.audio_formats, packet.time) {
                Ok(file) => {
                    for (track, audio) in self.pending_audio.drain(..) {
                        if let Err(e) = file.write(Stream::Audio(track), &audio) {
                            self.error.get_or_insert(e);
                        }
                    }
                    (self.file, self.file_start, self.file_end, self.resuming) = (Some(file), packet.time, packet.time, false);
                    (self.part_start, self.part_skipped) = (packet.time, self.skipped);
                }
                Err(e) => {
                    self.error.get_or_insert(e);
                }
            }
        }
        if self.resuming && packet.key && self.file.is_some() {
            // The pause is taken out: the file goes on from where it stopped.
            self.skipped += packet.time - self.file_end;
            (self.resuming, self.resumed_at) = (false, packet.time);
            for (track, audio) in std::mem::take(&mut self.pending_audio) {
                self.write_file(Stream::Audio(track), &audio);
            }
        }
        if self.split_due && packet.key && !self.paused && !self.resuming && self.file.is_some() && packet.time > self.part_start {
            self.next_part(packet.time);
        }
        if !self.paused && !self.resuming {
            self.write_file(Stream::Video, &packet);
            self.file_end = self.file_end.max(packet.time + packet.duration);
            if !self.split_due && self.file.is_some() && self.part_full() {
                // The next part starts at a keyframe, asked for now; audio waits for it.
                (self.split_due, self.keyframe_wanted) = (true, true);
            }
        }
        if !self.streams.is_empty() {
            if let Some(data) = self.video_format.as_ref().and_then(M::video_codec_data) {
                // Sent once to each target (the sink keeps track).
                for (_, sink) in &mut self.streams {
                    sink.push_video_codec_data(data.clone());
                }
            }
            self.send_to_streams(Delayed::Video(packet.clone()));
        }
        if let Some(ring) = &mut self.replay
            && ring.push_video(packet)
        {
            self.keyframe_wanted = true;
        }
    }

    /// Encoded audio of `track` (from 0). Every track goes through the same pauses and the same
    /// replay buffer, so they stay in step; only Track 1 is streamed.
    pub fn audio(&mut self, track: usize, packets: Vec<Packet>) {
        for packet in packets {
            // Audio comes a little after the video of its time: what was made before the pause
            // is recorded even if it comes after it.
            let paused = (self.paused || self.resuming) && packet.time >= self.paused_from;
            match &self.file {
                // Sound made while paused is not recorded.
                _ if self.paused && paused => {}
                // The last moments of the part before, coming after their video.
                Some(_) if !paused && self.closing.as_ref().is_some_and(|(_, end)| packet.time < *end) => {
                    self.write_closing(Stream::Audio(track), &packet);
                }
                // A split waits for its keyframe: the audio is shared out then.
                Some(_) if !paused && self.split_due => {
                    self.held_audio.push_back((track, packet.clone()));
                    // An encoder that does not make the keyframe asked for: what waited too long
                    // stays in the part it is in.
                    while self.held_audio.front().is_some_and(|(_, p)| p.time < packet.time - 10 * TICKS_PER_SECOND) {
                        let (track, audio) = self.held_audio.pop_front().expect("checked");
                        self.write_file(Stream::Audio(track), &audio);
                    }
                }
                Some(_) if !paused => self.write_file(Stream::Audio(track), &packet),
                // Resuming: kept for the keyframe the file goes on at.
                Some(_) => self.pending_audio.push_back((track, packet.clone())),
                None => {
                    self.pending_audio.push_back((track, packet.clone()));
                    // Without a recording waiting for its keyframe, a second is plenty.
                    if self.path.is_none() || self.error.is_some() {
                        while self.pending_audio.front().is_some_and(|(_, p)| p.time < packet.time - TICKS_PER_SECOND) {
                            self.pending_audio.pop_front();
                        }
                    }
                }
            }
            // The part before has all its audio once a second past its end has come.
            if self.closing.as_ref().is_some_and(|(_, end)| packet.time >= end + TICKS_PER_SECOND) {
                let (part, _) = self.closing.take().expect("checked");
                self.done_parts.push(part);
            }
            if track == 0 && !self.streams.is_empty() {
                self.send_to_streams(Delayed::Audio(packet.clone()));
            }
            if let Some(ring) = &mut self.replay {
                ring.push_audio(track, packet);
            }
        }
    }

    /// The encoder failed: nothing more will be encoded, for this recording or any later one.
    pub fn record_error(&mut self, error: String) {
        self.error.get_or_insert_with(|| error.clone());
        self.encoder_error.get_or_insert(error);
    }

    /// Why the encoder failed, if it did: the whole session should be stopped.
    pub fn encoder_error(&self) -> Option<&str> {
        self.encoder_error.as_deref()
    }

    /// Writes `packet` to the file, if there is one, with the time pauses took out removed.
    /// Audio from the last pause (coming late) is dropped: it would overlap what came after it.
    fn write_file(&mut self, stream: Stream, packet: &Packet) {
        let Some(file) = &self.file else { return };
        match write_shifted(file, stream, packet, self.skipped, self.paused_from, self.resumed_at) {
            Ok(written) => self.part_bytes += written as u64,
            Err(e) => {
                self.error.get_or_insert(e);
            }
        }
    }
}

/// Writes `packet` to `file` with the time pauses took out (`skipped`) removed; audio from the
/// last pause (`paused_from..resumed_at`, coming late) is dropped. The bytes written.
fn write_shifted<M: Muxer>(file: &Paced<M>, stream: Stream, packet: &Packet, skipped: i64, paused_from: i64, resumed_at: i64) -> Result<usize, String> {
    if stream != Stream::Video && (paused_from..resumed_at).contains(&packet.time) {
        return Ok(0);
    }
    if skipped == 0 {
        file.write(stream, packet)?;
    } else {
        file.write(stream, &Packet { time: packet.time - skipped, ..packet.clone() })?;
    }
    Ok(packet.data.len())
}

/// The path of part `n` of a recording whose first part is `first`: `name.mp4` gives
/// `name_part02.mp4`, `name_part03.mp4`… (never a file that exists).
pub fn part_path(first: &Path, n: u32) -> PathBuf {
    let stem = first.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    // The first part's own suffix, if it is one, is not repeated.
    let stem = match stem.rfind("_part") {
        Some(at) if stem[at + 5..].chars().all(|c| c.is_ascii_digit()) && at + 5 < stem.len() => stem[..at].to_owned(),
        _ => stem,
    };
    let ext = first.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_else(|| "mp4".to_owned());
    let dir = first.parent().unwrap_or(Path::new(""));
    (1..)
        .map(|k| dir.join(if k == 1 { format!("{stem}_part{n:02}.{ext}") } else { format!("{stem}_part{n:02} ({k}).{ext}") }))
        .find(|p| !p.exists())
        .expect("a free name")
}

/// A muxer whose video packets last until the next one, as a frame stays on screen until the next
/// is shown. Frames are skipped when the machine falls behind; with their own fixed durations
/// that time was lost (Media Foundation's fragments keep no start times) and the video ran ahead
/// of the audio. So each video packet is held until the next one comes.
struct Paced<M: Muxer> {
    muxer: M,
    held: Mutex<Option<Packet>>,
}

impl<M: Muxer> Paced<M> {
    fn create(path: &Path, video: &M::Format, audio: &[M::Format], start: i64) -> Result<Self, String> {
        Ok(Self { muxer: M::create(path, video, audio, start)?, held: Mutex::new(None) })
    }

    fn write(&self, stream: Stream, packet: &Packet) -> Result<(), String> {
        if stream != Stream::Video {
            return self.muxer.write(stream, packet);
        }
        let Some(previous) = self.held.lock().unwrap().replace(packet.clone()) else { return Ok(()) };
        let gap = packet.time - previous.time;
        let duration = if gap > 0 { gap } else { previous.duration };
        self.muxer.write(Stream::Video, &Packet { duration, ..previous })
    }

    /// Writes the last video packet, with its own duration (unless writing has failed already),
    /// and finishes the file.
    fn finish(self, failed: bool) -> Result<(), String> {
        let last = self.held.into_inner().unwrap().filter(|_| !failed);
        let written = last.map_or(Ok(()), |last| self.muxer.write(Stream::Video, &last));
        let finished = self.muxer.finish();
        written.and(finished)
    }
}

/// A recording that was stopped, still to be written out, with the parts before it not
/// finished yet.
pub struct PendingFile<M: Muxer> {
    path: PathBuf,
    file: Option<Paced<M>>,
    error: Option<String>,
    earlier: Vec<PendingFile<M>>,
}

impl<M: Muxer> PendingFile<M> {
    /// Finishes the file (and the parts before it, first). After an error the file is finished
    /// too, so it keeps what was recorded until then, and the error says where it is.
    pub fn finish(mut self) -> Result<PathBuf, String> {
        let earlier: Vec<Result<PathBuf, String>> = std::mem::take(&mut self.earlier).into_iter().map(PendingFile::finish).collect();
        let last = self.finish_one();
        match earlier.into_iter().find_map(Result::err) {
            Some(e) if last.is_ok() => Err(e),
            _ => last,
        }
    }

    fn finish_one(self) -> Result<PathBuf, String> {
        let failed = self.error.is_some();
        let finished = self.file.map(|file| file.finish(failed));
        match (self.error, finished) {
            (None, Some(result)) => result.map(|()| self.path),
            (None, None) => Err(tr!("no se codificó ningún fotograma", "no frame was encoded").to_owned()),
            (Some(e), Some(Ok(()))) => Err(tr!(
                "{} (lo grabado hasta entonces está en '{}')",
                "{} (what was recorded until then is in '{}')",
                e,
                crate::platform::sys::display_path(&self.path).display()
            )),
            (Some(e), _) => Err(e),
        }
    }
}

/// The last seconds of encoded packets, starting at a video keyframe so they play on their own.
struct Ring {
    /// 100 ns units.
    length: i64,
    video: VecDeque<Packet>,
    /// With their tracks, in the order they came.
    audio: VecDeque<(usize, Packet)>,
    /// A keyframe was asked for and has not come yet.
    asked: bool,
}

impl Ring {
    fn new(length: i64) -> Self {
        Self { length, video: VecDeque::new(), audio: VecDeque::new(), asked: false }
    }

    /// Keeps `packet`; true if a keyframe should be asked for. Old video goes only a whole
    /// keyframe interval at a time, so an encoder that makes keyframes further apart than it was
    /// told (or none after the first) would have it keep everything: once it holds twice its
    /// length, a keyframe is asked for.
    fn push_video(&mut self, packet: Packet) -> bool {
        if self.video.is_empty() && !packet.key {
            return false;
        }
        let oldest_needed = packet.time - self.length;
        if packet.key {
            self.asked = false;
        }
        self.video.push_back(packet);
        // Drop whole keyframe intervals while the next keyframe still covers `length`.
        while let Some(next) = self.video.iter().skip(1).position(|p| p.key).map(|i| i + 1)
            && self.video[next].time <= oldest_needed
        {
            self.video.drain(..next);
        }
        self.trim_audio();
        // With a later keyframe, the old video goes once that one is old enough.
        let too_long = self.video.front().is_some_and(|first| first.time < oldest_needed - self.length)
            && !self.video.iter().skip(1).any(|p| p.key);
        let ask = too_long && !self.asked;
        self.asked |= ask;
        ask
    }

    fn push_audio(&mut self, track: usize, packet: Packet) {
        self.audio.push_back((track, packet));
        self.trim_audio();
    }

    /// Audio from before the first video frame is of no use, nor is audio older than `length`.
    /// The tracks come block by block, so the oldest are at the front whatever their track.
    fn trim_audio(&mut self) {
        let start = match (self.video.front(), self.audio.back()) {
            (Some(video), _) => video.time,
            (None, Some((_, audio))) => audio.time - self.length,
            (None, None) => return,
        };
        self.audio.retain(|(_, p)| p.time >= start);
    }
}

/// A packet held by the stream delay.
#[derive(Clone, Debug)]
pub enum Delayed {
    Video(Packet),
    /// Track 1's audio: the only track streamed.
    Audio(Packet),
}

impl Delayed {
    fn packet(&self) -> &Packet {
        match self {
            Self::Video(p) | Self::Audio(p) => p,
        }
    }
}

/// The most the stream delay holds, whatever the delay: past it the oldest packets are sent
/// early rather than piling up (a bitrate or clock anomaly).
pub const DELAY_MAX_BYTES: usize = 256 << 20;
/// How much more than the delay it may cover before the oldest go early.
pub const DELAY_SLACK_SECS: i64 = 15;

/// What the stream delay holds, for the window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DelayStatus {
    pub buffered_secs: f32,
    pub target_secs: u32,
    pub flushing: bool,
    pub remaining_flush_secs: f32,
}

/// Holds the stream's packets until `delay` has gone by since they were made (anti
/// stream-sniping), in the order they came. What goes out starts at a video keyframe, so the
/// ingest can decode it at once; audio from before that is dropped.
pub struct DelayQueue {
    /// 100 ns units.
    delay: i64,
    queue: VecDeque<Delayed>,
    /// The newest time seen: what has been held since `delay` before it goes out.
    now: i64,
    bytes: usize,
    /// A video keyframe has come: from then on everything is held.
    started: bool,
    /// The time of that keyframe: audio from before it is dropped.
    start: i64,
    /// Stop Streaming: nothing more is held, what is goes out at its pace.
    flushing: bool,
    max_bytes: usize,
}

impl DelayQueue {
    pub fn new(seconds: u32) -> Self {
        Self {
            delay: i64::from(seconds) * TICKS_PER_SECOND,
            queue: VecDeque::new(),
            now: 0,
            bytes: 0,
            started: false,
            start: 0,
            flushing: false,
            max_bytes: DELAY_MAX_BYTES,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Holds `item`; returns what goes out now, oldest first.
    pub fn push(&mut self, item: Delayed) -> Vec<Delayed> {
        let time = item.packet().time;
        if self.flushing {
            return self.advance(time);
        }
        if !self.started {
            match &item {
                Delayed::Video(p) if p.key => (self.started, self.start) = (true, p.time),
                // Nothing that cannot be decoded on its own goes first.
                _ => return Vec::new(),
            }
        }
        if matches!(item, Delayed::Audio(_)) && time < self.start {
            return Vec::new();
        }
        self.bytes += item.packet().data.len();
        self.queue.push_back(item);
        self.advance(time)
    }

    /// Moves the clock on to `now`; returns what goes out.
    pub fn advance(&mut self, now: i64) -> Vec<Delayed> {
        self.now = self.now.max(now);
        let mut out = Vec::new();
        while let Some(front) = self.queue.front() {
            let age = self.now - front.packet().time;
            let over = self.bytes > self.max_bytes || age > self.delay + DELAY_SLACK_SECS * TICKS_PER_SECOND;
            if age < self.delay && !over {
                break;
            }
            let item = self.queue.pop_front().expect("front");
            self.bytes -= item.packet().data.len();
            out.push(item);
        }
        out
    }

    pub fn start_flush(&mut self) {
        self.flushing = true;
    }

    /// Everything still held, in order (the stream is ending now).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn drain(&mut self) -> Vec<Delayed> {
        self.bytes = 0;
        self.queue.drain(..).collect()
    }

    pub fn clear(&mut self) {
        self.queue.clear();
        self.bytes = 0;
    }

    pub fn status(&self) -> DelayStatus {
        let secs = |ticks: i64| ticks.max(0) as f32 / TICKS_PER_SECOND as f32;
        let buffered = self.queue.front().map_or(0, |f| self.now - f.packet().time);
        let remaining = self.queue.back().map_or(0, |b| b.packet().time + self.delay - self.now);
        DelayStatus {
            buffered_secs: secs(buffered),
            target_secs: (self.delay / TICKS_PER_SECOND) as u32,
            flushing: self.flushing,
            remaining_flush_secs: if self.flushing { secs(remaining) } else { 0.0 },
        }
    }
}

/// A copy of the replay buffer.
pub struct Replay<M: Muxer> {
    video_format: M::Format,
    audio_formats: Vec<M::Format>,
    video: Vec<Packet>,
    audio: Vec<(usize, Packet)>,
}

impl<M: Muxer> Replay<M> {
    pub fn save(mut self, path: PathBuf) -> Result<PathBuf, String> {
        let start = self.video[0].time;
        // Each frame lasts until the next, as `Paced` does for a recording.
        for i in 1..self.video.len() {
            let gap = self.video[i].time - self.video[i - 1].time;
            if gap > 0 {
                self.video[i - 1].duration = gap;
            }
        }
        let file = M::create(&path, &self.video_format, &self.audio_formats, start)?;
        // Interleaved by time, the order a player reads them in (the tracks of a block stay
        // together, as they came).
        let (mut audio, mut video) = (self.audio.iter().peekable(), self.video.iter().peekable());
        loop {
            let is_video = match (audio.peek(), video.peek()) {
                (Some((_, a)), Some(v)) => v.time <= a.time,
                (Some(_), None) => false,
                (None, Some(_)) => true,
                (None, None) => break,
            };
            let (stream, packet) = if is_video {
                (Stream::Video, video.next().expect("peeked"))
            } else {
                let (track, packet) = audio.next().expect("peeked");
                (Stream::Audio(*track), packet)
            };
            if let Err(e) = file.write(stream, packet) {
                // Still finished, so the file is not left half written.
                let _ = file.finish();
                return Err(e);
            }
        }
        file.finish()?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;

    fn packet(time: i64, key: bool) -> Packet {
        Packet { data: vec![0; 4].into(), time, duration: 0, key }
    }

    /// 30 fps video with a keyframe every 2 s, and audio every 1024 samples, for `seconds`.
    fn fill(ring: &mut Ring, seconds: i64) {
        let audio_step = 1024 * TICKS_PER_SECOND / 48_000;
        let mut audio = 0;
        for n in 0..seconds * 30 {
            let time = n * TICKS_PER_SECOND / 30;
            while audio <= time {
                ring.push_audio(0, packet(audio, true));
                audio += audio_step;
            }
            ring.push_video(packet(time, n % 60 == 0));
        }
    }

    /// Records the video packets written, as (time, duration).
    struct Timing(Arc<Mutex<Vec<(i64, i64)>>>);

    impl Muxer for Timing {
        type Format = Arc<Mutex<Vec<(i64, i64)>>>;

        fn create(_: &Path, video: &Self::Format, _: &[Self::Format], _: i64) -> Result<Self, String> {
            Ok(Self(video.clone()))
        }

        fn write(&self, stream: Stream, packet: &Packet) -> Result<(), String> {
            if stream == Stream::Video {
                self.0.lock().unwrap().push((packet.time, packet.duration));
            }
            Ok(())
        }

        fn finish(self) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn a_frame_lasts_until_the_next_one_when_frames_were_skipped() {
        // 30 fps, but the machine fell behind and frames 3 and 4 were never made: frame 2 is on
        // screen until frame 5. With 1/30 s each, the video lost that time and ran ahead of the audio.
        let step = TICKS_PER_SECOND / 30;
        let frames = [0, 1, 2, 5, 6];
        let expected = vec![(0, step), (step, step), (2 * step, 3 * step), (5 * step, step), (6 * step, step)];
        let video = |outputs: &mut Outputs<Timing>, written: &Arc<Mutex<Vec<(i64, i64)>>>| {
            for n in frames {
                outputs.video(Packet { duration: step, ..packet(n * step, n == 0) }, || Ok(written.clone()));
            }
        };
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut outputs = Outputs::<Timing>::default();
        outputs.start_file(PathBuf::from("rec.mp4"));
        video(&mut outputs, &written);
        outputs.take_file().unwrap().finish().unwrap();
        assert_eq!(*written.lock().unwrap(), expected, "recording");

        let written = Arc::new(Mutex::new(Vec::new()));
        let mut outputs = Outputs::<Timing>::default();
        outputs.set_replay(Some(20));
        video(&mut outputs, &written);
        outputs.replay().unwrap().save(PathBuf::from("replay.mp4")).unwrap();
        assert_eq!(*written.lock().unwrap(), expected, "replay");
    }

    #[test]
    fn the_clock_leaves_out_a_sleep_of_the_computer() {
        let clock = Clock::new();
        let _ = clock.elapsed();
        // Windows' clock counts the time asleep: it jumps by it on waking up.
        clock.move_on(Duration::from_secs(600));
        assert!(clock.elapsed() < Duration::from_secs(1), "{:?}", clock.elapsed());
        // Time goes on from there.
        clock.move_on(Duration::from_millis(500));
        let after = clock.elapsed();
        assert!(after >= Duration::from_millis(500) && after < Duration::from_secs(1), "{after:?}");
    }

    #[test]
    fn replay_keeps_the_last_seconds_from_a_keyframe() {
        let mut ring = Ring::new(20 * TICKS_PER_SECOND);
        fill(&mut ring, 60);
        let (first, newest) = (&ring.video[0], ring.video.back().unwrap());
        assert!(first.key, "the replay must start on a keyframe");
        let covered = newest.time - first.time;
        assert!(covered >= 20 * TICKS_PER_SECOND, "only {covered} covered");
        assert!(covered < 22 * TICKS_PER_SECOND, "{covered} kept: more than one keyframe interval too many");
        assert!(ring.audio[0].1.time >= first.time, "audio from before the first frame was kept");
        assert!(ring.audio[0].1.time - first.time < TICKS_PER_SECOND / 40, "audio at the start is missing");
    }

    #[test]
    fn replay_shorter_than_its_length_keeps_everything() {
        let mut ring = Ring::new(20 * TICKS_PER_SECOND);
        fill(&mut ring, 5);
        assert_eq!(ring.video.len(), 150);
        assert_eq!(ring.video[0].time, 0);
    }

    #[test]
    fn replay_asks_for_a_keyframe_when_none_comes() {
        // An encoder that made no keyframe after the first: the buffer held all of it, for as long
        // as it ran (gigabytes an hour).
        let mut outputs = Outputs::<FakeMuxer>::default();
        outputs.set_replay(Some(20));
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut asked = Vec::new();
        for n in 0..60 * 30 {
            outputs.video(packet(n * TICKS_PER_SECOND / 30, n == 0), || Ok(written.clone()));
            if outputs.take_keyframe_request() {
                asked.push(n);
            }
        }
        // Once, when it held twice its length, until a keyframe comes.
        assert_eq!(asked, [40 * 30 + 1]);
        // The keyframe it asked for, and its length after it: the buffer is back to its length.
        for n in 60 * 30..81 * 30 {
            outputs.video(packet(n * TICKS_PER_SECOND / 30, n == 60 * 30), || unreachable!());
        }
        let ring = outputs.replay.as_ref().unwrap();
        assert_eq!(ring.video[0].time, 60 * TICKS_PER_SECOND);
        assert!(!outputs.take_keyframe_request());
    }

    #[test]
    fn replay_starts_at_the_first_keyframe() {
        let mut ring = Ring::new(20 * TICKS_PER_SECOND);
        ring.push_video(packet(0, false));
        ring.push_video(packet(1, false));
        assert!(ring.video.is_empty());
        ring.push_video(packet(2, true));
        assert_eq!(ring.video.len(), 1);
    }

    /// Records what would be written, as (video, time relative to the file's start).
    struct FakeMuxer {
        start: i64,
        written: Arc<Mutex<Vec<(bool, i64)>>>,
    }

    impl Muxer for FakeMuxer {
        type Format = Arc<Mutex<Vec<(bool, i64)>>>;

        fn create(_: &Path, video: &Self::Format, _: &[Self::Format], start: i64) -> Result<Self, String> {
            Ok(Self { start, written: video.clone() })
        }

        fn write(&self, stream: Stream, packet: &Packet) -> Result<(), String> {
            let time = packet.time - self.start;
            if time >= 0 {
                self.written.lock().unwrap().push((stream == Stream::Video, time));
            }
            Ok(())
        }

        fn finish(self) -> Result<(), String> {
            Ok(())
        }
    }

    /// What a `Broken` muxer was asked to do, and what fails.
    #[derive(Default)]
    struct Calls {
        creates: usize,
        finished: bool,
        fail_create: bool,
        fail_write: bool,
    }

    /// A muxer whose file cannot be created or written, as set in its `Calls`.
    struct Broken(Arc<Mutex<Calls>>);

    impl Muxer for Broken {
        type Format = Arc<Mutex<Calls>>;

        fn create(_: &Path, calls: &Self::Format, _: &[Self::Format], _: i64) -> Result<Self, String> {
            let mut c = calls.lock().unwrap();
            c.creates += 1;
            if c.fail_create { Err("cannot create".into()) } else { Ok(Self(calls.clone())) }
        }

        fn write(&self, _: Stream, _: &Packet) -> Result<(), String> {
            if self.0.lock().unwrap().fail_write { Err("disk full".into()) } else { Ok(()) }
        }

        fn finish(self) -> Result<(), String> {
            self.0.lock().unwrap().finished = true;
            Ok(())
        }
    }

    #[test]
    fn a_file_that_cannot_be_created_fails_the_recording_once() {
        let calls = Arc::new(Mutex::new(Calls { fail_create: true, ..Calls::default() }));
        let mut outputs = Outputs::<Broken>::default();
        outputs.start_file(PathBuf::from("rec.mp4"));
        outputs.video(packet(0, true), || Ok(calls.clone()));
        assert!(outputs.failed(), "the app must hear of it while recording");
        // 10 s: a packet of each every 0.1 s, a keyframe every second.
        for n in 1..100 {
            outputs.audio(0, vec![packet(n * TICKS_PER_SECOND / 10, true)]);
            outputs.video(packet(n * TICKS_PER_SECOND / 10, n % 10 == 0), || unreachable!());
        }
        assert_eq!(calls.lock().unwrap().creates, 1, "not tried again at every keyframe");
        assert!(outputs.pending_audio.len() < 20, "audio is not kept for a file that will not come");
        assert!(outputs.take_file().unwrap().finish().is_err());
    }

    #[test]
    fn a_recording_that_fails_is_still_finished() {
        let calls = Arc::new(Mutex::new(Calls::default()));
        let mut outputs = Outputs::<Broken>::default();
        outputs.start_file(PathBuf::from("rec.mp4"));
        outputs.video(packet(0, true), || Ok(calls.clone()));
        assert!(!outputs.failed());
        calls.lock().unwrap().fail_write = true;
        outputs.video(packet(10, false), || unreachable!());
        assert!(outputs.failed());
        let error = outputs.take_file().unwrap().finish().unwrap_err();
        assert!(calls.lock().unwrap().finished, "the file keeps what was recorded until then");
        assert!(error.contains("disk full") && error.contains("rec.mp4"), "{error}");
    }

    #[test]
    fn audio_waiting_for_the_first_keyframe_reports_a_write_failure() {
        let calls = Arc::new(Mutex::new(Calls { fail_write: true, ..Calls::default() }));
        let mut outputs = Outputs::<Broken>::default();
        outputs.start_file(PathBuf::from("rec.mp4"));
        outputs.audio(0, vec![packet(0, true)]);
        outputs.video(packet(0, true), || Ok(calls.clone()));
        // The first video packet is held until the next frame. Only the buffered audio has
        // reached the muxer, and its error must already stop the recording.
        assert!(outputs.failed(), "the buffered audio write failed without telling the app");
        // Even a transient failure must not be reported as a successful save later.
        calls.lock().unwrap().fail_write = false;
        let error = outputs.take_file().unwrap().finish().unwrap_err();
        assert!(error.contains("disk full") && error.contains("rec.mp4"), "{error}");
        assert!(calls.lock().unwrap().finished, "the partial file is still finalized");
    }

    #[test]
    fn a_replay_that_fails_to_write_is_still_finished() {
        let calls = Arc::new(Mutex::new(Calls::default()));
        let mut outputs = Outputs::<Broken>::default();
        outputs.set_replay(Some(20));
        outputs.video(packet(0, true), || Ok(calls.clone()));
        calls.lock().unwrap().fail_write = true;
        assert!(outputs.replay().unwrap().save(PathBuf::from("replay.mp4")).is_err());
        assert!(calls.lock().unwrap().finished);
    }

    #[test]
    fn a_recording_starts_at_the_next_keyframe_with_the_audio_since_then() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut outputs = Outputs::<FakeMuxer>::default();
        // Running for the replay buffer before the recording is asked for.
        outputs.video(packet(0, true), || Ok(written.clone()));
        outputs.audio(0, vec![packet(5, true)]);
        outputs.start_file(PathBuf::from("rec.mp4"));
        assert!(outputs.take_keyframe_request(), "a new recording must ask for a keyframe");
        assert!(!outputs.take_keyframe_request(), "the request is taken once");
        outputs.audio(0, vec![packet(15, true)]);
        outputs.video(packet(10, false), || unreachable!());
        outputs.video(packet(20, true), || unreachable!());
        outputs.audio(0, vec![packet(25, true)]);
        let file = outputs.take_file().expect("a recording was started");
        assert_eq!(file.finish().unwrap(), PathBuf::from("rec.mp4"));
        // Nothing before the keyframe at 20 reaches the file (the audio at 5 and 15 is older);
        // the rest is written relative to it (the frame once the next one, or the end, comes).
        assert_eq!(*written.lock().unwrap(), vec![(false, 5), (true, 0)]);
    }

    #[test]
    fn a_recording_without_frames_is_an_error() {
        let mut outputs = Outputs::<FakeMuxer>::default();
        outputs.start_file(PathBuf::from("rec.mp4"));
        assert!(outputs.take_file().unwrap().finish().is_err());
        assert!(outputs.take_file().is_none(), "the file is handed out once");
    }

    #[test]
    fn a_saved_replay_is_interleaved_by_time() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut outputs = Outputs::<FakeMuxer>::default();
        outputs.set_replay(Some(20));
        assert!(outputs.replay().is_err(), "nothing to save yet");
        outputs.video(packet(100, true), || Ok(written.clone()));
        outputs.audio(0, vec![packet(90, true), packet(110, true)]);
        outputs.video(packet(120, false), || unreachable!());
        let replay = outputs.replay().unwrap();
        thread::spawn(move || replay.save(PathBuf::from("replay.mp4")).unwrap()).join().unwrap();
        assert_eq!(*written.lock().unwrap(), vec![(true, 0), (false, 10), (true, 20)]);
    }

    /// 30 fps video (a keyframe every 2 s, or when asked for) and audio every 1/30 s, from `from`
    /// to `to` seconds, given to `outputs`.
    fn feed(outputs: &mut Outputs<FakeMuxer>, written: &Arc<Mutex<Vec<(bool, i64)>>>, from: i64, to: i64) {
        let step = TICKS_PER_SECOND / 30;
        for n in from * 30..to * 30 {
            outputs.audio(0, vec![Packet { duration: step, ..packet(n * step, true) }]);
            let key = n % 60 == 0 || outputs.take_keyframe_request();
            outputs.video(Packet { duration: step, ..packet(n * step, key) }, || Ok(written.clone()));
        }
    }

    #[test]
    fn audio_made_before_a_pause_and_coming_after_it_is_recorded() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut outputs = Outputs::<FakeMuxer>::default();
        outputs.start_file(PathBuf::from("rec.mp4"));
        let step = TICKS_PER_SECOND / 30;
        outputs.video(Packet { duration: step, ..packet(0, true) }, || Ok(written.clone()));
        outputs.video(Packet { duration: step, ..packet(step, false) }, || unreachable!());
        outputs.set_file_paused(true);
        // Made before the video stopped, and after.
        outputs.audio(0, vec![packet(step, true), packet(2 * step, true)]);
        outputs.set_file_paused(false);
        // Late, from the pause, and then the file goes on.
        outputs.audio(0, vec![packet(3 * step, true)]);
        outputs.video(Packet { duration: step, ..packet(10 * step, true) }, || unreachable!());
        outputs.audio(0, vec![packet(5 * step, true), packet(10 * step, true)]);
        let audio: Vec<i64> = written.lock().unwrap().iter().filter(|(v, _)| !*v).map(|(_, t)| *t).collect();
        assert_eq!(audio, [step, 2 * step], "before the pause, and where the file goes on");
    }

    #[test]
    fn a_pause_is_left_out_of_the_file_but_not_out_of_the_replay_buffer() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut outputs = Outputs::<FakeMuxer>::default();
        outputs.set_replay(Some(20));
        outputs.start_file(PathBuf::from("rec.mp4"));
        feed(&mut outputs, &written, 0, 2);
        outputs.set_file_paused(true);
        assert!(outputs.file_paused());
        feed(&mut outputs, &written, 2, 5);
        let frames = |n: i64| Duration::from_nanos((n * (TICKS_PER_SECOND / 30) * 100) as u64);
        assert_eq!(outputs.recorded(), frames(60), "the timer stops while paused");
        // At 5 s, between keyframes: the file goes on at the one asked for.
        outputs.set_file_paused(false);
        feed(&mut outputs, &written, 5, 7);
        assert_eq!(outputs.recorded(), frames(120));
        outputs.take_file().unwrap().finish().unwrap();
        let written = written.lock().unwrap();
        let video: Vec<i64> = written.iter().filter(|(v, _)| *v).map(|(_, t)| *t).collect();
        let audio: Vec<i64> = written.iter().filter(|(v, _)| !*v).map(|(_, t)| *t).collect();
        // 4 s of frames, one after the other with no gap where the pause was, in both streams.
        let step = TICKS_PER_SECOND / 30;
        assert_eq!(video, (0..120).map(|n| n * step).collect::<Vec<_>>());
        assert!(audio.windows(2).all(|w| w[1] - w[0] == step), "a gap or overlap in the audio");
        assert!(*audio.last().unwrap() >= 119 * step - step);
        // The replay buffer has all 7 s, from a keyframe.
        let replay = outputs.replay().unwrap();
        assert_eq!(replay.video.len(), 210);
    }

    #[test]
    fn an_encoder_that_failed_fails_the_replay_buffer_and_every_later_recording() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut outputs = Outputs::<FakeMuxer>::default();
        outputs.set_replay(Some(20));
        feed(&mut outputs, &written, 0, 1);
        outputs.record_error("the GPU could not convert the picture".into());
        assert!(outputs.encoder_error().is_some(), "the replay buffer alone must hear of it too");
        // No frame will come: a recording started now must say why, not 'no frame was encoded'.
        outputs.start_file(PathBuf::from("rec.mp4"));
        assert!(outputs.failed());
        let error = outputs.take_file().unwrap().finish().unwrap_err();
        assert!(error.contains("GPU"), "{error}");
    }

    #[test]
    fn saving_a_replay_does_not_copy_what_was_encoded() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut outputs = Outputs::<FakeMuxer>::default();
        outputs.set_replay(Some(20));
        feed(&mut outputs, &written, 0, 1);
        let replay = outputs.replay().unwrap();
        let ring = outputs.replay.as_ref().unwrap();
        // Taken under the lock the encoders need: it must be quick even for minutes of video.
        assert_eq!(replay.video[0].data.as_ptr(), ring.video[0].data.as_ptr());
        assert_eq!(replay.audio[0].1.data.as_ptr(), ring.audio[0].1.data.as_ptr());
    }

    /// Records every packet written, as (stream, time relative to the file's start), and the
    /// number of audio tracks the file was made with.
    /// The number of audio tracks, and every packet written as (stream, time from the file's start).
    type TrackLog = Arc<Mutex<(usize, Vec<(Stream, i64)>)>>;

    struct Tracks {
        start: i64,
        log: TrackLog,
    }

    impl Muxer for Tracks {
        type Format = TrackLog;

        fn create(_: &Path, video: &Self::Format, audio: &[Self::Format], start: i64) -> Result<Self, String> {
            video.lock().unwrap().0 = audio.len();
            Ok(Self { start, log: video.clone() })
        }

        fn write(&self, stream: Stream, packet: &Packet) -> Result<(), String> {
            let time = packet.time - self.start;
            if time >= 0 {
                self.log.lock().unwrap().1.push((stream, time));
            }
            Ok(())
        }

        fn finish(self) -> Result<(), String> {
            Ok(())
        }
    }

    /// 30 fps video and, every 1/30 s, a block of audio on each of `tracks` tracks.
    fn feed_tracks(outputs: &mut Outputs<Tracks>, log: &TrackLog, tracks: usize, from: i64, to: i64) {
        let step = TICKS_PER_SECOND / 30;
        for n in from * 30..to * 30 {
            for track in 0..tracks {
                outputs.audio(track, vec![Packet { duration: step, ..packet(n * step, true) }]);
            }
            let key = n % 60 == 0 || outputs.take_keyframe_request();
            outputs.video(Packet { duration: step, ..packet(n * step, key) }, || Ok(log.clone()));
        }
    }

    fn times(log: &[(Stream, i64)], stream: Stream) -> Vec<i64> {
        log.iter().filter(|(s, _)| *s == stream).map(|(_, t)| *t).collect()
    }

    #[test]
    fn a_pause_is_taken_out_of_every_audio_track_alike() {
        for tracks in 2..=4 {
            let log = Arc::new(Mutex::new((0, Vec::new())));
            let mut outputs = Outputs::<Tracks>::default();
            outputs.set_audio_formats(vec![log.clone(); tracks]);
            outputs.start_file(PathBuf::from("rec.mp4"));
            feed_tracks(&mut outputs, &log, tracks, 0, 2);
            outputs.set_file_paused(true);
            feed_tracks(&mut outputs, &log, tracks, 2, 5);
            outputs.set_file_paused(false);
            feed_tracks(&mut outputs, &log, tracks, 5, 7);
            outputs.take_file().unwrap().finish().unwrap();
            let log = log.lock().unwrap();
            assert_eq!(log.0, tracks, "one stream per track");
            let step = TICKS_PER_SECOND / 30;
            let first = times(&log.1, Stream::Audio(0));
            assert!(first.windows(2).all(|w| w[1] - w[0] == step), "a gap or overlap in Track 1");
            for track in 1..tracks {
                assert_eq!(times(&log.1, Stream::Audio(track)), first, "Track {} out of step with Track 1", track + 1);
            }
            assert_eq!(times(&log.1, Stream::Video), (0..120).map(|n| n * step).collect::<Vec<_>>());
        }
    }

    #[test]
    fn a_replay_keeps_every_audio_track_in_step() {
        let log = Arc::new(Mutex::new((0, Vec::new())));
        let mut outputs = Outputs::<Tracks>::default();
        outputs.set_audio_formats(vec![log.clone(); 4]);
        outputs.set_replay(Some(3));
        feed_tracks(&mut outputs, &log, 4, 0, 10);
        let replay = outputs.replay().unwrap();
        thread::spawn(move || replay.save(PathBuf::from("replay.mp4")).unwrap()).join().unwrap();
        let log = log.lock().unwrap();
        assert_eq!(log.0, 4);
        let first = times(&log.1, Stream::Audio(0));
        assert!(!first.is_empty() && first[0] >= 0 && first[0] < TICKS_PER_SECOND / 30, "{:?}", &first[..3]);
        for track in 1..4 {
            assert_eq!(times(&log.1, Stream::Audio(track)), first, "Track {}", track + 1);
        }
        // Interleaved by time: no packet comes before one more than a frame older.
        let all: Vec<i64> = log.1.iter().map(|(_, t)| *t).collect();
        assert!(all.windows(2).all(|w| w[1] >= w[0] - TICKS_PER_SECOND / 30), "out of order");
    }

    #[test]
    fn only_track_1_reaches_the_stream() {
        let (client, sink) = crate::rtmp::StreamSink::for_test();
        let log = Arc::new(Mutex::new((0, Vec::new())));
        let mut outputs = Outputs::<Tracks>::default();
        outputs.set_audio_formats(vec![log.clone(); 4]);
        outputs.add_stream(0, sink);
        outputs.start_file(PathBuf::from("rec.mp4"));
        feed_tracks(&mut outputs, &log, 4, 0, 1);
        assert_eq!(client.audio_packets(), 30, "one block per frame, from Track 1 alone");
        outputs.take_file().unwrap().finish().unwrap();
        assert_eq!(times(&log.lock().unwrap().1, Stream::Audio(3)).len(), 30, "the recording has all four");
    }

    #[test]
    fn pausing_again_before_the_file_goes_on_takes_the_pause_out_once() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut outputs = Outputs::<FakeMuxer>::default();
        outputs.start_file(PathBuf::from("rec.mp4"));
        feed(&mut outputs, &written, 0, 2);
        outputs.set_file_paused(true);
        feed(&mut outputs, &written, 2, 5);
        // Resumed and paused again before the keyframe the file would go on at.
        outputs.set_file_paused(false);
        outputs.set_file_paused(true);
        feed(&mut outputs, &written, 5, 8);
        let frames = |n: i64| Duration::from_nanos((n * (TICKS_PER_SECOND / 30) * 100) as u64);
        assert_eq!(outputs.recorded(), frames(60), "still 2 s while paused");
        outputs.set_file_paused(false);
        feed(&mut outputs, &written, 8, 10);
        assert_eq!(outputs.recorded(), frames(120));
        outputs.take_file().unwrap().finish().unwrap();
        let step = TICKS_PER_SECOND / 30;
        let video: Vec<i64> = written.lock().unwrap().iter().filter(|(v, _)| *v).map(|(_, t)| *t).collect();
        assert_eq!(video, (0..120).map(|n| n * step).collect::<Vec<_>>());
    }

    /// A muxer whose formats carry codec data, as the real ones do, for what a stream is sent.
    struct Coded;

    impl Muxer for Coded {
        type Format = ();

        fn create(_: &Path, _: &(), _: &[()], _: i64) -> Result<Self, String> {
            Ok(Self)
        }

        fn write(&self, _: Stream, _: &Packet) -> Result<(), String> {
            Ok(())
        }

        fn finish(self) -> Result<(), String> {
            Ok(())
        }

        fn video_codec_data(_: &()) -> Option<Vec<u8>> {
            Some(vec![1, 2, 3])
        }

        fn audio_codec_data(_: &()) -> Option<Vec<u8>> {
            Some(vec![4, 5])
        }
    }

    /// 30 fps video (a keyframe every second, or when asked for) with a block of audio per frame
    /// on `tracks` tracks, from frame `from` to `to`.
    fn feed_coded(outputs: &mut Outputs<Coded>, tracks: usize, from: i64, to: i64) {
        let step = TICKS_PER_SECOND / 30;
        for n in from..to {
            for track in 0..tracks {
                outputs.audio(track, vec![Packet { duration: step, ..packet(n * step, true) }]);
            }
            let key = n % 30 == 0 || outputs.take_keyframe_request();
            outputs.video(Packet { duration: step, ..packet(n * step, key) }, || Ok(()));
        }
    }

    fn kinds(items: &[(&'static str, i64)], kind: &str) -> Vec<i64> {
        items.iter().filter(|(k, _)| *k == kind).map(|(_, t)| *t).collect()
    }

    #[test]
    fn every_stream_target_gets_the_same_packets_without_copying_them() {
        let mut outputs = Outputs::<Coded>::default();
        outputs.set_audio_formats(vec![(), ()]);
        let probes: Vec<_> = (0..3)
            .map(|id| {
                let (probe, sink) = crate::rtmp::StreamSink::for_test();
                outputs.add_stream(id, sink);
                probe
            })
            .collect();
        assert!(outputs.has_streams());
        assert_eq!(outputs.stream_ids(), [0, 1, 2]);
        feed_coded(&mut outputs, 2, 0, 30);
        let all: Vec<_> = probes.iter().map(|p| p.items()).collect();
        for items in &all {
            assert_eq!(items, &all[0], "every target is sent the same");
            assert_eq!(kinds(items, "vcodec").len(), 1, "the video header once");
            assert_eq!(kinds(items, "acodec").len(), 1, "the audio header once");
            assert_eq!(kinds(items, "key").len() + kinds(items, "video").len(), 30);
            assert_eq!(kinds(items, "audio").len(), 30, "Track 1 alone");
        }
    }

    #[test]
    fn a_target_joining_a_live_gets_the_headers_and_a_keyframe() {
        let mut outputs = Outputs::<Coded>::default();
        outputs.set_audio_formats(vec![()]);
        let (first, sink) = crate::rtmp::StreamSink::for_test();
        outputs.add_stream(0, sink);
        // The new target's own request is set, and the encoder's: both are taken.
        feed_coded(&mut outputs, 1, 0, 45);
        let _ = first.items();
        let (late, sink) = crate::rtmp::StreamSink::for_test();
        outputs.add_stream(7, sink);
        let items = late.items();
        assert_eq!(items, [("vcodec", 0), ("acodec", 0)], "the headers right away");
        assert!(outputs.take_keyframe_request(), "a keyframe for it to start on");
        assert!(!outputs.take_keyframe_request(), "asked once");
        let step = TICKS_PER_SECOND / 30;
        outputs.video(packet(45 * step, true), || Ok(()));
        assert_eq!(late.items(), [("key", 45 * step)]);
        assert_eq!(first.items(), [("key", 45 * step)], "the first target goes on");
    }

    #[test]
    fn removing_a_target_leaves_the_others_streaming() {
        let mut outputs = Outputs::<Coded>::default();
        outputs.set_audio_formats(vec![()]);
        let (a, sink) = crate::rtmp::StreamSink::for_test();
        outputs.add_stream(0, sink);
        let (b, sink) = crate::rtmp::StreamSink::for_test();
        outputs.add_stream(1, sink);
        feed_coded(&mut outputs, 1, 0, 10);
        outputs.remove_stream(1);
        assert_eq!(outputs.stream_ids(), [0]);
        let (_, _) = (a.items(), b.items());
        feed_coded(&mut outputs, 1, 10, 20);
        assert_eq!(kinds(&a.items(), "audio").len(), 10);
        assert!(b.items().is_empty(), "nothing more reaches a removed target");
        outputs.clear_streams();
        assert!(!outputs.has_streams());
    }

    fn v(time_secs: f64, key: bool) -> Delayed {
        Delayed::Video(packet((time_secs * TICKS_PER_SECOND as f64) as i64, key))
    }

    fn a(time_secs: f64) -> Delayed {
        Delayed::Audio(packet((time_secs * TICKS_PER_SECOND as f64) as i64, true))
    }

    fn delayed_times(items: &[Delayed]) -> Vec<(bool, i64)> {
        items.iter().map(|i| (matches!(i, Delayed::Video(_)), i.packet().time)).collect()
    }

    #[test]
    fn the_delay_holds_packets_for_its_seconds() {
        let mut delay = DelayQueue::new(5);
        let mut out = Vec::new();
        for n in 0..300 {
            let t = n as f64 / 30.0;
            out.extend(delay.push(a(t)));
            out.extend(delay.push(v(t, n % 60 == 0)));
            // Nothing goes out before it is 5 s old.
            if let Some(last) = out.last() {
                assert!(n * TICKS_PER_SECOND / 30 - last.packet().time >= 5 * TICKS_PER_SECOND);
            }
        }
        assert!(!out.is_empty());
        let status = delay.status();
        assert_eq!(status.target_secs, 5);
        assert!((status.buffered_secs - 5.0).abs() < 0.1, "{status:?}");
        assert!(!status.flushing);
    }

    #[test]
    fn what_the_delay_lets_go_starts_at_a_keyframe() {
        let mut delay = DelayQueue::new(1);
        let mut out = Vec::new();
        // Audio and frames from before the first keyframe (at 0.5 s), and audio made just before it.
        out.extend(delay.push(a(0.0)));
        out.extend(delay.push(v(0.0, false)));
        out.extend(delay.push(v(0.2, false)));
        out.extend(delay.push(v(0.5, true)));
        out.extend(delay.push(a(0.4)));
        out.extend(delay.push(a(0.5)));
        for n in 1..60 {
            out.extend(delay.push(v(0.5 + n as f64 / 30.0, false)));
        }
        let first = &out[0];
        assert!(matches!(first, Delayed::Video(p) if p.key), "{:?}", delayed_times(&out[..2]));
        assert!(out.iter().all(|i| i.packet().time >= TICKS_PER_SECOND / 2), "nothing from before the keyframe");
    }

    #[test]
    fn a_flush_sends_the_rest_in_order_and_takes_nothing_new() {
        let mut delay = DelayQueue::new(3);
        let mut out = Vec::new();
        for n in 0..150 {
            out.extend(delay.push(v(n as f64 / 30.0, n % 30 == 0)));
        }
        delay.start_flush();
        assert!(delay.status().flushing);
        assert!(delay.status().remaining_flush_secs > 2.9, "{:?}", delay.status());
        // New frames keep coming from the encoder: they move the clock, they are not held.
        for n in 150..180 {
            out.extend(delay.push(v(n as f64 / 30.0, false)));
        }
        assert!(delay.status().remaining_flush_secs < 2.1);
        out.extend(delay.drain());
        assert!(delay.is_empty());
        let sent = delayed_times(&out);
        assert_eq!(sent.len(), 150, "the held frames, and none of the new ones");
        assert!(sent.windows(2).all(|w| w[0].1 < w[1].1), "in order");
        // Through Outputs, the clock alone paces it once the encoder adds nothing.
        let mut outputs = Outputs::<Coded>::default();
        outputs.set_stream_delay(Some(3));
        let (probe, sink) = crate::rtmp::StreamSink::for_test();
        outputs.add_stream(0, sink);
        feed_coded(&mut outputs, 1, 0, 150);
        assert!(outputs.start_delay_flush() && outputs.delay_flushing());
        assert!(!outputs.delay_flushed());
        let before = kinds(&probe.items(), "video").len();
        outputs.pump_delay(6 * TICKS_PER_SECOND);
        assert!(!kinds(&probe.items(), "video").is_empty() || before > 0);
        outputs.pump_delay(8 * TICKS_PER_SECOND);
        assert!(outputs.delay_flushed(), "{:?}", outputs.delay_status());
    }

    #[test]
    fn a_target_joining_outputs_that_feed_none_is_delayed_too() {
        // The only target failed and left (the delay went with it), then is retried.
        let mut outputs = Outputs::<Coded>::default();
        outputs.set_stream_delay(Some(10));
        let (_, sink) = crate::rtmp::StreamSink::for_test();
        assert!(outputs.join_stream(0, sink, Some(10)));
        outputs.remove_stream(0);
        assert!(outputs.delay_status().is_none());
        let (probe, sink) = crate::rtmp::StreamSink::for_test();
        assert!(outputs.join_stream(0, sink, Some(10)));
        assert!(outputs.delay_status().is_some(), "the retried target is held back as before");
        feed_coded(&mut outputs, 1, 0, 90);
        let items = probe.items();
        assert_eq!(kinds(&items, "key").len() + kinds(&items, "video").len(), 0, "all held");
        // Another target joining one that runs keeps what the delay holds.
        let held = outputs.delay_status().unwrap().buffered_secs;
        let (_, sink) = crate::rtmp::StreamSink::for_test();
        assert!(outputs.join_stream(1, sink, Some(10)));
        assert_eq!(outputs.delay_status().unwrap().buffered_secs, held);
    }

    #[test]
    fn of_encoders_starting_together_one_starts_the_clock() {
        let clock = Clock::new();
        let started = AtomicBool::new(false);
        clock.move_on(Duration::from_secs(3));
        assert!(clock.start_once(&started), "the first one starts it");
        assert!(started.load(Ordering::Acquire));
        clock.move_on(Duration::from_secs(2));
        assert!(!clock.start_once(&started), "the second one joins it");
        assert!(clock.elapsed() >= Duration::from_secs(2), "the clock was started again: {:?}", clock.elapsed());
    }

    #[test]
    fn discarding_the_delay_drops_what_it_held() {
        let mut outputs = Outputs::<Coded>::default();
        outputs.set_stream_delay(Some(10));
        let (probe, sink) = crate::rtmp::StreamSink::for_test();
        outputs.add_stream(0, sink);
        feed_coded(&mut outputs, 1, 0, 90);
        let items = probe.items();
        assert_eq!(kinds(&items, "key").len() + kinds(&items, "video").len(), 0, "all held");
        assert!(outputs.start_delay_flush());
        outputs.discard_delay();
        assert!(outputs.delay_flushed());
        outputs.pump_delay(60 * TICKS_PER_SECOND);
        assert!(probe.items().iter().all(|(k, _)| k.ends_with("codec")));
    }

    #[test]
    fn the_delay_never_grows_past_its_limits() {
        // A clock gone wrong: packets far apart in time but all at once.
        let mut delay = DelayQueue::new(5);
        let mut out = Vec::new();
        out.extend(delay.push(v(0.0, true)));
        for n in 1..100 {
            out.extend(delay.push(v(n as f64, false)));
            let status = delay.status();
            assert!(status.buffered_secs <= (5 + DELAY_SLACK_SECS) as f32 + 0.01, "{status:?}");
        }
        // Too many bytes: the oldest go early instead of piling up.
        let mut delay = DelayQueue::new(300);
        delay.max_bytes = 1000;
        let big = |t: i64, key: bool| Delayed::Video(Packet { data: vec![0; 100].into(), time: t, duration: 0, key });
        let mut sent = 0;
        for n in 0..1000 {
            sent += delay.push(big(n * TICKS_PER_SECOND / 30, n == 0)).len();
            assert!(delay.bytes <= 1000, "{} bytes held", delay.bytes);
        }
        assert_eq!(sent + delay.queue.len(), 1000, "nothing lost, only sent early");
    }

    /// Every file a split recording made: its path, where it starts, what was written to it
    /// (stream, encoder time) and whether it was finished.
    /// One file of a split recording: its path, where it starts, what was written to it and whether it was finished.
    type PartFile = (PathBuf, i64, Vec<(Stream, i64)>, bool);

    #[derive(Default)]
    struct PartLog {
        files: Vec<PartFile>,
    }

    struct Parts {
        index: usize,
        log: Arc<Mutex<PartLog>>,
    }

    impl Muxer for Parts {
        type Format = Arc<Mutex<PartLog>>;

        fn create(path: &Path, log: &Self::Format, _: &[Self::Format], start: i64) -> Result<Self, String> {
            let mut l = log.lock().unwrap();
            l.files.push((path.to_owned(), start, Vec::new(), false));
            Ok(Self { index: l.files.len() - 1, log: log.clone() })
        }

        fn write(&self, stream: Stream, packet: &Packet) -> Result<(), String> {
            let mut l = self.log.lock().unwrap();
            let file = &mut l.files[self.index];
            // As the MP4 writer does: audio from before the file's start is not in it.
            if packet.time >= file.1 {
                file.2.push((stream, packet.time));
            }
            Ok(())
        }

        fn finish(self) -> Result<(), String> {
            self.log.lock().unwrap().files[self.index].3 = true;
            Ok(())
        }
    }

    /// `seconds` of 30 fps video (a keyframe every 2 s, `bytes` each frame) with audio arriving
    /// 100 ms after the video of its time, as encoders deliver it; finished parts are finished
    /// as the app does, in the meantime.
    fn record_parts(outputs: &mut Outputs<Parts>, log: &Arc<Mutex<PartLog>>, seconds: i64, bytes: usize) {
        let step = TICKS_PER_SECOND / 30;
        let frame = vec![0u8; bytes];
        for n in 0..seconds * 30 {
            let video = Packet { data: frame.as_slice().into(), time: n * step, duration: step, key: n % 60 == 0 };
            outputs.video(video, || Ok(log.clone()));
            if n >= 3 {
                outputs.audio(0, vec![Packet { data: vec![1; 8].into(), time: (n - 3) * step, duration: step, key: true }]);
            }
            for part in outputs.take_done_parts() {
                part.finish().unwrap();
            }
        }
    }

    /// The parts join exactly: each starts at a keyframe, video and audio go on from one part to
    /// the next without a gap or anything twice, and every part is finished.
    fn check_parts(log: &PartLog, step: i64) {
        let mut video: Vec<i64> = Vec::new();
        let mut audio: Vec<i64> = Vec::new();
        for (i, (_, start, written, finished)) in log.files.iter().enumerate() {
            assert!(finished, "part {} was not finished", i + 1);
            let first = written.iter().find(|(s, _)| *s == Stream::Video).map(|(_, t)| *t);
            assert_eq!(first, Some(*start), "part {} starts with its keyframe", i + 1);
            assert_eq!(start % (60 * step), 0, "part {} starts on a keyframe", i + 1);
            let end = log.files.get(i + 1).map_or(i64::MAX, |next| next.1);
            for (stream, time) in written {
                assert!(*time >= *start && *time < end, "part {}: {stream:?} at {time} is outside {start}..{end}", i + 1);
                match stream {
                    Stream::Video => video.push(*time),
                    Stream::Audio(_) => audio.push(*time),
                }
            }
        }
        for (name, times) in [("video", &video), ("audio", &audio)] {
            assert!(times.windows(2).all(|w| w[1] - w[0] == step), "{name} has a gap or a repeat");
        }
    }

    #[test]
    fn a_recording_is_cut_into_parts_at_keyframes_after_its_minutes() {
        let log = Arc::new(Mutex::new(PartLog::default()));
        let mut outputs = Outputs::<Parts>::default();
        outputs.set_split(crate::config::SplitMode::ByMinutes(1));
        let dir = std::env::temp_dir().join(format!("livox-parts-{}", std::process::id()));
        outputs.start_file(dir.join("2026-12-13 10-00-00.mp4"));
        record_parts(&mut outputs, &log, 150, 4);
        assert_eq!(outputs.part(), 3);
        assert_eq!(outputs.current_path(), Some(dir.join("2026-12-13 10-00-00_part03.mp4").as_path()), "the part being written is the one to repair");
        let last = outputs.take_file().unwrap();
        assert!(last.finish().is_ok());
        let log = log.lock().unwrap();
        let starts: Vec<i64> = log.files.iter().map(|f| (f.1 + TICKS_PER_SECOND / 2) / TICKS_PER_SECOND).collect();
        assert_eq!(starts, [0, 60, 120], "a part of 60 s, then the next at the first keyframe");
        let names: Vec<String> = log.files.iter().map(|f| f.0.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["2026-12-13 10-00-00.mp4", "2026-12-13 10-00-00_part02.mp4", "2026-12-13 10-00-00_part03.mp4"]);
        check_parts(&log, TICKS_PER_SECOND / 30);
    }

    #[test]
    fn a_recording_is_cut_into_parts_after_its_megabytes() {
        let log = Arc::new(Mutex::new(PartLog::default()));
        let mut outputs = Outputs::<Parts>::default();
        outputs.set_split(crate::config::SplitMode::BySizeMb(50));
        outputs.start_file(PathBuf::from("big.mp4"));
        // 512 KiB a frame: 15 MiB a second, 50 MiB after 3.3 s, so a part every 4 s (keyframes).
        record_parts(&mut outputs, &log, 13, 512 * 1024);
        outputs.take_file().unwrap().finish().unwrap();
        let log = log.lock().unwrap();
        let starts: Vec<i64> = log.files.iter().map(|f| (f.1 + TICKS_PER_SECOND / 2) / TICKS_PER_SECOND).collect();
        assert_eq!(starts, [0, 4, 8, 12]);
        check_parts(&log, TICKS_PER_SECOND / 30);
    }

    #[test]
    fn stopping_finishes_every_part_not_finished_yet() {
        let log = Arc::new(Mutex::new(PartLog::default()));
        let mut outputs = Outputs::<Parts>::default();
        outputs.set_split(crate::config::SplitMode::ByMinutes(1));
        outputs.start_file(PathBuf::from("rec.mp4"));
        let step = TICKS_PER_SECOND / 30;
        // Stopped right after a split: the part before still waits for its last audio.
        for n in 0..=(60 * 30) {
            outputs.video(Packet { duration: step, ..packet(n * step, n % 60 == 0) }, || Ok(log.clone()));
        }
        assert!(outputs.take_file().unwrap().finish().is_ok());
        let log = log.lock().unwrap();
        assert_eq!(log.files.len(), 2);
        assert!(log.files.iter().all(|f| f.3), "both parts finished");
    }

    #[test]
    fn an_encoder_making_hevc_or_av1_feeds_no_stream() {
        let mut outputs = Outputs::<Coded>::default();
        outputs.set_streamable(false);
        let (probe, sink) = crate::rtmp::StreamSink::for_test();
        assert!(!outputs.add_stream(0, sink), "FLV carries H.264 only");
        assert!(!outputs.has_streams());
        feed_coded(&mut outputs, 1, 0, 30);
        assert!(probe.items().is_empty(), "nothing reached the server");
        // A recording is made as usual meanwhile.
        outputs.set_streamable(true);
        let (_, sink) = crate::rtmp::StreamSink::for_test();
        assert!(outputs.add_stream(0, sink));
    }

    #[test]
    fn part_names_follow_the_first_one() {
        let dir = std::env::temp_dir();
        assert_eq!(part_path(&dir.join("a b.mp4"), 2), dir.join("a b_part02.mp4"));
        assert_eq!(part_path(&dir.join("a b_part02.mp4"), 3), dir.join("a b_part03.mp4"));
        assert_eq!(part_path(&dir.join("x.mp4"), 12), dir.join("x_part12.mp4"));
    }
}
