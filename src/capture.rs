//! Capture sources, recording settings and picture helpers shared by every platform. The
//! capture session itself is platform code (`platform::capture`).

use std::time::{Duration, Instant};

use crate::camera::Place;
use crate::config::{EncoderPreference, Quality, Region, Resolution, VideoCodec};
use crate::i18n::tr;

pub use crate::platform::capture::{Session, list_audio_apps, list_sources};
#[cfg(windows)]
pub use crate::platform::capture::default_canvas;
#[cfg(windows)]
pub use crate::platform::capture::window_open;
#[cfg(target_os = "linux")]
pub use crate::platform::capture::forget_choice;

/// Asks for a repaint, for a new picture to show. Pictures only come when the canvas changed and
/// the window is shown (see `Shared::preview_hidden`), so a still screen costs nothing.
pub fn repaint_for_picture(ctx: &eframe::egui::Context) {
    // At once: a repaint asked for 1 ms later waits for the next timer tick, up to 15.6 ms on
    // Windows, which made the preview uneven.
    ctx.request_repaint();
}

/// The part of a `size` source that is recorded or captured: all of it without a region. A region
/// that no longer fits the source (a window made smaller) is an error: recording the whole
/// source instead would show what the region was drawn to leave out.
#[cfg_attr(windows, allow(dead_code))]
pub fn recorded_area(region: Option<Region>, size: (u32, u32)) -> Result<Option<Region>, String> {
    match region {
        None => Ok(None),
        Some(region) => region
            .fit(size)
            .map(Some)
            .ok_or_else(|| tr!("la región ya no cabe en la fuente; selecciónala de nuevo", "the region no longer fits the source; select it again").to_owned()),
    }
}

/// Preview width until the UI reports how wide the preview is drawn.
pub(crate) const PREVIEW_DEFAULT_WIDTH: usize = 640;

/// When the next preview picture is due if the frame captured `now` makes one, or `None` if it
/// does not, with frames captured `fps` times a second and the last picture due at `next`. A frame
/// up to half a capture frame early counts: frames come a little early or late, and a preview at
/// the capture rate would otherwise skip about every other one. The schedule advances on the
/// preview's own clock, so late frames do not lower its rate; after a whole interval without a
/// picture it starts again from `now` instead of catching up.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn next_preview_deadline(
    now: Instant,
    next: Option<Instant>,
    interval: Duration,
    fps: u32,
) -> Option<Instant> {
    let due = next.unwrap_or(now);
    if now + Duration::from_secs_f64(0.5 / f64::from(fps.max(1))) < due {
        return None;
    }
    let following = due + interval;
    Some(if following > now { following } else { now + interval })
}

// Windows lists displays and windows itself; on Linux the portal picks them.
#[cfg_attr(target_os = "linux", allow(dead_code))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SourceId {
    Monitor(isize),
    Window(isize),
    /// Chosen by the user in the ScreenCast portal's dialog.
    #[cfg(target_os = "linux")]
    Portal,
}

#[derive(Clone, Debug)]
pub struct Source {
    pub id: SourceId,
    pub label: String,
}

/// An application whose audio can be captured on its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioApp {
    pub pid: u32,
    /// Executable name, e.g. "Spotify.exe": what the settings remember.
    pub exe: String,
    pub title: String,
}

/// What makes the video: the codec, the encoder and the graphics card (Windows; the Linux
/// encoder makes H.264 with GStreamer's choice of encoder).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub struct VideoChoice {
    pub codec: VideoCodec,
    pub encoder: EncoderPreference,
    /// The adapter LUID the canvas is drawn and encoded on; `None` is the captured screen's.
    pub adapter: Option<u64>,
}

#[derive(Clone)]
pub struct RecordConfig {
    pub quality: Quality,
    pub resolution: Resolution,
    /// Stretch a source narrower than 16:9 to the 16:9 frame at its height. (On Windows the
    /// composition says so, as it says where the region and the webcam are.)
    #[cfg_attr(windows, allow(dead_code))]
    pub stretch_16_9: bool,
    pub audio: bool,
    /// Audio tracks recorded (1 to 4; the Linux encoder records Track 1 only).
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub audio_tracks: usize,
    #[cfg_attr(windows, allow(dead_code))]
    pub region: Option<Region>,
    #[cfg_attr(windows, allow(dead_code))]
    pub overlay: Option<Place>,
    pub bitrate_override: Option<u32>,
    pub cbr: bool,
    pub keyframe_secs: u32,
    pub audio_bitrate: u32,
    /// Codec, encoder and graphics card.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub video: VideoChoice,
}

impl RecordConfig {
    /// The video bitrate the encoder is set to for an `output`-sized recording at `fps`. (The
    /// Linux encoder takes the quality's bitrate only.)
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub fn video_bitrate(&self, output: (u32, u32), fps: u32) -> u32 {
        self.bitrate_override.unwrap_or_else(|| self.quality.bitrate(output.0, output.1, fps))
    }
}

/// The encoder settings a running session was started with: what a stream joining it really
/// sends, whichever output started it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncodingProfile {
    pub quality: Quality,
    pub bitrate_override: Option<u32>,
    pub cbr: bool,
    pub keyframe_secs: u32,
    pub audio_bitrate: u32,
    pub fps: u32,
    /// The video codec (H.264 whenever a stream may join).
    pub codec: VideoCodec,
    /// Made from the stream settings (for a stream, or with "use the stream settings for
    /// recordings"), so a stream can always join it.
    pub stream_settings: bool,
}

impl EncodingProfile {
    pub fn new(rec: &RecordConfig, fps: u32, stream_settings: bool) -> Self {
        Self {
            quality: rec.quality,
            bitrate_override: rec.bitrate_override,
            cbr: rec.cbr,
            keyframe_secs: rec.keyframe_secs,
            audio_bitrate: rec.audio_bitrate,
            fps,
            // The Linux encoder makes H.264 only.
            codec: if cfg!(windows) { rec.video.codec } else { VideoCodec::H264 },
            stream_settings,
        }
    }

    /// The video bitrate, in bits a second, for an `output`-sized picture. The Linux encoder
    /// always encodes at the recording quality's bitrate.
    pub fn video_bitrate(&self, output: (u32, u32)) -> u32 {
        let bitrate = if cfg!(windows) { self.bitrate_override } else { None };
        bitrate.unwrap_or_else(|| self.quality.bitrate(output.0, output.1, self.fps))
    }
}

pub struct PreviewFrame {
    pub size: [usize; 2],
    pub rgba: Vec<u8>,
    pub seq: u64,
}

/// How big the canvas a session draws on is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub enum CanvasSetup {
    /// The source's size, region or 16:9 widening, known from its first picture (and scaled by
    /// the output resolution), as before scenes.
    FromSource,
    /// This size, from the start; `scale` says whether the output resolution scales it (not a
    /// vertical canvas, which is its own resolution).
    Fixed { size: (u32, u32), scale: bool },
}

/// The vertical (9:16) canvas drawn beside the main one, from the same capture: its size and
/// what is drawn on it.
#[derive(Clone)]
// Made by the app from Task 4 (`sync_vertical`) on.
#[allow(dead_code)]
pub struct VerticalSetup {
    pub size: (u32, u32),
    pub composition: crate::scene::Composition,
}

pub struct SessionOptions {
    /// The screen or window captured; none for a scene without one.
    pub source: Option<SourceId>,
    pub fps: u32,
    pub cursor: bool,
    /// Preview updates per second; 0 disables the preview.
    pub preview_fps: u32,
    pub record: Option<RecordConfig>,
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub canvas: CanvasSetup,
    /// What is drawn on the canvas (Windows; the Linux recording shows the capture and webcam).
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub composition: crate::scene::Composition,
}

/// Area-average downscale of BGRA rows (`pitch` bytes apart) to `size` opaque RGBA. Every
/// source pixel counts, so text stays legible; picking one pixel per block did not. This runs
/// for every preview picture, so the rows of each output row are first added up as plain
/// numbers (which the compiler vectorizes), and only then grouped into output columns.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn downscale(bgra: &[u8], (w, h): (usize, usize), pitch: usize, size: (usize, usize)) -> Vec<u8> {
    let (pw, ph) = size;
    // Source column x belongs to output column x * pw / w; `starts[c]..starts[c + 1]` are
    // the source columns of output column c (empty when the preview is wider than the source).
    let starts: Vec<usize> = (0..=pw).map(|c| (c * w).div_ceil(pw)).collect();
    let mut rows = vec![0u32; w * 4];
    let mut rgba = Vec::with_capacity(pw * ph * 4);
    for y in 0..ph {
        let (top, bottom) = (y * h / ph, ((y + 1) * h / ph).max(y * h / ph + 1));
        rows.fill(0);
        for sy in top..bottom {
            for (sum, &v) in rows.iter_mut().zip(&bgra[sy * pitch..sy * pitch + w * 4]) {
                *sum += v as u32;
            }
        }
        for span in starts.windows(2) {
            let mut bgr = [0u32; 3];
            for px in rows[span[0] * 4..span[1] * 4].as_chunks::<4>().0 {
                bgr = [bgr[0] + px[0], bgr[1] + px[1], bgr[2] + px[2]];
            }
            let n = (((bottom - top) * (span[1] - span[0])) as u32).max(1);
            rgba.extend_from_slice(&[(bgr[2] / n) as u8, (bgr[1] / n) as u8, (bgr[0] / n) as u8, 255]);
        }
    }
    rgba
}

/// Converts BGRA rows (`pitch` bytes apart) into tightly packed opaque RGBA.
pub(crate) fn bgra_to_rgba(bgra: &[u8], width: usize, height: usize, pitch: usize) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(width * height * 4);
    for row in bgra.chunks(pitch).take(height) {
        for px in row[..width * 4].as_chunks::<4>().0 {
            rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
        }
    }
    rgba
}

/// Cuts `region` out of a packed RGBA image that is `width` pixels wide.
#[cfg_attr(windows, allow(dead_code))]
pub fn crop_rgba(rgba: &[u8], width: u32, region: Region) -> Vec<u8> {
    let (x, w) = (region.x as usize * 4, region.width as usize * 4);
    let rows = rgba.chunks(width as usize * 4).skip(region.y as usize).take(region.height as usize);
    rows.flat_map(|row| &row[x..x + w]).copied().collect()
}

/// Writes an RGBA image as PNG.
pub fn write_png(path: &std::path::Path, width: u32, height: u32, rgba: &[u8]) -> Result<(), String> {
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(rgba).map_err(|e| e.to_string())?;
    writer.finish().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_preview_picture_is_due_half_a_capture_frame_early() {
        let ms = Duration::from_millis;
        let fps30 = Duration::from_secs_f64(1.0 / 30.0);
        let start = Instant::now();
        // Whether a frame `since` the last picture makes the next one.
        let preview_is_due = |since, interval, fps| next_preview_deadline(start + since, Some(start + interval), interval, fps).is_some();
        // A preview at the capture rate: a frame 3 ms early still counts.
        assert!(preview_is_due(ms(30), fps30, 30));
        // A 60 fps recording with a 30 fps preview: the next frame (16.7 ms) is not due, the one
        // after it is, even a little early.
        assert!(!preview_is_due(ms(17), fps30, 60));
        assert!(preview_is_due(ms(32), fps30, 60));
        // The default 5 a second at 60.
        assert!(!preview_is_due(ms(183), Duration::from_millis(200), 60));
        assert!(preview_is_due(ms(196), Duration::from_millis(200), 60));
    }

    #[test]
    fn a_late_frame_does_not_push_the_preview_clock_back() {
        let start = Instant::now();
        let interval = Duration::from_secs_f64(1.0 / 30.0);
        let mut next = None;
        let mut shown = Vec::new();
        for ms in (0..=198).step_by(22) {
            if let Some(deadline) = next_preview_deadline(start + Duration::from_millis(ms), next, interval, 60) {
                next = Some(deadline);
                shown.push(ms);
            }
        }
        assert_eq!(shown, [0, 44, 66, 110, 132, 176, 198]);
    }

    #[test]
    fn a_preview_resuming_after_a_stall_does_not_try_to_catch_up() {
        let start = Instant::now();
        let interval = Duration::from_millis(200);
        let next = next_preview_deadline(start, None, interval, 60);
        let resumed = start + Duration::from_secs(2);
        let next = next_preview_deadline(resumed, next, interval, 60);
        assert_eq!(next, Some(resumed + interval));
        assert_eq!(next_preview_deadline(resumed + Duration::from_millis(17), next, interval, 60), None);
    }

    #[test]
    fn a_region_that_no_longer_fits_is_refused_not_dropped() {
        let region = Region { x: 800, y: 100, width: 400, height: 300 };
        assert_eq!(recorded_area(None, (1920, 1080)), Ok(None));
        assert_eq!(recorded_area(Some(region), (1920, 1080)), Ok(Some(region)));
        // The window was made narrower than where the region starts: the whole window was
        // recorded, what the region was drawn to leave out included.
        assert!(recorded_area(Some(region), (640, 1080)).is_err());
    }

    #[test]
    fn bgra_rows_with_padding_become_packed_rgba() {
        // 2×2 image, rows padded to 12 bytes.
        let bgra = [1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 0, 9, 10, 11, 12, 13, 14, 15, 16, 0, 0, 0, 0];
        assert_eq!(
            bgra_to_rgba(&bgra, 2, 2, 12),
            [3, 2, 1, 255, 7, 6, 5, 255, 11, 10, 9, 255, 15, 14, 13, 255]
        );
    }

    #[test]
    fn preview_downscale_averages_every_pixel() {
        // 4×2 BGRA, rows padded to 20 bytes: left half black/white columns, right half grey.
        let mut bgra = Vec::new();
        for _ in 0..2 {
            bgra.extend_from_slice(&[0, 0, 0, 255, 255, 255, 255, 255, 100, 100, 100, 255, 100, 100, 100, 255, 9, 9, 9, 9]);
        }
        // Half size: each output pixel is the mean of a 2×2 block.
        assert_eq!(downscale(&bgra, (4, 2), 20, (2, 1)), [127, 127, 127, 255, 100, 100, 100, 255]);
        // Same size: a plain BGRA to RGBA copy.
        let same = downscale(&bgra, (4, 2), 20, (4, 2));
        assert_eq!(same, bgra_to_rgba(&bgra, 4, 2, 20));
    }

    /// The straightforward version `downscale` must match: each source pixel added to its
    /// output column one by one.
    fn reference_downscale(bgra: &[u8], (w, h): (usize, usize), pitch: usize, size: (usize, usize)) -> Vec<u8> {
        let (pw, ph) = size;
        let column: Vec<usize> = (0..w).map(|x| x * pw / w).collect();
        let mut sums = vec![0u32; pw * 3];
        let mut counts = vec![0u32; pw];
        let mut rgba = Vec::with_capacity(pw * ph * 4);
        for y in 0..ph {
            let (top, bottom) = (y * h / ph, ((y + 1) * h / ph).max(y * h / ph + 1));
            sums.fill(0);
            counts.fill(0);
            for sy in top..bottom {
                let row = &bgra[sy * pitch..sy * pitch + w * 4];
                for (&c, &[b, g, r, _]) in column.iter().zip(row.as_chunks::<4>().0) {
                    sums[c * 3] += r as u32;
                    sums[c * 3 + 1] += g as u32;
                    sums[c * 3 + 2] += b as u32;
                    counts[c] += 1;
                }
            }
            for (rgb, &n) in sums.as_chunks::<3>().0.iter().zip(&counts) {
                let n = n.max(1);
                rgba.extend_from_slice(&[(rgb[0] / n) as u8, (rgb[1] / n) as u8, (rgb[2] / n) as u8, 255]);
            }
        }
        rgba
    }

    #[test]
    fn preview_downscale_matches_the_straightforward_average() {
        // Odd sizes and ratios, padded rows, varied pixel values.
        let (w, h, pitch) = (37, 23, 37 * 4 + 12);
        let bgra: Vec<u8> = (0..pitch * h).map(|i| (i * 7 % 251) as u8).collect();
        for size in [(37, 23), (36, 22), (20, 11), (13, 8), (5, 3), (1, 1)] {
            assert_eq!(downscale(&bgra, (w, h), pitch, size), reference_downscale(&bgra, (w, h), pitch, size), "{size:?}");
        }
    }

    #[test]
    #[ignore = "timing, run by hand: cargo test --release preview_downscale_speed -- --ignored --nocapture"]
    fn preview_downscale_speed() {
        let (w, h) = (1920, 1080);
        let bgra: Vec<u8> = (0..w * h * 4).map(|i| (i * 7 % 251) as u8).collect();
        for (name, f) in [("new", downscale as fn(&[u8], (usize, usize), usize, (usize, usize)) -> Vec<u8>), ("reference", reference_downscale)] {
            let start = Instant::now();
            for _ in 0..50 {
                std::hint::black_box(f(&bgra, (w, h), w * 4, (868, 488)));
            }
            println!("{name}: {:.2} ms", start.elapsed().as_secs_f64() * 1e3 / 50.0);
        }
    }

    #[test]
    fn crop_keeps_only_the_region() {
        // 3×2 image whose pixels are numbered 0..6 in the red channel.
        let rgba: Vec<u8> = (0..6).flat_map(|i| [i, 0, 0, 255]).collect();
        let region = Region { x: 1, y: 0, width: 2, height: 2 };
        assert_eq!(crop_rgba(&rgba, 3, region), [1, 0, 0, 255, 2, 0, 0, 255, 4, 0, 0, 255, 5, 0, 0, 255]);
    }

    #[test]
    fn png_round_trips() {
        let path = std::env::temp_dir().join(format!("livox-test-{}.png", std::process::id()));
        let rgba = [255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255];
        write_png(&path, 2, 2, &rgba).unwrap();
        let decoder = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(&path).unwrap()));
        let mut reader = decoder.read_info().unwrap();
        let mut out = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut out).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!((info.width, info.height), (2, 2));
        assert_eq!(out, rgba);
    }
}
