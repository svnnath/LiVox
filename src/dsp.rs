//! Audio filters in plain Rust, on 48 kHz interleaved stereo f32, as OBS's per-source filters:
//! mono downmix, noise gate, compressor, a delay line for the sync offset and sidechain ducking.
//! Nothing here touches the system, so every filter is tested sample by sample.
//!
//! The settings (`ChannelFilters`) are plain values: the capture thread copies them at every
//! block (10 ms), so a change made while recording or live takes effect at the next block,
//! without restarting the device. The filters' state (`NoiseGate`, `Compressor`, …) stays with
//! the thread that runs them.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

pub const SAMPLE_RATE: f32 = 48_000.0;
const CHANNELS: usize = 2;
/// The sync offset's range, in milliseconds (as OBS's).
pub const SYNC_OFFSET_RANGE: std::ops::RangeInclusive<i32> = -500..=2000;

pub fn db_to_gain(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

pub fn gain_to_db(gain: f32) -> f32 {
    20.0 * gain.max(1e-9).log10()
}

/// The share of the way to a target covered per sample, for a time constant of `ms`.
fn smoothing(ms: f32) -> f32 {
    if ms <= 0.0 { 1.0 } else { 1.0 - (-1.0 / (ms * 0.001 * SAMPLE_RATE)).exp() }
}

/// How much a linear ramp moves per sample to go from 0 to 1 in `ms`.
fn ramp(ms: f32) -> f32 {
    if ms <= 0.0 { 1.0 } else { 1.0 / (ms * 0.001 * SAMPLE_RATE) }
}

fn frames_of(ms: f32) -> u32 {
    (ms.max(0.0) * 0.001 * SAMPLE_RATE) as u32
}

/// A number from a hand-edited file within `range`, or `default` when it is not a number.
fn within(value: f32, range: std::ops::RangeInclusive<f32>, default: f32) -> f32 {
    if value.is_finite() { value.clamp(*range.start(), *range.end()) } else { default }
}

/// Silences the sound below a level, as OBS's Noise Gate: it opens above `open_threshold_db` and
/// closes only below `close_threshold_db`, lower, so a voice hovering near one level does not
/// make it flutter. It fades in over `attack_ms`, stays open `hold_ms` after the sound drops and
/// fades out over `release_ms`, so it never clicks.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NoiseGateConfig {
    pub enabled: bool,
    pub close_threshold_db: f32,
    pub open_threshold_db: f32,
    pub attack_ms: f32,
    pub hold_ms: f32,
    pub release_ms: f32,
}

impl Default for NoiseGateConfig {
    fn default() -> Self {
        Self { enabled: false, close_threshold_db: -40.0, open_threshold_db: -32.0, attack_ms: 25.0, hold_ms: 200.0, release_ms: 150.0 }
    }
}

impl NoiseGateConfig {
    pub fn clamped(self) -> Self {
        let d = Self::default();
        let close = within(self.close_threshold_db, -96.0..=0.0, d.close_threshold_db);
        Self {
            enabled: self.enabled,
            close_threshold_db: close,
            // Opening below the closing level would make it flutter.
            open_threshold_db: within(self.open_threshold_db, -96.0..=0.0, d.open_threshold_db).max(close),
            attack_ms: within(self.attack_ms, 0.0..=1000.0, d.attack_ms),
            hold_ms: within(self.hold_ms, 0.0..=5000.0, d.hold_ms),
            release_ms: within(self.release_ms, 0.0..=5000.0, d.release_ms),
        }
    }
}

/// Evens out the volume, as OBS's Compressor: what goes over `threshold_db` is brought down by
/// `ratio` (4: 4 dB over becomes 1 dB over), reacting within `attack_ms` and letting go over
/// `release_ms`; `output_gain_db` then makes up for it.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompressorConfig {
    pub enabled: bool,
    pub threshold_db: f32,
    pub ratio: f32,
    pub attack_ms: f32,
    pub release_ms: f32,
    pub output_gain_db: f32,
}

impl Default for CompressorConfig {
    fn default() -> Self {
        Self { enabled: false, threshold_db: -18.0, ratio: 4.0, attack_ms: 6.0, release_ms: 60.0, output_gain_db: 0.0 }
    }
}

impl CompressorConfig {
    pub const RATIO: std::ops::RangeInclusive<f32> = 1.0..=20.0;
    pub const OUTPUT_GAIN: std::ops::RangeInclusive<f32> = -12.0..=24.0;

    pub fn clamped(self) -> Self {
        let d = Self::default();
        Self {
            enabled: self.enabled,
            threshold_db: within(self.threshold_db, -60.0..=0.0, d.threshold_db),
            ratio: within(self.ratio, Self::RATIO, d.ratio),
            attack_ms: within(self.attack_ms, 0.0..=1000.0, d.attack_ms),
            release_ms: within(self.release_ms, 0.0..=5000.0, d.release_ms),
            output_gain_db: within(self.output_gain_db, Self::OUTPUT_GAIN, d.output_gain_db),
        }
    }
}

/// Lowers a channel while Mic/Aux speaks (sidechain), as OBS's Ducking: by `amount_db` once the
/// microphone goes over `threshold_db`, within `attack_ms`; back up over `release_ms` after it
/// has been quiet for `hold_ms`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DuckingConfig {
    pub enabled: bool,
    pub threshold_db: f32,
    pub amount_db: f32,
    pub attack_ms: f32,
    pub hold_ms: f32,
    pub release_ms: f32,
}

impl Default for DuckingConfig {
    fn default() -> Self {
        Self { enabled: false, threshold_db: -32.0, amount_db: -10.0, attack_ms: 20.0, hold_ms: 250.0, release_ms: 300.0 }
    }
}

impl DuckingConfig {
    pub const AMOUNT: std::ops::RangeInclusive<f32> = -30.0..=0.0;

    pub fn clamped(self) -> Self {
        let d = Self::default();
        Self {
            enabled: self.enabled,
            threshold_db: within(self.threshold_db, -96.0..=0.0, d.threshold_db),
            amount_db: within(self.amount_db, Self::AMOUNT, d.amount_db),
            attack_ms: within(self.attack_ms, 0.0..=1000.0, d.attack_ms),
            hold_ms: within(self.hold_ms, 0.0..=5000.0, d.hold_ms),
            release_ms: within(self.release_ms, 0.0..=5000.0, d.release_ms),
        }
    }
}

/// The filters of one mixer channel. RNNoise is Mic/Aux's own setting (`Config::mic_denoise`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelFilters {
    /// Left and right averaged into both: a one-channel microphone heard in one ear only.
    pub mono: bool,
    pub gate: NoiseGateConfig,
    pub compressor: CompressorConfig,
    /// Only on Desktop Audio and Application Audio; Mic/Aux is what triggers it.
    pub ducking: DuckingConfig,
    /// Delay (positive) or advance (negative) against the other channels and the video.
    pub sync_offset_ms: i32,
}

impl ChannelFilters {
    pub fn clamped(self) -> Self {
        Self {
            mono: self.mono,
            gate: self.gate.clamped(),
            compressor: self.compressor.clamped(),
            ducking: self.ducking.clamped(),
            sync_offset_ms: self.sync_offset_ms.clamp(*SYNC_OFFSET_RANGE.start(), *SYNC_OFFSET_RANGE.end()),
        }
    }

    /// Whether any filter changes the sound (for the mixer's badge).
    pub fn any(&self) -> bool {
        self.mono || self.gate.enabled || self.compressor.enabled || self.ducking.enabled || self.sync_offset_ms != 0
    }
}

/// Left and right averaged, in both.
pub fn downmix(samples: &mut [f32]) {
    for frame in samples.as_chunks_mut::<CHANNELS>().0 {
        let mono = (frame[0] + frame[1]) * 0.5;
        *frame = [mono; CHANNELS];
    }
}

/// The level of a stereo frame: its louder side.
fn frame_peak(frame: &[f32; CHANNELS]) -> f32 {
    frame[0].abs().max(frame[1].abs())
}

/// The noise gate's state. It starts closed: a room's hiss is not let through while it learns.
#[derive(Clone, Debug)]
pub struct NoiseGate {
    /// The level followed: rises at once with a peak, falls over `LEVEL_FALL`.
    level: f32,
    /// How open it is (0 closed, 1 open), ramped by attack and release.
    gain: f32,
    open: bool,
    /// Samples it stays open after the sound dropped below the closing level.
    held: u32,
}

/// How fast the gate's level falls between peaks: slow enough to hold through the cycles of a
/// low voice, fast enough to close soon after it stops.
const LEVEL_FALL_MS: f32 = 10.0;

impl Default for NoiseGate {
    fn default() -> Self {
        Self { level: 0.0, gain: 0.0, open: false, held: 0 }
    }
}

impl NoiseGate {
    /// Gates `samples` in place; whether it lets sound through now (for the UI's indicator).
    pub fn process(&mut self, cfg: &NoiseGateConfig, samples: &mut [f32]) -> bool {
        if !cfg.enabled {
            *self = Self { gain: 1.0, open: true, ..Self::default() };
            return true;
        }
        let (open_at, close_at) = (db_to_gain(cfg.open_threshold_db), db_to_gain(cfg.close_threshold_db));
        let (attack, release, hold) = (ramp(cfg.attack_ms), ramp(cfg.release_ms), frames_of(cfg.hold_ms));
        let fall = 1.0 - smoothing(LEVEL_FALL_MS);
        for frame in samples.as_chunks_mut::<CHANNELS>().0 {
            let peak = frame_peak(frame);
            self.level = if peak > self.level { peak } else { self.level * fall };
            if !self.open && self.level >= open_at {
                self.open = true;
            } else if self.open && self.level < close_at {
                self.open = false;
                self.held = hold;
            }
            if self.open {
                self.gain = (self.gain + attack).min(1.0);
            } else if self.held > 0 {
                self.held -= 1;
            } else {
                self.gain = (self.gain - release).max(0.0);
            }
            if self.gain < 1.0 {
                frame.iter_mut().for_each(|s| *s *= self.gain);
            }
        }
        self.gain > 0.5
    }
}

/// The compressor's state: the level it follows, both channels together so the stereo image
/// stays where it is.
#[derive(Clone, Debug, Default)]
pub struct Compressor {
    envelope: f32,
}

impl Compressor {
    /// Compresses `samples` in place; the most it took off in this block, in dB (for the UI).
    pub fn process(&mut self, cfg: &CompressorConfig, samples: &mut [f32]) -> f32 {
        if !cfg.enabled {
            self.envelope = 0.0;
            return 0.0;
        }
        let (attack, release) = (smoothing(cfg.attack_ms), smoothing(cfg.release_ms));
        let slope = 1.0 - 1.0 / cfg.ratio.max(1.0);
        let makeup = cfg.output_gain_db;
        let mut most = 0f32;
        for frame in samples.as_chunks_mut::<CHANNELS>().0 {
            let peak = frame_peak(frame);
            let coefficient = if peak > self.envelope { attack } else { release };
            self.envelope += (peak - self.envelope) * coefficient;
            let over = gain_to_db(self.envelope) - cfg.threshold_db;
            let reduction = if over > 0.0 { over * slope } else { 0.0 };
            most = most.max(reduction);
            let gain_db = makeup - reduction;
            if gain_db != 0.0 {
                let gain = db_to_gain(gain_db);
                frame.iter_mut().for_each(|s| *s *= gain);
            }
        }
        most
    }
}

/// What a channel's filters report to the UI after a block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FilterMeter {
    pub gate_open: bool,
    pub gain_reduction_db: f32,
}

/// The filters a capture thread runs on its channel, after RNNoise: gate, then compressor (the
/// downmix comes first, before RNNoise, in `audio::InputShared::deliver`).
#[derive(Clone, Debug, Default)]
pub struct ChannelDsp {
    gate: NoiseGate,
    compressor: Compressor,
}

impl ChannelDsp {
    pub fn process(&mut self, filters: &ChannelFilters, samples: &mut [f32]) -> FilterMeter {
        let gate_open = self.gate.process(&filters.gate, samples);
        let gain_reduction_db = self.compressor.process(&filters.compressor, samples);
        FilterMeter { gate_open, gain_reduction_db }
    }
}

/// Delays a stereo stream by whole frames. A longer delay inserts silence once; a shorter one
/// drops the oldest samples once: the stream goes on from there without a gap.
#[derive(Clone, Debug, Default)]
pub struct DelayLine {
    queue: VecDeque<f32>,
    frames: usize,
}

impl DelayLine {
    pub fn set_delay(&mut self, frames: usize) {
        if frames > self.frames {
            for _ in 0..(frames - self.frames) * CHANNELS {
                self.queue.push_front(0.0);
            }
        } else {
            let fewer = ((self.frames - frames) * CHANNELS).min(self.queue.len());
            self.queue.drain(..fewer);
        }
        self.frames = frames;
    }

    pub fn delay(&self) -> usize {
        self.frames
    }

    /// `samples` come out `delay()` frames later.
    pub fn process(&mut self, samples: &mut [f32]) {
        if self.frames == 0 && self.queue.is_empty() {
            return;
        }
        self.queue.extend(samples.iter().copied());
        for s in samples.iter_mut() {
            *s = self.queue.pop_front().unwrap_or(0.0);
        }
    }
}

/// The delay of each channel, in frames, for their sync offsets in ms. A negative offset cannot
/// play a channel early in real time: all the others are delayed by as much instead (the video is
/// not, so a negative offset brings that channel earlier against the others only).
pub fn sync_delays(offsets_ms: &[i32]) -> Vec<usize> {
    let shift = offsets_ms.iter().copied().min().unwrap_or(0).min(0).unsigned_abs() as i64;
    offsets_ms.iter().map(|&ms| ((ms as i64 + shift).max(0) * SAMPLE_RATE as i64 / 1000) as usize).collect()
}

/// Sidechain ducking's state: how far down the channel is now, in dB.
#[derive(Clone, Debug, Default)]
pub struct Ducker {
    gain_db: f32,
    held: u32,
}

impl Ducker {
    /// Ducks `samples` in place by the trigger's level for this block (Mic/Aux's peak); the
    /// gain it ends at, in dB.
    pub fn process(&mut self, cfg: &DuckingConfig, trigger_peak: f32, samples: &mut [f32]) -> f32 {
        if !cfg.enabled {
            *self = Self::default();
            return 0.0;
        }
        let speaking = trigger_peak >= db_to_gain(cfg.threshold_db);
        if speaking {
            self.held = frames_of(cfg.hold_ms);
        }
        let (attack, release) = (smoothing(cfg.attack_ms), smoothing(cfg.release_ms));
        for frame in samples.as_chunks_mut::<CHANNELS>().0 {
            let target = if speaking || self.held > 0 { cfg.amount_db } else { 0.0 };
            if !speaking && self.held > 0 {
                self.held -= 1;
            }
            let coefficient = if target < self.gain_db { attack } else { release };
            self.gain_db += (target - self.gain_db) * coefficient;
            if self.gain_db < -0.001 {
                let gain = db_to_gain(self.gain_db);
                frame.iter_mut().for_each(|s| *s *= gain);
            }
        }
        self.gain_db
    }
}

/// The peak of interleaved samples.
pub fn peak(samples: &[f32]) -> f32 {
    samples.iter().fold(0f32, |p, s| p.max(s.abs()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `seconds` of a constant level on both sides (a level the detectors read at once).
    fn level(value: f32, seconds: f32) -> Vec<f32> {
        vec![value; (SAMPLE_RATE * seconds) as usize * CHANNELS]
    }

    fn frames(ms: f32) -> usize {
        (ms * 0.001 * SAMPLE_RATE) as usize
    }

    fn close(a: f32, b: f32, tolerance: f32) -> bool {
        (a - b).abs() <= tolerance
    }

    #[test]
    fn a_left_only_microphone_is_heard_in_both_ears() {
        let mut samples = vec![0.8, 0.0, 0.8, 0.0, -0.25, 0.75];
        downmix(&mut samples);
        assert_eq!(samples, [0.4, 0.4, 0.4, 0.4, 0.25, 0.25]);
    }

    #[test]
    fn the_gate_silences_noise_and_opens_smoothly_for_a_voice() {
        let cfg = NoiseGateConfig { enabled: true, ..NoiseGateConfig::default() };
        let mut gate = NoiseGate::default();
        // Hiss at -46 dB, under the closing level: nothing comes through.
        let mut hiss = level(0.005, 0.5);
        assert!(!gate.process(&cfg, &mut hiss));
        assert!(hiss.iter().all(|s| s.abs() < 1e-6), "hiss let through");
        // A voice at -6 dB: open, over the 25 ms attack in even steps, then the voice unchanged.
        let mut voice = level(0.5, 0.2);
        assert!(gate.process(&cfg, &mut voice));
        let step = 0.5 * ramp(cfg.attack_ms);
        assert!(voice.windows(2).all(|w| w[1] - w[0] <= step + 1e-6), "a jump: it would click");
        let attack = frames(cfg.attack_ms) * CHANNELS;
        assert!(close(voice[attack / 2], 0.25, 0.01), "halfway through the attack: {}", voice[attack / 2]);
        assert!(voice[attack + 2..].iter().all(|&s| s == 0.5), "the voice is not let through whole");
    }

    #[test]
    fn the_gate_holds_then_fades_and_its_two_levels_keep_it_steady() {
        let cfg = NoiseGateConfig { enabled: true, ..NoiseGateConfig::default() };
        let mut gate = NoiseGate::default();
        gate.process(&cfg, &mut level(0.5, 0.2));
        // Between the two levels (-36 dB): an open gate stays open…
        let between = db_to_gain(-36.0);
        let mut middle = level(between, 0.5);
        assert!(gate.process(&cfg, &mut middle));
        assert!(middle.iter().all(|&s| s == between), "closed between its two levels");
        // …and a closed one stays closed.
        let mut shut = NoiseGate::default();
        let mut middle = level(between, 0.5);
        assert!(!shut.process(&cfg, &mut middle));
        assert!(middle.iter().all(|s| s.abs() < 1e-6));
        // Silence: still open through the 200 ms hold, then down over the 150 ms release.
        let mut quiet = level(0.005, 0.6);
        assert!(!gate.process(&cfg, &mut quiet));
        let at = |ms: f32| quiet[frames(ms) * CHANNELS];
        assert!(close(at(150.0), 0.005, 1e-6), "closed during the hold");
        assert!(at(330.0) < 0.005 && at(330.0) > 0.0, "fading: {}", at(330.0));
        assert!(at(500.0) == 0.0, "closed: {}", at(500.0));
        assert!(quiet.windows(2).all(|w| (w[1] - w[0]).abs() <= 0.005 * ramp(cfg.release_ms) + 1e-6), "a jump");
    }

    #[test]
    fn the_compressor_brings_down_what_goes_over_by_its_ratio() {
        let cfg = CompressorConfig { enabled: true, ..CompressorConfig::default() };
        // -6 dB is 12 dB over -18 dB; at 4:1 it comes out 3 dB over: -15 dB, 9 dB taken off.
        let mut loud = level(0.5, 0.3);
        let mut compressor = Compressor::default();
        let reduction = compressor.process(&cfg, &mut loud);
        assert!(close(reduction, 9.0, 0.03), "{reduction}");
        assert!(close(gain_to_db(*loud.last().unwrap()), -15.0, 0.01), "{}", gain_to_db(*loud.last().unwrap()));
        // With 3 dB of makeup gain: -12 dB.
        let mut loud = level(0.5, 0.3);
        let made_up = CompressorConfig { output_gain_db: 3.0, ..cfg };
        Compressor::default().process(&made_up, &mut loud);
        assert!(close(gain_to_db(*loud.last().unwrap()), -12.0, 0.01));
        // Under the threshold: untouched.
        let mut soft = level(0.05, 0.3);
        assert_eq!(Compressor::default().process(&cfg, &mut soft), 0.0);
        assert!(soft.iter().all(|&s| s == 0.05));
    }

    #[test]
    fn the_compressor_keeps_the_stereo_image() {
        let cfg = CompressorConfig { enabled: true, ratio: 10.0, ..CompressorConfig::default() };
        let mut samples: Vec<f32> = (0..frames(300.0)).flat_map(|_| [0.8, 0.2]).collect();
        Compressor::default().process(&cfg, &mut samples);
        for frame in samples.as_chunks::<2>().0 {
            assert!(close(frame[0] / frame[1], 4.0, 1e-4), "left and right reduced differently: {frame:?}");
        }
        assert!(samples[samples.len() - 2] < 0.8 * 0.5, "not compressed");
    }

    #[test]
    fn the_compressor_reacts_within_its_attack_without_jumps() {
        let cfg = CompressorConfig { enabled: true, ..CompressorConfig::default() };
        let mut samples = [level(0.05, 0.1), level(0.5, 0.2)].concat();
        Compressor::default().process(&cfg, &mut samples);
        let start = frames(100.0) * CHANNELS;
        // After about five attack times it is where it settles.
        let settled = samples[start + frames(5.0 * cfg.attack_ms) * CHANNELS];
        assert!(close(gain_to_db(settled), -15.0, 0.3), "{}", gain_to_db(settled));
        let steps = samples[start + 2..].windows(2).map(|w| (w[1] - w[0]).abs()).fold(0f32, f32::max);
        assert!(steps < 0.01, "a jump of {steps}");
    }

    #[test]
    fn the_delay_line_shifts_by_exactly_the_frames_asked() {
        let mut delay = DelayLine::default();
        delay.set_delay(frames(10.0));
        assert_eq!(delay.delay(), 480);
        let input: Vec<f32> = (0..2000).map(|i| i as f32).collect();
        let mut output = input.clone();
        delay.process(&mut output[..700]);
        delay.process(&mut output[700..]);
        assert!(output[..960].iter().all(|&s| s == 0.0));
        assert_eq!(output[960..], input[..2000 - 960]);
        // Shorter: the oldest go once, then on without a gap.
        delay.set_delay(0);
        let mut next: Vec<f32> = (2000..2010).map(|i| i as f32).collect();
        delay.process(&mut next);
        assert_eq!(next, (2000..2010).map(|i| i as f32).collect::<Vec<_>>());
    }

    #[test]
    fn negative_offsets_delay_every_other_channel_instead() {
        assert_eq!(sync_delays(&[0, 0]), [0, 0]);
        assert_eq!(sync_delays(&[100, 0]), [4800, 0], "positive: that channel waits");
        // -200 ms: the other channels wait 200 ms, that one none.
        assert_eq!(sync_delays(&[-200, 0, 300]), [0, 9600, 24_000]);
        assert_eq!(sync_delays(&[]), Vec::<usize>::new());
    }

    #[test]
    fn ducking_lowers_the_game_while_the_mic_speaks_and_brings_it_back() {
        let cfg = DuckingConfig { enabled: true, ..DuckingConfig::default() };
        let mut ducker = Ducker::default();
        let block = |ducker: &mut Ducker, mic: f32| {
            let mut game = level(0.5, 0.01);
            ducker.process(&cfg, mic, &mut game);
            *game.last().unwrap()
        };
        // Quiet mic: untouched.
        assert_eq!(block(&mut ducker, 0.001), 0.5);
        // Speaking for 300 ms: down by 10 dB.
        let mut last = 0.5;
        for _ in 0..30 {
            last = block(&mut ducker, 0.3);
        }
        assert!(close(gain_to_db(last / 0.5), cfg.amount_db, 0.1), "{}", gain_to_db(last / 0.5));
        // Quiet again: held for 250 ms, then back up over the release.
        for _ in 0..20 {
            last = block(&mut ducker, 0.0);
        }
        assert!(close(gain_to_db(last / 0.5), cfg.amount_db, 0.5), "came back during the hold");
        for _ in 0..300 {
            last = block(&mut ducker, 0.0);
        }
        assert!(close(last, 0.5, 0.001), "not back: {last}");
        // Off: nothing is ducked.
        let mut game = level(0.5, 0.01);
        Ducker::default().process(&DuckingConfig::default(), 1.0, &mut game);
        assert!(game.iter().all(|&s| s == 0.5));
    }

    #[test]
    fn disabled_filters_leave_the_sound_alone() {
        let mut dsp = ChannelDsp::default();
        let mut samples: Vec<f32> = (0..960).map(|i| (i as f32 * 0.01).sin() * 0.3).collect();
        let before = samples.clone();
        let meter = dsp.process(&ChannelFilters::default(), &mut samples);
        assert_eq!(samples, before);
        assert_eq!(meter, FilterMeter { gate_open: true, gain_reduction_db: 0.0 });
    }

    #[test]
    fn hand_edited_settings_are_brought_within_range() {
        let wild = ChannelFilters {
            mono: true,
            gate: NoiseGateConfig { enabled: true, close_threshold_db: -20.0, open_threshold_db: -50.0, attack_ms: f32::NAN, hold_ms: -5.0, release_ms: 1e9 },
            compressor: CompressorConfig { enabled: true, threshold_db: 10.0, ratio: 0.0, attack_ms: 5.0, release_ms: 5.0, output_gain_db: 99.0 },
            ducking: DuckingConfig { enabled: true, threshold_db: -200.0, amount_db: 6.0, ..DuckingConfig::default() },
            sync_offset_ms: 99_999,
        }
        .clamped();
        assert_eq!(wild.gate.open_threshold_db, -20.0, "opens no lower than it closes");
        assert_eq!((wild.gate.attack_ms, wild.gate.hold_ms, wild.gate.release_ms), (25.0, 0.0, 5000.0));
        assert_eq!((wild.compressor.threshold_db, wild.compressor.ratio, wild.compressor.output_gain_db), (0.0, 1.0, 24.0));
        assert_eq!((wild.ducking.threshold_db, wild.ducking.amount_db), (-96.0, 0.0));
        assert_eq!(wild.sync_offset_ms, 2000);
        assert_eq!(ChannelFilters { sync_offset_ms: -9999, ..ChannelFilters::default() }.clamped().sync_offset_ms, -500);
    }
}
