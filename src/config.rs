//! Persistent user settings stored as JSON in %APPDATA%\livox\settings.json, or in a
//! settings.json next to the executable when there is one (a portable copy).

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::audio::{ChannelSettings, MonitorMode, TrackMask};
use crate::camera::CameraConfig;
use crate::i18n::{Language, tr};
use crate::scene::{CanvasMode, Scene, TransitionKind, VerticalLayout};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Quality {
    Low,
    Medium,
    High,
}

impl Quality {
    pub const ALL: [Self; 3] = [Self::Low, Self::Medium, Self::High];

    pub fn label(self) -> &'static str {
        match self {
            Self::Low => tr!("Calidad estándar, tamaño de archivo pequeño", "Standard Quality, Small File Size"),
            Self::Medium => tr!("Alta calidad, tamaño de archivo medio", "High Quality, Medium File Size"),
            Self::High => tr!("Calidad indistinguible, tamaño de archivo grande", "Indistinguishable Quality, Large File Size"),
        }
    }

    /// Bitrate from a 1080p60 reference for gameplay, scaled by pixel rate to the power 0.75 (a
    /// smaller picture needs less, but not proportionally less: each pixel then carries more
    /// detail), never under a floor for 60 FPS (by frame rate), rounded to kbit/s. Balanced for
    /// Windows' software encoder on a 4-core CPU, whose bursts follow the mean (about 1.8 times
    /// it in the busiest second): Medium at 1366 x 768 and 60 FPS is about 9 Mbit/s, High about
    /// 17. A recording's own bitrate (Settings › Output) goes up to 80.
    pub fn bitrate(self, width: u32, height: u32, fps: u32) -> u32 {
        let (reference, floor_at_60) = match self {
            Self::Low => (8_000_000.0, 5_000_000.0),
            Self::Medium => (15_000_000.0, 8_000_000.0),
            Self::High => (28_000_000.0, 15_000_000.0),
        };
        let pixel_rate = width as f64 * height as f64 * fps as f64 / (1920.0 * 1080.0 * 60.0);
        let floor = floor_at_60 * fps as f64 / 60.0;
        let bitrate = (reference * pixel_rate.powf(0.75)).max(floor).clamp(MIN_VIDEO_BITRATE as f64, MAX_VIDEO_BITRATE as f64);
        ((bitrate / 1000.0).round() * 1000.0) as u32
    }
}

/// The video bitrates a recording can have, bits a second.
pub const MIN_VIDEO_BITRATE: u32 = 1_500_000;
pub const MAX_VIDEO_BITRATE: u32 = 80_000_000;
/// What a recording's own bitrate (Settings › Output) can be set to, kbit/s.
pub const RECORDING_BITRATE_KBPS: std::ops::RangeInclusive<u32> = 2_000..=80_000;

/// The widest a stretched frame goes, in pixels: a wider frame fails to start recording.
/// 3840x2160 at 60 fps is 1,944,000 macroblocks a second, within the 2,073,600 of H.264
/// level 5.2.
const MAX_FRAME_WIDTH: u32 = 3840;

/// The most macroblocks H.264 level 5.1/5.2 allows in a frame.
const MAX_MACROBLOCKS: u32 = 36864;

/// The tallest a 16:9 frame goes while staying within that: 3840x2160 is 32400
/// macroblocks, and the Microsoft software encoder and some AMD encoders stop at
/// 4096x2304, so 3840x2160 stays under both.
const MAX_16_BY_9_HEIGHT: u32 = 2160;

// The frame is within the macroblock budget, and 16:9 at its height is exactly its
// width, which is what canvas_size relies on.
const _: () = assert!((MAX_FRAME_WIDTH / 16) * (MAX_16_BY_9_HEIGHT / 16) <= MAX_MACROBLOCKS);
const _: () = assert!(MAX_16_BY_9_HEIGHT * 16 / 9 == MAX_FRAME_WIDTH);

/// The width of the 16:9 frame at `height`, even.
fn sixteen_nine_width_uncapped(height: u32) -> u32 {
    ((height as u64 * 16 / 9 + 1) as u32) & !1
}

/// The width of the 16:9 frame at `height`, even, and no wider than H.264 takes.
fn sixteen_nine_width(height: u32) -> u32 {
    sixteen_nine_width_uncapped(height).min(MAX_FRAME_WIDTH)
}

/// The frame a source is recorded on: its own size, or, with Stretch to 16:9 on, the 16:9
/// frame at the source height, so any source narrower than 16:9 fills the frame, whatever
/// its resolution. A source already 16:9 or wider is recorded as it is. Even sides, as
/// H.264 needs. A tall source would make the 16:9 frame exceed the macroblock budget, so
/// it is scaled down proportionally to the tallest 16:9 frame that fits, 3840x2160.
pub fn canvas_size(stretch: bool, source: (u32, u32)) -> (u32, u32) {
    let height = (source.1 & !1).max(2);
    if !stretch {
        return ((source.0 & !1).max(2), height);
    }
    let source_w = (source.0 & !1).max(2);
    // The 16:9 width at the source height, before the 3840 cap: a source wider than
    // 3840 but narrower than 16:9 (a 4096x2560 display) is still stretched.
    if sixteen_nine_width_uncapped(height) <= source_w {
        // Already 16:9 or wider: the frame is the source itself.
        return (source_w, height);
    }
    // The frame is the 16:9 widening. A tall source would make it exceed the macroblock
    // budget, so scale it down proportionally: the height to the tallest that fits, the
    // width following at 16:9.
    let height = height.min(MAX_16_BY_9_HEIGHT);
    (sixteen_nine_width(height), height)
}

/// Output height; the capture is only ever scaled down. `Custom` is an exact output size
/// (the canvas is scaled to it), written `{"Custom":[1280,720]}`; the other values keep the
/// names older settings files have.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Resolution {
    Native,
    P1440,
    P1080,
    P936,
    P720,
    P480,
    Custom(u32, u32),
}

/// The sides a custom output resolution takes, in pixels (even).
pub const CUSTOM_WIDTH: std::ops::RangeInclusive<u32> = 160..=3840;
pub const CUSTOM_HEIGHT: std::ops::RangeInclusive<u32> = 120..=2160;

impl Resolution {
    /// The presets, as Settings lists them (Custom is offered after them).
    pub const ALL: [Self; 6] = [Self::Native, Self::P1440, Self::P1080, Self::P936, Self::P720, Self::P480];
    /// What Custom starts at when chosen.
    pub const CUSTOM_DEFAULT: Self = Self::Custom(1280, 720);

    pub fn label(self) -> &'static str {
        match self {
            Self::Native => tr!("Nativa", "Native"),
            Self::P1440 => "1440p",
            Self::P1080 => "1080p",
            Self::P936 => "936p",
            Self::P720 => "720p",
            Self::P480 => "480p",
            Self::Custom(..) => tr!("Personalizada", "Custom"),
        }
    }

    pub fn is_custom(self) -> bool {
        matches!(self, Self::Custom(..))
    }

    /// A custom size brought within `CUSTOM_WIDTH` × `CUSTOM_HEIGHT`, with even sides (H.264
    /// and NV12 need them); the presets as they are.
    pub fn clamped(self) -> Self {
        match self {
            Self::Custom(w, h) => Self::Custom(
                w.clamp(*CUSTOM_WIDTH.start(), *CUSTOM_WIDTH.end()) & !1,
                h.clamp(*CUSTOM_HEIGHT.start(), *CUSTOM_HEIGHT.end()) & !1,
            ),
            other => other,
        }
    }

    /// Output size for a capture of `(w, h)`, keeping the aspect ratio and even dimensions.
    pub fn apply(self, (w, h): (u32, u32)) -> (u32, u32) {
        let target = match self {
            Self::Native => return (w & !1, h & !1),
            Self::Custom(..) => {
                let Self::Custom(cw, ch) = self.clamped() else { unreachable!() };
                return (cw, ch);
            }
            Self::P1440 => 1440,
            Self::P1080 => 1080,
            Self::P936 => 936,
            Self::P720 => 720,
            Self::P480 => 480,
        };
        if h <= target {
            return (w & !1, h & !1);
        }
        let scaled_w = (w as u64 * target as u64 / h as u64) as u32;
        (scaled_w.max(2) & !1, target)
    }
}

/// Part of the source to record, in source pixels.
/// The codec recordings and the replay buffer are encoded with. A live stream is always H.264:
/// FLV over RTMP carries nothing else (see `rtmp`), so a session made for a stream uses H.264
/// whatever is chosen here.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum VideoCodec {
    #[default]
    H264,
    Hevc,
    Av1,
}

impl VideoCodec {
    pub const ALL: [Self; 3] = [Self::H264, Self::Hevc, Self::Av1];

    pub fn label(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC (H.265)",
            Self::Av1 => "AV1",
        }
    }

    /// Whether a live stream can carry it (FLV/RTMP: H.264 only).
    pub fn streamable(self) -> bool {
        self == Self::H264
    }
}

/// Which encoder makes the video: the first hardware one that starts (then the software one),
/// the Windows software encoder only, or a hardware encoder by its name.
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum EncoderPreference {
    #[default]
    Auto,
    Software,
    Named(String),
}

/// Recordings cut into parts of at most so many minutes or megabytes, each a complete file
/// starting at a keyframe.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum SplitMode {
    #[default]
    Off,
    ByMinutes(u32),
    BySizeMb(u32),
}

impl SplitMode {
    pub const MINUTES: std::ops::RangeInclusive<u32> = 1..=1440;
    pub const SIZE_MB: std::ops::RangeInclusive<u32> = 50..=100_000;
    pub const BY_MINUTES: Self = Self::ByMinutes(30);
    pub const BY_SIZE: Self = Self::BySizeMb(2048);

    pub fn clamped(self) -> Self {
        match self {
            Self::Off => Self::Off,
            Self::ByMinutes(m) => Self::ByMinutes(m.clamp(*Self::MINUTES.start(), *Self::MINUTES.end())),
            Self::BySizeMb(mb) => Self::BySizeMb(mb.clamp(*Self::SIZE_MB.start(), *Self::SIZE_MB.end())),
        }
    }

    /// The limit of a part: its length (100 ns units) and its size (bytes).
    pub fn limits(self) -> (Option<i64>, Option<u64>) {
        match self.clamped() {
            Self::Off => (None, None),
            Self::ByMinutes(m) => (Some(i64::from(m) * 60 * crate::media::TICKS_PER_SECOND), None),
            Self::BySizeMb(mb) => (None, Some(u64::from(mb) * 1024 * 1024)),
        }
    }
}

/// How recordings are named unless changed: the time they start, as before templates.
pub const DEFAULT_FILENAME_TEMPLATE: &str = "%Y-%m-%d %H-%M-%S";

/// A file name from `template` at local time `[year, month, day, hour, minute, second]` with
/// the scene `scene` shown: `%Y %m %d %H %M %S` are the time, `%s` the scene, `%%` a percent sign.
/// Made safe for Windows (`sanitize_file_name`); an empty result is the time itself.
pub fn file_stem(template: &str, [year, month, day, hour, minute, second]: [u32; 6], scene: &str) -> String {
    let mut out = String::new();
    let mut chars = template.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('Y') => out.push_str(&format!("{year:04}")),
            Some('m') => out.push_str(&format!("{month:02}")),
            Some('d') => out.push_str(&format!("{day:02}")),
            Some('H') => out.push_str(&format!("{hour:02}")),
            Some('M') => out.push_str(&format!("{minute:02}")),
            Some('S') => out.push_str(&format!("{second:02}")),
            Some('s') => out.push_str(scene),
            Some('%') => out.push('%'),
            Some(other) => {
                out.push('%');
                out.push(other);
            }
            None => out.push('%'),
        }
    }
    let safe = sanitize_file_name(&out);
    if safe.is_empty() {
        format!("{year:04}-{month:02}-{day:02} {hour:02}-{minute:02}-{second:02}")
    } else {
        safe
    }
}

/// `name` as a Windows file name: the characters Windows refuses (`\ / : * ? " < > |` and
/// control characters) become `_`, spaces and dots at the end go (Windows drops them), a
/// reserved device name (`CON`, `NUL`, `COM1`…) gets a `_` before it, and it is cut at 150
/// characters. Can be empty.
pub fn sanitize_file_name(name: &str) -> String {
    let replaced: String = name.chars().map(|c| if c.is_control() || r#"\/:*?"<>|"#.contains(c) { '_' } else { c }).take(150).collect();
    let trimmed = replaced.trim_start().trim_end_matches([' ', '.']).to_owned();
    let base = trimmed.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    let reserved = matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (base.len() == 4 && (base.starts_with("COM") || base.starts_with("LPT")) && base.as_bytes()[3].is_ascii_digit() && base.as_bytes()[3] != b'0');
    if reserved { format!("_{trimmed}") } else { trimmed }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Region {
    /// Smaller regions are almost certainly a mis-click.
    const MIN: u32 = 16;

    /// The region clipped to a source of `(w, h)`, with the even dimensions H.264 needs;
    /// `None` if little or nothing of it is left.
    pub fn fit(self, (w, h): (u32, u32)) -> Option<Self> {
        if self.x >= w || self.y >= h {
            return None;
        }
        let width = self.width.min(w - self.x) & !1;
        let height = self.height.min(h - self.y) & !1;
        (width >= Self::MIN && height >= Self::MIN).then_some(Self { width, height, ..self })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum StreamService {
    #[default]
    Custom,
    TikTokLive,
    YouTubeRtmps,
    YouTubeRtmp,
    Twitch,
    Kick,
    FacebookLive,
}

impl StreamService {
    pub const ALL: [Self; 7] = [
        Self::Custom,
        Self::TikTokLive,
        Self::YouTubeRtmps,
        Self::YouTubeRtmp,
        Self::Twitch,
        Self::Kick,
        Self::FacebookLive,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Custom => tr!("Personalizado (RTMP / RTMPS)", "Custom (RTMP / RTMPS)"),
            Self::TikTokLive => "TikTok Live (Direct RTMP)",
            Self::YouTubeRtmps => "YouTube - RTMPS",
            Self::YouTubeRtmp => "YouTube - RTMP",
            Self::Twitch => "Twitch",
            Self::Kick => "Kick",
            Self::FacebookLive => "Facebook Live",
        }
    }

    pub fn default_server(self) -> Option<&'static str> {
        match self {
            Self::Custom | Self::TikTokLive => None,
            Self::YouTubeRtmps => Some("rtmps://a.rtmps.youtube.com/live2"),
            Self::YouTubeRtmp => Some("rtmp://a.rtmp.youtube.com/live2"),
            Self::Twitch => Some("rtmp://live.twitch.tv/app"),
            Self::Kick => Some("rtmps://fa723fc1b171.global-contribute.live-video.net/app"),
            Self::FacebookLive => Some("rtmps://live-api-s.facebook.com:443/rtmp/"),
        }
    }

    pub fn dashboard_url(self) -> Option<&'static str> {
        match self {
            Self::Custom => None,
            Self::TikTokLive => Some("https://livecenter.tiktok.com/producer"),
            Self::YouTubeRtmps | Self::YouTubeRtmp => Some("https://studio.youtube.com/"),
            Self::Twitch => Some("https://dashboard.twitch.tv/settings/stream"),
            Self::Kick => Some("https://dashboard.kick.com/settings/stream"),
            Self::FacebookLive => Some("https://www.facebook.com/live/producer/"),
        }
    }

    pub fn storage_key(self) -> &'static str {
        match self {
            Self::Custom => "custom",
            Self::TikTokLive => "tiktok_live",
            Self::YouTubeRtmps => "youtube_rtmps",
            Self::YouTubeRtmp => "youtube_rtmp",
            Self::Twitch => "twitch",
            Self::Kick => "kick",
            Self::FacebookLive => "facebook_live",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedStreamTarget {
    pub server: String,
    pub key: String,
}

/// Stream targets besides the main one, at most (four in all, from one encode).
pub const MAX_EXTRA_TARGETS: usize = 3;
/// The stream delay's range, in seconds.
pub const DELAY_RANGE: std::ops::RangeInclusive<u32> = 1..=300;

/// Which canvas a stream target is sent: the main one, or the second 9:16 canvas.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum TargetCanvas {
    #[default]
    Main,
    Vertical,
}

impl TargetCanvas {
    #[allow(dead_code)] // the Stream page lists them (a later task)
    pub const ALL: [Self; 2] = [Self::Main, Self::Vertical];
}

/// The second, 9:16 canvas streamed alongside the main one.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct VerticalOutput {
    pub size: CanvasMode,
    pub layout: VerticalLayout,
    pub bitrate_kbps: u32,
}

impl Default for VerticalOutput {
    fn default() -> Self {
        Self { size: CanvasMode::Vertical1080, layout: VerticalLayout::FitBlur, bitrate_kbps: 6000 }
    }
}

/// The preview's tab: the main canvas or the vertical one.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum PreviewTab {
    #[default]
    Landscape,
    Vertical,
}

/// Another server the stream is sent to at the same time (multistreaming): the same encoded
/// packets, each target with its own connection, failing on its own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExtraStreamTarget {
    /// Unique among the targets, never 0 (the main one's).
    pub id: u64,
    pub name: String,
    pub enabled: bool,
    pub service: StreamService,
    pub server: String,
    /// A secret: encrypted in the file, left out of exported settings.
    pub key: String,
    pub canvas: TargetCanvas,
}

impl Default for ExtraStreamTarget {
    fn default() -> Self {
        Self { id: 0, name: String::new(), enabled: true, service: StreamService::Custom, server: String::new(), key: String::new(), canvas: TargetCanvas::Main }
    }
}

impl ExtraStreamTarget {
    /// Changes the service; TikTok LIVE is vertical, so it sends the vertical canvas (a choice
    /// is never undone by another service).
    pub fn switch_service(&mut self, next: StreamService) {
        self.service = next;
        if next == StreamService::TikTokLive {
            self.canvas = TargetCanvas::Vertical;
        }
    }

    pub fn effective_server(&self) -> String {
        let s = self.server.trim();
        if !s.is_empty() {
            return s.to_owned();
        }
        self.service.default_server().unwrap_or("").to_owned()
    }

    /// The name shown: the one given, or the service's.
    pub fn label(&self) -> String {
        if self.name.trim().is_empty() { self.service.label().to_owned() } else { self.name.trim().to_owned() }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum RateControl {
    #[default]
    Cbr,
    Vbr,
}

impl RateControl {
    pub const ALL: [Self; 2] = [Self::Cbr, Self::Vbr];

    pub fn label(self) -> &'static str {
        match self {
            Self::Cbr => "CBR (Constant Bitrate)",
            Self::Vbr => "VBR (Variable Bitrate)",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamConfig {
    pub service: StreamService,
    pub server: String,
    pub key: String,
    pub video_bitrate_kbps: u32,
    pub audio_bitrate_kbps: u32,
    pub rate_control: RateControl,
    pub keyframe_interval_secs: u32,
    pub auto_reconnect: bool,
    /// The title of the room created when signing in to TikTok (TikTok requires one).
    pub tiktok_title: String,
    /// The LIVE topic (category) the room is created in, as TikTok lists it (`hashtag_id`), and
    /// its name to show; none lets TikTok decide.
    pub tiktok_hashtag_id: Option<u64>,
    pub tiktok_hashtag_name: String,
    /// The game the LIVE is listed under (`game_tag_id`), and its name to show.
    pub tiktok_game_tag_id: Option<u64>,
    pub tiktok_game_tag_name: String,
    /// The browser the TikTok login opens (Automatic: the first one installed, Edge first).
    pub tiktok_browser: crate::tiktok::LoginBrowser,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub profiles: BTreeMap<String, SavedStreamTarget>,
    /// Other servers streamed to at the same time (at most `MAX_EXTRA_TARGETS`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_targets: Vec<ExtraStreamTarget>,
    /// The canvas the main target is sent.
    pub canvas: TargetCanvas,
    /// Hold the stream `delay_secs` behind what happens (anti stream-sniping).
    pub delay_enabled: bool,
    pub delay_secs: u32,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            service: StreamService::Custom,
            server: String::new(),
            key: String::new(),
            video_bitrate_kbps: 4500,
            audio_bitrate_kbps: 160,
            rate_control: RateControl::Cbr,
            keyframe_interval_secs: 2,
            auto_reconnect: true,
            tiktok_title: "Live".to_owned(),
            tiktok_hashtag_id: None,
            tiktok_hashtag_name: String::new(),
            tiktok_game_tag_id: None,
            tiktok_game_tag_name: String::new(),
            tiktok_browser: crate::tiktok::LoginBrowser::Auto,
            profiles: BTreeMap::new(),
            extra_targets: Vec::new(),
            canvas: TargetCanvas::Main,
            delay_enabled: false,
            delay_secs: 15,
        }
    }
}

impl StreamConfig {
    pub fn switch_service(&mut self, next: StreamService) {
        if self.service == next {
            return;
        }
        if !self.server.trim().is_empty() || !self.key.trim().is_empty() {
            self.profiles.insert(
                self.service.storage_key().to_owned(),
                SavedStreamTarget {
                    server: self.server.clone(),
                    key: self.key.clone(),
                },
            );
        } else {
            self.profiles.remove(self.service.storage_key());
        }
        self.service = next;
        if next == StreamService::TikTokLive {
            self.canvas = TargetCanvas::Vertical;
        }
        if let Some(saved) = self.profiles.get(next.storage_key()) {
            self.server = if saved.server.trim().is_empty() {
                next.default_server().unwrap_or("").to_owned()
            } else {
                saved.server.clone()
            };
            self.key = saved.key.clone();
        } else {
            self.server = next.default_server().unwrap_or("").to_owned();
            self.key.clear();
        }
    }

    pub fn effective_server(&self) -> String {
        let s = self.server.trim();
        if !s.is_empty() {
            return s.to_owned();
        }
        self.service.default_server().unwrap_or("").to_owned()
    }

    /// The delay the stream is held by, if any.
    pub fn delay(&self) -> Option<u32> {
        self.delay_enabled.then(|| self.delay_secs.clamp(*DELAY_RANGE.start(), *DELAY_RANGE.end()))
    }

    /// Adds an extra target with an id of its own; whether there was room.
    pub fn add_extra_target(&mut self) -> bool {
        if self.extra_targets.len() >= MAX_EXTRA_TARGETS {
            return false;
        }
        let id = self.extra_targets.iter().map(|t| t.id).max().unwrap_or(0) + 1;
        self.extra_targets.push(ExtraStreamTarget { id, ..ExtraStreamTarget::default() });
        true
    }

    /// Every stream key (the main one, the saved services' and the extra targets'), to encrypt,
    /// decrypt or clear them all alike.
    pub fn keys_mut(&mut self) -> impl Iterator<Item = &mut String> {
        std::iter::once(&mut self.key)
            .chain(self.profiles.values_mut().map(|p| &mut p.key))
            .chain(self.extra_targets.iter_mut().map(|t| &mut t.key))
    }

    /// Hand-edited settings brought within range: the delay, and extra targets few enough, with
    /// ids unique and not the main one's.
    fn within_range(&mut self) {
        self.delay_secs = self.delay_secs.clamp(*DELAY_RANGE.start(), *DELAY_RANGE.end());
        self.extra_targets.truncate(MAX_EXTRA_TARGETS);
        let mut seen = Vec::new();
        let mut next = self.extra_targets.iter().map(|t| t.id).max().unwrap_or(0);
        for target in &mut self.extra_targets {
            if target.id == 0 || seen.contains(&target.id) {
                next += 1;
                target.id = next;
            }
            seen.push(target.id);
            // TikTok's key comes from signing in, for the main target only.
            if target.service == StreamService::TikTokLive {
                target.service = StreamService::Custom;
            }
        }
    }

    pub fn audio_bitrate_bps(&self) -> u32 {
        let kbps = match self.audio_bitrate_kbps {
            0..=111 => 96,
            112..=143 => 128,
            144..=175 => 160,
            _ => 192,
        };
        kbps * 1000
    }
}

/// Global hotkeys as text ("Ctrl+Alt+R"); `None` means unassigned.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Hotkeys {
    pub record: Option<String>,
    pub pause: Option<String>,
    pub screenshot: Option<String>,
    pub mute_mic: Option<String>,
    /// Held down, Mic/Aux is heard; while one is set, Mic/Aux is silent otherwise.
    pub push_to_talk: Option<String>,
    pub replay: Option<String>,
    pub save_replay: Option<String>,
    pub stream: Option<String>,
    /// A second combination for any action ("+" in Settings). Left out of the file while there
    /// is none; versions before it ignore it. One that cannot be read (a hand edit, another
    /// version's shape) loses only the second combinations, not the first ones with it.
    #[serde(skip_serializing_if = "SecondHotkeys::is_empty", deserialize_with = "second_or_none")]
    pub second: SecondHotkeys,
    /// Switches to scene 1, 2… (at most `scene::SCENE_HOTKEYS`). Left out of the file while none
    /// is set; one that cannot be read loses only these.
    #[serde(skip_serializing_if = "no_scene_hotkeys", deserialize_with = "scenes_or_none")]
    pub scenes: Vec<Option<String>>,
}

fn no_scene_hotkeys(scenes: &[Option<String>]) -> bool {
    scenes.iter().all(Option::is_none)
}

fn scenes_or_none<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<Option<String>>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    let mut scenes: Vec<Option<String>> = serde_json::from_value(value).unwrap_or_default();
    scenes.truncate(crate::scene::SCENE_HOTKEYS);
    Ok(scenes)
}

impl Default for Hotkeys {
    fn default() -> Self {
        Self {
            record: Some("Ctrl+Alt+R".into()),
            pause: Some("Ctrl+Alt+P".into()),
            screenshot: None,
            mute_mic: None,
            push_to_talk: None,
            replay: None,
            save_replay: None,
            stream: None,
            second: SecondHotkeys::default(),
            scenes: Vec::new(),
        }
    }
}

/// Each action's second combination; none by default.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SecondHotkeys {
    pub record: Option<String>,
    pub pause: Option<String>,
    pub screenshot: Option<String>,
    pub mute_mic: Option<String>,
    pub push_to_talk: Option<String>,
    pub replay: Option<String>,
    pub save_replay: Option<String>,
    pub stream: Option<String>,
}

impl SecondHotkeys {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// How many actions have hotkeys.
pub const HOTKEY_ACTIONS: usize = 8;

/// Whether a second combination takes the place of a first one that was cleared. Not on Linux:
/// the desktop keeps each shortcut's key under its id, the second one's under its own, so moved
/// up it would be offered under the first one's id, which still has the key that was cleared.
pub const SECONDS_MOVE_UP: bool = !cfg!(target_os = "linux");

/// `second` as read, or none if it cannot be read.
fn second_or_none<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<SecondHotkeys, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

impl Hotkeys {
    /// Each action's first and second combination, in the order Settings lists them: Start / Stop
    /// Recording, Pause / Resume, the replay buffer, Save Replay, Screenshot, Mute and
    /// push-to-talk.
    pub fn slots(&self) -> [[&Option<String>; 2]; HOTKEY_ACTIONS] {
        let s = &self.second;
        [
            [&self.record, &s.record],
            [&self.pause, &s.pause],
            [&self.replay, &s.replay],
            [&self.save_replay, &s.save_replay],
            [&self.screenshot, &s.screenshot],
            [&self.mute_mic, &s.mute_mic],
            [&self.push_to_talk, &s.push_to_talk],
            [&self.stream, &s.stream],
        ]
    }

    /// Moves each second combination whose first is unset into its place, so that an action
    /// never has only a second one: Settings does so as the first is cleared, but not while the
    /// second waits for a key, and a hand edit can do it too. Not on Linux (`SECONDS_MOVE_UP`).
    pub fn move_seconds_up(&mut self) {
        if !SECONDS_MOVE_UP {
            return;
        }
        for [first, second] in self.slots_mut() {
            if first.is_none() {
                *first = second.take();
            }
        }
    }

    pub fn slots_mut(&mut self) -> [[&mut Option<String>; 2]; HOTKEY_ACTIONS] {
        let s = &mut self.second;
        [
            [&mut self.record, &mut s.record],
            [&mut self.pause, &mut s.pause],
            [&mut self.replay, &mut s.replay],
            [&mut self.save_replay, &mut s.save_replay],
            [&mut self.screenshot, &mut s.screenshot],
            [&mut self.mute_mic, &mut s.mute_mic],
            [&mut self.push_to_talk, &mut s.push_to_talk],
            [&mut self.stream, &mut s.stream],
        ]
    }

    /// The hotkey of scene `n` (from 0), if set.
    pub fn scene(&self, n: usize) -> Option<&String> {
        self.scenes.get(n).and_then(Option::as_ref)
    }
}

/// The volume sliders' top: 1 is 100 % (0 dB) and the gain is the square, so 2 is +12 dB.
pub const MAX_VOLUME: f32 = 2.0;
/// Applications whose audio is captured on their own, at most: each is a capture thread.
pub const MAX_APP_AUDIO: usize = 8;

/// An application whose audio is captured on its own (Application Audio Capture): its own
/// channel in the mixer, with its volume, filters, monitoring and tracks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppAudioConfig {
    /// The executable, as Windows names its process ("Spotify.exe"); matched without case.
    pub exe: String,
    pub volume: f32,
    pub muted: bool,
    #[serde(flatten)]
    pub channel: ChannelSettings,
}

impl Default for AppAudioConfig {
    fn default() -> Self {
        Self { exe: String::new(), volume: 1.0, muted: false, channel: ChannelSettings::default() }
    }
}

impl AppAudioConfig {
    pub fn new(exe: String) -> Self {
        Self { exe, ..Self::default() }
    }
}

/// The Phone Mirroring window's tabs: Easy (an RTMP app on the phone, no ADB), Android Pro
/// (scrcpy over USB or Wi-Fi) and iOS (AirPlay through UxPlay, or an HDMI capture card).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PhoneTab {
    #[default]
    Easy,
    AndroidPro,
    IosAirPlay,
}

/// Phone Mirroring: the built-in RTMP receiver's port and stream key, the network shown in the
/// QR code, and the Phone Audio channel.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PhoneConfig {
    /// The tab the window opens on.
    pub tab: PhoneTab,
    /// The TCP port the receiver listens on (1935, RTMP's own, unless taken).
    pub port: u16,
    /// What the phone app's Stream Key must be: only that phone is taken.
    pub stream_key: String,
    /// The network adapter (by name) whose address the QR code and URLs show; `None` picks the
    /// likeliest (USB tethering, then Wi-Fi, then Ethernet).
    pub interface: Option<String>,
    /// Add a Phone Mirroring layer to the active scene when the receiver starts without one.
    pub auto_add: bool,
    /// Phone Audio's volume, mute, filters, monitoring and tracks.
    pub volume: f32,
    pub muted: bool,
    #[serde(flatten)]
    pub channel: ChannelSettings,
    /// New Phone Mirroring layers cut the black bars a phone app adds around the screen.
    #[serde(default = "yes")]
    pub auto_crop_black_bars: bool,
    /// Android Pro: scrcpy and how it mirrors.
    pub scrcpy: ScrcpyConfig,
    /// The phone's address over Wi-Fi (`ip:port`) last connected to with adb.
    pub last_android_wifi: Option<String>,
    /// iOS: the UxPlay AirPlay receiver.
    pub uxplay: UxPlayConfig,
}

fn yes() -> bool {
    true
}

/// scrcpy's settings (Android Pro). Only flags scrcpy 2 and later know are ever passed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScrcpyConfig {
    /// A `scrcpy.exe` chosen by hand; `None` looks in LiVox's tools folder, PATH, WinGet, Scoop.
    pub path: Option<PathBuf>,
    /// The picture's longer side in pixels (`--max-size`); 0 keeps the phone's own.
    pub max_size: u32,
    pub max_fps: u32,
    /// `--video-bit-rate`, in Mbit/s.
    pub bitrate_mbps: u32,
    /// Mirror the phone's sound (Android 11 and later).
    pub audio: bool,
    /// Mirror only: no mouse or keyboard control of the phone.
    pub no_control: bool,
    pub borderless: bool,
    /// With control: the phone's screen off while it mirrors, the phone awake, taps shown.
    pub turn_screen_off: bool,
    pub stay_awake: bool,
    pub show_touches: bool,
    /// The serial (`adb devices`) mirrored last.
    pub serial: Option<String>,
    /// Put the mirror's window into the active scene once it opens.
    pub auto_capture: bool,
    /// Capture scrcpy's sound as an application channel of the mixer.
    pub auto_audio: bool,
}

impl Default for ScrcpyConfig {
    fn default() -> Self {
        Self {
            path: None,
            max_size: 1080,
            max_fps: 60,
            bitrate_mbps: 12,
            audio: true,
            no_control: false,
            borderless: false,
            turn_screen_off: false,
            stay_awake: true,
            show_touches: false,
            serial: None,
            auto_capture: true,
            auto_audio: true,
        }
    }
}

impl ScrcpyConfig {
    pub const MAX_SIZES: [u32; 4] = [0, 720, 1080, 1440];
    pub const MAX_FPS: [u32; 3] = [30, 60, 120];

    fn within_range(&mut self) {
        if !Self::MAX_SIZES.contains(&self.max_size) {
            self.max_size = 1080;
        }
        if !Self::MAX_FPS.contains(&self.max_fps) {
            self.max_fps = 60;
        }
        self.bitrate_mbps = self.bitrate_mbps.clamp(1, 100);
    }
}

/// The resolution UxPlay asks the iPhone for (`-s`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum UxPlayResolution {
    /// UxPlay's own default (1920×1080 at 60).
    #[default]
    Auto,
    P720,
    P1080,
    P1440,
}

impl UxPlayResolution {
    pub const ALL: [Self; 4] = [Self::Auto, Self::P720, Self::P1080, Self::P1440];

    /// `-s`'s value, `None` for UxPlay's default.
    pub fn arg(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::P720 => Some("1280x720@60"),
            Self::P1080 => Some("1920x1080@60"),
            Self::P1440 => Some("2560x1440@60"),
        }
    }
}

/// UxPlay's settings (iOS AirPlay). It is never bundled: found where it is installed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UxPlayConfig {
    /// A `uxplay.exe` (or `uxplay-windows.exe`) chosen by hand.
    pub path: Option<PathBuf>,
    /// The name the iPhone lists under Screen Mirroring.
    pub name: String,
    pub resolution: UxPlayResolution,
    /// A new iPhone can take over from the one mirroring (`-nohold`).
    pub nohold: bool,
    pub auto_capture: bool,
    pub auto_audio: bool,
}

impl Default for UxPlayConfig {
    fn default() -> Self {
        Self { path: None, name: "LiVox".into(), resolution: UxPlayResolution::Auto, nohold: true, auto_capture: true, auto_audio: true }
    }
}

impl Default for PhoneConfig {
    fn default() -> Self {
        Self {
            tab: PhoneTab::Easy,
            port: crate::rtmp_ingest::DEFAULT_PORT,
            stream_key: crate::phone::DEFAULT_KEY.to_owned(),
            interface: None,
            auto_add: true,
            volume: 1.0,
            muted: false,
            channel: ChannelSettings::default(),
            auto_crop_black_bars: true,
            scrcpy: ScrcpyConfig::default(),
            last_android_wifi: None,
            uxplay: UxPlayConfig::default(),
        }
    }
}

impl PhoneConfig {
    fn within_range(&mut self) {
        if self.port == 0 {
            self.port = crate::rtmp_ingest::DEFAULT_PORT;
        }
        let key: String = self.stream_key.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).take(64).collect();
        self.stream_key = if key.is_empty() { crate::phone::DEFAULT_KEY.to_owned() } else { key };
        self.volume = if self.volume.is_finite() { self.volume.clamp(0.0, MAX_VOLUME) } else { 1.0 };
        self.channel = self.channel.clamped();
        self.scrcpy.within_range();
        self.uxplay.name = crate::phone::receiver_name(&self.uxplay.name);
        self.last_android_wifi = self.last_android_wifi.take().filter(|a| crate::phone::parse_endpoint(a, None).is_some());
    }
}

/// The size a recording is made after it is saved: its long side's and short side's pixels,
/// the long side across for a landscape video and down for a vertical one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpscaleTarget {
    #[default]
    P1440,
    Uhd4k,
}

impl UpscaleTarget {
    pub const ALL: [Self; 2] = [Self::P1440, Self::Uhd4k];

    /// (long side, short side) in pixels.
    pub fn sides(self) -> (u32, u32) {
        match self {
            Self::P1440 => (2560, 1440),
            Self::Uhd4k => (3840, 2160),
        }
    }

    /// What the new file's name ends with (`_1440p`, `_4K`), and what the status bar shows.
    pub fn tag(self) -> &'static str {
        match self {
            Self::P1440 => "1440p",
            Self::Uhd4k => "4K",
        }
    }
}

/// How much an upscaled recording is sharpened (AMD FidelityFX CAS).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpscaleSharpen {
    Off,
    #[default]
    Subtle,
    Crisp,
}

impl UpscaleSharpen {
    pub const ALL: [Self; 3] = [Self::Off, Self::Subtle, Self::Crisp];

    /// The `cas` filter's strength; `None` when off.
    pub fn strength(self) -> Option<f32> {
        match self {
            Self::Off => None,
            Self::Subtle => Some(0.25),
            Self::Crisp => Some(0.45),
        }
    }
}

/// How long an upscale may take for how good its picture: the encoder's preset and quality.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpscaleQuality {
    Fast,
    #[default]
    Balanced,
    High,
}

impl UpscaleQuality {
    pub const ALL: [Self; 3] = [Self::Fast, Self::Balanced, Self::High];
}

/// Post-recording upscale: off by default, and then nothing of it runs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PostUpscaleConfig {
    pub enabled: bool,
    pub target: UpscaleTarget,
    pub sharpen: UpscaleSharpen,
    pub quality: UpscaleQuality,
    /// The original is deleted once the upscaled file is there; off, both are kept.
    pub replace_original: bool,
    /// `ffmpeg.exe` chosen by hand; `None` looks next to livox.exe, then in `PATH`.
    pub ffmpeg_path: Option<PathBuf>,
}

/// Where the main window was and how big when LiVox last closed.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowPlace {
    /// Top-left corner of the window's frame on the desktop, in pixels. Only Windows places a
    /// window itself; on Linux the desktop does.
    pub position: Option<[i32; 2]>,
    /// The size inside the frame, in points, when neither maximized nor minimized.
    pub size: [f32; 2],
    pub maximized: bool,
}

/// The colors of LiVox's own interface (Settings › General). Like the language, it belongs to
/// this copy of LiVox and not to a profile.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum Theme {
    #[default]
    ModernDark,
    ModernLight,
    ViceCity,
    ViceCityLight,
}

impl Theme {
    pub const ALL: [Self; 4] = [Self::ModernDark, Self::ModernLight, Self::ViceCity, Self::ViceCityLight];

    /// A name, not translated.
    pub fn name(self) -> &'static str {
        match self {
            Self::ModernDark => "Modern Dark",
            Self::ModernLight => "Modern Light",
            Self::ViceCity => "Vice City",
            Self::ViceCityLight => "Vice City Light",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// `None` follows the Windows display language.
    pub language: Option<Language>,
    pub theme: Theme,
    /// Keep the livox window out of every capture, including its own preview.
    pub hide_from_capture: bool,
    /// Minimizing hides the window; the tray icon brings it back.
    pub minimize_to_tray: bool,
    /// A desktop notification when a recording, a replay or a screenshot has been saved.
    pub notifications: bool,
    /// Show the capture in the preview; off, no preview pictures are made, as when minimized.
    pub preview: bool,
    /// Preview pictures a second: more is smoother and uses more CPU. Recordings are not affected.
    pub preview_fps: u32,
    /// The preview rate was looked at once since its default went from 5 to 30: settings still
    /// at the old default got the new one (see `load_from`).
    pub preview_fps_upgraded: bool,
    /// Ask GitHub for a newer release at start-up.
    pub check_updates: bool,
    /// Release whose start-up dialog the user asked not to see again.
    pub skipped_version: Option<String>,
    pub output_dir: PathBuf,
    pub fps: u32,
    pub resolution: Resolution,
    /// The codec of recordings and the replay buffer (a stream is always H.264).
    pub video_codec: VideoCodec,
    /// Which encoder makes the video.
    pub video_encoder: EncoderPreference,
    /// The graphics card (its adapter LUID) the canvas is drawn and encoded on; `None` is the
    /// one the captured screen is on.
    pub gpu_adapter: Option<u64>,
    /// How recordings, replays and screenshots are named (see `file_stem`).
    pub filename_template: String,
    /// Recordings cut into parts.
    pub split_mode: SplitMode,
    /// The configuration profile in use (`profiles`), if one was ever chosen.
    pub profile: Option<String>,
    /// Stretch a source narrower than 16:9 to the 16:9 frame at its height, so it fills the
    /// frame instead of leaving black bars at its sides. One global value: it stays on when
    /// the source changes.
    pub stretch_16_9: bool,
    pub quality: Quality,
    /// A recording's (and the replay buffer's) own video bitrate in kbit/s instead of the
    /// quality's; not used with the stream's encoder settings.
    pub recording_bitrate_kbps: Option<u32>,
    /// Recordings made larger (1440p or 4K) once saved, in the background (`upscale`).
    pub post_upscale: PostUpscaleConfig,
    pub cursor: bool,
    pub system_audio: bool,
    pub system_volume: f32,
    pub system_muted: bool,
    pub mic: bool,
    pub mic_volume: f32,
    pub mic_muted: bool,
    /// RNNoise noise suppression on the microphone.
    pub mic_denoise: bool,
    /// Desktop Audio's and Mic/Aux's filters, monitoring and tracks.
    pub system_channel: ChannelSettings,
    pub mic_channel: ChannelSettings,
    /// Applications captured on their own, each its own mixer channel (at most `MAX_APP_AUDIO`).
    pub app_audios: Vec<AppAudioConfig>,
    /// Phone Mirroring's receiver and its Phone Audio channel.
    pub phone: PhoneConfig,
    /// The one application of settings from before several could be captured: read, moved into
    /// `app_audios` (`migrate_app_audio`) and not written again.
    #[serde(skip_serializing)]
    app_audio: Option<String>,
    #[serde(skip_serializing)]
    app_volume: f32,
    #[serde(skip_serializing)]
    app_muted: bool,
    /// Record each audio track the channels are sent to (up to 4), not only Track 1. Off, one
    /// AAC encoder runs, as before.
    pub multi_track_audio: bool,
    /// The output monitored channels are heard on; `None` follows Windows' default output.
    pub monitor_device: Option<String>,
    /// WASAPI endpoint IDs; `None` follows the Windows default device.
    pub system_device: Option<String>,
    pub mic_device: Option<String>,
    /// The microphone is on by default once; settings saved before that lack this flag and are
    /// turned on at the next start (`load_from`), as OBS starts with Mic/Aux enabled. Its own
    /// serde default is `false`: the struct-wide default would hide a missing flag behind
    /// `Config::default()`'s `true` and the one-time turn-on would never run.
    #[serde(default)]
    pub audio_setup: bool,
    pub source_label: Option<String>,
    /// Record only this part of the source.
    pub region: Option<Region>,
    /// Webcam overlaid on the recording.
    pub camera: Option<CameraConfig>,
    pub hotkeys: Hotkeys,
    /// Seconds the replay buffer keeps.
    pub replay_seconds: u32,
    pub stream: StreamConfig,
    /// Saved when LiVox closes, so the window opens again where it was.
    pub window: Option<WindowPlace>,
    /// The last recording started, repaired at start-up in case livox stopped while writing it.
    pub last_recording: Option<PathBuf>,
    /// `last_recording` as this livox last read or wrote it (see `save_to`).
    #[serde(skip)]
    last_recording_on_disk: Option<PathBuf>,
    /// Ask before Start Streaming goes live (button, tray or hotkey).
    pub confirm_stream_start: bool,
    /// Ask before Stop Streaming ends the live (and a TikTok room): a stray click or hotkey
    /// would otherwise cut it.
    pub confirm_stream_stop: bool,
    /// Recordings and the replay buffer use the stream's encoder settings (bitrate, CBR,
    /// keyframe interval), so a stream can join them at any time without restarting them.
    pub record_with_stream_settings: bool,
    /// Start recording when a stream starts (unless recording already).
    pub auto_record_when_streaming: bool,
    /// A recording started by a stream goes on when the stream stops; off, it stops with it.
    pub keep_recording_when_stream_stops: bool,
    /// Start the replay buffer once LiVox has started and has a source.
    pub auto_start_replay_on_launch: bool,
    /// The scenes, the one shown first; none in settings from before scenes, which become one
    /// (see `load_from`).
    pub scenes: Vec<Scene>,
    pub active_scene: usize,
    /// How one scene gives way to the next.
    pub transition: TransitionKind,
    /// Landscape (the source's or the output resolution's size) or a 9:16 canvas.
    pub canvas: CanvasMode,
    /// How a landscape screen goes onto a vertical canvas.
    pub vertical_layout: VerticalLayout,
    /// The second 9:16 canvas streamed alongside the main one.
    pub vertical_output: VerticalOutput,
    /// The preview's tab.
    pub preview_tab: PreviewTab,
    /// The scenes were made at this start from settings from before them: a source never chosen
    /// is the first screen, as it was then.
    #[serde(skip)]
    pub scenes_migrated: bool,
    /// Stream keys in the file could not be decrypted when it was read (it comes from another
    /// computer or Windows user): they were left empty, the rest of the settings kept.
    #[serde(skip)]
    pub secrets_lost: bool,
    /// Stream keys were read in plain text (settings from before they were encrypted): saving
    /// encrypts them.
    #[serde(skip)]
    pub secrets_in_plain_text: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            language: None,
            theme: Theme::ModernDark,
            hide_from_capture: true,
            minimize_to_tray: false,
            notifications: false,
            preview: true,
            preview_fps: 30,
            preview_fps_upgraded: false,
            check_updates: false,
            skipped_version: None,
            output_dir: dirs::video_dir().or_else(dirs::home_dir).unwrap_or_else(|| PathBuf::from(".")),
            fps: 60,
            resolution: Resolution::Native,
            video_codec: VideoCodec::H264,
            video_encoder: EncoderPreference::Auto,
            gpu_adapter: None,
            filename_template: DEFAULT_FILENAME_TEMPLATE.to_owned(),
            split_mode: SplitMode::Off,
            profile: None,
            stretch_16_9: false,
            quality: Quality::Medium,
            recording_bitrate_kbps: None,
            post_upscale: PostUpscaleConfig::default(),
            cursor: true,
            system_audio: true,
            system_volume: 1.0,
            system_muted: false,
            mic: true,
            mic_volume: 1.0,
            mic_muted: false,
            mic_denoise: false,
            system_channel: ChannelSettings::default(),
            mic_channel: ChannelSettings::default(),
            app_audios: Vec::new(),
            phone: PhoneConfig::default(),
            app_audio: None,
            app_volume: 1.0,
            app_muted: false,
            multi_track_audio: false,
            monitor_device: None,
            system_device: None,
            mic_device: None,
            audio_setup: true,
            source_label: None,
            region: None,
            camera: None,
            hotkeys: Hotkeys::default(),
            replay_seconds: 20,
            stream: StreamConfig::default(),
            window: None,
            last_recording: None,
            last_recording_on_disk: None,
            confirm_stream_start: false,
            confirm_stream_stop: true,
            record_with_stream_settings: false,
            auto_record_when_streaming: false,
            keep_recording_when_stream_stops: false,
            auto_start_replay_on_launch: false,
            scenes: Vec::new(),
            active_scene: 0,
            transition: TransitionKind::default(),
            canvas: CanvasMode::default(),
            vertical_layout: VerticalLayout::default(),
            vertical_output: VerticalOutput::default(),
            preview_tab: PreviewTab::default(),
            scenes_migrated: false,
            secrets_lost: false,
            secrets_in_plain_text: false,
        }
    }
}

/// Where the settings are, decided once at start: a `settings.json` next to livox makes it
/// portable, its settings kept with it; otherwise the user's config folder.
pub fn path() -> Option<&'static Path> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| {
        // Tests never touch the user's settings.
        if cfg!(test) {
            return Some(std::env::temp_dir().join(format!("livox-test-{}", std::process::id())).join("settings.json"));
        }
        std::env::current_exe().ok().and_then(|exe| portable(&exe)).or_else(usual_path)
    })
    .as_deref()
}

/// The settings file in the user's config folder.
fn usual_path() -> Option<PathBuf> {
    Some(dirs::config_dir()?.join("livox").join("settings.json"))
}

/// The config folders LiVox takes over from, newest first: RustKam (`%APPDATA%\rustkam`), the
/// project LiVox grew from, and Obs Lite (`%APPDATA%\obs-lite`), the project RustKam grew from.
const LEGACY_FOLDERS: [&str; 2] = ["rustkam", "obs-lite"];

/// What lives next to `settings.json` and belongs to the user's set-up: carried over from the
/// legacy folder along with the settings. Browser profiles (TikTok login, browser sources) are
/// left behind: they are large caches that are made again when needed.
const LEGACY_ITEMS: &[&str] = &["profiles", "fonts", "tiktok-categories.json", "screencast-token"];

/// One-time move from an older project's folder: when `new_dir` has no `settings.json` yet and
/// `legacy_dir` has one, copies it and [`LEGACY_ITEMS`] into `new_dir`, so scenes, audio, stream
/// keys and profiles are kept. Nothing in `legacy_dir` is changed or removed, nothing already in
/// `new_dir` is overwritten, and `settings.json` is copied last, so an interrupted copy is
/// finished at the next start. Returns whether the settings were carried over.
fn migrate_legacy(legacy_dir: &Path, new_dir: &Path) -> bool {
    let (old, new) = (legacy_dir.join("settings.json"), new_dir.join("settings.json"));
    if new.exists() || !old.is_file() || fs::create_dir_all(new_dir).is_err() {
        return false;
    }
    for item in LEGACY_ITEMS {
        let _ = copy_missing(&legacy_dir.join(item), &new_dir.join(item));
    }
    fs::copy(&old, &new).is_ok()
}

/// Tries each of [`LEGACY_FOLDERS`] under `config_dir` in order and stops at the first whose
/// settings are carried over into `new_dir`, so RustKam's newer settings win over Obs Lite's.
fn migrate_from_legacy_folders(config_dir: &Path, new_dir: &Path) -> bool {
    LEGACY_FOLDERS.iter().any(|folder| migrate_legacy(&config_dir.join(folder), new_dir))
}

/// Copies the file or folder `from` to `to`, keeping whatever is already at `to`.
fn copy_missing(from: &Path, to: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(from)?;
    if meta.is_dir() {
        fs::create_dir_all(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            let _ = copy_missing(&entry.path(), &to.join(entry.file_name()));
        }
    } else if meta.is_file() && !to.exists() {
        fs::copy(from, to)?;
    }
    Ok(())
}

/// The `settings.json` next to the executable `exe`, if there is one.
fn portable(exe: &Path) -> Option<PathBuf> {
    let path = exe.with_file_name("settings.json");
    path.is_file().then_some(path)
}

/// Where *Export Settings* first opens: the folder of a portable copy, where a `settings.json`
/// makes it keep its settings there. `None` for an installed copy and on Linux (the Flatpak's
/// folder is read-only), which leave it to the system.
pub fn export_folder() -> Option<PathBuf> {
    if cfg!(windows) && !crate::update::installed() {
        std::env::current_exe().ok()?.parent().map(Path::to_path_buf)
    } else {
        None
    }
}

impl Config {
    pub fn load() -> Self {
        let Some(path) = path() else { return Self::default() };
        // Only for the settings in the user's config folder: a portable copy keeps its own.
        if !cfg!(test)
            && usual_path().as_deref() == Some(path)
            && let (Some(new_dir), Some(config_dir)) = (path.parent(), dirs::config_dir())
        {
            migrate_from_legacy_folders(&config_dir, new_dir);
        }
        Self::load_from(path)
    }

    /// Writes the settings in use to `target`, for a backup or another copy of LiVox (as the
    /// `settings.json` next to a portable `livox.exe`). A recording to repair stays with this
    /// copy, unless `target` is its own settings file.
    pub fn export_to(&mut self, target: &Path) -> std::io::Result<()> {
        self.export_with_settings(target, path())
    }

    fn export_with_settings(&mut self, target: &Path, settings: Option<&Path>) -> std::io::Result<()> {
        // A path alias (or a different spelling on Windows) may still reach the settings
        // in use. Exporting a recovery-free copy over that file would lose the repair path.
        if let Some(settings) = settings
            && (settings == target || matches!((fs::canonicalize(settings), fs::canonicalize(target)), (Ok(a), Ok(b)) if a == b))
        {
            return self.save_to(settings);
        }
        // A copy for elsewhere carries no stream keys: they are secrets, and encrypted ones could
        // not be read on another computer anyway. Servers and the rest are kept.
        let mut copy = Self { last_recording: None, ..self.clone() };
        copy.stream.keys_mut().for_each(String::clear);
        let json = serde_json::to_string_pretty(&copy).map_err(std::io::Error::other)?;
        write_replacing(target, json.as_bytes())
    }

    /// This copy of the settings as a profile file (`profiles`): stream keys encrypted, as in
    /// settings.json, and without what belongs to this copy of LiVox rather than to a profile
    /// (the window, the recording to repair, the language, the version skipped, the profile name).
    pub fn profile_json(&self) -> Result<String, String> {
        let copy = Self { window: None, last_recording: None, skipped_version: None, language: None, profile: None, ..self.for_disk() };
        serde_json::to_string_pretty(&copy).map_err(|e| e.to_string())
    }

    /// The same for another computer or person (Export Profile): no stream key at all.
    pub fn profile_export_json(&self) -> Result<String, String> {
        let mut copy = Self { window: None, last_recording: None, skipped_version: None, language: None, profile: None, ..self.clone() };
        copy.stream.keys_mut().for_each(String::clear);
        serde_json::to_string_pretty(&copy).map_err(|e| e.to_string())
    }

    /// A profile file read as the settings to switch to: brought within range, its keys
    /// decrypted (one that cannot be is left empty, `secrets_lost`), and with this copy's own
    /// window, recording to repair, language, skipped version and profile name kept from `keep`.
    /// `None` if it is not a settings file.
    pub fn from_profile_json(json: &str, keep: &Self) -> Option<Self> {
        let mut config = Self::parse(json)?.within_range();
        config.unseal_secrets();
        config.audio_setup = true;
        config.preview_fps_upgraded = true;
        config.migrate_to_scenes();
        config.language = keep.language;
        config.theme = keep.theme;
        config.window = keep.window;
        config.last_recording = keep.last_recording.clone();
        config.last_recording_on_disk = keep.last_recording_on_disk.clone();
        config.skipped_version = keep.skipped_version.clone();
        config.profile = keep.profile.clone();
        Some(config)
    }

    /// The settings as written to their file: stream keys encrypted (`seal`).
    fn for_disk(&self) -> Self {
        let mut copy = self.clone();
        for key in copy.stream.keys_mut() {
            *key = seal(key);
        }
        copy
    }

    /// Decrypts the stream keys read from the file. A key that cannot be decrypted is left
    /// empty (and `secrets_lost` set) rather than failing the whole file; one in plain text is
    /// kept, and encrypted at the next save.
    fn unseal_secrets(&mut self) {
        let (mut lost, mut plain) = (false, false);
        for key in self.stream.keys_mut() {
            match unseal(key) {
                Unsealed::Plain => plain |= !key.is_empty(),
                Unsealed::Decrypted(secret) => *key = secret,
                Unsealed::Lost => {
                    key.clear();
                    lost = true;
                }
            }
        }
        (self.secrets_lost, self.secrets_in_plain_text) = (lost, plain);
    }

    fn load_from(path: &Path) -> Self {
        let read = fs::read(path).ok().map(|bytes| String::from_utf8(bytes).ok().and_then(|s| Self::parse(&s)));
        let mut config = match read {
            Some(Some(config)) => config.within_range(),
            // Not a settings file any more (a hand edit gone wrong, another encoding): kept aside
            // rather than replaced by the defaults at the next save.
            Some(None) => {
                let _ = fs::rename(path, path.with_extension("json.bad"));
                Self::default()
            }
            None => Self::default(),
        };
        config.unseal_secrets();
        config.last_recording_on_disk = config.last_recording.clone();
        // Settings from before the microphone was on by default: turn it on once, with the
        // default device and unmuted, so the first live has the voice track without a trip to
        // Settings. The old mixer hid the microphone row, so a mute left there was never visible.
        if !config.audio_setup {
            config.mic = true;
            config.mic_muted = false;
            config.audio_setup = true;
        }
        // The preview used to default to 5 pictures a second, which looks jerky: settings still
        // at that default get the new one, once (a 5 chosen afterwards stays).
        if !config.preview_fps_upgraded {
            if config.preview_fps == 5 {
                config.preview_fps = Self::default().preview_fps;
            }
            config.preview_fps_upgraded = true;
        }
        config.migrate_to_scenes();
        config
    }

    /// Settings from before several applications could be captured: the one application, with
    /// its volume and mute, becomes the first of `app_audios`.
    fn migrate_app_audio(&mut self) {
        let Some(exe) = self.app_audio.take().filter(|e| !e.trim().is_empty()) else { return };
        if self.app_audios.iter().any(|a| a.exe.eq_ignore_ascii_case(&exe)) {
            return;
        }
        let volume = if self.app_volume.is_finite() { self.app_volume } else { 1.0 };
        self.app_audios.insert(0, AppAudioConfig { exe, volume, muted: self.app_muted, channel: ChannelSettings::default() });
    }

    /// An application captured on its own, by executable (case does not matter).
    pub fn app_audio_mut(&mut self, exe: &str) -> Option<&mut AppAudioConfig> {
        self.app_audios.iter_mut().find(|a| a.exe.eq_ignore_ascii_case(exe))
    }

    /// Adds an application to capture on its own; whether it was added (not there yet, and
    /// fewer than `MAX_APP_AUDIO`).
    pub fn add_app_audio(&mut self, exe: String) -> bool {
        if self.app_audios.len() >= MAX_APP_AUDIO || self.app_audios.iter().any(|a| a.exe.eq_ignore_ascii_case(&exe)) {
            return false;
        }
        let mut app = AppAudioConfig::new(exe);
        if self.multi_track_audio {
            app.channel.tracks = TrackMask(TrackMask::APPLICATIONS);
        }
        self.app_audios.push(app);
        true
    }

    /// Multi-track recording turned on with every channel still on Track 1 alone: the usual
    /// layout, as OBS users set it up (Track 1 everything, 2 desktop, 3 microphone, 4
    /// applications), each still changeable in its Advanced Audio Properties.
    pub fn apply_track_preset(&mut self) {
        let untouched = std::iter::once(&self.system_channel)
            .chain(std::iter::once(&self.mic_channel))
            .chain(self.app_audios.iter().map(|a| &a.channel))
            .chain(std::iter::once(&self.phone.channel))
            .all(|c| c.tracks == TrackMask::default());
        if !untouched {
            return;
        }
        self.system_channel.tracks = TrackMask(TrackMask::DESKTOP);
        self.mic_channel.tracks = TrackMask(TrackMask::MICROPHONE);
        for app in &mut self.app_audios {
            app.channel.tracks = TrackMask(TrackMask::APPLICATIONS);
        }
        self.phone.channel.tracks = TrackMask(TrackMask::APPLICATIONS);
    }

    /// Whether some enabled channel is heard on the monitor.
    pub fn monitoring(&self) -> bool {
        (self.system_audio && self.system_channel.monitor != MonitorMode::Off)
            || (self.mic && self.mic_channel.monitor != MonitorMode::Off)
            || self.app_audios.iter().any(|a| a.channel.monitor != MonitorMode::Off)
            || self.phone.channel.monitor != MonitorMode::Off
    }

    /// Settings from before scenes: the source, its region and the webcam become the one scene.
    pub fn migrate_to_scenes(&mut self) {
        if self.scenes.is_empty() {
            let scene = crate::scene::migrate(self.source_label.as_deref(), self.cursor, self.region, self.stretch_16_9, self.camera.as_ref());
            self.scenes.push(scene);
            self.active_scene = 0;
            self.scenes_migrated = true;
        }
        crate::scene::within_range(&mut self.scenes, &mut self.active_scene);
    }

    /// The scene shown (an empty one before `migrate_to_scenes`).
    pub fn scene(&self) -> &Scene {
        static EMPTY: std::sync::LazyLock<Scene> = std::sync::LazyLock::new(Scene::default);
        self.scenes.get(self.active_scene.min(self.scenes.len().saturating_sub(1))).unwrap_or(&EMPTY)
    }

    pub fn scene_mut(&mut self) -> &mut Scene {
        if self.scenes.is_empty() {
            self.migrate_to_scenes();
        }
        let n = self.active_scene.min(self.scenes.len() - 1);
        &mut self.scenes[n]
    }

    /// The second canvas's size; none when the main canvas is already vertical.
    #[allow(dead_code)] // used by the vertical output (a later task)
    pub fn vertical_size(&self) -> Option<(u32, u32)> {
        if self.canvas.is_vertical() { None } else { self.vertical_output.size.size() }
    }

    /// Settings edited by hand brought within limits: a replay buffer of a day would fill
    /// the memory, and a relative folder would put recordings wherever livox was started from.
    fn within_range(mut self) -> Self {
        self.migrate_app_audio();
        self.hotkeys.move_seconds_up();
        self.replay_seconds = self.replay_seconds.clamp(5, 600);
        self.stream.video_bitrate_kbps = self.stream.video_bitrate_kbps.clamp(500, 25_000);
        self.recording_bitrate_kbps = self.recording_bitrate_kbps.map(|k| k.clamp(*RECORDING_BITRATE_KBPS.start(), *RECORDING_BITRATE_KBPS.end()));
        self.stream.audio_bitrate_kbps = match self.stream.audio_bitrate_kbps {
            0..=111 => 96,
            112..=143 => 128,
            144..=175 => 160,
            _ => 192,
        };
        self.stream.keyframe_interval_secs = self.stream.keyframe_interval_secs.clamp(1, 4);
        self.stream.within_range();
        self.vertical_output.bitrate_kbps = self.vertical_output.bitrate_kbps.clamp(1000, 20_000);
        if !self.vertical_output.size.is_vertical() {
            self.vertical_output.size = CanvasMode::Vertical1080;
        }
        self.fps = self.fps.clamp(1, 240);
        self.resolution = self.resolution.clamped();
        self.split_mode = self.split_mode.clamped();
        if self.filename_template.chars().count() > 200 {
            self.filename_template = self.filename_template.chars().take(200).collect();
        }
        self.preview_fps = self.preview_fps.clamp(1, 60);
        for volume in [&mut self.system_volume, &mut self.mic_volume] {
            *volume = volume.clamp(0.0, MAX_VOLUME);
        }
        self.system_channel = self.system_channel.clamped();
        self.mic_channel = self.mic_channel.clamped();
        // Each application once (Windows names do not mind case), named, and not too many.
        let mut seen: Vec<String> = Vec::new();
        self.app_audios.retain(|app| {
            let key = app.exe.trim().to_lowercase();
            let new = !key.is_empty() && !seen.contains(&key);
            seen.push(key);
            new
        });
        self.app_audios.truncate(MAX_APP_AUDIO);
        for app in &mut self.app_audios {
            app.volume = if app.volume.is_finite() { app.volume.clamp(0.0, MAX_VOLUME) } else { 1.0 };
            app.channel = app.channel.clamped();
        }
        self.phone.within_range();
        if !self.output_dir.is_absolute() {
            self.output_dir = Self::default().output_dir;
        }
        self
    }

    /// Editors such as Windows PowerShell save UTF-8 with a BOM, which serde_json rejects; and a
    /// setting that cannot be read (a value from a newer version, a hand edit of the wrong type)
    /// only loses itself. Otherwise the app would start with defaults and overwrite the file on
    /// exit, the recording to repair included.
    fn parse(json: &str) -> Option<Self> {
        let serde_json::Value::Object(fields) = serde_json::from_str(json.trim_start_matches('\u{feff}')).ok()? else { return None };
        let reads = |key: &String, value: &serde_json::Value| {
            let alone = serde_json::Map::from_iter([(key.clone(), value.clone())]);
            serde_json::from_value::<Self>(serde_json::Value::Object(alone)).is_ok()
        };
        let readable = fields.into_iter().filter(|(key, value)| reads(key, value));
        serde_json::from_value(serde_json::Value::Object(readable.collect())).ok()
    }

    /// Writes the settings; on failure the old file stays whole and a background save can retry.
    pub fn save(&mut self) -> std::io::Result<()> {
        let path = path().ok_or_else(|| std::io::Error::other("settings path unavailable"))?;
        self.save_to(path)
    }

    /// Another livox may run with the same settings and have started a recording since this
    /// one read them: its `last_recording` is kept, unless this one started a recording since
    /// (the newer one), or cleared the very recording still saved there.
    fn save_to(&mut self, path: &Path) -> std::io::Result<()> {
        let on_disk = Self::load_from(path).last_recording;
        let changed = self.last_recording != self.last_recording_on_disk;
        let ours = changed && (self.last_recording.is_some() || on_disk == self.last_recording_on_disk);
        if !ours {
            self.last_recording = on_disk;
            self.last_recording_on_disk = self.last_recording.clone();
        }
        let json = serde_json::to_string_pretty(&self.for_disk()).map_err(std::io::Error::other)?;
        write_replacing(path, json.as_bytes())?;
        self.last_recording_on_disk = self.last_recording.clone();
        self.secrets_in_plain_text = false;
        Ok(())
    }
}

/// How an encrypted secret is marked in the settings file.
const SEALED_PREFIX: &str = "dpapi:";

/// `secret` as stored in the file: encrypted for this Windows user and marked, or as it is where
/// there is no secret store (Linux) or Windows refuses.
fn seal(secret: &str) -> String {
    if secret.is_empty() {
        return String::new();
    }
    match crate::platform::sys::protect_secret(secret.as_bytes()) {
        Some(sealed) => format!("{SEALED_PREFIX}{}", base64_encode(&sealed)),
        None => secret.to_owned(),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Unsealed {
    /// Not encrypted: kept as it is.
    Plain,
    Decrypted(String),
    /// Encrypted, but not for this user on this computer (or damaged).
    Lost,
}

fn unseal(stored: &str) -> Unsealed {
    let Some(encoded) = stored.strip_prefix(SEALED_PREFIX) else { return Unsealed::Plain };
    base64_decode(encoded)
        .and_then(|sealed| crate::platform::sys::unprotect_secret(&sealed))
        .and_then(|secret| String::from_utf8(secret).ok())
        .map_or(Unsealed::Lost, Unsealed::Decrypted)
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding, for the few bytes of an encrypted key.
fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(BASE64[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let text = text.trim().as_bytes();
    if !text.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    for (index, quad) in text.chunks(4).enumerate() {
        let last = index == text.len() / 4 - 1;
        let pad = quad.iter().rev().take_while(|&&c| c == b'=').count();
        if pad > 2 || (pad > 0 && !last) {
            return None;
        }
        let mut n = 0u32;
        for (i, &c) in quad[..4 - pad].iter().enumerate() {
            let v = BASE64.iter().position(|&b| b == c)? as u32;
            n |= v << (18 - 6 * i);
        }
        out.extend_from_slice(&n.to_be_bytes()[1..4 - pad]);
    }
    Some(out)
}

/// Writes `path` through a new file next to it, so a crash or a full disk midway leaves the old
/// contents rather than a cut-short file (which would load as the defaults).
fn write_replacing(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let new = new_file(path);
    let written = File::create(&new).and_then(|mut f| f.write_all(data).and_then(|()| f.sync_all()));
    match written.and_then(|()| fs::rename(&new, path)) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&new);
            Err(e)
        }
    }
}

/// The new file `write_replacing` writes first: one per process, as another livox saving at the
/// same moment would otherwise write into the same one and leave a mix of both.
fn new_file(path: &Path) -> PathBuf {
    path.with_extension(format!("{}.new", std::process::id()))
}

/// Whether no other livox runs with these settings: the first holds a lock on a file next to
/// them until it exits. Only that one repairs a recording cut short, which another may still be
/// writing.
pub fn first_instance() -> bool {
    static LOCK: OnceLock<Option<File>> = OnceLock::new();
    let lock = LOCK.get_or_init(|| path().and_then(|p| try_lock(&p.with_file_name("instance.lock"))));
    lock.is_some()
}

/// The file at `path`, locked for as long as it is open; `None` if another process holds it.
fn try_lock(path: &Path) -> Option<File> {
    fs::create_dir_all(path.parent()?).ok()?;
    let file = File::options().create(true).truncate(false).write(true).open(path).ok()?;
    file.try_lock().ok()?;
    Some(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_settings_send_every_target_the_main_canvas() {
        let c = Config::parse(r#"{"stream":{"extra_targets":[{"id":1,"name":"YT"}]}}"#).unwrap();
        assert_eq!((c.stream.canvas, c.stream.extra_targets[0].canvas), (TargetCanvas::Main, TargetCanvas::Main));
        assert_eq!(c.preview_tab, PreviewTab::Landscape);
        assert_eq!((c.vertical_output.size, c.vertical_output.layout, c.vertical_output.bitrate_kbps), (CanvasMode::Vertical1080, VerticalLayout::FitBlur, 6000));
    }

    #[test]
    fn a_tiktok_target_is_sent_the_vertical_canvas() {
        let mut c = Config::default();
        c.stream.switch_service(StreamService::TikTokLive);
        assert_eq!(c.stream.canvas, TargetCanvas::Vertical);
        let mut extra = ExtraStreamTarget::default();
        extra.switch_service(StreamService::TikTokLive);
        assert_eq!(extra.canvas, TargetCanvas::Vertical);
        extra.switch_service(StreamService::YouTubeRtmps);
        assert_eq!(extra.canvas, TargetCanvas::Vertical, "a choice is not undone by another service");
    }

    #[test]
    fn the_vertical_output_is_kept_in_range_and_absent_on_a_vertical_main_canvas() {
        let mut c = Config::default();
        c.vertical_output.bitrate_kbps = 50;
        c.vertical_output.size = CanvasMode::Landscape;
        let c = c.within_range();
        assert_eq!((c.vertical_output.bitrate_kbps, c.vertical_output.size), (1000, CanvasMode::Vertical1080));
        assert_eq!(c.vertical_size(), Some((1080, 1920)));
        assert_eq!(Config { canvas: CanvasMode::Vertical720, ..c }.vertical_size(), None);
    }

    #[test]
    fn another_instance_does_not_lose_the_recording_to_repair() {
        let dir = std::env::temp_dir().join(format!("livox-two-{}", std::process::id()));
        let file = dir.join("settings.json");
        Config::default().save_to(&file).unwrap();
        let (mut first, mut second) = (Config::load_from(&file), Config::load_from(&file));
        // The second instance records; the first one is then closed, saving its settings.
        second.last_recording = Some(PathBuf::from("rec.mp4"));
        second.save_to(&file).unwrap();
        first.mic_volume = 0.5;
        first.save_to(&file).unwrap();
        let saved = Config::load_from(&file);
        std::fs::remove_dir_all(&dir).unwrap();
        // If the second one now stops partway, its recording must still be repaired.
        assert_eq!(saved.last_recording, Some(PathBuf::from("rec.mp4")));
        assert_eq!(saved.mic_volume, 0.5);
    }

    #[test]
    fn the_newest_recording_and_a_repair_are_saved() {
        let dir = std::env::temp_dir().join(format!("livox-repair-{}", std::process::id()));
        let file = dir.join("settings.json");
        let mut config = Config { last_recording: Some(PathBuf::from("cut.mp4")), ..Config::default() };
        config.save_to(&file).unwrap();
        // The first livox repairs the recording cut short; another one records meanwhile.
        let (mut first, mut second) = (Config::load_from(&file), Config::load_from(&file));
        first.last_recording = None;
        second.last_recording = Some(PathBuf::from("new.mp4"));
        second.save_to(&file).unwrap();
        first.save_to(&file).unwrap();
        assert_eq!(Config::load_from(&file).last_recording, Some(PathBuf::from("new.mp4")), "the repair cleared the new one");
        // With nobody else, the repair is saved; and a recording started here is saved over another's.
        let mut alone = Config::load_from(&file);
        alone.last_recording = None;
        alone.save_to(&file).unwrap();
        assert_eq!(Config::load_from(&file).last_recording, None);
        first.last_recording = Some(PathBuf::from("mine.mp4"));
        first.save_to(&file).unwrap();
        let saved = Config::load_from(&file).last_recording;
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(saved, Some(PathBuf::from("mine.mp4")));
    }

    #[test]
    fn only_one_process_holds_the_instance_lock() {
        let path = std::env::temp_dir().join(format!("livox-lock-{}", std::process::id()));
        let held = try_lock(&path).expect("free at first");
        // A second open file is what a second process would have.
        assert!(try_lock(&path).is_none());
        drop(held);
        assert!(try_lock(&path).is_some(), "released when the holder exits");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn settings_are_replaced_whole() {
        let dir = std::env::temp_dir().join(format!("livox-settings-{}", std::process::id()));
        let path = dir.join("settings.json");
        write_replacing(&path, b"old").unwrap();
        write_replacing(&path, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "no temporary file left");
        // The new contents cannot be written (a folder is in the way): the old ones stay.
        fs::create_dir(new_file(&path)).unwrap();
        assert!(write_replacing(&path, b"lost").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"new");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_save_does_not_forget_the_recording_before_a_retry() {
        let dir = std::env::temp_dir().join(format!("livox-retry-save-{}", std::process::id()));
        let path = dir.join("settings.json");
        let mut config = Config::default();
        config.save_to(&path).unwrap();
        config.last_recording = Some(PathBuf::from("rec.mp4"));
        // A directory in the way makes creating the temporary settings file fail.
        fs::create_dir(new_file(&path)).unwrap();
        assert!(config.save_to(&path).is_err());
        assert_eq!(Config::load_from(&path).last_recording, None);
        fs::remove_dir(new_file(&path)).unwrap();
        config.save_to(&path).unwrap();
        let saved = Config::load_from(&path).last_recording;
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(saved, Some(PathBuf::from("rec.mp4")));
    }

    #[test]
    fn a_failed_save_does_not_replace_a_newer_recording_from_another_instance() {
        let dir = std::env::temp_dir().join(format!("livox-retry-other-{}", std::process::id()));
        let path = dir.join("settings.json");
        let (mut first, mut second) = (Config::default(), Config::default());
        second.last_recording = Some(PathBuf::from("one.mp4"));
        second.save_to(&path).unwrap();
        fs::create_dir(new_file(&path)).unwrap();
        assert!(first.save_to(&path).is_err());
        fs::remove_dir(new_file(&path)).unwrap();
        second.last_recording = Some(PathBuf::from("two.mp4"));
        second.save_to(&path).unwrap();
        first.save_to(&path).unwrap();
        let saved = Config::load_from(&path).last_recording;
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(saved, Some(PathBuf::from("two.mp4")));
    }

    #[test]
    fn a_failed_save_retries_clearing_a_repaired_recording() {
        let dir = std::env::temp_dir().join(format!("livox-retry-clear-{}", std::process::id()));
        let path = dir.join("settings.json");
        let mut config = Config { last_recording: Some(PathBuf::from("repaired.mp4")), ..Config::default() };
        config.save_to(&path).unwrap();
        config.last_recording = None;
        fs::create_dir(new_file(&path)).unwrap();
        assert!(config.save_to(&path).is_err());
        assert_eq!(Config::load_from(&path).last_recording, Some(PathBuf::from("repaired.mp4")));
        fs::remove_dir(new_file(&path)).unwrap();
        config.save_to(&path).unwrap();
        let saved = Config::load_from(&path).last_recording;
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(saved, None, "the repaired recording was restored instead of cleared on retry");
    }

    #[test]
    fn bitrate_scales_with_pixel_rate() {
        // The 1080p60 references.
        assert_eq!(Quality::Low.bitrate(1920, 1080, 60), 8_000_000);
        assert_eq!(Quality::Medium.bitrate(1920, 1080, 60), 15_000_000);
        assert_eq!(Quality::High.bitrate(1920, 1080, 60), 28_000_000);
        // Half the pixel rate: less, but not half (sub-linear).
        let half = Quality::Medium.bitrate(1920, 1080, 30);
        assert!(half > 7_500_000 && half < 15_000_000, "{half}");
        assert_eq!(half, 8_919_000);
        assert_eq!(Quality::High.bitrate(3840, 2160, 60), 79_196_000);
        assert_eq!(Quality::High.bitrate(3840, 2160, 120), MAX_VIDEO_BITRATE); // clamped
        assert_eq!(Quality::High.bitrate(2560, 1440, 60), 43_109_000);
        // Tiny pictures still get their floor (by frame rate), never under the minimum.
        assert_eq!(Quality::Low.bitrate(640, 360, 30), 2_500_000);
        assert_eq!(Quality::Low.bitrate(64, 36, 5), MIN_VIDEO_BITRATE);
        // More quality, more bits, at every size.
        for (w, h, fps) in [(1366, 768, 60), (1280, 720, 30), (1920, 1080, 60), (2560, 1440, 144)] {
            let [l, m, hi] = Quality::ALL.map(|q| q.bitrate(w, h, fps));
            assert!(l < m && m < hi, "{w}x{h}@{fps}: {l} {m} {hi}");
        }
    }

    /// A 1366 x 768 laptop screen recording a 60 FPS game: sharper than the 5.4 Mbit/s Medium
    /// once was, and still light for the software encoder on a 4-core CPU.
    #[test]
    fn a_1366_by_768_game_at_60_fps_is_balanced_for_the_cpu() {
        assert_eq!(Quality::Low.bitrate(1366, 768, 60), 5_000_000, "the floor");
        assert_eq!(Quality::Medium.bitrate(1366, 768, 60), 8_998_000, "about 9");
        assert_eq!(Quality::High.bitrate(1366, 768, 60), 16_797_000, "16 to 18");
        assert_eq!(Quality::Medium.bitrate(1366, 768, 30), 5_350_000);
    }

    #[test]
    fn a_recording_bitrate_of_its_own_is_optional_and_kept_in_range() {
        let old: Config = serde_json::from_str(r#"{"quality": "High"}"#).unwrap();
        assert_eq!((old.quality, old.recording_bitrate_kbps), (Quality::High, None), "settings from before it: the quality's bitrate");
        let set: Config = serde_json::from_str(r#"{"recording_bitrate_kbps": 30000}"#).unwrap();
        assert_eq!(set.clone().within_range().recording_bitrate_kbps, Some(30_000));
        let wild: Config = serde_json::from_str(r#"{"recording_bitrate_kbps": 900000}"#).unwrap();
        assert_eq!(wild.within_range().recording_bitrate_kbps, Some(80_000));
        let low: Config = serde_json::from_str(r#"{"recording_bitrate_kbps": 10}"#).unwrap();
        assert_eq!(low.within_range().recording_bitrate_kbps, Some(2_000));
        let round: Config = serde_json::from_str(&serde_json::to_string(&set).unwrap()).unwrap();
        assert_eq!(round.recording_bitrate_kbps, Some(30_000));
    }

    #[test]
    fn post_upscale_is_off_in_old_settings_and_round_trips() {
        let old: Config = serde_json::from_str(r#"{"quality": "High", "fps": 60}"#).unwrap();
        assert_eq!(old.post_upscale, PostUpscaleConfig::default(), "settings from before it: off");
        let d = PostUpscaleConfig::default();
        assert!(!d.enabled && !d.replace_original && d.ffmpeg_path.is_none());
        assert_eq!((d.target, d.sharpen, d.quality), (UpscaleTarget::P1440, UpscaleSharpen::Subtle, UpscaleQuality::Balanced));
        let partial: Config = serde_json::from_str(r#"{"post_upscale": {"enabled": true, "target": "Uhd4k"}}"#).unwrap();
        assert!(partial.post_upscale.enabled);
        assert_eq!((partial.post_upscale.target, partial.post_upscale.sharpen), (UpscaleTarget::Uhd4k, UpscaleSharpen::Subtle), "what is missing: the default");
        let set = Config {
            post_upscale: PostUpscaleConfig {
                enabled: true,
                target: UpscaleTarget::Uhd4k,
                sharpen: UpscaleSharpen::Crisp,
                quality: UpscaleQuality::High,
                replace_original: true,
                ffmpeg_path: Some(PathBuf::from(r"C:\tools\ffmpeg.exe")),
            },
            ..Config::default()
        };
        let round: Config = serde_json::from_str(&serde_json::to_string(&set).unwrap()).unwrap();
        assert_eq!(round.post_upscale, set.post_upscale);
        assert_eq!(UpscaleSharpen::Subtle.strength(), Some(0.25));
        assert_eq!(UpscaleSharpen::Crisp.strength(), Some(0.45));
        assert_eq!(UpscaleSharpen::Off.strength(), None);
        assert_eq!((UpscaleTarget::P1440.sides(), UpscaleTarget::Uhd4k.sides()), ((2560, 1440), (3840, 2160)));
    }

    #[test]
    fn resolution_scales_down_only_and_keeps_aspect() {
        assert_eq!(Resolution::P1080.apply((3840, 2160)), (1920, 1080));
        assert_eq!(Resolution::P720.apply((2560, 1440)), (1280, 720));
        assert_eq!(Resolution::P1080.apply((1280, 720)), (1280, 720));
        assert_eq!(Resolution::P720.apply((3440, 1440)), (1720, 720));
        assert_eq!(Resolution::Native.apply((1001, 777)), (1000, 776));
    }

    #[test]
    fn stretch_to_16_by_9_widens_only_narrower_sources() {
        let stretch = |s| canvas_size(true, s);
        // Any source narrower than 16:9 fills the 16:9 frame at its height.
        assert_eq!(stretch((1350, 1080)), (1920, 1080));
        assert_eq!(stretch((1024, 768)), (1366, 768));
        assert_eq!(stretch((1600, 1200)), (2134, 1200), "a 4:3 source");
        assert_eq!(stretch((800, 600)), (1066, 600));
        assert_eq!(stretch((1001, 777)), (1380, 776), "odd sides are made even");
        // Already 16:9, or wider: the frame is the source itself.
        assert_eq!(stretch((1920, 1080)), (1920, 1080));
        assert_eq!(stretch((3440, 1440)), (3440, 1440), "an ultrawide source already fills the frame");
        // A portrait monitor: the 16:9 frame at its height would be wider than H.264 takes,
        // so the width stops at 3840, and taller than the cap allows, so the
        // frame is scaled down to 3840x2160, the tallest 16:9 frame that fits.
        assert_eq!(stretch((1440, 2560)), (3840, 2160));
        // Taller than the cap (a 2306-high source) scales down to the same frame.
        assert_eq!(stretch((1440, 2306)), (3840, 2160), "taller than the cap scales down");
        assert_eq!(stretch((1440, 2160)), (3840, 2160), "exactly at the cap stays");
        // A source already 16:9 or wider keeps its own size, even if tall.
        assert_eq!(stretch((5000, 2560)), (5000, 2560));
        assert_eq!(stretch((5120, 2880)), (5120, 2880), "a 16:9 5K display is not squashed");
        assert_eq!(stretch((3840, 2160)), (3840, 2160));
        // Wider than the cap but narrower than 16:9: still stretched, to the cap.
        assert_eq!(stretch((4096, 2560)), (3840, 2160));
        // Off, the frame is the source, never widened or stretched.
        assert_eq!(canvas_size(false, (1350, 1080)), (1350, 1080));
        assert_eq!(canvas_size(false, (1001, 777)), (1000, 776));
    }

    #[test]
    fn region_is_clipped_to_the_source_with_even_sides() {
        let r = Region { x: 100, y: 50, width: 301, height: 2000 };
        assert_eq!(r.fit((1920, 1080)), Some(Region { x: 100, y: 50, width: 300, height: 1030 }));
        assert_eq!(r.fit((300, 1080)), Some(Region { x: 100, y: 50, width: 200, height: 1030 }));
        assert_eq!(r.fit((100, 1080)), None); // starts outside a source that shrank
        assert_eq!(Region { x: 0, y: 0, width: 10, height: 500 }.fit((1920, 1080)), None);
    }

    #[test]
    fn an_unreadable_settings_file_is_kept_aside() {
        let dir = std::env::temp_dir().join(format!("livox-bad-{}", std::process::id()));
        let path = dir.join("settings.json");
        // A hand edit that left a missing quote.
        write_replacing(&path, br#"{"fps": 30, "output_dir": "D:\Videos}"#).unwrap();
        let loaded = Config::load_from(&path);
        let kept = fs::read(dir.join("settings.json.bad"));
        let replaced = path.exists();
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(loaded.fps, Config::default().fps);
        assert_eq!(kept.unwrap(), br#"{"fps": 30, "output_dir": "D:\Videos}"#, "the user's file would be overwritten with the defaults");
        assert!(!replaced);
    }

    #[test]
    fn exported_settings_next_to_the_executable_make_it_portable() {
        let dir = std::env::temp_dir().join(format!("livox-portable-{}", std::process::id()));
        let exe = dir.join("livox.exe");
        fs::create_dir_all(&dir).unwrap();
        let without = portable(&exe);
        // Exported there: the same settings, without the recording this copy has to repair.
        let mut config = Config { fps: 30, last_recording: Some(PathBuf::from("cut.mp4")), ..Config::default() };
        let exported = config.export_to(&dir.join("settings.json"));
        let found = portable(&exe);
        let loaded = found.as_deref().map(Config::load_from);
        fs::remove_dir_all(&dir).unwrap();
        assert!(exported.is_ok());
        assert_eq!(without, None);
        assert_eq!(found, Some(dir.join("settings.json")));
        let loaded = loaded.unwrap();
        assert_eq!((loaded.fps, loaded.last_recording), (30, None));
        assert_eq!(config.last_recording, Some(PathBuf::from("cut.mp4")), "taken from the copy in use");
    }

    #[test]
    fn exporting_to_a_folder_that_cannot_be_written_says_so() {
        let dir = std::env::temp_dir().join(format!("livox-export-{}", std::process::id()));
        // A folder where the file should go: it cannot be replaced by a file.
        fs::create_dir_all(dir.join("settings.json")).unwrap();
        let exported = Config::default().export_to(&dir.join("settings.json"));
        fs::remove_dir_all(&dir).unwrap();
        assert!(exported.is_err());
    }

    #[test]
    fn exporting_over_the_settings_in_use_reports_failure_and_keeps_recovery_state() {
        let dir = std::env::temp_dir().join(format!("livox-export-own-{}", std::process::id()));
        let path = dir.join("settings.json");
        let mut config = Config { fps: 30, last_recording: Some(PathBuf::from("cut.mp4")), ..Config::default() };
        config.save_to(&path).unwrap();
        let before = fs::read(&path).unwrap();
        config.fps = 60;
        fs::create_dir(new_file(&path)).unwrap();
        let failed = config.export_with_settings(&path, Some(&path));
        let unchanged = fs::read(&path).unwrap();
        fs::remove_dir(new_file(&path)).unwrap();
        let retried = config.export_with_settings(&path, Some(&path));
        let saved = Config::load_from(&path);
        fs::remove_dir_all(&dir).unwrap();
        assert!(failed.is_err(), "the status bar would report a successful export");
        assert_eq!(unchanged, before, "failed export replaced the settings");
        retried.unwrap();
        assert_eq!(saved.fps, 60);
        assert_eq!(saved.last_recording, Some(PathBuf::from("cut.mp4")));
    }

    #[test]
    fn exporting_through_a_path_alias_preserves_the_recording_to_repair() {
        let dir = std::env::temp_dir().join(format!("livox-export-alias-{}", std::process::id()));
        fs::create_dir_all(dir.join("nested")).unwrap();
        let path = dir.join("settings.json");
        let mut aliases = vec![dir.join("nested").join("..").join("settings.json")];
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&dir, dir.join("alias")).unwrap();
            aliases.push(dir.join("alias").join("settings.json"));
            std::os::unix::fs::symlink(&path, dir.join("file-alias.json")).unwrap();
            aliases.push(dir.join("file-alias.json"));
        }
        #[cfg(windows)]
        aliases.push(dir.join("SETTINGS.JSON"));
        for target in aliases {
            let mut config = Config { fps: 30, last_recording: Some(PathBuf::from("cut.mp4")), ..Config::default() };
            config.save_to(&path).unwrap();
            let mut other = Config::load_from(&path);
            other.last_recording = Some(PathBuf::from("newer.mp4"));
            other.save_to(&path).unwrap();
            config.fps = 60;
            config.export_with_settings(&target, Some(&path)).unwrap();
            let saved = Config::load_from(&path);
            assert_eq!(saved.fps, 60, "the alias reaches the settings in use");
            assert_eq!(saved.last_recording, Some(PathBuf::from("newer.mp4")), "recovery was lost through {}", target.display());
            assert_eq!(config.last_recording, saved.last_recording, "adopt the current recovery state as a normal save does");
            let backup = dir.join("backup.json");
            config.export_with_settings(&backup, Some(&path)).unwrap();
            assert!(Config::load_from(&backup).last_recording.is_none(), "a separate export still leaves recovery with this copy");
        }
        #[cfg(unix)]
        assert!(fs::symlink_metadata(dir.join("file-alias.json")).unwrap().file_type().is_symlink(), "a file alias is kept intact");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn settings_edited_by_hand_stay_within_limits() {
        let dir = std::env::temp_dir().join(format!("livox-range-{}", std::process::id()));
        let path = dir.join("settings.json");
        let absolute = std::env::temp_dir().join("recordings");
        let load = |json: String| {
            write_replacing(&path, json.as_bytes()).unwrap();
            Config::load_from(&path)
        };
        let wild = load(r#"{"replay_seconds": 86400, "fps": 0, "preview_fps": 0, "mic_volume": 5.0, "output_dir": ""}"#.to_owned());
        let huge = load(r#"{"replay_seconds": 1, "fps": 3000000000, "preview_fps": 240, "system_volume": -1.0, "output_dir": "videos"}"#.to_owned());
        let fine = load(serde_json::json!({"replay_seconds": 90, "fps": 30, "mic_volume": 0.5, "output_dir": absolute}).to_string());
        fs::remove_dir_all(&dir).unwrap();
        // A day of video in memory, and recordings wherever livox was started from.
        assert_eq!((wild.replay_seconds, wild.fps, wild.preview_fps, wild.mic_volume), (600, 1, 1, MAX_VOLUME));
        assert_eq!(wild.output_dir, Config::default().output_dir);
        assert_eq!((huge.replay_seconds, huge.fps, huge.preview_fps, huge.system_volume), (5, 240, 60, 0.0));
        assert_eq!(huge.output_dir, Config::default().output_dir);
        assert_eq!((fine.replay_seconds, fine.fps, fine.mic_volume, fine.output_dir), (90, 30, 0.5, absolute));
    }

    #[test]
    fn the_microphone_turns_on_once_for_settings_from_before_it_was_on() {
        let dir = std::env::temp_dir().join(format!("livox-audio-{}", std::process::id()));
        let path = dir.join("settings.json");
        // Written before the microphone was on by default: no audio_setup flag.
        write_replacing(&path, br#"{"mic": false, "mic_volume": 0.75, "mic_muted": true}"#).unwrap();
        let mut config = Config::load_from(&path);
        assert!(config.mic, "an update starts with Mic/Aux on, as OBS does");
        assert!(!config.mic_muted, "the voice track is not left muted out of sight");
        assert!(config.audio_setup, "the default is marked as applied");
        assert_eq!(config.mic_volume, 0.75, "the rest of the settings are kept");
        // Turned off afterwards it stays off: the flag is saved with the settings.
        config.mic = false;
        config.save_to(&path).unwrap();
        assert!(!Config::load_from(&path).mic, "the default is applied only once");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_fields_fall_back_to_defaults() {
        let c: Config = serde_json::from_str(r#"{"fps": 30}"#).unwrap();
        assert_eq!(c.fps, 30);
        assert_eq!(c.quality, Quality::Medium);
    }

    /// Settings from before Phone Mirroring load with its defaults; its own settings come back
    /// as saved, and hand edits are brought within limits.
    #[test]
    fn phone_mirroring_settings_load_old_saved_and_hand_edited() {
        let old = Config::parse(r#"{"fps": 60, "mic": false, "app_audios": []}"#).unwrap().within_range();
        assert_eq!(old.phone, PhoneConfig::default());
        assert_eq!((old.fps, old.mic), (60, false), "the rest is kept");
        assert_eq!((old.phone.port, old.phone.stream_key.as_str(), old.phone.auto_add), (1935, "mirror", true));

        let phone = PhoneConfig { tab: PhoneTab::AndroidPro, port: 1940, stream_key: "k3yZ_-".into(), interface: Some("Wi-Fi".into()), auto_add: false, volume: 0.5, muted: true, ..PhoneConfig::default() };
        let mut c = Config { phone, ..Config::default() };
        c.phone.channel.monitor = MonitorMode::MonitorAndOutput;
        let back = Config::parse(&serde_json::to_string(&c).unwrap()).unwrap().within_range();
        assert_eq!(back.phone, c.phone);
        assert!(back.monitoring(), "Phone Audio monitored");

        let edited = Config::parse(r#"{"phone": {"port": 0, "stream_key": "my key/1", "volume": 9.0}}"#).unwrap().within_range();
        assert_eq!((edited.phone.port, edited.phone.stream_key.as_str(), edited.phone.volume), (1935, "mykey1", MAX_VOLUME));
        let empty = Config::parse(r#"{"phone": {"stream_key": "///"}}"#).unwrap().within_range();
        assert_eq!(empty.phone.stream_key, "mirror");
    }

    /// Settings from 1.0.x (no Phone Mirroring) and from 1.1.0's first stage (Easy mode only) load
    /// with scrcpy's and UxPlay's defaults and black bars cut; Stage 2's come back as saved, and
    /// hand edits are brought within limits.
    #[test]
    fn android_pro_and_ios_settings_load_old_saved_and_hand_edited() {
        let v100 = Config::parse(r#"{"fps": 60, "scenes": [], "app_audios": [{"exe": "Spotify.exe"}]}"#).unwrap().within_range();
        assert_eq!(v100.phone, PhoneConfig::default());
        assert!(v100.phone.auto_crop_black_bars && v100.phone.scrcpy.audio && v100.phone.scrcpy.auto_capture && v100.phone.uxplay.auto_audio);
        assert_eq!((v100.phone.scrcpy.max_size, v100.phone.scrcpy.max_fps, v100.phone.scrcpy.bitrate_mbps, v100.phone.uxplay.name.as_str()), (1080, 60, 12, "LiVox"));

        let stage1 = Config::parse(r#"{"phone": {"tab": "Easy", "port": 1936, "stream_key": "abc123", "interface": null, "auto_add": false, "volume": 0.8, "muted": false}}"#).unwrap().within_range();
        assert_eq!((stage1.phone.port, stage1.phone.stream_key.as_str(), stage1.phone.auto_add), (1936, "abc123", false), "Stage 1's own settings kept");
        assert!(stage1.phone.auto_crop_black_bars);
        assert_eq!((stage1.phone.scrcpy.clone(), stage1.phone.uxplay.clone(), stage1.phone.last_android_wifi.clone()), (ScrcpyConfig::default(), UxPlayConfig::default(), None));

        let mut c = Config::default();
        c.phone.tab = PhoneTab::IosAirPlay;
        c.phone.auto_crop_black_bars = false;
        c.phone.last_android_wifi = Some("192.168.1.23:5555".into());
        c.phone.scrcpy = ScrcpyConfig { path: Some(PathBuf::from("C:/tools/scrcpy.exe")), max_size: 1440, max_fps: 120, bitrate_mbps: 24, audio: false, no_control: true, serial: Some("R58N".into()), ..ScrcpyConfig::default() };
        c.phone.uxplay = UxPlayConfig { name: "Studio".into(), resolution: UxPlayResolution::P720, nohold: false, ..UxPlayConfig::default() };
        let back = Config::parse(&serde_json::to_string(&c).unwrap()).unwrap().within_range();
        assert_eq!(back.phone, c.phone);

        let edited = Config::parse(r#"{"phone": {"scrcpy": {"max_size": 999, "max_fps": 75, "bitrate_mbps": 0}, "uxplay": {"name": "  "}, "last_android_wifi": "phone.local:5555"}}"#).unwrap().within_range();
        assert_eq!((edited.phone.scrcpy.max_size, edited.phone.scrcpy.max_fps, edited.phone.scrcpy.bitrate_mbps), (1080, 60, 1));
        assert_eq!((edited.phone.uxplay.name.as_str(), edited.phone.last_android_wifi), ("LiVox", None));
    }

    #[test]
    fn settings_saved_with_a_utf8_bom_still_load() {
        let c = Config::parse("\u{feff}{\"fps\": 30}").expect("settings with a BOM are rejected");
        assert_eq!(c.fps, 30);
    }

    #[test]
    fn a_setting_that_cannot_be_read_only_loses_itself() {
        // A value from a newer version, after going back to this one, and a hand edit of the
        // wrong type: every other setting stays.
        let json = r#"{"fps": 30, "resolution": "P2160", "cursor": "yes", "last_recording": "cut.mp4"}"#;
        let c = Config::parse(json).expect("every setting was lost");
        assert_eq!((c.fps, c.resolution, c.cursor), (30, Resolution::Native, true));
        assert_eq!(c.last_recording, Some(PathBuf::from("cut.mp4")), "the recording to repair");
    }

    #[test]
    fn second_hotkeys_are_kept_and_left_out_while_there_are_none() {
        let json = serde_json::to_string(&Config::default()).unwrap();
        assert!(!json.contains("\"second\""), "nothing for older versions to stumble on");
        // A file from before second hotkeys, with only some of the first ones.
        let c = Config::parse(r#"{"hotkeys": {"pause": null, "screenshot": "F9"}}"#).unwrap();
        assert_eq!((c.hotkeys.record.as_deref(), c.hotkeys.pause.as_deref(), c.hotkeys.screenshot.as_deref()), (Some("Ctrl+Alt+R"), None, Some("F9")));
        assert_eq!(c.hotkeys.second, SecondHotkeys::default());
        let mut c = Config::default();
        c.hotkeys.second.push_to_talk = Some("ControlLeft".into());
        let json = serde_json::to_string(&c).unwrap();
        let back = Config::parse(&json).unwrap();
        assert_eq!(back.hotkeys, c.hotkeys);
        assert_eq!(back.hotkeys.slots()[6], [&None, &Some("ControlLeft".to_owned())], "push-to-talk is the last action");
        // Only a second one (written by hand): it becomes the first when the file is read,
        // except on Linux, where the desktop keeps it under the second one's id.
        let c = Config::parse(r#"{"hotkeys": {"record": null, "second": {"record": "F9"}}}"#).unwrap().within_range();
        let wanted = if SECONDS_MOVE_UP { (Some("F9"), None) } else { (None, Some("F9")) };
        assert_eq!((c.hotkeys.record.as_deref(), c.hotkeys.second.record.as_deref()), wanted);
        // Second combinations that cannot be read lose only themselves.
        for second in ["null", r#"{"record": 5}"#, r#""F9""#] {
            let c = Config::parse(&format!(r#"{{"hotkeys": {{"record": "F9", "push_to_talk": "F10", "second": {second}}}}}"#)).unwrap();
            assert_eq!((c.hotkeys.record.as_deref(), c.hotkeys.push_to_talk.as_deref()), (Some("F9"), Some("F10")), "{second}");
            assert_eq!(c.hotkeys.second, SecondHotkeys::default());
        }
    }

    #[test]
    fn base64_round_trips_and_rejects_garbage() {
        for data in [&b""[..], b"f", b"fo", b"foo", b"foob", b"fooba", b"foobar", &[0, 255, 128, 7, 63]] {
            assert_eq!(base64_decode(&base64_encode(data)).as_deref(), Some(data), "{data:?}");
        }
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        for bad in ["Zm8", "Zm9v!mFy", "Z===", "Zm==Zm9v"] {
            assert_eq!(base64_decode(bad), None, "{bad}");
        }
    }

    fn with_keys() -> Config {
        let mut config = Config::default();
        config.stream.service = StreamService::Twitch;
        config.stream.server = "rtmp://live.twitch.tv/app".into();
        config.stream.key = "live_123_secret".into();
        config.stream.profiles.insert("youtube_rtmps".into(), SavedStreamTarget { server: "rtmps://a.rtmps.youtube.com/live2".into(), key: "yt-key-456".into() });
        config
    }

    #[test]
    fn stream_keys_are_encrypted_in_the_file_and_read_back() {
        let dir = std::env::temp_dir().join(format!("livox-sealed-{}", std::process::id()));
        let path = dir.join("settings.json");
        with_keys().save_to(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let loaded = Config::load_from(&path);
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(loaded.stream.key, "live_123_secret");
        assert_eq!(loaded.stream.profiles["youtube_rtmps"].key, "yt-key-456");
        assert!(!loaded.secrets_lost && !loaded.secrets_in_plain_text);
        assert!(text.contains("rtmp://live.twitch.tv/app"), "servers stay readable");
        if cfg!(windows) {
            assert!(!text.contains("live_123_secret") && !text.contains("yt-key-456"), "{text}");
            assert_eq!(text.matches("\"dpapi:").count(), 2, "{text}");
        }
    }

    #[test]
    fn a_plain_text_key_from_an_older_version_is_read_and_encrypted_at_the_next_save() {
        let dir = std::env::temp_dir().join(format!("livox-plain-key-{}", std::process::id()));
        let path = dir.join("settings.json");
        write_replacing(&path, br#"{"fps": 30, "stream": {"service": "Twitch", "key": "live_plain", "profiles": {"kick": {"server": "rtmps://k", "key": "kick_plain"}}}}"#).unwrap();
        let mut config = Config::load_from(&path);
        assert_eq!((config.fps, config.stream.key.as_str(), config.stream.profiles["kick"].key.as_str()), (30, "live_plain", "kick_plain"));
        assert!(config.secrets_in_plain_text, "the app saves at start to encrypt them");
        config.save_to(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let again = Config::load_from(&path);
        fs::remove_dir_all(&dir).unwrap();
        assert!(!config.secrets_in_plain_text);
        assert_eq!((again.stream.key.as_str(), again.stream.profiles["kick"].key.as_str()), ("live_plain", "kick_plain"));
        if cfg!(windows) {
            assert!(!text.contains("live_plain") && !text.contains("kick_plain"), "{text}");
        }
    }

    #[test]
    fn a_key_that_cannot_be_decrypted_is_cleared_and_the_rest_kept() {
        let dir = std::env::temp_dir().join(format!("livox-lost-key-{}", std::process::id()));
        let path = dir.join("settings.json");
        // Encrypted by another user or computer (here: not DPAPI data), and not base64 at all.
        let foreign = format!("dpapi:{}", base64_encode(b"someone else's blob"));
        let json = serde_json::json!({"fps": 30, "mic_volume": 0.5, "stream": {"server": "rtmp://x/app", "key": foreign, "profiles": {"twitch": {"server": "rtmp://t", "key": "dpapi:%%%"}, "kick": {"server": "rtmps://k", "key": "kick_plain"}}}});
        write_replacing(&path, json.to_string().as_bytes()).unwrap();
        let loaded = Config::load_from(&path);
        let kept_aside = dir.join("settings.json.bad").exists();
        let still_there = path.exists();
        fs::remove_dir_all(&dir).unwrap();
        assert!(loaded.secrets_lost, "the user is told");
        assert_eq!(loaded.stream.key, "");
        assert_eq!(loaded.stream.profiles["twitch"].key, "");
        assert_eq!(loaded.stream.profiles["kick"].key, "kick_plain", "a key that can be read stays");
        assert_eq!((loaded.fps, loaded.mic_volume, loaded.stream.server.as_str()), (30, 0.5, "rtmp://x/app"), "the other settings stay");
        assert!(!kept_aside && still_there, "the settings file is not set aside as unreadable");
    }

    #[test]
    fn exported_settings_carry_no_stream_keys() {
        let dir = std::env::temp_dir().join(format!("livox-export-keys-{}", std::process::id()));
        let (settings, backup) = (dir.join("settings.json"), dir.join("backup.json"));
        let mut config = with_keys();
        config.save_to(&settings).unwrap();
        config.export_with_settings(&backup, Some(&settings)).unwrap();
        let text = fs::read_to_string(&backup).unwrap();
        let exported = Config::load_from(&backup);
        // Exporting over the settings in use is a save: the keys stay there.
        config.export_with_settings(&settings, Some(&settings)).unwrap();
        let own = Config::load_from(&settings);
        fs::remove_dir_all(&dir).unwrap();
        assert!(!text.contains("live_123_secret") && !text.contains("yt-key-456") && !text.contains("dpapi:"), "{text}");
        assert_eq!(exported.stream.key, "");
        assert_eq!(exported.stream.profiles["youtube_rtmps"].key, "");
        assert_eq!(exported.stream.server, "rtmp://live.twitch.tv/app", "the server is exported");
        assert_eq!(exported.stream.profiles["youtube_rtmps"].server, "rtmps://a.rtmps.youtube.com/live2");
        assert_eq!(config.stream.key, "live_123_secret", "the copy in use keeps its key");
        assert_eq!(own.stream.key, "live_123_secret");
    }

    fn with_extra_targets() -> Config {
        let mut config = with_keys();
        for (name, server, key) in [("YT", "rtmps://a.rtmps.youtube.com/live2", "extra-yt-111"), ("Kick", "rtmps://kick/app", "extra-kick-222")] {
            assert!(config.stream.add_extra_target());
            let target = config.stream.extra_targets.last_mut().unwrap();
            (target.name, target.server, target.key) = (name.into(), server.into(), key.into());
        }
        config
    }

    #[test]
    fn extra_target_keys_are_encrypted_in_the_file_and_read_back() {
        let dir = std::env::temp_dir().join(format!("livox-extra-sealed-{}", std::process::id()));
        let path = dir.join("settings.json");
        with_extra_targets().save_to(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let loaded = Config::load_from(&path);
        fs::remove_dir_all(&dir).unwrap();
        let keys: Vec<&str> = loaded.stream.extra_targets.iter().map(|t| t.key.as_str()).collect();
        assert_eq!(keys, ["extra-yt-111", "extra-kick-222"]);
        assert_eq!(loaded.stream.extra_targets.iter().map(|t| t.id).collect::<Vec<_>>(), [1, 2]);
        assert!(!loaded.secrets_lost && !loaded.secrets_in_plain_text);
        assert!(text.contains("rtmps://kick/app"), "servers stay readable");
        if cfg!(windows) {
            assert!(!text.contains("extra-yt-111") && !text.contains("extra-kick-222"), "{text}");
            assert_eq!(text.matches("\"dpapi:").count(), 4, "{text}");
        }
    }

    #[test]
    fn a_plain_or_undecryptable_extra_target_key_is_handled_like_the_main_one() {
        let dir = std::env::temp_dir().join(format!("livox-extra-plain-{}", std::process::id()));
        let path = dir.join("settings.json");
        let foreign = format!("dpapi:{}", base64_encode(b"someone else's blob"));
        let json = serde_json::json!({"fps": 30, "stream": {"extra_targets": [
            {"id": 1, "name": "A", "server": "rtmp://a/app", "key": "plain_a"},
            {"id": 2, "name": "B", "server": "rtmp://b/app", "key": foreign}
        ]}});
        write_replacing(&path, json.to_string().as_bytes()).unwrap();
        let mut config = Config::load_from(&path);
        assert!(config.secrets_in_plain_text, "saved encrypted at start");
        assert!(config.secrets_lost, "the user is told");
        assert_eq!(config.stream.extra_targets[0].key, "plain_a");
        assert_eq!(config.stream.extra_targets[1].key, "", "cleared, not failing the file");
        assert_eq!(config.stream.extra_targets[1].server, "rtmp://b/app", "the rest is kept");
        config.save_to(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let again = Config::load_from(&path);
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(again.stream.extra_targets[0].key, "plain_a");
        if cfg!(windows) {
            assert!(!text.contains("plain_a"), "{text}");
        }
    }

    #[test]
    fn exported_settings_carry_no_extra_target_keys() {
        let dir = std::env::temp_dir().join(format!("livox-extra-export-{}", std::process::id()));
        let (settings, backup) = (dir.join("settings.json"), dir.join("backup.json"));
        let mut config = with_extra_targets();
        config.save_to(&settings).unwrap();
        config.export_with_settings(&backup, Some(&settings)).unwrap();
        let text = fs::read_to_string(&backup).unwrap();
        let exported = Config::load_from(&backup);
        fs::remove_dir_all(&dir).unwrap();
        for secret in ["extra-yt-111", "extra-kick-222", "live_123_secret", "yt-key-456", "dpapi:"] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
        assert!(exported.stream.extra_targets.iter().all(|t| t.key.is_empty()));
        assert_eq!(exported.stream.extra_targets[1].server, "rtmps://kick/app", "the servers are exported");
        assert_eq!(config.stream.extra_targets[0].key, "extra-yt-111", "the copy in use keeps its keys");
    }

    #[test]
    fn the_stream_delay_and_extra_targets_are_brought_within_range() {
        let json = r#"{"stream": {"delay_enabled": true, "delay_secs": 9999, "extra_targets": [
            {"id": 0, "server": "rtmp://a"}, {"id": 5, "server": "rtmp://b"}, {"id": 5, "service": "TikTokLive"},
            {"id": 9}, {"id": 10}]}}"#;
        let c = Config::parse(json).unwrap().within_range();
        assert_eq!(c.stream.delay_secs, 300);
        assert_eq!(c.stream.delay(), Some(300));
        assert_eq!(c.stream.extra_targets.len(), MAX_EXTRA_TARGETS);
        let ids: Vec<u64> = c.stream.extra_targets.iter().map(|t| t.id).collect();
        assert!(ids.iter().all(|&id| id != 0), "{ids:?}");
        assert!(ids.windows(2).all(|w| w[0] != w[1]) && ids[0] != ids[2], "{ids:?}");
        assert_eq!(c.stream.extra_targets[2].service, StreamService::Custom, "TikTok is for the main target");
        let low = Config::parse(r#"{"stream": {"delay_enabled": true, "delay_secs": 0}}"#).unwrap().within_range();
        assert_eq!(low.stream.delay(), Some(1));
        let mut room = StreamConfig::default();
        assert!((0..MAX_EXTRA_TARGETS).all(|_| room.add_extra_target()));
        assert!(!room.add_extra_target(), "four targets in all");
    }

    #[test]
    fn settings_from_phase_3_read_with_the_new_options_off() {
        let json = r#"{"fps": 60, "mic_volume": 0.7, "multi_track_audio": true,
            "stream": {"service": "Twitch", "server": "rtmp://live.twitch.tv/app", "video_bitrate_kbps": 6000, "auto_reconnect": false},
            "app_audios": [{"exe": "Spotify.exe", "volume": 0.5}]}"#;
        let c = Config::parse(json).unwrap().within_range();
        assert_eq!((c.fps, c.mic_volume, c.multi_track_audio), (60, 0.7, true));
        assert_eq!((c.stream.service, c.stream.video_bitrate_kbps, c.stream.auto_reconnect), (StreamService::Twitch, 6000, false));
        assert_eq!(c.app_audios[0].exe, "Spotify.exe");
        assert!(c.stream.extra_targets.is_empty() && !c.stream.delay_enabled && c.stream.delay_secs == 15);
        assert_eq!(c.stream.delay(), None);
        assert!(!c.auto_record_when_streaming && !c.keep_recording_when_stream_stops && !c.auto_start_replay_on_launch);
        // Written without the empty list, so older versions see what they wrote.
        let json = serde_json::to_string(&c).unwrap();
        assert!(!json.contains("extra_targets"));
        let flags = Config::parse(r#"{"auto_record_when_streaming": true, "keep_recording_when_stream_stops": true, "auto_start_replay_on_launch": true}"#).unwrap();
        assert!(flags.auto_record_when_streaming && flags.keep_recording_when_stream_stops && flags.auto_start_replay_on_launch);
    }

    #[test]
    fn the_stream_confirmations_default_to_asking_only_before_stopping() {
        let old: Config = Config::parse(r#"{"fps": 30}"#).unwrap();
        assert!(!old.confirm_stream_start);
        assert!(old.confirm_stream_stop, "settings from before the option ask before cutting a live");
        assert!(!old.record_with_stream_settings);
        let c = Config::parse(r#"{"confirm_stream_start": true, "confirm_stream_stop": false, "record_with_stream_settings": true}"#).unwrap();
        assert!(c.confirm_stream_start && !c.confirm_stream_stop && c.record_with_stream_settings);
        let json = serde_json::to_string(&Config::default()).unwrap();
        assert!(!json.contains("secrets_lost") && !json.contains("secrets_in_plain_text"), "flags for this run only");
    }

    #[test]
    fn settings_from_before_scenes_get_one_scene_with_their_source_and_webcam() {
        let dir = std::env::temp_dir().join(format!("livox-scenes-{}", std::process::id()));
        let file = dir.join("settings.json");
        std::fs::create_dir_all(&dir).unwrap();
        // As a Fase 1 livox wrote it: no scenes, a window with a region, a webcam.
        let old = r#"{"source_label": "Game — game.exe", "cursor": false, "region": {"x": 10, "y": 20, "width": 800, "height": 600},
            "camera": {"device": "cam-1", "name": "Webcam", "place": {"x": 0.9, "y": 0.9, "width": 0.25}},
            "hotkeys": {"record": "Ctrl+F9"}}"#;
        std::fs::write(&file, old).unwrap();
        let mut c = Config::load_from(&file);
        assert_eq!(c.scenes.len(), 1);
        assert_eq!(c.active_scene, 0);
        let scene = c.scene();
        let capture = scene.capture().expect("the source became the scene's capture");
        assert!(matches!(capture.kind, crate::scene::LayerKind::Window(_)), "{:?}", capture.kind);
        let item = capture.kind.capture().unwrap();
        assert_eq!((item.label.as_str(), item.cursor, item.region.map(|r| r.width)), ("Game — game.exe", false, Some(800)));
        let webcam = scene.webcam().expect("and the webcam its layer, on top");
        assert_eq!((webcam.device.as_str(), webcam.place.width), ("cam-1", 0.25));
        assert!(matches!(scene.items.last().unwrap().kind, crate::scene::LayerKind::Webcam(_)));
        assert_eq!(c.hotkeys.record.as_deref(), Some("Ctrl+F9"), "the rest is kept");
        assert_eq!((c.transition, c.canvas), (TransitionKind::Fade { duration_ms: 250 }, CanvasMode::Landscape));
        // Saved and read again: the same scene, not a second one.
        c.save_to(&file).unwrap();
        let again = Config::load_from(&file);
        assert_eq!(again.scenes, c.scenes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_one_application_of_old_settings_becomes_the_first_of_several() {
        let dir = std::env::temp_dir().join(format!("livox-apps-{}", std::process::id()));
        let file = dir.join("settings.json");
        std::fs::create_dir_all(&dir).unwrap();
        // Settings from before: one application, its volume and mute, and RNNoise on.
        std::fs::write(&file, r#"{"app_audio": "Spotify.exe", "app_volume": 0.5, "app_muted": true, "mic_denoise": true}"#).unwrap();
        let mut c = Config::load_from(&file);
        assert_eq!(c.app_audios.len(), 1);
        let app = &c.app_audios[0];
        assert_eq!((app.exe.as_str(), app.volume, app.muted), ("Spotify.exe", 0.5, true));
        assert_eq!(app.channel, ChannelSettings::default(), "Track 1, no filters, not monitored");
        assert!(c.mic_denoise, "RNNoise kept");
        // Saved the new way only, and read back the same.
        c.save_to(&file).unwrap();
        let saved = std::fs::read_to_string(&file).unwrap();
        assert!(!saved.contains("\"app_audio\"") && !saved.contains("app_volume"), "the old fields stay behind");
        assert_eq!(Config::load_from(&file).app_audios, c.app_audios);
        // An old field next to the new list (an older LiVox wrote it since): not doubled.
        std::fs::write(&file, r#"{"app_audio": "spotify.EXE", "app_audios": [{"exe": "Spotify.exe", "volume": 1.0}]}"#).unwrap();
        assert_eq!(Config::load_from(&file).app_audios.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hand_edited_audio_settings_are_brought_within_range() {
        let dir = std::env::temp_dir().join(format!("livox-audio-{}", std::process::id()));
        let file = dir.join("settings.json");
        std::fs::create_dir_all(&dir).unwrap();
        let apps: Vec<String> = (0..12).map(|n| format!(r#"{{"exe": "app{n}.exe", "volume": 9}}"#)).collect();
        let json = format!(
            r#"{{"app_audios": [{{"exe": "App0.EXE"}}, {{"exe": ""}}, {}],
                "mic_channel": {{"filters": {{"sync_offset_ms": 99999, "compressor": {{"enabled": true, "ratio": 500}}}}, "tracks": 255, "monitor": "MonitorOnly"}}}}"#,
            apps.join(",")
        );
        std::fs::write(&file, json).unwrap();
        let c = Config::load_from(&file);
        assert_eq!(c.app_audios.len(), MAX_APP_AUDIO, "at most 8");
        assert_eq!(c.app_audios[0].exe, "App0.EXE", "the first of a name is kept, the empty one dropped");
        assert!(!c.app_audios[1..].iter().any(|a| a.exe.eq_ignore_ascii_case("app0.exe")), "no duplicate");
        assert!(c.app_audios.iter().all(|a| a.volume <= MAX_VOLUME));
        assert_eq!(c.mic_channel.filters.sync_offset_ms, 2000);
        assert_eq!(c.mic_channel.filters.compressor.ratio, 20.0);
        assert_eq!(c.mic_channel.tracks, TrackMask(0b1111), "only four tracks");
        assert_eq!(c.mic_channel.monitor, MonitorMode::MonitorOnly);
        assert!(!c.multi_track_audio, "one track unless asked");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_track_starts_from_the_usual_layout_and_keeps_a_custom_one() {
        let mut c = Config::default();
        c.add_app_audio("game.exe".into());
        c.apply_track_preset();
        assert_eq!((c.system_channel.tracks, c.mic_channel.tracks, c.app_audios[0].channel.tracks), (TrackMask(0b0011), TrackMask(0b0101), TrackMask(0b1001)));
        // Music on Track 1 only (streamed, kept out of the VOD tracks): not undone.
        c.app_audios[0].channel.tracks = TrackMask(0b0001);
        c.apply_track_preset();
        assert_eq!(c.app_audios[0].channel.tracks, TrackMask(0b0001));
        assert!(!c.add_app_audio("GAME.EXE".into()), "already there");
        c.multi_track_audio = true;
        assert!(c.add_app_audio("music.exe".into()));
        assert_eq!(c.app_audios[1].channel.tracks, TrackMask(0b1001), "a new one joins Track 4");
        for n in 0..10 {
            c.add_app_audio(format!("more{n}.exe"));
        }
        assert_eq!(c.app_audios.len(), MAX_APP_AUDIO);
    }

    #[test]
    fn the_old_preview_default_becomes_30_once_and_up_to_60_is_kept() {
        let dir = std::env::temp_dir().join(format!("livox-preview-{}", std::process::id()));
        let file = dir.join("settings.json");
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(Config::default().preview_fps, 30, "smooth out of the box");
        // Still at the old default: 30 from now on, and only once.
        std::fs::write(&file, r#"{"preview_fps": 5}"#).unwrap();
        let mut c = Config::load_from(&file);
        assert_eq!((c.preview_fps, c.preview_fps_upgraded), (30, true));
        c.preview_fps = 5;
        c.save_to(&file).unwrap();
        assert_eq!(Config::load_from(&file).preview_fps, 5, "a 5 chosen since stays");
        // Another rate chosen before stays; 60 is allowed, more is not.
        std::fs::write(&file, r#"{"preview_fps": 15}"#).unwrap();
        assert_eq!(Config::load_from(&file).preview_fps, 15);
        std::fs::write(&file, r#"{"preview_fps": 60}"#).unwrap();
        assert_eq!(Config::load_from(&file).preview_fps, 60);
        std::fs::write(&file, r#"{"preview_fps": 144, "preview_fps_upgraded": true}"#).unwrap();
        assert_eq!(Config::load_from(&file).preview_fps, 60);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scene_hotkeys_are_optional_and_a_bad_list_loses_only_them() {
        let c = Config::parse(r#"{"hotkeys": {"record": "Ctrl+F9", "scenes": [null, "Ctrl+2"]}}"#).unwrap();
        assert_eq!((c.hotkeys.scene(0), c.hotkeys.scene(1).map(String::as_str)), (None, Some("Ctrl+2")));
        assert_eq!(c.hotkeys.record.as_deref(), Some("Ctrl+F9"));
        let bad = Config::parse(r#"{"hotkeys": {"record": "Ctrl+F9", "scenes": 7}}"#).unwrap();
        assert!(bad.hotkeys.scenes.is_empty());
        assert_eq!(bad.hotkeys.record.as_deref(), Some("Ctrl+F9"), "the other hotkeys stay");
        let json = serde_json::to_string(&Hotkeys::default()).unwrap();
        assert!(!json.contains("scenes"), "left out while none is set: {json}");
        let many = Config::parse(r#"{"hotkeys": {"scenes": ["1", "2", "3", "4", "5", "6", "7", "8"]}}"#).unwrap();
        assert_eq!(many.hotkeys.scenes.len(), crate::scene::SCENE_HOTKEYS);
    }

    #[test]
    fn scenes_edited_by_hand_are_brought_within_limits() {
        let c = Config::parse(r#"{"scenes": [], "active_scene": 9}"#).unwrap().within_range();
        let mut c = c;
        c.migrate_to_scenes();
        assert_eq!((c.scenes.len(), c.active_scene), (1, 0));
        let dupes = r#"{"scenes": [{"name": "A", "items": [{"id": 1, "kind": {"Image": {"path": "a.png"}}}, {"id": 1, "kind": {"Image": {"path": "b.png"}}}]}], "active_scene": 3}"#;
        let mut c = Config::parse(dupes).unwrap();
        c.migrate_to_scenes();
        let ids: Vec<u64> = c.scene().items.iter().map(|i| i.id).collect();
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1], "item ids are unique");
        assert_eq!(c.active_scene, 0);
    }

    #[test]
    fn stream_service_switch_keeps_per_service_credentials() {
        let mut s = StreamConfig::default();
        s.switch_service(StreamService::Twitch);
        assert_eq!(s.server, "rtmp://live.twitch.tv/app");
        assert_eq!(s.key, "");
        s.key = "live_twitch_123".into();

        s.switch_service(StreamService::YouTubeRtmps);
        assert_eq!(s.server, "rtmps://a.rtmps.youtube.com/live2");
        assert_eq!(s.key, "");
        s.key = "yt_key_456".into();

        // Switching back restores Twitch key without losing YouTube key.
        s.switch_service(StreamService::Twitch);
        assert_eq!(s.server, "rtmp://live.twitch.tv/app");
        assert_eq!(s.key, "live_twitch_123");

        let json = serde_json::to_string(&s).unwrap();
        let mut back: StreamConfig = serde_json::from_str(&json).unwrap();
        back.switch_service(StreamService::YouTubeRtmps);
        assert_eq!(back.key, "yt_key_456");
    }

    #[test]
    fn new_resolutions_read_and_old_ones_still_do() {
        for (json, resolution) in [
            (r#""Native""#, Resolution::Native),
            (r#""P1080""#, Resolution::P1080),
            (r#""P720""#, Resolution::P720),
            (r#""P936""#, Resolution::P936),
            (r#""P480""#, Resolution::P480),
            (r#"{"Custom":[1280,720]}"#, Resolution::Custom(1280, 720)),
        ] {
            assert_eq!(serde_json::from_str::<Resolution>(json).unwrap(), resolution, "{json}");
            assert_eq!(serde_json::to_string(&resolution).unwrap(), json);
        }
        assert_eq!(Resolution::P936.apply((1920, 1080)), (1664, 936));
        assert_eq!(Resolution::P480.apply((1920, 1080)), (852, 480));
        assert_eq!(Resolution::P480.apply((640, 360)), (640, 360), "never scaled up");
        // A custom size is exact, even, and within 160..=3840 x 120..=2160.
        assert_eq!(Resolution::Custom(1281, 721).apply((1920, 1080)), (1280, 720));
        assert_eq!(Resolution::Custom(10, 10).clamped(), Resolution::Custom(160, 120));
        assert_eq!(Resolution::Custom(9999, 9999).clamped(), Resolution::Custom(3840, 2160));
        let config = Config::parse(r#"{"resolution":{"Custom":[99999,7]}}"#).unwrap().within_range();
        assert_eq!(config.resolution, Resolution::Custom(3840, 120));
    }

    #[test]
    fn codec_encoder_split_and_template_settings_read_back() {
        let mut config = Config::default();
        assert_eq!((config.video_codec, &config.video_encoder, config.gpu_adapter), (VideoCodec::H264, &EncoderPreference::Auto, None));
        assert_eq!(config.filename_template, "%Y-%m-%d %H-%M-%S");
        config.video_codec = VideoCodec::Av1;
        config.video_encoder = EncoderPreference::Named("NVIDIA AV1 Encoder MFT".into());
        config.gpu_adapter = Some(0x0000_0001_0000_ABCD);
        config.split_mode = SplitMode::BySizeMb(4096);
        config.filename_template = "%s %Y".into();
        let json = serde_json::to_string(&config).unwrap();
        let back = Config::parse(&json).unwrap();
        assert_eq!(back.video_codec, VideoCodec::Av1);
        assert_eq!(back.video_encoder, config.video_encoder);
        assert_eq!(back.gpu_adapter, config.gpu_adapter);
        assert_eq!(back.split_mode, SplitMode::BySizeMb(4096));
        assert_eq!(back.filename_template, "%s %Y");
        assert!(!VideoCodec::Hevc.streamable() && !VideoCodec::Av1.streamable() && VideoCodec::H264.streamable());
        // Out of range, brought back.
        let config = Config::parse(r#"{"split_mode":{"ByMinutes":0}}"#).unwrap().within_range();
        assert_eq!(config.split_mode, SplitMode::ByMinutes(1));
        let config = Config::parse(r#"{"split_mode":{"BySizeMb":10}}"#).unwrap().within_range();
        assert_eq!(config.split_mode, SplitMode::BySizeMb(50));
        assert_eq!(SplitMode::ByMinutes(2).limits(), (Some(120 * crate::media::TICKS_PER_SECOND), None));
        assert_eq!(SplitMode::BySizeMb(50).limits(), (None, Some(50 << 20)));
        assert_eq!(SplitMode::Off.limits(), (None, None));
        // A codec from a newer version only loses itself.
        let config = Config::parse(r#"{"video_codec":"Vvc","fps":30}"#).unwrap();
        assert_eq!((config.video_codec, config.fps), (VideoCodec::H264, 30));
    }

    #[test]
    fn file_names_follow_the_template_and_stay_valid_on_windows() {
        let time = [2026, 12, 13, 9, 5, 7];
        assert_eq!(file_stem(DEFAULT_FILENAME_TEMPLATE, time, "Game"), "2026-12-13 09-05-07", "as before templates");
        assert_eq!(file_stem("%s %Y%m%d-%H%M%S", time, "Just Chatting"), "Just Chatting 20261213-090507");
        assert_eq!(file_stem("100%% %s", time, "A"), "100% A");
        assert_eq!(file_stem("%q", time, "A"), "%q", "an unknown token is kept");
        // Characters Windows refuses, from the template or the scene name.
        assert_eq!(file_stem("%s", time, r#"a\b/c:d*e?f"g<h>i|j"#), "a_b_c_d_e_f_g_h_i_j");
        assert_eq!(file_stem("rec\t%Y", time, "x"), "rec_2026", "a control character");
        assert_eq!(file_stem("%s...  ", time, "end"), "end");
        // Reserved device names, whatever the case or extension after them.
        for reserved in ["CON", "nul", "Aux", "PRN", "COM1", "lpt9", "con.backup"] {
            assert_eq!(file_stem(reserved, time, ""), format!("_{reserved}"), "{reserved}");
        }
        assert_eq!(file_stem("COM0", time, ""), "COM0");
        assert_eq!(file_stem("CONSOLE", time, ""), "CONSOLE");
        // Nothing left: the time.
        assert_eq!(file_stem("", time, ""), "2026-12-13 09-05-07");
        assert_eq!(file_stem("%s", time, "  ..."), "2026-12-13 09-05-07");
        assert_eq!(file_stem("???", time, ""), "___");
        assert!(file_stem(&"x".repeat(400), time, "").chars().count() <= 150);
    }

    #[test]
    fn tiktok_topic_and_game_read_back_and_are_off_in_older_settings() {
        let old = Config::parse(r#"{"stream":{"service":"TikTokLive","tiktok_title":"Hi"}}"#).unwrap();
        assert_eq!((old.stream.tiktok_hashtag_id, old.stream.tiktok_game_tag_id), (None, None));
        let mut config = Config::default();
        config.stream.tiktok_hashtag_id = Some(5);
        config.stream.tiktok_hashtag_name = "Gaming".into();
        config.stream.tiktok_game_tag_id = Some(1001);
        config.stream.tiktok_game_tag_name = "Mobile Legends".into();
        let back = Config::parse(&serde_json::to_string(&config).unwrap()).unwrap();
        assert_eq!(back.stream, config.stream);
    }

    #[test]
    fn a_profile_file_keeps_its_keys_encrypted_and_this_copy_s_own_settings() {
        let mut config = Config::default();
        config.stream.key = "live_main".into();
        config.window = Some(WindowPlace { position: None, size: [1.0, 2.0], maximized: true });
        config.last_recording = Some(PathBuf::from("rec.mp4"));
        let json = config.profile_json().unwrap();
        assert!(!json.contains("live_main"));
        assert!(!json.contains("rec.mp4") && !json.contains("maximized"), "{json}");
        if cfg!(windows) {
            assert!(json.contains("dpapi:"));
        }
        let keep = Config { language: Some(Language::German), theme: Theme::ViceCityLight, skipped_version: Some("9.9".into()), profile: Some("Mine".into()), ..Config::default() };
        let back = Config::from_profile_json(&json, &keep).unwrap();
        assert_eq!(back.stream.key, "live_main");
        assert_eq!((back.language, back.skipped_version.as_deref(), back.profile.as_deref()), (Some(Language::German), Some("9.9"), Some("Mine")));
        assert_eq!(back.theme, Theme::ViceCityLight, "the theme is this copy's, not the profile's");
        assert!(back.window.is_none() && back.last_recording.is_none(), "this copy's, from `keep`");
        let export = config.profile_export_json().unwrap();
        assert!(!export.contains("live_main") && !export.contains("dpapi:"), "{export}");
        assert!(Config::from_profile_json("not json", &keep).is_none());
    }

    #[test]
    fn the_theme_is_saved_and_older_settings_load_as_modern_dark() {
        assert_eq!(Config::parse(r#"{"fps": 48}"#).unwrap().theme, Theme::ModernDark);
        let config = Config { theme: Theme::ViceCity, ..Config::default() };
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains(r#""theme":"ViceCity""#), "{json}");
        assert_eq!(Config::parse(&json).unwrap().theme, Theme::ViceCity);
    }

    #[test]
    fn obs_lite_settings_are_carried_over_once_without_touching_them() {
        let root = std::env::temp_dir().join(format!("livox-legacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (old, new) = (root.join("obs-lite"), root.join("livox"));
        std::fs::create_dir_all(old.join("profiles")).unwrap();
        std::fs::create_dir_all(old.join("fonts")).unwrap();
        std::fs::create_dir_all(old.join("tiktok-edge")).unwrap();
        std::fs::write(old.join("settings.json"), r#"{"fps": 48}"#).unwrap();
        std::fs::write(old.join("profiles").join("Live.json"), "{}").unwrap();
        std::fs::write(old.join("fonts").join("installed.json"), "[]").unwrap();
        std::fs::write(old.join("tiktok-categories.json"), "[]").unwrap();

        assert!(migrate_legacy(&old, &new));
        assert_eq!(Config::load_from(&new.join("settings.json")).fps, 48, "the old settings are read from the new folder");
        assert!(new.join("profiles").join("Live.json").is_file());
        assert!(new.join("fonts").join("installed.json").is_file());
        assert!(new.join("tiktok-categories.json").is_file());
        assert!(!new.join("tiktok-edge").exists(), "browser profiles stay behind");
        assert_eq!(std::fs::read_to_string(old.join("settings.json")).unwrap(), r#"{"fps": 48}"#, "the old file is untouched");

        // Once there are settings of its own, the old ones are never read again.
        std::fs::write(new.join("settings.json"), r#"{"fps": 30}"#).unwrap();
        std::fs::write(old.join("settings.json"), r#"{"fps": 60}"#).unwrap();
        assert!(!migrate_legacy(&old, &new));
        assert_eq!(Config::load_from(&new.join("settings.json")).fps, 30);

        // Nothing to carry over: nothing made.
        let fresh = root.join("fresh");
        assert!(!migrate_legacy(&root.join("missing"), &fresh));
        assert!(!fresh.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rustkam_settings_are_copied_into_livox() {
        let root = std::env::temp_dir().join(format!("livox-from-rustkam-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (old, new) = (root.join("rustkam"), root.join("livox"));
        std::fs::create_dir_all(old.join("profiles")).unwrap();
        std::fs::create_dir_all(old.join("tiktok-edge")).unwrap();
        std::fs::write(old.join("settings.json"), r#"{"fps": 48}"#).unwrap();
        std::fs::write(old.join("profiles").join("Live.json"), "{}").unwrap();
        std::fs::write(old.join("tiktok-edge").join("cache"), "x").unwrap();

        assert!(migrate_from_legacy_folders(&root, &new));
        assert_eq!(Config::load_from(&new.join("settings.json")).fps, 48);
        assert!(new.join("profiles").join("Live.json").is_file());
        assert!(!new.join("tiktok-edge").exists(), "browser profiles stay behind");
        assert_eq!(std::fs::read_to_string(old.join("settings.json")).unwrap(), r#"{"fps": 48}"#, "the rustkam folder is untouched");
        assert!(old.join("profiles").join("Live.json").is_file());
        assert!(old.join("tiktok-edge").join("cache").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rustkam_is_preferred_over_obs_lite() {
        let root = std::env::temp_dir().join(format!("livox-prefer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let new = root.join("livox");
        for (folder, fps) in [("obs-lite", 24), ("rustkam", 48)] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
            std::fs::write(root.join(folder).join("settings.json"), format!(r#"{{"fps": {fps}}}"#)).unwrap();
        }

        assert!(migrate_from_legacy_folders(&root, &new));
        assert_eq!(Config::load_from(&new.join("settings.json")).fps, 48, "RustKam's newer settings win");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The settings in use on this computer read as before (nothing lost, keys decrypted): run
    /// by hand after an update with `cargo test -- --ignored the_settings_in_use`.
    #[test]
    #[ignore]
    fn the_settings_in_use_still_load() {
        let Some(path) = std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("livox").join("settings.json")) else { return };
        let Ok(text) = std::fs::read_to_string(&path) else { return };
        let raw: serde_json::Value = serde_json::from_str(&text).unwrap();
        let mut config = Config::parse(&text).expect("the settings in use parse");
        config.unseal_secrets();
        assert!(!config.secrets_lost, "the stream keys still decrypt");
        let again: serde_json::Value = serde_json::to_value(&config).unwrap();
        // Every field that was there is still there.
        for key in raw.as_object().unwrap().keys() {
            assert!(again.get(key).is_some(), "{key} was dropped");
        }
        eprintln!("{} fields, {} scenes, service {:?}", raw.as_object().unwrap().len(), config.scenes.len(), config.stream.service);
    }
}
