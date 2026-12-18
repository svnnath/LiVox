//! Phone Mirroring, Easy mode: the phone streams its screen (or camera) with an RTMP app over
//! Wi-Fi or a USB tethering cable to LiVox's own RTMP server (`rtmp_ingest`), and the
//! receiver here decodes it (H.264 to RGBA pictures, AAC to 48 kHz stereo) for the scene's Phone
//! Mirroring layer and the mixer's Phone Audio channel. No ADB, no driver, no other program:
//! Android and iPhone alike.
//!
//! Also here: the computer's IPv4 addresses phones can reach (Wi-Fi, Ethernet, USB tethering),
//! the URLs to type or scan, and the pure pieces of the decoding (NV12 to RGBA, resampling),
//! tested without a phone.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::audio::InputShared;
use crate::overlay::Bitmap;
use crate::rtmp_ingest::{self, AvcConfig, Ingest, RtmpIngestServer};
#[cfg(not(windows))]
use crate::rtmp_ingest::AacConfig;

/// The default stream key: short to type; a random one is a click away (`random_key`).
pub const DEFAULT_KEY: &str = "mirror";
/// The largest picture taken, either way round.
pub const MAX_SIDE: (u32, u32) = (3840, 2160);

// ------------------------------------------------------------------ the computer's addresses

/// What kind of network a phone reaches the computer over.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InterfaceKind {
    /// A phone's USB tethering (Android RNDIS) or Personal Hotspot over USB (iPhone).
    UsbTethering,
    WiFi,
    Ethernet,
    Other,
}

/// An IPv4 address of this computer on a network adapter that is up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalInterface {
    /// The adapter's name as Windows shows it ("Wi-Fi", "Ethernet 2").
    pub name: String,
    pub ip: Ipv4Addr,
    pub kind: InterfaceKind,
}

/// The kind of an adapter, from its interface type (IANA ifType) and its description.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn classify(if_type: u32, description: &str) -> InterfaceKind {
    const ETHERNET: u32 = 6;
    const IEEE80211: u32 = 71;
    let d = description.to_ascii_lowercase();
    if d.contains("rndis") || d.contains("remote ndis") || d.contains("apple mobile device ethernet") || d.contains("usb tether") {
        InterfaceKind::UsbTethering
    } else if if_type == IEEE80211 || d.contains("wi-fi") || d.contains("wireless") || d.contains("802.11") {
        InterfaceKind::WiFi
    } else if if_type == ETHERNET && !["virtual", "hyper-v", "vmware", "virtualbox", "vpn", "tap-", "wan miniport"].iter().any(|v| d.contains(v)) {
        InterfaceKind::Ethernet
    } else {
        InterfaceKind::Other
    }
}

/// Whether a phone could reach `ip`: not loopback, link-local, unspecified or multicast.
pub fn reachable(ip: Ipv4Addr) -> bool {
    !(ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast())
}

/// The addresses phones can reach, the likeliest first: USB tethering, Wi-Fi, Ethernet, others.
pub fn local_interfaces() -> Vec<LocalInterface> {
    let mut list: Vec<LocalInterface> = adapters().into_iter().filter(|i| reachable(i.ip)).collect();
    if list.is_empty() {
        // No adapter list (another system): the address the default route leaves from.
        if let Some(ip) = default_route_ip() {
            list.push(LocalInterface { name: "Network".into(), ip, kind: InterfaceKind::Other });
        }
    }
    list.sort_by_key(|i| (i.kind, u8::from(!i.ip.is_private())));
    list.dedup_by(|a, b| a.ip == b.ip);
    list
}

#[cfg(windows)]
fn adapters() -> Vec<LocalInterface> {
    crate::platform::sys::ipv4_adapters()
        .into_iter()
        .map(|(name, description, if_type, ip)| LocalInterface { kind: classify(if_type, &description), name, ip })
        .collect()
}

#[cfg(not(windows))]
fn adapters() -> Vec<LocalInterface> {
    Vec::new()
}

/// The local address of a UDP socket "connected" to a public address: no packet is sent.
fn default_route_ip() -> Option<Ipv4Addr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:53").ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if reachable(ip) => Some(ip),
        _ => None,
    }
}

/// `rtmp://<ip>:<port>/live`: the Server (URL) field of a phone app.
pub fn server_url(ip: Ipv4Addr, port: u16) -> String {
    format!("rtmp://{ip}:{port}/{}", rtmp_ingest::APP)
}

/// `rtmp://<ip>:<port>/live/<key>`: for apps with one field for everything.
pub fn full_url(ip: Ipv4Addr, port: u16, key: &str) -> String {
    format!("{}/{key}", server_url(ip, port))
}

/// Whether `key` can be a stream key: 1 to 64 letters, digits, `-` or `_`.
pub fn valid_key(key: &str) -> bool {
    (1..=64).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A random key of `len` characters, without look-alikes (0/O, 1/l/I) to type from a screen.
pub fn random_key(len: usize) -> String {
    const ALPHABET: &[u8] = b"abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    // Mixed with an address on the stack, so two keys in the same instant differ too.
    seed ^= ((&raw const seed).addr() as u64).rotate_left(29) ^ 0x9E37_79B9_7F4A_7C15;
    (0..len)
        .map(|_| {
            // splitmix64
            seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = seed;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            ALPHABET[((z ^ (z >> 31)) % ALPHABET.len() as u64) as usize] as char
        })
        .collect()
}

// ------------------------------------------------------------------ pictures and sound

/// The colours a decoder's YUV means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum YuvMatrix {
    Bt601,
    Bt709,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl YuvMatrix {
    /// The usual guess without a signal in the stream: HD and up is BT.709.
    pub fn for_size(width: u32, height: u32) -> Self {
        if width.max(height) >= 1280 || width.min(height) >= 720 { Self::Bt709 } else { Self::Bt601 }
    }
}

/// The part of a decoded picture that is shown (the rest is the codec's padding to 16 lines).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Crop {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// NV12 (a Y plane, then interleaved U/V at half size) to RGBA, the `crop` of it. `stride` is
/// the bytes per row of both planes (it may be more than the width); `uv` starts at the UV plane.
/// `None` if the planes are too small for the crop.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn nv12_to_rgba(y_plane: &[u8], uv_plane: &[u8], stride: usize, crop: Crop, matrix: YuvMatrix, full_range: bool) -> Option<Vec<u8>> {
    let (w, h) = (crop.width as usize, crop.height as usize);
    let (x0, y0) = (crop.x as usize, crop.y as usize);
    if w == 0 || h == 0 || x0 + w > stride {
        return None;
    }
    let last_row = y0 + h - 1;
    if y_plane.len() < last_row * stride + x0 + w || uv_plane.len() < (last_row / 2) * stride + ((x0 + w - 1) / 2) * 2 + 2 {
        return None;
    }
    // 16.16 fixed point: luma scale and offset, then the chroma weights.
    let (ys, yo) = if full_range { (65_536, 0) } else { (76_309, 16) };
    let (rv, gu, gv, bu) = match (matrix, full_range) {
        (YuvMatrix::Bt709, false) => (117_489, 13_975, 34_925, 138_438),
        (YuvMatrix::Bt709, true) => (103_206, 12_276, 30_679, 121_609),
        (YuvMatrix::Bt601, false) => (104_597, 25_675, 53_279, 132_201),
        (YuvMatrix::Bt601, true) => (91_881, 22_553, 46_802, 116_130),
    };
    let clamp = |v: i32| (v.clamp(0, 255 << 16) >> 16) as u8;
    let mut out = vec![0u8; w * h * 4];
    for (row, line) in out.chunks_exact_mut(w * 4).enumerate() {
        let sy = y0 + row;
        let luma = &y_plane[sy * stride + x0..sy * stride + x0 + w];
        let chroma = &uv_plane[(sy / 2) * stride..];
        for (col, (px, &yv)) in line.as_chunks_mut::<4>().0.iter_mut().zip(luma).enumerate() {
            let cx = (x0 + col) / 2 * 2;
            let (u, v) = (i32::from(chroma[cx]) - 128, i32::from(chroma[cx + 1]) - 128);
            let l = (i32::from(yv) - yo) * ys + 32_768;
            px[0] = clamp(l + rv * v);
            px[1] = clamp(l - gu * u - gv * v);
            px[2] = clamp(l + bu * u);
            px[3] = 255;
        }
    }
    Some(out)
}

/// Whether a `width` × `height` picture is within what is taken (4K either way round).
pub fn size_allowed(width: u32, height: u32) -> bool {
    width > 0 && height > 0 && width.max(height) <= MAX_SIDE.0 && width.min(height) <= MAX_SIDE.1
}

// ------------------------------------------------------------------ black bars

/// A pixel with R, G and B all at or under this is black: part of a bar.
pub const BLACK_LEVEL: u8 = 8;
/// A bar is cut only from 2 % of its side up (thinner is the picture's own dark edge)…
const MIN_BAR_PERCENT: u32 = 2;
/// …and only while at least 20 % of the picture is left each way.
const MIN_CONTENT_PERCENT: u32 = 20;
/// The frames in a row a narrower crop must be seen in before it is taken (about a second).
pub const SHRINK_FRAMES: u32 = 30;
/// Pixels two crops may differ by and still be the same (compression noise at the edges).
const BAR_TOLERANCE: u32 = 4;
/// The rows (or columns) looked at to tell whether a column (or row) is black.
const BAR_SAMPLES: u32 = 96;

fn is_black(rgba: &[u8], i: usize) -> bool {
    rgba[i] <= BLACK_LEVEL && rgba[i + 1] <= BLACK_LEVEL && rgba[i + 2] <= BLACK_LEVEL
}

/// Up to `BAR_SAMPLES` positions spread evenly along `len`.
fn bar_samples(len: u32) -> Vec<u32> {
    let n = len.min(BAR_SAMPLES);
    (0..n).map(|i| ((u64::from(i) * 2 + 1) * u64::from(len) / (2 * u64::from(n))) as u32).collect()
}

/// The smallest box holding everything that is not black in a `width` × `height` RGBA picture;
/// `None` when it is all black (or the buffer is too short). A column or row counts as black when
/// all its samples are, but one in fifty (compression noise).
pub fn content_bounds(width: u32, height: u32, rgba: &[u8]) -> Option<Crop> {
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 || rgba.len() < w * h * 4 {
        return None;
    }
    let (rows, cols) = (bar_samples(height), bar_samples(width));
    let column_black = |x: u32| rows.iter().filter(|&&y| !is_black(rgba, (y as usize * w + x as usize) * 4)).count() <= rows.len() / 50;
    let row_black = |y: u32| cols.iter().filter(|&&x| !is_black(rgba, (y as usize * w + x as usize) * 4)).count() <= cols.len() / 50;
    let left = (0..width).find(|&x| !column_black(x))?;
    let right = (left..width).rev().find(|&x| !column_black(x))?;
    let top = (0..height).find(|&y| !row_black(y))?;
    let bottom = (top..height).rev().find(|&y| !row_black(y))?;
    Some(Crop { x: left, y: top, width: right - left + 1, height: bottom - top + 1 })
}

/// The crop that cuts the black bars around `bounds` (what `content_bounds` found): only bars of
/// 2 % of their side or more, in even pixels rounded inwards, leaving at least 20 % each way.
/// `None`: nothing to cut.
fn crop_for_bounds(width: u32, height: u32, b: Crop) -> Option<Crop> {
    let (min_x, min_y) = ((width * MIN_BAR_PERCENT / 100).max(2), (height * MIN_BAR_PERCENT / 100).max(2));
    let bar = |size: u32, min: u32| if size >= min { size } else { 0 };
    let (left, right) = (bar(b.x, min_x), bar(width.saturating_sub(b.x + b.width), min_x));
    let (top, bottom) = (bar(b.y, min_y), bar(height.saturating_sub(b.y + b.height), min_y));
    if left + right + top + bottom == 0 {
        return None;
    }
    let (x, y) = ((left + 1) & !1, (top + 1) & !1);
    let w = (width - right).saturating_sub(x) & !1;
    let h = (height - bottom).saturating_sub(y) & !1;
    (w * 100 >= width * MIN_CONTENT_PERCENT && h * 100 >= height * MIN_CONTENT_PERCENT).then_some(Crop { x, y, width: w, height: h })
}

/// The black bars of one picture, as the crop that leaves its content (`x`, `y`, `width` and
/// `height` even): a 20:9 phone screen in the 16:9 picture a phone app sends has bars at its
/// sides (or above and below). `None` when there are none to cut, or the picture is too dark to
/// tell; `BarTracker` follows them from picture to picture.
#[cfg_attr(not(test), allow(dead_code))]
pub fn detect_black_bars(width: u32, height: u32, rgba: &[u8]) -> Option<Crop> {
    crop_for_bounds(width, height, content_bounds(width, height, rgba)?)
}

/// The black bars of a phone's pictures, kept steady: a crop that shows more is taken at once
/// (the phone left a dark screen, or turned), a narrower one only once seen for `SHRINK_FRAMES`
/// pictures in a row and with even bars on both sides, as an app's are. A dark picture keeps the
/// crop there was, so a dark game scene never zooms in.
#[derive(Debug, Default)]
pub struct BarTracker {
    size: (u32, u32),
    crop: Option<Crop>,
    /// A narrower crop seen, and in how many pictures in a row.
    pending: Option<(Crop, u32)>,
}

impl BarTracker {
    /// The crop for this picture.
    pub fn update(&mut self, width: u32, height: u32, rgba: &[u8]) -> Option<Crop> {
        self.observe(width, height, content_bounds(width, height, rgba))
    }

    fn observe(&mut self, width: u32, height: u32, bounds: Option<Crop>) -> Option<Crop> {
        if self.size != (width, height) {
            // Another size (the phone turned, the app changed resolution): start afresh.
            *self = Self { size: (width, height), ..Self::default() };
        }
        let enough = |b: &Crop| b.width * 100 >= width * MIN_CONTENT_PERCENT && b.height * 100 >= height * MIN_CONTENT_PERCENT;
        let Some(bounds) = bounds.filter(enough) else { return self.crop };
        let wanted = crop_for_bounds(width, height, bounds);
        let whole = Crop { x: 0, y: 0, width, height };
        let (now, next) = (self.crop.unwrap_or(whole), wanted.unwrap_or(whole));
        if !crop_within(next, now) {
            self.crop = wanted;
            self.pending = None;
        } else if crop_near(next, now) {
            self.pending = None;
        } else if crop_even(next, width, height) {
            let seen = match self.pending {
                Some((p, n)) if crop_near(p, next) => n + 1,
                _ => 1,
            };
            if seen >= SHRINK_FRAMES {
                self.crop = wanted;
                self.pending = None;
            } else {
                self.pending = Some((next, seen));
            }
        } else {
            // Uneven: a dark corner of the picture, not an app's bars.
            self.pending = None;
        }
        self.crop
    }
}

/// Whether `inner` lies within `outer` (give or take the tolerance).
fn crop_within(inner: Crop, outer: Crop) -> bool {
    let t = BAR_TOLERANCE;
    inner.x + t >= outer.x && inner.y + t >= outer.y && inner.x + inner.width <= outer.x + outer.width + t && inner.y + inner.height <= outer.y + outer.height + t
}

fn crop_near(a: Crop, b: Crop) -> bool {
    let t = BAR_TOLERANCE;
    a.x.abs_diff(b.x) <= t && a.y.abs_diff(b.y) <= t && a.width.abs_diff(b.width) <= t && a.height.abs_diff(b.height) <= t
}

/// Whether the bars left and right, and above and below, are as thick as each other.
fn crop_even(c: Crop, width: u32, height: u32) -> bool {
    let (right, bottom) = (width.saturating_sub(c.x + c.width), height.saturating_sub(c.y + c.height));
    c.x.abs_diff(right) <= BAR_TOLERANCE.max(width / 100) && c.y.abs_diff(bottom) <= BAR_TOLERANCE.max(height / 100)
}

// ------------------------------------------------------------------ Android Pro and iOS: the pure parts

/// How an Android phone is reached by adb.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Usb,
    Wifi,
}

/// What adb says of a phone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceStatus {
    Ready,
    /// USB debugging not allowed yet on the phone's screen.
    Unauthorized,
    Offline,
}

/// A phone `adb devices -l` lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AndroidDevice {
    pub serial: String,
    pub transport: Transport,
    pub status: DeviceStatus,
    /// `model:Pixel_7` as "Pixel 7".
    pub model: Option<String>,
}

impl AndroidDevice {
    /// The model, or the serial when adb does not tell it (unauthorized phones).
    pub fn name(&self) -> &str {
        self.model.as_deref().unwrap_or(&self.serial)
    }
}

/// The phones in the output of `adb devices -l`; the daemon's messages, errors and other lines
/// are left out.
pub fn parse_adb_devices(output: &str) -> Vec<AndroidDevice> {
    output
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.starts_with('*') || line.starts_with("List of devices") {
                return None;
            }
            let mut words = line.split_whitespace();
            let serial = words.next()?;
            let valid = serial.len() <= 128 && serial.bytes().all(|b| b.is_ascii_alphanumeric() || b"._:-[]%".contains(&b));
            if !valid {
                return None;
            }
            let status = match words.next()? {
                "device" => DeviceStatus::Ready,
                "unauthorized" | "authorizing" => DeviceStatus::Unauthorized,
                "offline" | "connecting" | "no" | "recovery" | "sideload" | "rescue" | "bootloader" => DeviceStatus::Offline,
                _ => return None,
            };
            let model = words.find_map(|w| w.strip_prefix("model:")).filter(|m| !m.is_empty()).map(|m| m.replace('_', " "));
            let wifi = parse_endpoint(serial, None).is_some() || serial.contains("._adb-tls-connect._tcp") || serial.contains("._adb._tcp");
            Some(AndroidDevice { serial: serial.to_owned(), transport: if wifi { Transport::Wifi } else { Transport::Usb }, status, model })
        })
        .collect()
}

/// The phone's private IPv4 address on its LAN, from `ip route` (`… src 192.168.1.23`) or
/// `ip -f inet addr show wlan0` (`inet 192.168.1.23/24 …`): Wi-Fi's (`wlan`) first, never
/// loopback, mobile data's carrier addresses or public ones.
pub fn parse_android_ip(output: &str) -> Option<String> {
    let mut found = None;
    for line in output.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        let after = |key: &str| words.iter().position(|w| *w == key).and_then(|i| words.get(i + 1));
        let Some(ip) = after("src").or_else(|| after("inet")).and_then(|a| a.split('/').next()?.parse::<Ipv4Addr>().ok()) else { continue };
        if !ip.is_private() || ip.is_loopback() {
            continue;
        }
        if line.contains("wlan") {
            return Some(ip.to_string());
        }
        found.get_or_insert(ip);
    }
    found.map(|ip| ip.to_string())
}

/// `ip:port` typed for adb (`connect`, `pair`): an IPv4 address and a port; a bare address gets
/// `default_port` when there is one.
pub fn parse_endpoint(text: &str, default_port: Option<u16>) -> Option<std::net::SocketAddrV4> {
    let text = text.trim();
    let addr = match text.parse::<std::net::SocketAddrV4>() {
        Ok(a) => a,
        Err(_) => std::net::SocketAddrV4::new(text.parse().ok()?, default_port?),
    };
    let ip = addr.ip();
    (addr.port() != 0 && !(ip.is_unspecified() || ip.is_broadcast() || ip.is_multicast() || ip.is_loopback())).then_some(addr)
}

/// A Wireless debugging pairing code: six digits.
pub fn valid_pair_code(code: &str) -> bool {
    code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit())
}

/// The title of scrcpy's window for phone `serial`: LiVox finds the window by it.
pub fn scrcpy_window_title(serial: &str) -> String {
    format!("LiVox Phone - {serial}")
}

/// scrcpy's command line for phone `serial`, with flags scrcpy 2 and later all know. The screen
/// off, keep awake and show touches options need control: left out without it.
pub fn scrcpy_args(cfg: &crate::config::ScrcpyConfig, serial: &str, window_title: &str) -> Vec<String> {
    let mut args = vec![
        "-s".to_owned(),
        serial.to_owned(),
        format!("--window-title={window_title}"),
        format!("--max-size={}", cfg.max_size),
        format!("--max-fps={}", cfg.max_fps),
        format!("--video-bit-rate={}M", cfg.bitrate_mbps.max(1)),
    ];
    if !cfg.audio {
        args.push("--no-audio".into());
    }
    if cfg.no_control {
        args.push("--no-control".into());
    } else {
        for (on, flag) in [(cfg.turn_screen_off, "--turn-screen-off"), (cfg.stay_awake, "--stay-awake"), (cfg.show_touches, "--show-touches")] {
            if on {
                args.push(flag.into());
            }
        }
    }
    if cfg.borderless {
        args.push("--window-borderless".into());
    }
    args
}

/// What scrcpy wrote that the user should hear about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrcpyProblem {
    /// The phone cannot mirror its sound (before Android 11, or locked on Android 11): video only.
    NoAudio,
    Unauthorized,
    NoDevice,
}

/// The first problem in scrcpy's output lines.
pub fn scrcpy_problem<'a>(lines: impl IntoIterator<Item = &'a str>) -> Option<ScrcpyProblem> {
    lines.into_iter().find_map(|line| {
        let l = line.to_ascii_lowercase();
        if l.contains("audio disabled") || (l.contains("audio") && (l.contains("not supported") || l.contains("could not") || l.contains("failed"))) {
            Some(ScrcpyProblem::NoAudio)
        } else if l.contains("unauthorized") {
            Some(ScrcpyProblem::Unauthorized)
        } else if l.contains("could not find any adb device") || l.contains("device not found") {
            Some(ScrcpyProblem::NoDevice)
        } else {
            None
        }
    })
}

/// The AirPlay name the iPhone lists: printable, no quotes or `%` (uxplay-windows expands
/// `%VARIABLES%`), at most 40 characters; "LiVox" when nothing is left.
pub fn receiver_name(name: &str) -> String {
    let name: String = name.chars().filter(|c| !c.is_control() && !matches!(c, '"' | '%')).take(40).collect();
    match name.trim() {
        "" => "LiVox".to_owned(),
        name => name.to_owned(),
    }
}

/// UxPlay's command line, with only flags UxPlay knows: `-n` the name, `-nh` without
/// "@computer" after it, `-s` the resolution asked for, `-nohold` a new device takes over.
pub fn uxplay_args(cfg: &crate::config::UxPlayConfig) -> Vec<String> {
    let mut args = vec!["-n".to_owned(), receiver_name(&cfg.name), "-nh".to_owned()];
    if let Some(size) = cfg.resolution.arg() {
        args.extend(["-s".to_owned(), size.to_owned()]);
    }
    if cfg.nohold {
        args.push("-nohold".into());
    }
    args
}

/// The arguments as uxplay-windows' `arguments.txt` holds them: on one line, a value with spaces
/// in quotes.
pub fn uxplay_arguments_file(args: &[String]) -> String {
    args.iter().map(|a| if a.contains(' ') { format!("\"{a}\"") } else { a.clone() }).collect::<Vec<_>>().join(" ")
}

/// Where scrcpy's releases are asked about, and where their files must come from.
pub const SCRCPY_LATEST: &str = "https://api.github.com/repos/Genymobile/scrcpy/releases/latest";
pub const SCRCPY_DOWNLOADS: &str = "https://github.com/Genymobile/scrcpy/releases/download/";

/// The Windows build of a scrcpy release, and the checksums file beside it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolRelease {
    pub version: String,
    pub zip_name: String,
    pub zip_url: String,
    pub sums_url: String,
    /// The SHA-256 GitHub gives for the zip, lowercase hex, when it gives one.
    pub digest: Option<String>,
}

/// The latest scrcpy release from GitHub's answer: `scrcpy-win64-v<version>.zip` and
/// `SHA256SUMS.txt`, both served from Genymobile/scrcpy's own release downloads, or nothing.
pub fn parse_scrcpy_release(json: &str) -> Option<ToolRelease> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let tag = value.get("tag_name")?.as_str()?;
    let version = tag.strip_prefix('v')?;
    if version.is_empty() || !version.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let assets = value.get("assets")?.as_array()?;
    let asset = |name: &str| assets.iter().find(|a| a.get("name").and_then(|n| n.as_str()) == Some(name));
    let url_of = |name: &str| {
        let url = asset(name)?.get("browser_download_url")?.as_str()?;
        (url == format!("{SCRCPY_DOWNLOADS}{tag}/{name}")).then(|| url.to_owned())
    };
    let zip_name = format!("scrcpy-win64-v{version}.zip");
    let digest = asset(&zip_name).and_then(|a| a.get("digest")?.as_str()?.strip_prefix("sha256:")).filter(|d| valid_sha256(d)).map(str::to_owned);
    Some(ToolRelease { version: version.to_owned(), zip_url: url_of(&zip_name)?, sums_url: url_of("SHA256SUMS.txt")?, zip_name, digest })
}

fn valid_sha256(hex: &str) -> bool {
    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `file`'s SHA-256 (lowercase hex) in a `SHA256SUMS.txt` (`<hash>  <name>` or `<hash> *<name>`).
pub fn sha256_from_sums(sums: &str, file: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        let (hash, name) = (words.next()?.to_ascii_lowercase(), words.next()?);
        (name.trim_start_matches('*') == file && words.next().is_none() && valid_sha256(&hash)).then_some(hash)
    })
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether a name in an archive stays inside the folder it is unpacked into: relative, without
/// `..`, a drive, a stream (`:`) or a NUL.
pub fn safe_archive_entry(name: &str) -> bool {
    let name = name.replace('\\', "/");
    !name.is_empty() && !name.starts_with('/') && !name.contains([':', '\0']) && name.split('/').all(|part| part != "..")
}

/// The folder holding `scrcpy.exe` and `adb.exe` in a scrcpy zip's list of names (`""` for the
/// top), or `None` if any name is unsafe (Zip Slip) or either program is missing.
pub fn scrcpy_archive_root(entries: &[String]) -> Option<String> {
    if entries.is_empty() || !entries.iter().all(|e| safe_archive_entry(e)) {
        return None;
    }
    let names: Vec<String> = entries.iter().map(|e| e.replace('\\', "/")).collect();
    let exe = names.iter().find(|n| n.rsplit('/').next() == Some("scrcpy.exe") && n.matches('/').count() <= 1)?;
    let root = exe.strip_suffix("scrcpy.exe")?.to_owned();
    names.iter().any(|n| *n == format!("{root}adb.exe")).then(|| root.trim_end_matches('/').to_owned())
}

/// Where a program may be, in order: the one chosen by hand, LiVox's tools folder, each
/// folder of `PATH`, then other folders (installers', WinGet's, Scoop's).
pub fn tool_candidates(names: &[&str], custom: Option<&std::path::Path>, tools: Option<&std::path::Path>, path: Option<&std::ffi::OsStr>, others: &[std::path::PathBuf]) -> Vec<std::path::PathBuf> {
    let mut out: Vec<std::path::PathBuf> = custom.map(std::path::Path::to_path_buf).into_iter().collect();
    let dirs = tools.map(std::path::Path::to_path_buf).into_iter().chain(path.map(|p| std::env::split_paths(p).collect::<Vec<_>>()).unwrap_or_default()).chain(others.iter().cloned());
    for dir in dirs.filter(|d| !d.as_os_str().is_empty()) {
        out.extend(names.iter().map(|n| dir.join(n)));
    }
    out
}

/// The folders in `parent` whose names start with `prefix` (case ignored), as `UxPlay*` would.
pub fn folders_starting_with(parent: &std::path::Path, prefix: &str) -> Vec<std::path::PathBuf> {
    let prefix = prefix.to_ascii_lowercase();
    let mut out: Vec<std::path::PathBuf> = std::fs::read_dir(parent)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()) && e.file_name().to_string_lossy().to_ascii_lowercase().starts_with(&prefix))
        .map(|e| e.path())
        .collect();
    // The newest version (the highest name) first.
    out.sort_unstable_by(|a, b| b.cmp(a));
    out
}

/// Where a window is looked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MirrorWindow<'a> {
    /// scrcpy's window, by the title it was given.
    Titled(&'a str),
    /// UxPlay's video window: uxplay.exe's, or uxplay-windows' renamed one ("AirPlay Video
    /// Stream…", "Direct3D11 renderer" before it is renamed).
    UxPlay,
}

/// The window among `sources` (labelled "title — program.exe" by `capture::list_sources`).
pub fn find_mirror_window(sources: &[crate::capture::Source], want: MirrorWindow) -> Option<crate::capture::SourceId> {
    sources
        .iter()
        .filter(|s| matches!(s.id, crate::capture::SourceId::Window(_)))
        .find(|s| {
            let (title, exe) = s.label.rsplit_once(" — ").unwrap_or((&s.label, ""));
            let exe = exe.to_ascii_lowercase();
            match want {
                MirrorWindow::Titled(t) => title == t,
                MirrorWindow::UxPlay => {
                    let video = title.contains("AirPlay") || (title.contains("Direct") && title.contains("renderer"));
                    exe == "uxplay.exe" || (exe == "uxplay-windows.exe" && video)
                }
            }
        })
        .map(|s| s.id)
}

/// Interleaved audio of any rate and channel count to 48 kHz stereo, by linear interpolation,
/// block after block without a seam.
pub struct Resampler {
    rate: u32,
    /// The last stereo frame of the previous block: the first one this block interpolates from.
    last: Option<[f32; 2]>,
    /// Where the next output frame falls, in input frames after `last`.
    pos: f64,
}

impl Resampler {
    pub fn new(rate: u32) -> Self {
        Self { rate: rate.max(1), last: None, pos: 0.0 }
    }

    /// `samples` (interleaved, `channels` of them) as 48 kHz stereo: mono goes to both sides,
    /// past two channels the first two are kept.
    pub fn process(&mut self, samples: &[f32], channels: usize) -> Vec<f32> {
        let channels = channels.max(1);
        let frames: Vec<[f32; 2]> = samples.chunks_exact(channels).map(|f| if channels == 1 { [f[0], f[0]] } else { [f[0], f[1]] }).collect();
        if self.rate == crate::audio::SAMPLE_RATE {
            return frames.into_iter().flatten().collect();
        }
        if frames.is_empty() {
            return Vec::new();
        }
        // The previous block's last frame first: `pos` counts from it (from this block's first
        // frame at the very start).
        let mut all = Vec::with_capacity(frames.len() + 1);
        all.extend(self.last);
        all.extend_from_slice(&frames);
        let step = f64::from(self.rate) / f64::from(crate::audio::SAMPLE_RATE);
        let mut out = Vec::with_capacity((frames.len() as f64 / step) as usize * 2 + 4);
        while self.pos + 1.0 < all.len() as f64 {
            let i = self.pos as usize;
            let t = (self.pos - i as f64) as f32;
            let (a, b) = (all[i], all[i + 1]);
            out.push(a[0] + (b[0] - a[0]) * t);
            out.push(a[1] + (b[1] - a[1]) * t);
            self.pos += step;
        }
        self.pos -= (all.len() - 1) as f64;
        self.last = all.last().copied();
        out
    }
}

/// Decoded sound: interleaved f32 samples and their format.
pub struct Pcm {
    pub samples: Vec<f32>,
    pub rate: u32,
    pub channels: usize,
}

#[cfg(windows)]
use crate::platform::phone_decode::{AacDecoder, H264Decoder};

/// Without Media Foundation there is nothing to decode with yet: the decoders are never made.
#[cfg(not(windows))]
#[allow(dead_code)]
mod unavailable {
    use super::*;

    const WHY: &str = "Phone Mirroring decoding needs Windows (Media Foundation).";

    pub struct H264Decoder {
        pub oversize: Option<(u32, u32)>,
    }

    impl H264Decoder {
        pub fn new() -> Result<Self, String> {
            Err(WHY.into())
        }

        pub fn decode(&mut self, _annex_b: &[u8], _time: i64) -> Result<Vec<Bitmap>, String> {
            Err(WHY.into())
        }
    }

    pub struct AacDecoder;

    impl AacDecoder {
        pub fn new(_config: &AacConfig) -> Result<Self, String> {
            Err(WHY.into())
        }

        pub fn decode(&mut self, _raw: &[u8]) -> Result<Option<Pcm>, String> {
            Err(WHY.into())
        }
    }
}
#[cfg(not(windows))]
use unavailable::{AacDecoder, H264Decoder};

// ------------------------------------------------------------------ the receiver

/// The phone that is mirroring now.
#[derive(Clone, Debug, PartialEq)]
pub struct Mirroring {
    pub peer: IpAddr,
    /// What the app says it is (`flashVer`), when it says.
    pub encoder: Option<String>,
    /// The picture's size, once one is decoded (or the size `onMetaData` gave until then).
    pub size: Option<(u32, u32)>,
    /// Pictures decoded per second, over the last second.
    pub fps: f32,
    /// Pictures decoded since the phone started.
    pub pictures: u64,
    pub audio: bool,
}

/// Something to tell the user about the phone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    /// The phone sends a codec that cannot be shown, by name.
    UnsupportedVideo(String),
    UnsupportedAudio(String),
    /// A phone was turned away: with a wrong key, or while another one mirrors.
    Rejected { wrong_key: bool },
    /// The decoder failed.
    Decoder(String),
    /// The last phone stopped, with why when it was not the phone that stopped.
    Disconnected(Option<String>),
    /// A picture larger than 4K was left out.
    TooLarge(u32, u32),
}

/// What the receiver shows in the window.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReceiverState {
    pub mirroring: Option<Mirroring>,
    pub notice: Option<Notice>,
}

struct Shared {
    stop: AtomicBool,
    /// The last picture, and the crop that cuts its black bars.
    frame: Mutex<Option<(Arc<Bitmap>, Option<Crop>)>>,
    state: Mutex<ReceiverState>,
}

/// The RTMP server and the decoding thread, until dropped.
pub struct PhoneMirrorReceiver {
    /// Where it listens (the port it got, when asked for port 0).
    pub addr: SocketAddr,
    shared: Arc<Shared>,
    /// Dropped first, so the connections end (and say so) while the decoder still listens.
    server: Option<RtmpIngestServer>,
    worker: Option<JoinHandle<()>>,
}

impl PhoneMirrorReceiver {
    /// Listens on `bind` for a phone publishing with `key`; its sound goes to `audio` (the Phone
    /// Audio channel). `ctx` is woken at each new picture.
    pub fn start(bind: SocketAddr, key: &str, audio: Option<Arc<InputShared>>, ctx: Option<eframe::egui::Context>) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::sync_channel(rtmp_ingest::EVENT_QUEUE);
        let server = RtmpIngestServer::start(bind, key, tx)?;
        let shared = Arc::new(Shared { stop: AtomicBool::new(false), frame: Mutex::new(None), state: Mutex::new(ReceiverState::default()) });
        let worker = thread::Builder::new().name("phone-decode".into()).spawn({
            let shared = shared.clone();
            move || decode_loop(&rx, &shared, audio.as_deref(), ctx.as_ref())
        })?;
        Ok(Self { addr: server.local_addr(), shared, server: Some(server), worker: Some(worker) })
    }

    /// The phone's last picture, while one is mirroring.
    pub fn frame(&self) -> Option<Arc<Bitmap>> {
        self.shared.frame.lock().unwrap().as_ref().map(|(b, _)| b.clone())
    }

    /// The phone's last picture and the crop that cuts its black bars (`BarTracker`).
    pub fn frame_and_bars(&self) -> Option<(Arc<Bitmap>, Option<Crop>)> {
        self.shared.frame.lock().unwrap().clone()
    }

    pub fn state(&self) -> ReceiverState {
        self.shared.state.lock().unwrap().clone()
    }
}

impl Drop for PhoneMirrorReceiver {
    fn drop(&mut self) {
        drop(self.server.take());
        self.shared.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Pictures a second, counted over the last second.
#[derive(Default)]
struct RateMeter {
    times: std::collections::VecDeque<Instant>,
}

impl RateMeter {
    fn tick(&mut self, now: Instant) -> f32 {
        self.times.push_back(now);
        while self.times.front().is_some_and(|t| now.duration_since(*t) > Duration::from_secs(1)) {
            self.times.pop_front();
        }
        self.times.len() as f32
    }
}

/// What the decoding thread keeps for the phone that publishes.
#[derive(Default)]
struct Session {
    avc: Option<AvcConfig>,
    video: Option<H264Decoder>,
    /// A decoder failed: it is made again at the next keyframe.
    wait_key: bool,
    audio: Option<(AacDecoder, Resampler)>,
    rate: RateMeter,
    bars: BarTracker,
}

fn decode_loop(rx: &Receiver<Ingest>, shared: &Shared, audio: Option<&InputShared>, ctx: Option<&eframe::egui::Context>) {
    #[cfg(windows)]
    crate::platform::sys::init_com();
    #[cfg(windows)]
    let _media = crate::platform::mf::Media::start();
    let mut session = Session::default();
    let set = |f: &dyn Fn(&mut ReceiverState)| {
        f(&mut shared.state.lock().unwrap());
        if let Some(ctx) = ctx {
            ctx.request_repaint();
        }
    };
    loop {
        let event = match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) if shared.stop.load(Ordering::Acquire) => break,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        match event {
            Ingest::Started { peer, encoder } => {
                session = Session::default();
                set(&|s| {
                    s.mirroring = Some(Mirroring { peer: peer.ip(), encoder: encoder.clone(), size: None, fps: 0.0, pictures: 0, audio: false });
                    s.notice = None;
                });
            }
            Ingest::Metadata { width, height, .. } => {
                if size_allowed(width, height) {
                    set(&|s| {
                        if let Some(m) = &mut s.mirroring
                            && m.size.is_none()
                        {
                            m.size = Some((width, height));
                        }
                    });
                }
            }
            Ingest::VideoConfig(config) => {
                // New parameter sets (the phone turned, the app restarted its encoder): the
                // decoder follows them at the next keyframe, which carries them.
                if session.avc.as_ref() != Some(&config) {
                    session.avc = Some(config);
                }
            }
            Ingest::Video(frame) => {
                let Some(avc) = &session.avc else { continue };
                if session.wait_key && !frame.keyframe {
                    continue;
                }
                if session.video.is_none() {
                    if !frame.keyframe {
                        continue;
                    }
                    match H264Decoder::new() {
                        Ok(d) => session.video = Some(d),
                        Err(e) => {
                            set(&|s| s.notice = Some(Notice::Decoder(e.clone())));
                            session.wait_key = true;
                            continue;
                        }
                    }
                }
                let data = if frame.keyframe { [avc.annex_b(), frame.annex_b].concat() } else { frame.annex_b };
                let time = frame.pts_ms.max(0) * 10_000;
                let decoder = session.video.as_mut().expect("made above");
                match decoder.decode(&data, time) {
                    Ok(pictures) => {
                        session.wait_key = false;
                        if let Some((w, h)) = decoder.oversize.take() {
                            set(&|s| s.notice = Some(Notice::TooLarge(w, h)));
                        }
                        for picture in pictures {
                            let (w, h) = (picture.width, picture.height);
                            if !size_allowed(w, h) {
                                set(&|s| s.notice = Some(Notice::TooLarge(w, h)));
                                continue;
                            }
                            let bars = session.bars.update(w, h, &picture.rgba);
                            *shared.frame.lock().unwrap() = Some((Arc::new(picture), bars));
                            let fps = session.rate.tick(Instant::now());
                            set(&|s| {
                                if let Some(m) = &mut s.mirroring {
                                    (m.size, m.fps) = (Some((w, h)), fps);
                                    m.pictures += 1;
                                }
                            });
                        }
                    }
                    Err(e) => {
                        session.video = None;
                        session.wait_key = true;
                        set(&|s| s.notice = Some(Notice::Decoder(e.clone())));
                    }
                }
            }
            Ingest::AudioConfig(config) => {
                session.audio = match AacDecoder::new(&config) {
                    Ok(d) => Some((d, Resampler::new(config.sample_rate))),
                    Err(e) => {
                        set(&|s| s.notice = Some(Notice::Decoder(e.clone())));
                        None
                    }
                };
            }
            Ingest::Audio(frame) => {
                let Some((decoder, resampler)) = &mut session.audio else { continue };
                match decoder.decode(&frame.data) {
                    Ok(Some(pcm)) => {
                        // The decoder's own rate wins (HE-AAC decodes to twice the core rate).
                        if pcm.rate != resampler.rate {
                            *resampler = Resampler::new(pcm.rate);
                        }
                        let stereo = resampler.process(&pcm.samples, pcm.channels);
                        if let Some(input) = audio
                            && !stereo.is_empty()
                        {
                            input.deliver(stereo);
                        }
                        let first = shared.state.lock().unwrap().mirroring.as_ref().is_some_and(|m| !m.audio);
                        if first {
                            set(&|s| {
                                if let Some(m) = &mut s.mirroring {
                                    m.audio = true;
                                }
                            });
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        session.audio = None;
                        set(&|s| s.notice = Some(Notice::Decoder(e.clone())));
                    }
                }
            }
            Ingest::UnsupportedVideo(codec) => set(&|s| s.notice = Some(Notice::UnsupportedVideo(codec.clone()))),
            Ingest::UnsupportedAudio(codec) => set(&|s| s.notice = Some(Notice::UnsupportedAudio(codec.clone()))),
            Ingest::Rejected(why) => {
                let wrong_key = why.contains("wrong stream key");
                set(&|s| s.notice = Some(Notice::Rejected { wrong_key }));
            }
            Ingest::Ended(why) => {
                session = Session::default();
                *shared.frame.lock().unwrap() = None;
                if let Some(input) = audio {
                    input.silent();
                }
                set(&|s| {
                    s.mirroring = None;
                    s.notice = Some(Notice::Disconnected(why.clone()));
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adapters_are_told_apart() {
        assert_eq!(classify(6, "Remote NDIS based Internet Sharing Device"), InterfaceKind::UsbTethering);
        assert_eq!(classify(6, "Apple Mobile Device Ethernet"), InterfaceKind::UsbTethering);
        assert_eq!(classify(71, "Intel(R) Wi-Fi 6 AX201 160MHz"), InterfaceKind::WiFi);
        assert_eq!(classify(6, "Realtek PCIe GbE Family Controller"), InterfaceKind::Ethernet);
        assert_eq!(classify(6, "Hyper-V Virtual Ethernet Adapter"), InterfaceKind::Other);
        assert_eq!(classify(53, "TAP-Windows Adapter V9"), InterfaceKind::Other);
        assert!(InterfaceKind::UsbTethering < InterfaceKind::WiFi && InterfaceKind::WiFi < InterfaceKind::Ethernet, "the likeliest first");
        assert!(reachable(Ipv4Addr::new(192, 168, 1, 20)) && reachable(Ipv4Addr::new(172, 20, 10, 2)));
        assert!(!reachable(Ipv4Addr::LOCALHOST) && !reachable(Ipv4Addr::new(169, 254, 3, 4)) && !reachable(Ipv4Addr::UNSPECIFIED));
    }

    #[test]
    fn urls_and_keys() {
        let ip = Ipv4Addr::new(192, 168, 1, 20);
        assert_eq!(server_url(ip, 1935), "rtmp://192.168.1.20:1935/live");
        assert_eq!(full_url(ip, 1936, "mirror"), "rtmp://192.168.1.20:1936/live/mirror");
        let target = crate::rtmp::parse_rtmp_url(&server_url(ip, 1935), "mirror").unwrap();
        assert_eq!((target.app.as_str(), target.port), ("live", 1935), "LiVox's own client reads it as a phone app would");
        let key = random_key(6);
        assert_eq!(key.len(), 6);
        assert!(valid_key(&key) && !key.contains(['0', 'O', '1', 'l', 'I']));
        assert_ne!(random_key(12), random_key(12));
        assert!(valid_key("mirror") && valid_key("a-b_C9"));
        assert!(!valid_key("") && !valid_key("with space") && !valid_key("kunci/") && !valid_key(&"k".repeat(65)));
    }

    /// Pure colours through limited-range BT.709 come back as themselves (within a step).
    #[test]
    fn nv12_turns_into_rgba() {
        // 2×2: black, white; mid grey, and one chroma for all four (red: Y 63, U 102, V 240).
        let close = |a: [u8; 4], b: [u8; 4]| a.iter().zip(&b).all(|(x, y)| x.abs_diff(*y) <= 2);
        let y = [16u8, 235, 126, 126];
        let grey = [128u8, 128];
        let rgba = nv12_to_rgba(&y, &grey, 2, Crop { x: 0, y: 0, width: 2, height: 2 }, YuvMatrix::Bt709, false).unwrap();
        assert!(close(rgba[0..4].try_into().unwrap(), [0, 0, 0, 255]), "{:?}", &rgba[0..4]);
        assert!(close(rgba[4..8].try_into().unwrap(), [255, 255, 255, 255]), "{:?}", &rgba[4..8]);
        assert!(close(rgba[8..12].try_into().unwrap(), [128, 128, 128, 255]), "{:?}", &rgba[8..12]);
        let red = nv12_to_rgba(&[63, 63, 63, 63], &[102, 240], 2, Crop { x: 0, y: 0, width: 2, height: 2 }, YuvMatrix::Bt709, false).unwrap();
        assert!(close(red[0..4].try_into().unwrap(), [255, 0, 0, 255]), "{:?}", &red[0..4]);
        // Full range: Y is taken as it is.
        let full = nv12_to_rgba(&[0, 255, 0, 255], &grey, 2, Crop { x: 0, y: 0, width: 2, height: 2 }, YuvMatrix::Bt601, true).unwrap();
        assert_eq!(&full[0..8], &[0, 0, 0, 255, 255, 255, 255, 255]);
    }

    /// A 5 × 3 picture in 8-byte rows (the stride), cropped by one column and one row: odd sizes
    /// and padding are cut, not shown as a green edge.
    #[test]
    fn nv12_with_a_stride_and_an_odd_crop() {
        let stride = 8;
        let (w, h) = (5usize, 3usize);
        let mut y = vec![0u8; stride * 4];
        for row in 0..4 {
            for col in 0..stride {
                // Padding (columns 5..8, row 3) is bright: it must not show.
                y[row * stride + col] = if col < w && row < h { 16 + (row * w + col) as u8 * 10 } else { 235 };
            }
        }
        // Green-tinted chroma in the padding (U = V = 0 is green).
        let mut uv = vec![0u8; stride * 2];
        for row in 0..2 {
            for c in 0..3 {
                uv[row * stride + c * 2] = 128;
                uv[row * stride + c * 2 + 1] = 128;
            }
        }
        let rgba = nv12_to_rgba(&y, &uv, stride, Crop { x: 1, y: 1, width: 3, height: 2 }, YuvMatrix::Bt709, false).unwrap();
        assert_eq!(rgba.len(), 3 * 2 * 4);
        for (i, px) in rgba.chunks(4).enumerate() {
            let (row, col) = (1 + i / 3, 1 + i % 3);
            let luma = 16 + (row * w + col) as i32 * 10;
            let expected = (((luma - 16) * 76_309 + 32_768) >> 16).clamp(0, 255) as u8;
            assert_eq!(px, [expected, expected, expected, 255], "pixel ({col}, {row}) is grey, not green");
        }
        assert!(nv12_to_rgba(&y, &uv, stride, Crop { x: 4, y: 0, width: 5, height: 3 }, YuvMatrix::Bt709, false).is_none(), "past the stride");
        assert!(nv12_to_rgba(&y[..10], &uv, stride, Crop { x: 0, y: 0, width: 5, height: 3 }, YuvMatrix::Bt709, false).is_none(), "too short a plane");
        assert!(size_allowed(1080, 1920) && size_allowed(3840, 2160) && size_allowed(2160, 3840));
        assert!(!size_allowed(4096, 2160) && !size_allowed(2200, 2200) && !size_allowed(0, 10));
    }

    #[test]
    fn audio_is_resampled_to_48_khz_stereo() {
        // 48 kHz stereo passes as it is.
        let mut same = Resampler::new(48_000);
        assert_eq!(same.process(&[0.1, 0.2, 0.3, 0.4], 2), vec![0.1, 0.2, 0.3, 0.4]);
        // Mono at 48 kHz goes to both sides.
        assert_eq!(Resampler::new(48_000).process(&[0.5, -0.5], 1), vec![0.5, 0.5, -0.5, -0.5]);
        // A second of a 44.1 kHz mono sine, in blocks of 1024: 48 000 frames come out (within one),
        // both sides alike, close to the same sine at 48 kHz.
        let tone = |t: f64| (t * 1000.0 * std::f64::consts::TAU).sin() as f32 * 0.5;
        let input: Vec<f32> = (0..44_100).map(|i| tone(f64::from(i) / 44_100.0)).collect();
        let mut r = Resampler::new(44_100);
        let out: Vec<f32> = input.chunks(1024).flat_map(|block| r.process(block, 1)).collect();
        let frames = out.len() / 2;
        assert!(frames.abs_diff(48_000) <= 1, "{frames} frames");
        let mut worst = 0f32;
        for (i, f) in out.chunks(2).enumerate() {
            assert_eq!(f[0], f[1]);
            worst = worst.max((f[0] - tone(i as f64 / 48_000.0)).abs());
        }
        assert!(worst < 0.02, "linear interpolation within 2 %: {worst}");
        // 5.1 keeps its first two channels.
        assert_eq!(Resampler::new(48_000).process(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0], 6), vec![1.0, 2.0]);
        assert!(Resampler::new(44_100).process(&[], 2).is_empty());
    }

    // ---------------------------------------------------------------- black bars

    /// A `w` × `h` picture, black but for `content`, filled with a bright pattern (never black).
    fn picture(w: u32, h: u32, content: Crop) -> Vec<u8> {
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for y in content.y..content.y + content.height {
            for x in content.x..content.x + content.width {
                let i = ((y * w + x) * 4) as usize;
                rgba[i..i + 4].copy_from_slice(&[40 + (x % 200) as u8, 60 + (y % 180) as u8, 90, 255]);
            }
        }
        rgba
    }

    #[test]
    fn black_bars_are_found_in_a_portrait_and_a_landscape_picture() {
        // A 20:9 phone in Larix's 1080×1920: 864 px wide, 108 px bars left and right.
        let tall = Crop { x: 108, y: 0, width: 864, height: 1920 };
        assert_eq!(detect_black_bars(1080, 1920, &picture(1080, 1920, tall)), Some(tall));
        // The phone held upright inside a 1920×1080 landscape picture (9:16, 608 px wide).
        let upright = Crop { x: 656, y: 0, width: 608, height: 1080 };
        assert_eq!(detect_black_bars(1920, 1080, &picture(1920, 1080, upright)), Some(upright));
        // Letterbox: bars above and below, kept even (odd bars rounded inwards).
        let letterbox = picture(1920, 1080, Crop { x: 0, y: 101, width: 1920, height: 877 });
        let c = detect_black_bars(1920, 1080, &letterbox).unwrap();
        assert_eq!((c.x, c.width), (0, 1920));
        assert!(c.y >= 101 && c.y.is_multiple_of(2) && c.height.is_multiple_of(2) && c.y + c.height <= 978, "{c:?}");
        // A picture filled to its edges, and one with a 1 % dark edge (the picture's own), are left whole.
        let whole = Crop { x: 0, y: 0, width: 1080, height: 1920 };
        assert_eq!(detect_black_bars(1080, 1920, &picture(1080, 1920, whole)), None);
        assert_eq!(detect_black_bars(1080, 1920, &picture(1080, 1920, Crop { x: 10, y: 0, width: 1060, height: 1920 })), None);
        // All black, too little content, or a short buffer: nothing to tell.
        assert_eq!(detect_black_bars(1080, 1920, &vec![0u8; 1080 * 1920 * 4]), None);
        assert_eq!(detect_black_bars(1080, 1920, &picture(1080, 1920, Crop { x: 500, y: 900, width: 80, height: 100 })), None);
        assert_eq!(detect_black_bars(1080, 1920, &[0u8; 16]), None);
        // Near-black compression noise in the bars is still black.
        let mut noisy = picture(1080, 1920, tall);
        for i in (0..noisy.len()).step_by(4 * 37) {
            if noisy[i] == 0 {
                noisy[i] = BLACK_LEVEL;
            }
        }
        assert_eq!(detect_black_bars(1080, 1920, &noisy), Some(tall));
    }

    #[test]
    fn the_bar_tracker_waits_before_cutting_and_shows_more_at_once() {
        let (w, h) = (1080, 1920);
        let tall = Crop { x: 108, y: 0, width: 864, height: 1920 };
        let (bars, black, whole) = (picture(w, h, tall), vec![0u8; (w * h * 4) as usize], picture(w, h, Crop { x: 0, y: 0, width: w, height: h }));
        let mut t = BarTracker::default();
        for _ in 1..SHRINK_FRAMES {
            assert_eq!(t.update(w, h, &bars), None, "not cut before a second of the same bars");
        }
        assert_eq!(t.update(w, h, &bars), Some(tall));
        // A game's black screen (a few frames, or many): the crop stays.
        for _ in 0..(SHRINK_FRAMES * 3) {
            assert_eq!(t.update(w, h, &black), Some(tall));
        }
        // A dark scene with only one bright corner: uneven, not bars, never cut further.
        let corner = picture(w, h, Crop { x: 108, y: 0, width: 400, height: 900 });
        for _ in 0..(SHRINK_FRAMES * 2) {
            assert_eq!(t.update(w, h, &corner), Some(tall));
        }
        // The phone shows its whole screen again: the whole picture at once.
        assert_eq!(t.update(w, h, &whole), None);
        // It turns (another size): afresh, nothing cut until the new bars hold.
        let wide = picture(h, w, Crop { x: 0, y: 108, width: h, height: 864 });
        let mut t = BarTracker::default();
        for _ in 0..SHRINK_FRAMES {
            t.update(w, h, &bars);
        }
        assert_eq!(t.update(h, w, &wide), None);
        let mut last = None;
        for _ in 0..SHRINK_FRAMES {
            last = t.update(h, w, &wide);
        }
        assert_eq!(last, Some(Crop { x: 0, y: 108, width: 1920, height: 864 }));
    }

    // ---------------------------------------------------------------- Android Pro

    #[test]
    fn adb_devices_are_read() {
        let out = "* daemon not running; starting now at tcp:5037\n* daemon started successfully\nList of devices attached\n\
            R58N123ABC             device usb:1-1 product:a52qnsxx model:SM_A525F device:a52q transport_id:1\n\
            192.168.1.23:5555      device product:husky model:Pixel_8_Pro device:husky transport_id:3\n\
            adb-R58N-xyz._adb-tls-connect._tcp device product:p model:Moto_G device:g transport_id:4\n\
            0123456789ABCDEF       unauthorized usb:1-2 transport_id:2\n\
            192.168.1.40:5555      offline transport_id:5\n\
            emulator-5554          no permissions; see [http://developer.android.com/tools/device.html]\n\
            \n";
        let devices = parse_adb_devices(out);
        assert_eq!(devices.len(), 6, "{devices:#?}");
        assert_eq!(devices[0], AndroidDevice { serial: "R58N123ABC".into(), transport: Transport::Usb, status: DeviceStatus::Ready, model: Some("SM A525F".into()) });
        assert_eq!((devices[1].transport, devices[1].status, devices[1].name()), (Transport::Wifi, DeviceStatus::Ready, "Pixel 8 Pro"));
        assert_eq!(devices[2].transport, Transport::Wifi, "an Android 11+ wireless debugging connection");
        assert_eq!((devices[3].status, devices[3].name()), (DeviceStatus::Unauthorized, "0123456789ABCDEF"));
        assert_eq!((devices[4].transport, devices[4].status), (Transport::Wifi, DeviceStatus::Offline));
        assert_eq!(devices[5].status, DeviceStatus::Offline);
        assert!(parse_adb_devices("List of devices attached\n\n").is_empty());
        assert!(parse_adb_devices("error: protocol fault (couldn't read status): No error\nadb server version (41) doesn't match this client (39); killing...\n").is_empty());
    }

    #[test]
    fn the_phones_wifi_address_is_read() {
        let route = "10.155.20.0/22 dev rmnet_data1 proto kernel scope link src 10.155.21.7\n192.168.1.0/24 dev wlan0 proto kernel scope link src 192.168.1.23\n";
        assert_eq!(parse_android_ip(route).as_deref(), Some("192.168.1.23"), "Wi-Fi's, before mobile data's");
        let addr = "30: wlan0: <BROADCAST,MULTICAST,UP,LOWER_UP> mtu 1500 qdisc mq state UP group default qlen 3000\n    inet 172.20.10.4/28 brd 172.20.10.15 scope global wlan0\n       valid_lft forever preferred_lft forever\n";
        assert_eq!(parse_android_ip(addr).as_deref(), Some("172.20.10.4"));
        assert_eq!(parse_android_ip("    inet 127.0.0.1/8 scope host lo\n"), None, "never loopback");
        assert_eq!(parse_android_ip("100.64.0.0/10 dev rmnet0 scope link src 100.71.3.9\n"), None, "a carrier's address is not on the LAN");
        assert_eq!(parse_android_ip("Device not found\n"), None);
        assert_eq!(parse_android_ip("192.168.0.0/24 dev eth0 proto kernel scope link src 192.168.0.9\n").as_deref(), Some("192.168.0.9"));
    }

    #[test]
    fn addresses_and_codes_typed_for_adb() {
        assert_eq!(parse_endpoint(" 192.168.1.23:5555 ", None).map(|a| a.to_string()).as_deref(), Some("192.168.1.23:5555"));
        assert_eq!(parse_endpoint("192.168.1.23", Some(5555)).map(|a| a.to_string()).as_deref(), Some("192.168.1.23:5555"));
        assert_eq!(parse_endpoint("192.168.1.23", None), None, "pairing needs its port");
        for bad in ["", "phone.local:5555", "192.168.1.23:0", "0.0.0.0:5555", "127.0.0.1:5555", "192.168.1.23:5555 -s x", "[::1]:5555"] {
            assert_eq!(parse_endpoint(bad, Some(5555)), None, "{bad:?}");
        }
        assert!(valid_pair_code("482913"));
        assert!(!valid_pair_code("48291") && !valid_pair_code("48291a") && !valid_pair_code("4829133"));
    }

    #[test]
    fn scrcpys_command_line() {
        use crate::config::ScrcpyConfig;
        let title = scrcpy_window_title("R58N123ABC");
        let args = scrcpy_args(&ScrcpyConfig::default(), "R58N123ABC", &title);
        assert_eq!(
            args,
            ["-s", "R58N123ABC", "--window-title=LiVox Phone - R58N123ABC", "--max-size=1080", "--max-fps=60", "--video-bit-rate=12M", "--stay-awake"],
            "audio on (the default: no flag), control on with the phone kept awake"
        );
        let cfg = ScrcpyConfig { max_size: 0, max_fps: 120, bitrate_mbps: 20, audio: false, no_control: true, borderless: true, turn_screen_off: true, show_touches: true, ..ScrcpyConfig::default() };
        let args = scrcpy_args(&cfg, "192.168.1.23:5555", &title);
        for flag in ["--max-size=0", "--max-fps=120", "--video-bit-rate=20M", "--no-audio", "--no-control", "--window-borderless"] {
            assert!(args.iter().any(|a| a == flag), "{flag} in {args:?}");
        }
        for flag in ["--turn-screen-off", "--stay-awake", "--show-touches"] {
            assert!(!args.iter().any(|a| a == flag), "{flag} needs control: {args:?}");
        }
        // Only flags scrcpy 2 and later know, never one that minimizes or hides the window.
        let known = ["-s", "--window-title=", "--max-size=", "--max-fps=", "--video-bit-rate=", "--no-audio", "--no-control", "--window-borderless", "--turn-screen-off", "--stay-awake", "--show-touches"];
        let all = scrcpy_args(&ScrcpyConfig { turn_screen_off: true, show_touches: true, borderless: true, audio: false, ..ScrcpyConfig::default() }, "x", &title);
        for arg in all.iter().filter(|a| a.starts_with('-')) {
            assert!(known.iter().any(|k| arg == k || (k.ends_with('=') && arg.starts_with(k))), "{arg}");
        }
    }

    #[test]
    fn what_scrcpy_says_is_understood() {
        assert_eq!(scrcpy_problem(["INFO: scrcpy 5.1", "WARN: Audio disabled: it is not supported before Android 11"]), Some(ScrcpyProblem::NoAudio));
        assert_eq!(scrcpy_problem(["ERROR: Device is unauthorized:", "ERROR:     -->   (usb)  R58N  unauthorized"]), Some(ScrcpyProblem::Unauthorized));
        assert_eq!(scrcpy_problem(["ERROR: Could not find any ADB device"]), Some(ScrcpyProblem::NoDevice));
        assert_eq!(scrcpy_problem(["INFO: Renderer: direct3d", "INFO: Texture: 1080x2400"]), None);
    }

    // ---------------------------------------------------------------- iOS

    #[test]
    fn uxplays_command_line() {
        use crate::config::{UxPlayConfig, UxPlayResolution};
        assert_eq!(uxplay_args(&UxPlayConfig::default()), ["-n", "LiVox", "-nh", "-nohold"]);
        let cfg = UxPlayConfig { name: "Studio \"A\" %USERNAME%".into(), resolution: UxPlayResolution::P1080, nohold: false, ..UxPlayConfig::default() };
        let args = uxplay_args(&cfg);
        assert_eq!(args, ["-n", "Studio A USERNAME", "-nh", "-s", "1920x1080@60"]);
        assert_eq!(uxplay_arguments_file(&args), "-n \"Studio A USERNAME\" -nh -s 1920x1080@60");
        assert_eq!(receiver_name("   "), "LiVox");
        assert_eq!(receiver_name(&"x".repeat(80)).len(), 40);
        assert_eq!(receiver_name("Line\nbreak"), "Linebreak");
    }

    #[test]
    fn mirror_windows_are_found_by_title_and_program() {
        use crate::capture::{Source, SourceId};
        let source = |id: isize, label: &str| Source { id: SourceId::Window(id), label: label.into() };
        let sources = vec![
            Source { id: SourceId::Monitor(1), label: "Display 1 (1920×1080)".into() },
            source(2, "LiVox Phone - R58N123ABC — notepad.exe"),
            source(3, "LiVox Phone - R58N123ABC — scrcpy.exe"),
            source(4, "uxplay-windows — uxplay-windows.exe"),
            source(5, "AirPlay Video Stream (ALT+ENTER for Fullscreen) — uxplay-windows.exe"),
        ];
        // The title is the scrcpy window's own (the program is whatever it is called).
        assert_eq!(find_mirror_window(&sources[2..], MirrorWindow::Titled("LiVox Phone - R58N123ABC")), Some(SourceId::Window(3)));
        assert_eq!(find_mirror_window(&sources, MirrorWindow::Titled("LiVox Phone - other")), None);
        assert_eq!(find_mirror_window(&sources, MirrorWindow::UxPlay), Some(SourceId::Window(5)), "the video window, not the settings window");
        assert_eq!(find_mirror_window(&sources[..4], MirrorWindow::UxPlay), None);
        assert_eq!(find_mirror_window(&[source(6, "Direct3D11 renderer — uxplay.exe")], MirrorWindow::UxPlay), Some(SourceId::Window(6)));
    }

    // ---------------------------------------------------------------- downloading and finding tools

    const SCRCPY_ZIP_SHA: &str = "c605b06a5875f54dcceecc499dcee0eca0e3102ecfacf738660c12dbcbdc78d4";

    fn scrcpy_release(zip_url: &str, sums_url: &str, digest: &str) -> String {
        serde_json::json!({
            "tag_name": "v5.1",
            "assets": [
                {"name": "scrcpy-win32-v5.1.zip", "browser_download_url": "https://github.com/Genymobile/scrcpy/releases/download/v5.1/scrcpy-win32-v5.1.zip"},
                {"name": "scrcpy-win64-v5.1.zip", "browser_download_url": zip_url, "digest": digest},
                {"name": "SHA256SUMS.txt", "browser_download_url": sums_url},
            ]
        })
        .to_string()
    }

    #[test]
    fn scrcpy_is_taken_only_from_its_own_github_releases() {
        let zip = "https://github.com/Genymobile/scrcpy/releases/download/v5.1/scrcpy-win64-v5.1.zip";
        let sums = "https://github.com/Genymobile/scrcpy/releases/download/v5.1/SHA256SUMS.txt";
        let release = parse_scrcpy_release(&scrcpy_release(zip, sums, &format!("sha256:{SCRCPY_ZIP_SHA}"))).unwrap();
        assert_eq!(release, ToolRelease { version: "5.1".into(), zip_name: "scrcpy-win64-v5.1.zip".into(), zip_url: zip.into(), sums_url: sums.into(), digest: Some(SCRCPY_ZIP_SHA.into()) });
        assert_eq!(parse_scrcpy_release(&scrcpy_release(zip, sums, "")).unwrap().digest, None, "the digest is optional");
        for (zip_url, sums_url) in [
            ("https://example.com/scrcpy-win64-v5.1.zip", sums),
            ("http://github.com/Genymobile/scrcpy/releases/download/v5.1/scrcpy-win64-v5.1.zip", sums),
            ("https://github.com/someone/scrcpy/releases/download/v5.1/scrcpy-win64-v5.1.zip", sums),
            ("https://github.com/Genymobile/scrcpy/releases/download/v5.0/scrcpy-win64-v5.1.zip", sums),
            ("https://github.com/Genymobile/scrcpy/releases/download/v5.1/../../evil/scrcpy-win64-v5.1.zip", sums),
            (zip, "https://example.com/SHA256SUMS.txt"),
        ] {
            assert_eq!(parse_scrcpy_release(&scrcpy_release(zip_url, sums_url, "")), None, "{zip_url} {sums_url}");
        }
        assert_eq!(parse_scrcpy_release(r#"{"message": "API rate limit exceeded"}"#), None);
        assert_eq!(parse_scrcpy_release(&scrcpy_release(zip, sums, "").replace("\"tag_name\":\"v5.1\"", "\"tag_name\":\"v5.1;rm\"")), None, "a strange tag");
    }

    #[test]
    fn the_zip_is_checked_against_sha256sums() {
        let sums = format!(
            "7adb82c9634e015df3b34d7eef44a2a0fde4cd2a5d302a886e438e47f15c1739  scrcpy-server-v5.1\n\
             cc2a110e7caa93f32aa2c9a0cc2d5e8158fabfb07e30e38a276f04839986b641  scrcpy-win32-v5.1.zip\n\
             {}  scrcpy-win64-v5.1.zip\n",
            SCRCPY_ZIP_SHA.to_uppercase()
        );
        assert_eq!(sha256_from_sums(&sums, "scrcpy-win64-v5.1.zip").as_deref(), Some(SCRCPY_ZIP_SHA));
        assert_eq!(sha256_from_sums(&format!("{SCRCPY_ZIP_SHA} *scrcpy-win64-v5.1.zip"), "scrcpy-win64-v5.1.zip").as_deref(), Some(SCRCPY_ZIP_SHA), "binary mode");
        assert_eq!(sha256_from_sums(&sums, "scrcpy-win64-v5.0.zip"), None);
        assert_eq!(sha256_from_sums("abc123  scrcpy-win64-v5.1.zip", "scrcpy-win64-v5.1.zip"), None, "not a SHA-256");
        assert_eq!(hex(&[0x00, 0xab, 0x10]), "00ab10");
    }

    #[test]
    fn a_zip_slip_is_refused() {
        let names = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let good = names(&["scrcpy-win64-v5.1/", "scrcpy-win64-v5.1/scrcpy.exe", "scrcpy-win64-v5.1/adb.exe", "scrcpy-win64-v5.1/SDL3.dll"]);
        assert_eq!(scrcpy_archive_root(&good).as_deref(), Some("scrcpy-win64-v5.1"));
        assert_eq!(scrcpy_archive_root(&names(&["scrcpy.exe", "adb.exe"])).as_deref(), Some(""), "at the top");
        for evil in ["../evil.exe", "scrcpy-win64-v5.1/../../evil.dll", "/etc/passwd", "C:\\Windows\\evil.dll", "scrcpy-win64-v5.1\\..\\evil.dll", "scrcpy.exe:stream", "a\0b"] {
            assert!(!safe_archive_entry(evil), "{evil:?}");
            let mut list = good.clone();
            list.push(evil.to_owned());
            assert_eq!(scrcpy_archive_root(&list), None, "{evil:?} spoils the whole archive");
        }
        assert_eq!(scrcpy_archive_root(&names(&["scrcpy-win64-v5.1/scrcpy.exe"])), None, "no adb");
        assert_eq!(scrcpy_archive_root(&names(&["a/b/scrcpy.exe", "a/b/adb.exe"])), None, "too deep");
        assert_eq!(scrcpy_archive_root(&[]), None);
    }

    #[test]
    fn tools_are_looked_for_in_order() {
        use std::path::{Path, PathBuf};
        let path = std::env::join_paths([Path::new("p1"), Path::new("p2")]).unwrap();
        let list = tool_candidates(&["uxplay.exe", "uxplay-windows.exe"], Some(Path::new("custom/uxplay.exe")), Some(Path::new("tools")), Some(&path), &[PathBuf::from("pf/uxplay-windows")]);
        let expected: Vec<PathBuf> = [
            PathBuf::from("custom/uxplay.exe"),
            Path::new("tools").join("uxplay.exe"),
            Path::new("tools").join("uxplay-windows.exe"),
            Path::new("p1").join("uxplay.exe"),
            Path::new("p1").join("uxplay-windows.exe"),
            Path::new("p2").join("uxplay.exe"),
            Path::new("p2").join("uxplay-windows.exe"),
            Path::new("pf/uxplay-windows").join("uxplay.exe"),
            Path::new("pf/uxplay-windows").join("uxplay-windows.exe"),
        ]
        .into();
        assert_eq!(list, expected);
        let dir = std::env::temp_dir().join(format!("livox-tools-{}", std::process::id()));
        for name in ["UxPlay-1.70", "uxplay-1.72", "Other"] {
            std::fs::create_dir_all(dir.join(name)).unwrap();
        }
        std::fs::write(dir.join("UxPlay-file"), b"").unwrap();
        let found = folders_starting_with(&dir, "UxPlay");
        assert_eq!(found, [dir.join("uxplay-1.72"), dir.join("UxPlay-1.70")], "folders only, case ignored, newest first");
        assert!(folders_starting_with(&dir.join("missing"), "UxPlay").is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Without a decoder behind it, the receiver still reports a phone that connects and leaves.
    #[test]
    fn the_receiver_reports_a_phone_that_comes_and_goes() {
        use crate::rtmp::{StreamClient, StreamConnectionState, StreamMeta, parse_rtmp_url};
        let receiver = PhoneMirrorReceiver::start("127.0.0.1:0".parse().unwrap(), "mirror", None, None).unwrap();
        let url = server_url(Ipv4Addr::LOCALHOST, receiver.addr.port());
        let meta = StreamMeta { width: 1080, height: 1920, fps: 30, video_kbps: 4000, audio_kbps: 128, has_audio: false };
        let (client, _sink) = StreamClient::start(parse_rtmp_url(&url, "mirror").unwrap(), meta, false, None);
        let deadline = Instant::now() + Duration::from_secs(10);
        while receiver.state().mirroring.is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(client.status().state, StreamConnectionState::Live);
        let m = receiver.state().mirroring.expect("connected");
        assert!(m.peer.is_loopback());
        client.stop();
        while receiver.state().mirroring.is_some() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let state = receiver.state();
        assert_eq!((state.mirroring, state.notice), (None, Some(Notice::Disconnected(None))));
        assert!(receiver.frame().is_none());
    }
}
