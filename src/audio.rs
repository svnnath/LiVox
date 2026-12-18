//! Audio inputs, their filters, a clock-driven mixer and the monitor.
//!
//! Each input runs on its own thread; the platform code (`platform::audio`) captures 48 kHz
//! stereo f32 and hands it over with `InputShared::deliver`, which runs the channel's filters
//! (mono downmix, RNNoise, noise gate, compressor: see `dsp`). Loopback capture delivers nothing
//! while the system is silent, so the mixer is driven by the recording clock and pads gaps with
//! silence; this keeps the audio tracks aligned with the video timestamps. The mixer applies each
//! channel's sync offset and sidechain ducking, and sums the channels into up to four tracks
//! (`TrackMask`), each kept from clipping by its own limiter. Channels set to be monitored are
//! also played on an output device (`Monitor`), whether or not anything is recorded.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use nnnoiseless::DenoiseState;
use serde::{Deserialize, Serialize};

use crate::dsp::{self, ChannelDsp, ChannelFilters, DelayLine, Ducker};
use crate::i18n::tr;
use crate::media::Clock;

pub use crate::platform::audio::{default_output, list_devices};

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// Upper bound on buffered samples per input, so idle inputs never grow unbounded.
const MAX_BUFFERED: usize = SAMPLE_RATE as usize * CHANNELS / 2; // 500 ms
/// Peak below which a meter shows -inf (−60 dB): silence, as far as the UI is concerned.
pub const METER_FLOOR: f32 = 0.001;
/// Latency above which the mixer drops the oldest input samples.
const MAX_LATENCY: usize = SAMPLE_RATE as usize * CHANNELS / 10; // 100 ms
/// What an input keeps buffered beyond the least it needed in the last second, against jitter.
const CUSHION: usize = SAMPLE_RATE as usize * CHANNELS / 100; // 10 ms
/// How long the limiter keeps a reduction before giving it back; longer than a cycle of the
/// lowest sounds, so the gain does not wobble within a sustained sound (which distorts it).
const HOLD: f32 = 0.05;
/// How long the limiter then takes to give back most of the volume it took (time constant).
const RELEASE: f32 = 0.2;
/// How long the mixer reports limiting after it last happened, so the UI can show it.
const LIMITING_HOLD: Duration = Duration::from_millis(1500);
/// Audio tracks of a recording, as in OBS. Track 1 is the stream's and the one players play.
pub const TRACKS: usize = 4;
/// What the monitor keeps of a channel at most: more is late, and is dropped down to
/// `MONITOR_TARGET` (the monitor is for listening, so it stays close to real time).
const MONITOR_LATENCY: usize = SAMPLE_RATE as usize * CHANNELS * 60 / 1000;
const MONITOR_TARGET: usize = SAMPLE_RATE as usize * CHANNELS * 20 / 1000;
/// What a monitored channel keeps for a monitor that is not reading it.
const MONITOR_MAX: usize = SAMPLE_RATE as usize * CHANNELS / 10;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum InputKind {
    System,
    /// Desktop audio without one process (and its children), by process id: the application
    /// captured on its own, which desktop audio would otherwise repeat.
    SystemExcept(u32),
    Microphone,
    /// The audio of one process (and its children), by process id.
    Application(u32),
    /// Phone Mirroring's sound, decoded from the phone's stream (`phone`): no device behind it.
    Phone,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub name: String,
}

/// The recording tracks a channel goes to: bit 0 is Track 1 (the stream's), up to Track 4.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TrackMask(pub u8);

impl Default for TrackMask {
    /// Track 1 only: the mix that is streamed and that players play.
    fn default() -> Self {
        Self(1)
    }
}

impl TrackMask {
    /// The usual multi-track layout (`Config::apply_track_preset`): Track 1 has everything,
    /// Track 2 desktop audio, Track 3 the microphone, Track 4 the applications.
    pub const DESKTOP: u8 = 0b0011;
    pub const MICROPHONE: u8 = 0b0101;
    pub const APPLICATIONS: u8 = 0b1001;

    pub fn has(self, track: usize) -> bool {
        track < TRACKS && self.0 & (1 << track) != 0
    }

    pub fn set(&mut self, track: usize, on: bool) {
        if track < TRACKS {
            if on { self.0 |= 1 << track } else { self.0 &= !(1 << track) }
        }
    }

    /// Only the four tracks there are (a hand-edited file may say anything).
    pub fn clamped(self) -> Self {
        Self(self.0 & ((1 << TRACKS) - 1))
    }
}

/// Whether a channel is heard on the monitoring device, and whether it is still recorded then.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MonitorMode {
    #[default]
    Off,
    /// Heard, and left out of the recording and the stream.
    MonitorOnly,
    MonitorAndOutput,
}

impl MonitorMode {
    pub const ALL: [Self; 3] = [Self::Off, Self::MonitorOnly, Self::MonitorAndOutput];

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => tr!("Monitor desactivado", "Monitor Off"),
            Self::MonitorOnly => tr!("Solo monitor (sin salida)", "Monitor Only (mute output)"),
            Self::MonitorAndOutput => tr!("Monitor y salida", "Monitor and Output"),
        }
    }

    pub fn monitored(self) -> bool {
        self != Self::Off
    }

    /// Whether the channel is in the recording and the stream.
    pub fn output(self) -> bool {
        self != Self::MonitorOnly
    }
}

/// What a channel does besides its volume: filters, monitoring and tracks. Read by the capture
/// thread and the mixer at every block, so a change applies within 10 ms, also while live.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelSettings {
    pub filters: ChannelFilters,
    pub monitor: MonitorMode,
    pub tracks: TrackMask,
}

impl ChannelSettings {
    pub fn clamped(self) -> Self {
        Self { filters: self.filters.clamped(), monitor: self.monitor, tracks: self.tracks.clamped() }
    }
}

/// The tracks a session records: Track 1 always, and with multi-track recording each other
/// track some recorded channel goes to (`channels`: each channel's settings).
pub fn output_tracks(multi_track: bool, channels: &[ChannelSettings]) -> Vec<usize> {
    if !multi_track {
        return vec![0];
    }
    (0..TRACKS).filter(|&t| t == 0 || channels.iter().any(|c| c.monitor.output() && c.tracks.has(t))).collect()
}

/// State shared between an input's capture thread, the mixer, the monitor and the UI.
pub struct InputShared {
    kind: InputKind,
    gain: AtomicU32,
    /// After the filters: what the meter shows.
    peak: AtomicU32,
    peak_l: AtomicU32,
    peak_r: AtomicU32,
    /// Before the gate and the compressor (after RNNoise), before the volume and the mute: what
    /// "Mic muted while talking" listens to, as a gate closed on a muted voice would hide it.
    raw_peak: AtomicU32,
    gate_open: AtomicBool,
    gain_reduction: AtomicU32,
    denoise: AtomicBool,
    stop: AtomicBool,
    settings: Mutex<ChannelSettings>,
    buffer: Mutex<VecDeque<f32>>,
    /// The filtered sound, for the monitor, while the channel is monitored.
    monitor: Mutex<VecDeque<f32>>,
    error: Mutex<Option<String>>,
    /// Only used by the capture thread; kept while noise suppression is on.
    denoiser: Mutex<Option<Denoiser>>,
    dsp: Mutex<ChannelDsp>,
    /// Woken when the input starts to make sound, so a silent, idle UI can repaint rarely.
    repaint: Option<eframe::egui::Context>,
}

impl InputShared {
    fn new(kind: InputKind, gain: f32, repaint: Option<eframe::egui::Context>) -> Self {
        Self {
            kind,
            gain: AtomicU32::new(gain.to_bits()),
            peak: AtomicU32::new(0),
            peak_l: AtomicU32::new(0),
            peak_r: AtomicU32::new(0),
            raw_peak: AtomicU32::new(0),
            gate_open: AtomicBool::new(true),
            gain_reduction: AtomicU32::new(0),
            denoise: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            settings: Mutex::new(ChannelSettings::default()),
            buffer: Mutex::new(VecDeque::with_capacity(MAX_BUFFERED)),
            monitor: Mutex::new(VecDeque::new()),
            error: Mutex::new(None),
            denoiser: Mutex::new(None),
            dsp: Mutex::new(ChannelDsp::default()),
            repaint,
        }
    }

    pub fn set_gain(&self, gain: f32) {
        self.gain.store(gain.to_bits(), Ordering::Relaxed);
    }

    pub fn set_denoise(&self, on: bool) {
        self.denoise.store(on, Ordering::Relaxed);
    }

    /// The channel's filters, monitoring and tracks, from the next block on.
    pub fn set_settings(&self, settings: ChannelSettings) {
        *self.settings.lock().unwrap() = settings.clamped();
    }

    pub fn settings(&self) -> ChannelSettings {
        *self.settings.lock().unwrap()
    }

    pub(crate) fn gain(&self) -> f32 {
        f32::from_bits(self.gain.load(Ordering::Relaxed))
    }

    /// Stereo L/R peak amplitudes (0..1) of the most recent captured block, after the filters
    /// and before the volume.
    pub fn stereo_peaks(&self) -> (f32, f32) {
        (f32::from_bits(self.peak_l.load(Ordering::Relaxed)), f32::from_bits(self.peak_r.load(Ordering::Relaxed)))
    }

    /// The peak of the last block before the gate and the compressor, the volume and the mute.
    pub fn raw_peak(&self) -> f32 {
        f32::from_bits(self.raw_peak.load(Ordering::Relaxed))
    }

    /// Whether the noise gate lets sound through (always, without a gate).
    pub fn gate_open(&self) -> bool {
        self.gate_open.load(Ordering::Relaxed)
    }

    /// How much the compressor took off in the last block, in dB.
    pub fn gain_reduction_db(&self) -> f32 {
        f32::from_bits(self.gain_reduction.load(Ordering::Relaxed))
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }

    /// Whether the capture thread should stop.
    pub(crate) fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Captured interleaved stereo samples, filtered, for the meter, the mixer and the monitor.
    pub(crate) fn deliver(&self, mut samples: Vec<f32>) {
        let settings = self.settings();
        if settings.filters.mono {
            dsp::downmix(&mut samples);
        }
        let mut denoiser = self.denoiser.lock().unwrap();
        if self.denoise.load(Ordering::Relaxed) {
            samples = denoiser.get_or_insert_with(Denoiser::new).process(&samples);
        } else {
            *denoiser = None;
        }
        drop(denoiser);
        self.raw_peak.store(dsp::peak(&samples).to_bits(), Ordering::Relaxed);
        let meter = self.dsp.lock().unwrap().process(&settings.filters, &mut samples);
        self.gate_open.store(meter.gate_open, Ordering::Relaxed);
        self.gain_reduction.store(meter.gain_reduction_db.to_bits(), Ordering::Relaxed);
        let (peak_l, peak_r) = samples.as_chunks::<2>().0.iter().fold((0f32, 0f32), |(pl, pr), &[l, r]| (pl.max(l.abs()), pr.max(r.abs())));
        let peak = peak_l.max(peak_r);
        let mut monitor = self.monitor.lock().unwrap();
        if settings.monitor.monitored() {
            monitor.extend(samples.iter().copied());
            let excess = monitor.len().saturating_sub(MONITOR_MAX);
            monitor.drain(..excess - excess % CHANNELS);
        } else if !monitor.is_empty() {
            monitor.clear();
        }
        drop(monitor);
        let mut buf = self.buffer.lock().unwrap();
        buf.extend(samples);
        let excess = buf.len().saturating_sub(MAX_BUFFERED);
        buf.drain(..excess);
        drop(buf);
        self.peak_l.store(peak_l.to_bits(), Ordering::Relaxed);
        self.peak_r.store(peak_r.to_bits(), Ordering::Relaxed);
        let before = f32::from_bits(self.peak.swap(peak.to_bits(), Ordering::Relaxed));
        if wakes(before, peak)
            && let Some(ctx) = &self.repaint
        {
            ctx.request_repaint();
        }
    }

    /// Nothing was captured this time: the meter drops to zero.
    pub(crate) fn silent(&self) {
        self.peak.store(0, Ordering::Relaxed);
        self.peak_l.store(0, Ordering::Relaxed);
        self.peak_r.store(0, Ordering::Relaxed);
        self.raw_peak.store(0, Ordering::Relaxed);
    }
}

pub struct Input {
    pub kind: InputKind,
    /// The device it was started on; `None` follows the default one.
    pub device: Option<String>,
    pub shared: Arc<InputShared>,
    thread: Option<JoinHandle<()>>,
}

impl Input {
    /// Starts capturing from `device_id`, or the system default device when `None`. `repaint` is
    /// woken when the input goes from silence to sound.
    pub fn start(kind: InputKind, device_id: Option<String>, gain: f32, repaint: Option<eframe::egui::Context>) -> Self {
        let device = device_id.clone();
        Self::start_with(kind, device_id, gain, repaint, move |shared| {
            crate::platform::audio::capture(kind, device.as_deref(), shared).map_err(|e| e.to_string())
        })
    }

    /// Runs the capture on its own thread; tests supply an input without opening a device.
    fn start_with(
        kind: InputKind,
        device_id: Option<String>,
        gain: f32,
        repaint: Option<eframe::egui::Context>,
        capture: impl FnOnce(&InputShared) -> Result<(), String> + Send + 'static,
    ) -> Self {
        let shared = Arc::new(InputShared::new(kind, gain, repaint));
        let thread = thread::Builder::new()
            .name(format!("audio-{kind:?}"))
            .spawn({
                let shared = shared.clone();
                move || {
                    let result = capture(&shared);
                    if !shared.stopped() {
                        let why = result.err().unwrap_or_else(|| {
                            tr!("la entrada de audio dejó de enviar sonido", "the audio input stopped sending sound").to_owned()
                        });
                        *shared.error.lock().unwrap() = Some(why);
                    }
                    shared.silent();
                }
            })
            .expect("spawn audio thread");
        Self { kind, device: device_id, shared, thread: Some(thread) }
    }
}

impl Input {
    /// An input fed from elsewhere with `InputShared::deliver` (Phone Mirroring's decoder), with
    /// no capture thread of its own: it is the channel, its meter, filters and monitoring.
    pub fn external(kind: InputKind, gain: f32, repaint: Option<eframe::egui::Context>) -> Self {
        Self { kind, device: None, shared: Arc::new(InputShared::new(kind, gain, repaint)), thread: None }
    }
}

#[cfg(test)]
impl Input {
    /// An input with no device behind it, for tests elsewhere. It runs until stopped, as a
    /// working one does: ending by itself would count as a failed input.
    pub(crate) fn idle(kind: InputKind) -> Self {
        Self::start_with(kind, None, 1.0, None, |shared| {
            while !shared.stopped() {
                thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        })
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// RNNoise noise suppression (as in OBS's filter). It works on mono 10 ms frames at 48 kHz,
/// so stereo input is downmixed and the result duplicated to both channels.
struct Denoiser {
    state: Box<DenoiseState<'static>>,
    pending: Vec<f32>,
    /// RNNoise's first frame contains artifacts; it is replaced by silence.
    first: bool,
}

impl Denoiser {
    fn new() -> Self {
        Self { state: DenoiseState::new(), pending: Vec::new(), first: true }
    }

    /// Interleaved stereo in, interleaved stereo out, delayed by under one frame.
    fn process(&mut self, stereo: &[f32]) -> Vec<f32> {
        // RNNoise expects 16-bit sample values.
        self.pending.extend(stereo.as_chunks::<2>().0.iter().map(|[l, r]| (l + r) * 0.5 * 32768.0));
        let mut out = Vec::with_capacity(stereo.len() + DenoiseState::FRAME_SIZE * 2);
        let mut frame = [0f32; DenoiseState::FRAME_SIZE];
        for input in self.pending.as_chunks::<{ DenoiseState::FRAME_SIZE }>().0 {
            self.state.process_frame(&mut frame, input);
            if std::mem::take(&mut self.first) {
                frame.fill(0.0);
            }
            out.extend(frame.iter().flat_map(|s| [s / 32768.0; 2]));
        }
        let done = self.pending.len() / DenoiseState::FRAME_SIZE * DenoiseState::FRAME_SIZE;
        self.pending.drain(..done);
        out
    }
}

/// Mixes the given inputs into 16-bit PCM following the recording clock, one stream per track.
pub struct Mixer {
    stop: Arc<AtomicBool>,
    /// When a track's channels last added up to more than full scale.
    limited_at: Arc<Mutex<Option<Instant>>>,
    thread: Option<JoinHandle<()>>,
}

impl Mixer {
    /// Starts mixing once `ready` becomes true (the encoder has restarted `clock`), delivering
    /// to `sink` a PCM block for each of `tracks` (track numbers from 0, Track 1 first), in that
    /// order.
    pub fn start(
        inputs: Vec<Arc<InputShared>>,
        tracks: Vec<usize>,
        ready: Arc<AtomicBool>,
        clock: Arc<Clock>,
        mut sink: impl FnMut(Vec<Vec<u8>>) + Send + 'static,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let limited_at: Arc<Mutex<Option<Instant>>> = Arc::default();
        let thread = thread::Builder::new()
            .name("audio-mixer".into())
            .spawn({
                let (stop, limited_at) = (stop.clone(), limited_at.clone());
                move || {
                    while !ready.load(Ordering::Acquire) {
                        if stop.load(Ordering::Relaxed) {
                            return;
                        }
                        thread::sleep(Duration::from_millis(2));
                    }
                    let clear = || inputs.iter().for_each(|i| i.buffer.lock().unwrap().clear());
                    clear();
                    let mut produced: u64 = 0;
                    let mut state = MixState::new(inputs.len(), tracks);
                    while !stop.load(Ordering::Relaxed) {
                        thread::sleep(Duration::from_millis(10));
                        let due = (clock.elapsed().as_secs_f64() * SAMPLE_RATE as f64) as u64;
                        let frames = due.saturating_sub(produced) as usize;
                        if frames == 0 {
                            continue;
                        }
                        produced += frames as u64;
                        mix_block(&inputs, frames * CHANNELS, &mut state);
                        let mut blocks = Vec::with_capacity(state.outs.len());
                        let mut limited = false;
                        for (out, limiter) in state.outs.iter_mut().zip(&mut state.limiters) {
                            limited |= limiter.process(out);
                            blocks.push(out.iter().flat_map(|s| ((s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16).to_le_bytes()).collect());
                        }
                        if limited {
                            *limited_at.lock().unwrap() = Some(Instant::now());
                        }
                        sink(blocks);
                    }
                }
            })
            .expect("spawn mixer thread");
        Self { stop, limited_at, thread: Some(thread) }
    }

    /// Whether the inputs went over full scale in the last moments, so the limiter is lowering
    /// the volume: a sign that some volume should come down.
    pub fn limiting(&self) -> bool {
        self.limited_at.lock().unwrap().is_some_and(|t| t.elapsed() < LIMITING_HOLD)
    }
}

impl Drop for Mixer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Whether a peak going from `before` to `now` is sound starting after silence.
fn wakes(before: f32, now: f32) -> bool {
    before <= METER_FLOOR && now > METER_FLOOR
}

/// Keeps the mix within full scale. Each input is at most full scale, but together they can
/// add up to more, which used to be clipped flat. When that would happen the gain drops at once
/// to just fit, stays there for `HOLD` and recovers over about `RELEASE`; a mix that fits
/// passes unchanged.
struct Limiter {
    gain: f32,
    /// Frames left before the gain starts to recover.
    hold: u32,
    /// Share of the way back to the wanted gain covered per frame.
    release: f32,
}

impl Limiter {
    fn new() -> Self {
        Self { gain: 1.0, hold: 0, release: 1.0 - (-1.0 / (RELEASE * SAMPLE_RATE as f32)).exp() }
    }

    /// Limits interleaved stereo in place; returns whether the mix went over full scale.
    fn process(&mut self, mix: &mut [f32]) -> bool {
        let mut over = false;
        for frame in mix.as_chunks_mut::<CHANNELS>().0 {
            let peak = frame.iter().fold(0f32, |p, s| p.max(s.abs()));
            // Both channels share the gain, so the stereo image does not shift.
            let fit = if peak > 1.0 { 1.0 / peak } else { 1.0 };
            over |= peak > 1.0;
            if fit <= self.gain {
                // Also when a held reduction is just enough: keep holding it.
                if fit < 1.0 {
                    self.hold = (HOLD * SAMPLE_RATE as f32) as u32;
                }
                self.gain = fit;
            } else if self.hold > 0 {
                self.hold -= 1;
            } else {
                self.gain += (fit - self.gain) * self.release;
            }
            if self.gain < 1.0 {
                frame.iter_mut().for_each(|s| *s *= self.gain);
            }
        }
        over
    }
}

/// The least an input had left buffered after a block, over about a second of audio: what it
/// holds beyond that is delay it does not need, left by a stall (the gap was filled with silence
/// and the late sound then played after it) or by a device a little faster than the clock.
#[derive(Clone)]
struct Backlog {
    least: usize,
    mixed: usize,
}

impl Default for Backlog {
    fn default() -> Self {
        Self { least: usize::MAX, mixed: 0 }
    }
}

/// What the mixer keeps from block to block: per input its backlog, sync delay, ducking and
/// the block taken from it; per track its mix and limiter.
struct MixState {
    backlogs: Vec<Backlog>,
    delays: Vec<DelayLine>,
    duckers: Vec<Ducker>,
    blocks: Vec<Vec<f32>>,
    tracks: Vec<usize>,
    outs: Vec<Vec<f32>>,
    limiters: Vec<Limiter>,
}

impl MixState {
    fn new(inputs: usize, tracks: Vec<usize>) -> Self {
        let tracks = if tracks.is_empty() { vec![0] } else { tracks };
        Self {
            backlogs: vec![Backlog::default(); inputs],
            delays: vec![DelayLine::default(); inputs],
            duckers: vec![Ducker::default(); inputs],
            blocks: vec![Vec::new(); inputs],
            outs: vec![Vec::new(); tracks.len()],
            limiters: tracks.iter().map(|_| Limiter::new()).collect(),
            tracks,
        }
    }
}

/// Mixes `samples` interleaved samples of every input into each track of `state.outs`.
fn mix_block(inputs: &[Arc<InputShared>], samples: usize, state: &mut MixState) {
    let settings: Vec<ChannelSettings> = inputs.iter().map(|i| i.settings()).collect();
    let offsets: Vec<i32> = settings.iter().map(|s| s.filters.sync_offset_ms).collect();
    for (delay, frames) in state.delays.iter_mut().zip(dsp::sync_delays(&offsets)) {
        if delay.delay() != frames {
            delay.set_delay(frames);
        }
    }
    for (i, input) in inputs.iter().enumerate() {
        let block = &mut state.blocks[i];
        block.clear();
        block.resize(samples, 0.0);
        let gain = input.gain();
        let mut buf = input.buffer.lock().unwrap();
        // Bound latency at once if a device delivers far faster than the clock.
        let excess = buf.len().saturating_sub(samples + MAX_LATENCY);
        buf.drain(..excess);
        let take = buf.len().min(samples);
        for (o, s) in block.iter_mut().zip(buf.drain(..take)) {
            *o = s * gain;
        }
        // Once a second, give back the delay that was never needed, keeping a cushion.
        let backlog = &mut state.backlogs[i];
        backlog.least = backlog.least.min(buf.len());
        backlog.mixed += samples;
        if backlog.mixed >= SAMPLE_RATE as usize * CHANNELS {
            let extra = backlog.least.saturating_sub(CUSHION);
            buf.drain(..extra - extra % CHANNELS);
            *backlog = Backlog::default();
        }
        drop(buf);
        state.delays[i].process(block);
    }
    // Mic/Aux as heard (filtered, at its volume, muted or not) is what ducks the others.
    let trigger = inputs
        .iter()
        .zip(&state.blocks)
        .filter(|(input, _)| input.kind == InputKind::Microphone)
        .map(|(_, block)| dsp::peak(block))
        .fold(0f32, f32::max);
    for (i, input) in inputs.iter().enumerate() {
        if input.kind != InputKind::Microphone {
            state.duckers[i].process(&settings[i].filters.ducking, trigger, &mut state.blocks[i]);
        }
    }
    for (out, &track) in state.outs.iter_mut().zip(&state.tracks) {
        out.clear();
        out.resize(samples, 0.0);
        for (block, s) in state.blocks.iter().zip(&settings) {
            if s.monitor.output() && s.tracks.has(track) {
                for (o, v) in out.iter_mut().zip(block) {
                    *o += v;
                }
            }
        }
    }
}

/// The monitored channels, as the monitor's output thread reads them.
pub struct MonitorFeed {
    inputs: Vec<Arc<InputShared>>,
    stop: AtomicBool,
}

impl MonitorFeed {
    pub(crate) fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// `frames` of the monitored channels mixed at their volume, into `out` (interleaved
    /// stereo); silence where they have nothing yet. A channel more than `MONITOR_LATENCY`
    /// behind is brought back to `MONITOR_TARGET` first.
    pub(crate) fn fill(&self, frames: usize, out: &mut Vec<f32>) {
        out.clear();
        out.resize(frames * CHANNELS, 0.0);
        for input in &self.inputs {
            if !input.settings().monitor.monitored() {
                continue;
            }
            let gain = input.gain();
            let mut buf = input.monitor.lock().unwrap();
            if buf.len() > MONITOR_LATENCY {
                let late = buf.len() - MONITOR_TARGET;
                buf.drain(..late - late % CHANNELS);
            }
            let take = buf.len().min(out.len());
            for (o, s) in out.iter_mut().zip(buf.drain(..take)) {
                *o += s * gain;
            }
        }
        out.iter_mut().for_each(|s| *s = s.clamp(-1.0, 1.0));
    }
}

/// Plays the monitored channels on an output device (Windows' default one with `None`), on a
/// thread of its own, until dropped.
pub struct Monitor {
    pub device: Option<String>,
    feed: Arc<MonitorFeed>,
    error: Arc<Mutex<Option<String>>>,
    thread: Option<JoinHandle<()>>,
}

impl Monitor {
    pub fn start(device: Option<String>, inputs: Vec<Arc<InputShared>>) -> Self {
        let feed = Arc::new(MonitorFeed { inputs, stop: AtomicBool::new(false) });
        let error: Arc<Mutex<Option<String>>> = Arc::default();
        let thread = thread::Builder::new()
            .name("audio-monitor".into())
            .spawn({
                let (feed, error, device) = (feed.clone(), error.clone(), device.clone());
                move || {
                    if let Err(e) = crate::platform::audio::monitor(device.as_deref(), &feed)
                        && !feed.stopped()
                    {
                        *error.lock().unwrap() = Some(e.to_string());
                    }
                }
            })
            .ok();
        Self { device, feed, error, thread }
    }

    /// The inputs it plays (to tell whether another set needs another monitor).
    pub fn inputs(&self) -> &[Arc<InputShared>] {
        &self.feed.inputs
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.feed.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::DuckingConfig;

    fn input_with(samples: &[f32], gain: f32) -> Arc<InputShared> {
        input_of(InputKind::System, samples, gain, ChannelSettings::default())
    }

    fn input_of(kind: InputKind, samples: &[f32], gain: f32, settings: ChannelSettings) -> Arc<InputShared> {
        let input = InputShared::new(kind, gain, None);
        input.buffer.lock().unwrap().extend(samples);
        input.set_settings(settings);
        Arc::new(input)
    }

    /// One block of Track 1 only.
    fn mix_one(inputs: &[Arc<InputShared>], samples: usize, state: &mut MixState) -> Vec<f32> {
        mix_block(inputs, samples, state);
        state.outs[0].clone()
    }

    #[test]
    fn an_ended_input_leaves_both_meters_silent() {
        for fails in [false, true] {
            let mut input = Input::start_with(InputKind::Microphone, None, 1.0, None, move |shared| {
                shared.deliver(vec![0.5, -0.75]);
                assert_eq!(shared.stereo_peaks(), (0.5, 0.75));
                if fails { Err("device disconnected".into()) } else { Ok(()) }
            });
            input.thread.take().unwrap().join().unwrap();
            assert_eq!(input.shared.stereo_peaks(), (0.0, 0.0), "frozen meters after capture ended (error: {fails})");
            if fails {
                assert_eq!(input.shared.error().as_deref(), Some("device disconnected"));
            } else {
                assert!(input.shared.error().is_some(), "a clean but unexpected exit was not reported");
            }
        }
    }

    #[test]
    fn an_unexpected_clean_audio_exit_is_reported_for_retry() {
        // A Linux appsink reaching EOS returns Ok, but this is a dead input, not silence.
        let mut input = Input::start_with(InputKind::Microphone, None, 1.0, None, |_| Ok(()));
        input.thread.take().unwrap().join().unwrap();
        assert!(input.shared.error().is_some(), "Settings and the next recording would never retry this input");
    }

    #[test]
    fn stopping_an_audio_input_does_not_report_a_failure() {
        for fails in [false, true] {
            let input = Input::start_with(InputKind::Microphone, None, 1.0, None, move |shared| {
                while !shared.stopped() {
                    thread::sleep(Duration::from_millis(1));
                }
                if fails { Err("device closed".into()) } else { Ok(()) }
            });
            let shared = input.shared.clone();
            drop(input);
            assert!(shared.error().is_none(), "the requested stop was reported as an input failure");
        }
    }

    #[test]
    fn a_sleep_of_the_computer_is_not_mixed_as_one_block() {
        let clock = Arc::new(Clock::new());
        let blocks = Arc::new(Mutex::new(Vec::new()));
        let mixer = Mixer::start(vec![input_with(&[], 1.0)], vec![0], Arc::new(AtomicBool::new(true)), clock.clone(), {
            let blocks = blocks.clone();
            move |pcm: Vec<Vec<u8>>| blocks.lock().unwrap().push(pcm[0].len())
        });
        thread::sleep(Duration::from_millis(50));
        // Ten minutes asleep: they were allocated, encoded and written at once (and an
        // overnight sleep ran out of memory).
        clock.move_on(Duration::from_secs(600));
        thread::sleep(Duration::from_millis(100));
        drop(mixer);
        let largest = blocks.lock().unwrap().iter().copied().max().unwrap();
        assert!(largest <= SAMPLE_RATE as usize * CHANNELS * 2, "a block of {largest} bytes");
    }

    #[test]
    fn mixes_with_gain_and_pads_silence() {
        let a = input_with(&[0.5, 0.5], 1.0);
        let b = input_with(&[0.2, 0.2, 0.2, 0.2], 0.5);
        let mut state = MixState::new(2, vec![0]);
        assert_eq!(mix_one(&[a.clone(), b], 4, &mut state), vec![0.6, 0.6, 0.1, 0.1]);
        assert!(a.buffer.lock().unwrap().is_empty());
    }

    /// A 50 Hz tone: low sounds are where a limiter's gain would wobble from cycle to cycle.
    fn sine(amplitude: f32, seconds: f32) -> Vec<f32> {
        let frames = (SAMPLE_RATE as f32 * seconds) as usize;
        (0..frames)
            .flat_map(|i| [amplitude * (i as f32 * 50.0 * std::f32::consts::TAU / SAMPLE_RATE as f32).sin(); 2])
            .collect()
    }

    #[test]
    fn inputs_adding_up_past_full_scale_are_limited_not_clipped() {
        // Two inputs at 0.7 add up to 1.4.
        let samples = sine(0.7, 0.5).len();
        let inputs = [input_with(&sine(0.7, 0.5), 1.0), input_with(&sine(0.7, 0.5), 1.0)];
        let mut mix = mix_one(&inputs, samples, &mut MixState::new(2, vec![0]));
        let summed = mix.clone();
        let limited = Limiter::new().process(&mut mix);
        assert!(mix.iter().all(|s| s.abs() <= 1.0), "nothing left over full scale");
        // Past the first cycle (20 ms) the wave keeps its shape: every sample is scaled by about the
        // same gain, where clipping would leave the peaks at 1/1.4 of the rest.
        let ratios: Vec<f32> =
            summed.iter().zip(&mix).skip(SAMPLE_RATE as usize * CHANNELS / 50).filter(|(s, _)| s.abs() > 0.1).map(|(s, o)| o / s).collect();
        let (low, high) = ratios.iter().fold((f32::MAX, 0f32), |(l, h), r| (l.min(*r), h.max(*r)));
        assert!(high / low < 1.001, "gain varied from {low} to {high}");
        assert!((0.70..0.73).contains(&low), "gain {low} is about 1/1.4");
        assert!(limited);
    }

    #[test]
    fn a_mix_within_full_scale_is_untouched() {
        let mut mix = [sine(0.6, 0.1), sine(-0.4, 0.1)].concat();
        let before = mix.clone();
        let mut limiter = Limiter::new();
        assert!(!limiter.process(&mut mix));
        assert_eq!(mix, before);
    }

    #[test]
    fn only_sound_after_silence_wakes_the_ui() {
        assert!(wakes(0.0, 0.5));
        assert!(wakes(METER_FLOOR, 0.01));
        assert!(!wakes(0.5, 0.6), "already sounding: the UI is repainting anyway");
        assert!(!wakes(0.0, 0.0005), "below the floor the meter still shows -inf");
        assert!(!wakes(0.5, 0.0));
    }

    #[test]
    fn denoiser_keeps_the_stream_length_in_whole_frames() {
        let mut d = Denoiser::new();
        let frame = DenoiseState::FRAME_SIZE;
        assert_eq!(d.process(&vec![0.0; 300 * 2]).len(), 0); // under one frame: held back
        assert_eq!(d.process(&vec![0.0; 700 * 2]).len(), 2 * frame * 2); // 1000 mono samples: two frames
        assert_eq!(d.pending.len(), 1000 - 2 * frame);
    }

    #[test]
    fn denoiser_keeps_silence_silent() {
        let output = Denoiser::new().process(&vec![0.0; SAMPLE_RATE as usize * 2]);
        assert!(!output.is_empty());
        assert!(output.iter().all(|s| s.abs() < 1e-4));
    }

    #[test]
    fn a_stall_does_not_leave_the_input_late_for_good() {
        let input = input_with(&[], 1.0);
        let mut state = MixState::new(1, vec![0]);
        let block = SAMPLE_RATE as usize * CHANNELS / 100; // 10 ms, as the mixer runs
        let deliver = |blocks: usize| input.buffer.lock().unwrap().extend(vec![0.5f32; block * blocks]);
        // Steady, then the input's thread stalls for 50 ms and catches up all at once: from then
        // on it has 50 ms waiting at every block, 50 ms of delay against the video.
        for tick in 0..300 {
            match tick {
                100..105 => {}
                105 => deliver(6),
                _ => deliver(1),
            }
            mix_block(std::slice::from_ref(&input), block, &mut state);
        }
        let left = input.buffer.lock().unwrap().len();
        assert!(left <= CUSHION, "{left} samples still waiting: the delay stayed");
    }

    #[test]
    fn drops_oldest_samples_beyond_latency_bound() {
        let data: Vec<f32> = (0..(MAX_LATENCY + 10)).map(|i| i as f32).collect();
        let a = input_with(&data, 1.0);
        let out = mix_one(std::slice::from_ref(&a), 4, &mut MixState::new(1, vec![0]));
        // Six oldest samples dropped, then four consumed.
        assert_eq!(out[0], 6.0);
        assert_eq!(a.buffer.lock().unwrap().len(), MAX_LATENCY);
    }

    fn routed(tracks: u8, monitor: MonitorMode) -> ChannelSettings {
        ChannelSettings { tracks: TrackMask(tracks), monitor, ..ChannelSettings::default() }
    }

    #[test]
    fn each_track_mixes_the_channels_routed_to_it() {
        // Desktop on Tracks 1 and 2, Mic on 1 and 3, an application on 1 and 4, and music on
        // Track 1 only (streamed, kept out of the VOD tracks).
        let desktop = input_of(InputKind::System, &[0.1; 4], 1.0, routed(0b0011, MonitorMode::Off));
        let mic = input_of(InputKind::Microphone, &[0.2; 4], 1.0, routed(0b0101, MonitorMode::Off));
        let app = input_of(InputKind::Application(7), &[0.4; 4], 1.0, routed(0b1001, MonitorMode::MonitorAndOutput));
        let music = input_of(InputKind::Application(8), &[0.05; 4], 1.0, routed(0b0001, MonitorMode::Off));
        let mut state = MixState::new(4, vec![0, 1, 2, 3]);
        mix_block(&[desktop, mic, app, music], 4, &mut state);
        let first = |t: usize| state.outs[t][0];
        assert!((first(0) - 0.75).abs() < 1e-6, "Track 1 has them all: {}", first(0));
        assert_eq!((first(1), first(2), first(3)), (0.1, 0.2, 0.4));
    }

    #[test]
    fn a_monitor_only_channel_stays_out_of_every_track() {
        let heard = input_of(InputKind::Application(1), &[0.3; 4], 1.0, routed(0b1111, MonitorMode::MonitorOnly));
        let desktop = input_of(InputKind::System, &[0.1; 4], 1.0, ChannelSettings::default());
        let mut state = MixState::new(2, vec![0, 1]);
        mix_block(&[heard, desktop], 4, &mut state);
        assert_eq!((state.outs[0][0], state.outs[1][0]), (0.1, 0.0));
    }

    #[test]
    fn the_tracks_recorded_follow_the_routing() {
        let channels = [routed(0b0011, MonitorMode::Off), routed(0b1000, MonitorMode::MonitorOnly)];
        assert_eq!(output_tracks(false, &channels), [0], "multi-track off: one encoder");
        // Track 4 only has a monitor-only channel: not recorded.
        assert_eq!(output_tracks(true, &channels), [0, 1]);
        assert_eq!(output_tracks(true, &[]), [0], "Track 1 always");
        let all = [routed(0b0011, MonitorMode::Off), routed(0b0101, MonitorMode::Off), routed(0b1001, MonitorMode::MonitorAndOutput)];
        assert_eq!(output_tracks(true, &all), [0, 1, 2, 3]);
    }

    #[test]
    fn sync_offsets_shift_the_channels_against_each_other() {
        let frames = 4800; // 100 ms
        let block = |v: f32| vec![v; frames * CHANNELS];
        let late = input_of(InputKind::System, &[], 1.0, ChannelSettings { filters: ChannelFilters { sync_offset_ms: 50, ..ChannelFilters::default() }, ..ChannelSettings::default() });
        let early = input_of(InputKind::Microphone, &[], 1.0, ChannelSettings { filters: ChannelFilters { sync_offset_ms: -50, ..ChannelFilters::default() }, ..ChannelSettings::default() });
        let mut state = MixState::new(2, vec![0, 1]);
        // Separate tracks, to see each channel on its own.
        late.set_settings(ChannelSettings { tracks: TrackMask(0b01), ..late.settings() });
        early.set_settings(ChannelSettings { tracks: TrackMask(0b10), ..early.settings() });
        late.buffer.lock().unwrap().extend(block(0.5));
        early.buffer.lock().unwrap().extend(block(0.25));
        mix_block(&[late.clone(), early.clone()], frames * CHANNELS, &mut state);
        // The latest one: +50 ms, and the 50 ms the earliest one is ahead: 100 ms, 4800 frames.
        let first_sound = |out: &[f32]| out.iter().position(|&s| s != 0.0).map(|i| i / CHANNELS);
        assert_eq!(first_sound(&state.outs[0]), None, "all of the first 100 ms is the delay");
        assert_eq!(first_sound(&state.outs[1]), Some(0), "the negative offset is not delayed");
        late.buffer.lock().unwrap().extend(block(0.5));
        early.buffer.lock().unwrap().extend(block(0.25));
        mix_block(&[late, early], frames * CHANNELS, &mut state);
        assert_eq!(first_sound(&state.outs[0]), Some(0));
        assert!(state.outs[0].iter().all(|&s| s == 0.5), "on without a gap");
    }

    #[test]
    fn the_mic_ducks_desktop_audio_but_not_itself() {
        let ducking = ChannelFilters { ducking: DuckingConfig { enabled: true, ..DuckingConfig::default() }, ..ChannelFilters::default() };
        let game = input_of(InputKind::System, &[], 1.0, ChannelSettings { filters: ducking, tracks: TrackMask(0b01), ..ChannelSettings::default() });
        let mic = input_of(InputKind::Microphone, &[], 1.0, ChannelSettings { filters: ducking, tracks: TrackMask(0b10), ..ChannelSettings::default() });
        let mut state = MixState::new(2, vec![0, 1]);
        let block = 480 * CHANNELS;
        let mut run = |mic_level: f32, blocks: usize| {
            for _ in 0..blocks {
                game.buffer.lock().unwrap().extend(vec![0.5; block]);
                mic.buffer.lock().unwrap().extend(vec![mic_level; block]);
                mix_block(&[game.clone(), mic.clone()], block, &mut state);
            }
            (*state.outs[0].last().unwrap(), *state.outs[1].last().unwrap())
        };
        let (quiet_game, _) = run(0.0, 10);
        assert_eq!(quiet_game, 0.5);
        let (ducked, voice) = run(0.3, 40);
        assert!((dsp::gain_to_db(ducked / 0.5) + 10.0).abs() < 0.1, "{ducked}");
        assert_eq!(voice, 0.3, "the trigger is not ducked");
        let (back, _) = run(0.0, 400);
        assert!((back - 0.5).abs() < 0.001, "{back}");
    }

    #[test]
    fn the_meter_shows_the_filtered_sound_and_the_raw_peak_stays_for_the_mute_warning() {
        let input = InputShared::new(InputKind::Microphone, 0.0, None);
        let gate = dsp::NoiseGateConfig { enabled: true, ..dsp::NoiseGateConfig::default() };
        input.set_settings(ChannelSettings { filters: ChannelFilters { gate, ..ChannelFilters::default() }, ..ChannelSettings::default() });
        // A quiet voice under the gate's opening level, while muted (gain 0).
        input.deliver(vec![0.02; 960]);
        assert_eq!(input.stereo_peaks(), (0.0, 0.0), "the gate is closed: the meter shows silence");
        assert!(!input.gate_open());
        assert_eq!(input.raw_peak(), 0.02, "what the mute warning hears");
        input.deliver(vec![0.5; 9600]);
        assert!(input.gate_open());
        assert_eq!(input.stereo_peaks(), (0.5, 0.5));
    }

    #[test]
    fn the_compressor_reports_its_reduction_and_mono_is_applied_first() {
        let input = InputShared::new(InputKind::Microphone, 1.0, None);
        let compressor = dsp::CompressorConfig { enabled: true, ..dsp::CompressorConfig::default() };
        input.set_settings(ChannelSettings { filters: ChannelFilters { mono: true, compressor, ..ChannelFilters::default() }, ..ChannelSettings::default() });
        // Left only: 1.0 in the left becomes 0.5 in both, then compressed.
        input.deliver((0..9600).flat_map(|_| [1.0, 0.0]).collect());
        let (l, r) = input.stereo_peaks();
        assert_eq!(l, r, "mono");
        assert!(input.gain_reduction_db() > 8.0, "{}", input.gain_reduction_db());
    }

    #[test]
    fn the_monitor_plays_the_monitored_channels_at_their_volume() {
        let heard = Arc::new(InputShared::new(InputKind::Microphone, 0.25, None));
        heard.set_settings(routed(1, MonitorMode::MonitorOnly));
        let unheard = Arc::new(InputShared::new(InputKind::System, 1.0, None));
        heard.deliver(vec![0.8; 960]);
        unheard.deliver(vec![0.8; 960]);
        assert!(unheard.monitor.lock().unwrap().is_empty(), "nothing is kept for a monitor off");
        let feed = MonitorFeed { inputs: vec![heard.clone(), unheard], stop: AtomicBool::new(false) };
        let mut out = Vec::new();
        feed.fill(600, &mut out);
        assert_eq!(out.len(), 1200);
        assert!(out[..960].iter().all(|&s| (s - 0.2).abs() < 1e-6), "at its volume");
        assert!(out[960..].iter().all(|&s| s == 0.0), "silence once it has nothing");
        // Fallen far behind (no device read it for a while): back near real time.
        heard.deliver(vec![0.8; MONITOR_MAX * 2]);
        assert!(heard.monitor.lock().unwrap().len() <= MONITOR_MAX);
        feed.fill(1, &mut out);
        assert_eq!(heard.monitor.lock().unwrap().len(), MONITOR_TARGET - CHANNELS);
    }
}
