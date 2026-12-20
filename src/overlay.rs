//! The pictures of image and text layers: PNG files read with the `png` crate, JPEG, WebP and BMP
//! with the `image` crate's decoders (all within limits, so a broken or huge file cannot take all
//! the memory), texts drawn with GDI on Windows, and text files read again whenever they change.
//! Each picture is made once and kept until what it shows changes; the compositor uploads it to
//! the GPU once.

use std::collections::HashMap;
use std::io::{BufRead, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use crate::i18n::tr;
use crate::scene::{LayerKind, REFERENCE_HEIGHT, SceneItem, TextItem, TextSource};

/// Larger pictures are refused: 8192 on a side, and no more pixels than an 8K screen has.
pub const MAX_IMAGE_SIDE: u32 = 8192;
pub const MAX_IMAGE_PIXELS: u64 = 7680 * 4320;
/// How often a text file is looked at for changes.
pub const TEXT_FILE_POLL: Duration = Duration::from_millis(750);
/// Only the start of a longer text file is shown.
pub const MAX_TEXT_FILE: u64 = 64 * 1024;
/// Text pictures are cut at this size.
const MAX_TEXT_SIDE: u32 = 4096;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// A picture in straight-alpha RGBA. Each one made has an id of its own, by which the
/// compositor knows whether it has it on the GPU already.
pub struct Bitmap {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub id: u64,
}

impl Bitmap {
    pub fn new(width: u32, height: u32, rgba: Vec<u8>) -> Self {
        debug_assert_eq!(rgba.len(), width as usize * height as usize * 4);
        Self { width, height, rgba, id: NEXT_ID.fetch_add(1, Ordering::Relaxed) }
    }

    /// One colour all over.
    #[cfg(test)]
    pub fn solid(width: u32, height: u32, rgba: [u8; 4]) -> Self {
        Self::new(width, height, rgba.repeat(width as usize * height as usize))
    }

    #[cfg(test)]
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let at = (y as usize * self.width as usize + x as usize) * 4;
        [self.rgba[at], self.rgba[at + 1], self.rgba[at + 2], self.rgba[at + 3]]
    }
}

impl PartialEq for Bitmap {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl std::fmt::Debug for Bitmap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Bitmap #{} {}×{}", self.id, self.width, self.height)
    }
}

/// What the image layer's file dialog offers; any of these is read by its content, whatever it is
/// called.
pub const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp", "bmp"];

/// Reads a PNG, JPEG, WebP or BMP file (transparency kept), known by its first bytes rather than
/// by its name: a JPEG called `.png`, or `.JPG`, is read all the same.
pub fn load_image(path: &Path) -> Result<Bitmap, String> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    decode_image(std::io::BufReader::new(file))
}

/// The formats an image layer reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    Jpeg,
    WebP,
    Bmp,
}

/// The format of a picture from its first bytes (its "magic number").
pub fn sniff_format(head: &[u8]) -> Option<ImageFormat> {
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(ImageFormat::Png)
    } else if head.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(ImageFormat::Jpeg)
    } else if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        Some(ImageFormat::WebP)
    } else if head.starts_with(b"BM") {
        Some(ImageFormat::Bmp)
    } else {
        None
    }
}

/// Whether a picture of this size may be decoded: asked before any pixel memory is taken.
fn check_size(width: u32, height: u32) -> Result<(), String> {
    if width == 0 || height == 0 || width > MAX_IMAGE_SIDE || height > MAX_IMAGE_SIDE || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return Err(tr!("la imagen es demasiado grande ({}×{})", "the image is too large ({}×{})", width, height));
    }
    Ok(())
}

/// Decodes a PNG, JPEG, WebP or BMP into straight-alpha RGBA, known by its first bytes. Its size is
/// checked from its header before any pixel memory is taken; a JPEG is turned as its EXIF
/// orientation says.
pub fn decode_image(mut reader: impl BufRead + Seek) -> Result<Bitmap, String> {
    let start = reader.stream_position().map_err(|e| e.to_string())?;
    let mut head = [0u8; 16];
    let mut read = 0;
    while read < head.len() {
        match reader.read(&mut head[read..]) {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    reader.seek(std::io::SeekFrom::Start(start)).map_err(|e| e.to_string())?;
    let format = sniff_format(&head[..read]).ok_or_else(|| tr!("formato de imagen no admitido", "unsupported image format").to_owned())?;
    let image_format = match format {
        ImageFormat::Png => return decode_png(reader),
        ImageFormat::Jpeg => image::ImageFormat::Jpeg,
        ImageFormat::WebP => image::ImageFormat::WebP,
        ImageFormat::Bmp => image::ImageFormat::Bmp,
    };
    decode_with_image_crate(reader, image_format)
}

/// JPEG, WebP and BMP, through the `image` crate's decoders, within the same limits as a PNG.
fn decode_with_image_crate(reader: impl BufRead + Seek, format: image::ImageFormat) -> Result<Bitmap, String> {
    use image::ImageDecoder;
    let invalid = |e: image::ImageError| tr!("no es una imagen válida: {}", "not a valid image: {}", e);
    // The size is checked below, with the same words as for a PNG; this caps what a decoder may
    // take besides.
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(512 << 20);
    let mut reader = image::ImageReader::with_format(reader, format);
    reader.limits(limits);
    // Only the header is read here: the size is known, and checked, before the pixels.
    let mut decoder = reader.into_decoder().map_err(invalid)?;
    let (width, height) = decoder.dimensions();
    check_size(width, height)?;
    let orientation = decoder.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut picture = image::DynamicImage::from_decoder(decoder).map_err(invalid)?;
    picture.apply_orientation(orientation);
    // Grey, RGB, RGBA (and CMYK/YCbCr, which the JPEG decoder gives as RGB) all become RGBA.
    let rgba = picture.into_rgba8();
    let (width, height) = rgba.dimensions();
    check_size(width, height)?;
    Ok(Bitmap::new(width, height, rgba.into_raw()))
}

/// Decodes a PNG into RGBA, whatever its colour type and depth. Its size is checked before any
/// pixel memory is taken.
pub fn decode_png(reader: impl BufRead + Seek) -> Result<Bitmap, String> {
    let not_png = |e: png::DecodingError| tr!("no es una imagen válida: {}", "not a valid image: {}", e);
    let mut decoder = png::Decoder::new_with_limits(reader, png::Limits { bytes: 512 << 20 });
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().map_err(not_png)?;
    let (width, height) = (reader.info().width, reader.info().height);
    check_size(width, height)?;
    let mut buf = vec![0; reader.output_buffer_size().ok_or_else(|| tr!("la imagen es demasiado grande ({}×{})", "the image is too large ({}×{})", width, height))?];
    let info = reader.next_frame(&mut buf).map_err(not_png)?;
    let data = &buf[..info.buffer_size()];
    let pixels = width as usize * height as usize;
    let rgba: Vec<u8> = match info.color_type {
        png::ColorType::Rgba => data[..pixels * 4].to_vec(),
        png::ColorType::Rgb => data.as_chunks::<3>().0.iter().take(pixels).flat_map(|&[r, g, b]| [r, g, b, 255]).collect(),
        png::ColorType::GrayscaleAlpha => data.as_chunks::<2>().0.iter().take(pixels).flat_map(|&[l, a]| [l, l, l, a]).collect(),
        png::ColorType::Grayscale => data.iter().take(pixels).flat_map(|&l| [l, l, l, 255]).collect(),
        png::ColorType::Indexed => return Err(tr!("formato de imagen no admitido", "unsupported image format").into()),
    };
    if rgba.len() != pixels * 4 {
        return Err(tr!("formato de imagen no admitido", "unsupported image format").into());
    }
    Ok(Bitmap::new(width, height, rgba))
}

/// A text file shown by a text layer, read again when it changes (looked at every
/// `TEXT_FILE_POLL`).
pub struct TextFile {
    path: PathBuf,
    checked: Option<Instant>,
    /// When it was last written and how long it was, as last read.
    stamp: Option<(SystemTime, u64)>,
    pub text: String,
    pub error: Option<String>,
    /// Counts the changes read, for the picture to be made again.
    pub generation: u64,
}

impl TextFile {
    pub fn new(path: PathBuf) -> Self {
        Self { path, checked: None, stamp: None, text: String::new(), error: None, generation: 0 }
    }

    /// Looks at the file if it is time to; true if what it says changed.
    pub fn poll(&mut self, now: Instant) -> bool {
        if self.checked.is_some_and(|at| now.duration_since(at) < TEXT_FILE_POLL) {
            return false;
        }
        self.checked = Some(now);
        let stamp = std::fs::metadata(&self.path).and_then(|m| Ok((m.modified()?, m.len())));
        let (text, error) = match stamp {
            Ok(stamp) if Some(stamp) == self.stamp => return false,
            Ok(stamp) => {
                self.stamp = Some(stamp);
                match read_text_file(&self.path) {
                    Ok(text) => (text, None),
                    Err(e) => (String::new(), Some(e)),
                }
            }
            Err(e) => {
                self.stamp = None;
                (String::new(), Some(e.to_string()))
            }
        };
        if text == self.text && error == self.error {
            return false;
        }
        (self.text, self.error) = (text, error);
        self.generation += 1;
        true
    }
}

/// The start of a text file: UTF-8 (with or without a BOM), or UTF-16 with its BOM, as Notepad
/// saves them.
pub fn read_text_file(path: &Path) -> Result<String, String> {
    let mut bytes = Vec::new();
    std::fs::File::open(path).and_then(|f| f.take(MAX_TEXT_FILE).read_to_end(&mut bytes)).map_err(|e| e.to_string())?;
    Ok(decode_text(&bytes))
}

fn decode_text(bytes: &[u8]) -> String {
    let utf16 = |le: bool, rest: &[u8]| {
        let units: Vec<u16> = rest.as_chunks::<2>().0.iter().map(|&[a, b]| if le { u16::from_le_bytes([a, b]) } else { u16::from_be_bytes([a, b]) }).collect();
        String::from_utf16_lossy(&units)
    };
    let text = match bytes {
        [0xFF, 0xFE, rest @ ..] => utf16(true, rest),
        [0xFE, 0xFF, rest @ ..] => utf16(false, rest),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    };
    text.replace("\r\n", "\n").trim_end_matches(['\n', '\r']).to_owned()
}

/// A text layer's look, in pixels of the canvas it is drawn on.
#[derive(Clone, Debug, PartialEq)]
pub struct TextLook {
    pub size: f32,
    /// The face GDI is asked for (`fonts::face_name`: Segoe UI when none is named).
    pub font_family: String,
    pub bold: bool,
    pub italic: bool,
    pub color: [u8; 4],
    pub outline: f32,
    pub outline_color: [u8; 4],
    pub shadow: bool,
    pub background: Option<[u8; 4]>,
    pub padding: f32,
    pub align: crate::scene::TextAlign,
}

impl TextLook {
    /// The look of `item` on a canvas `canvas_height` pixels high.
    pub fn of(item: &TextItem, canvas_height: u32) -> Self {
        let k = canvas_height as f32 / REFERENCE_HEIGHT;
        Self {
            size: (item.font_size * k).clamp(6.0, 512.0),
            font_family: crate::fonts::face_name(&item.font_family),
            bold: item.bold,
            italic: item.italic,
            color: item.color,
            outline: (item.outline * k).clamp(0.0, 12.0),
            outline_color: item.outline_color,
            shadow: item.shadow,
            background: item.background,
            padding: (item.padding * k).clamp(0.0, 200.0),
            align: item.align,
        }
    }
}

/// Composes a text picture from its coverage `mask` (`w` × `h`, the text drawn white with its
/// glyph edges smoothed): the box behind it, its shadow, its outline and the text, in straight
/// alpha. Shared by every platform's text drawing.
pub fn compose_text(mask: &[u8], (w, h): (usize, usize), look: &TextLook) -> Bitmap {
    let pad = if look.background.is_some() { look.padding.round() as usize } else { 0 };
    let (ow, oh) = (w + 2 * pad, h + 2 * pad);
    let mut out = vec![[0.0f32; 4]; ow * oh];
    let over = |dst: &mut [f32; 4], color: [u8; 4], coverage: f32| {
        let a = coverage * color[3] as f32 / 255.0;
        if a <= 0.0 {
            return;
        }
        let out_a = a + dst[3] * (1.0 - a);
        for c in 0..3 {
            dst[c] = (color[c] as f32 / 255.0 * a + dst[c] * dst[3] * (1.0 - a)) / out_a;
        }
        dst[3] = out_a;
    };
    if let Some(bg) = look.background {
        let r = (oh as f32 * 0.25).min(look.size * 0.4);
        for y in 0..oh {
            for x in 0..ow {
                over(&mut out[y * ow + x], bg, rounded_box_coverage((x as f32 + 0.5, y as f32 + 0.5), (ow as f32, oh as f32), r));
            }
        }
    }
    let at = |x: isize, y: isize| -> f32 {
        if x < 0 || y < 0 || x >= w as isize || y >= h as isize { 0.0 } else { mask[y as usize * w + x as usize] as f32 / 255.0 }
    };
    if look.shadow {
        let shift = (look.size / 18.0).max(1.0).round() as isize;
        for y in 0..h {
            for x in 0..w {
                // A small blur, so it reads as a shadow and not as a second text.
                let (xi, yi) = (x as isize - shift, y as isize - shift);
                let mut sum = 0.0;
                for (dx, dy) in [(0, 0), (1, 0), (-1, 0), (0, 1), (0, -1)] {
                    sum += at(xi + dx, yi + dy);
                }
                over(&mut out[(y + pad) * ow + x + pad], [0, 0, 0, 150], sum / 5.0);
            }
        }
    }
    if look.outline >= 0.5 {
        let r = look.outline;
        let ri = r.ceil() as isize;
        let offsets: Vec<(isize, isize, f32)> = (-ri..=ri)
            .flat_map(|dy| (-ri..=ri).map(move |dx| (dx, dy)))
            .filter_map(|(dx, dy)| {
                let d = ((dx * dx + dy * dy) as f32).sqrt();
                (d <= r + 1.0).then(|| (dx, dy, (r + 1.0 - d).clamp(0.0, 1.0)))
            })
            .collect();
        for y in 0..h {
            for x in 0..w {
                let mut cover = 0.0f32;
                for &(dx, dy, k) in &offsets {
                    cover = cover.max(at(x as isize + dx, y as isize + dy) * k);
                    if cover >= 1.0 {
                        break;
                    }
                }
                over(&mut out[(y + pad) * ow + x + pad], look.outline_color, cover);
            }
        }
    }
    for y in 0..h {
        for x in 0..w {
            over(&mut out[(y + pad) * ow + x + pad], look.color, mask[y * w + x] as f32 / 255.0);
        }
    }
    let rgba = out.iter().flat_map(|p| [(p[0] * 255.0).round() as u8, (p[1] * 255.0).round() as u8, (p[2] * 255.0).round() as u8, (p[3] * 255.0).round() as u8]).collect();
    Bitmap::new(ow as u32, oh as u32, rgba)
}

/// How much of a pixel centred at `p` lies inside a `size` box with corners rounded by `r`.
fn rounded_box_coverage((px, py): (f32, f32), (w, h): (f32, f32), r: f32) -> f32 {
    let r = r.min(w / 2.0).min(h / 2.0);
    let (qx, qy) = ((px - w / 2.0).abs() - w / 2.0 + r, (py - h / 2.0).abs() - h / 2.0 + r);
    let d = (qx.max(0.0).hypot(qy.max(0.0))) + qx.max(qy).min(0.0) - r;
    (0.5 - d).clamp(0.0, 1.0)
}

/// Draws `text` as a picture with the `look` (Windows: GDI, with the look's font: a system font
/// or one this process loaded; GDI picks its nearest one for a name it does not know).
#[cfg(windows)]
pub fn draw_text(text: &str, look: &TextLook) -> Result<Bitmap, String> {
    use windows::Win32::Foundation::{COLORREF, RECT};
    use windows::Win32::Graphics::Gdi::{
        ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CLIP_DEFAULT_PRECIS, CreateCompatibleDC, CreateDIBSection,
        CreateFontW, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_CALCRECT, DT_CENTER, DT_LEFT, DT_NOPREFIX, DT_RIGHT,
        DeleteDC, DeleteObject, DrawTextW, GdiFlush, OUT_TT_PRECIS, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
    };
    let text: String = text.chars().take(4096).collect();
    // An empty text still has a line's height, so its box can be seen and grabbed.
    let shown: Vec<u16> = if text.trim().is_empty() { " ".encode_utf16().collect() } else { text.encode_utf16().collect() };
    let align = match look.align {
        crate::scene::TextAlign::Left => DT_LEFT,
        crate::scene::TextAlign::Center => DT_CENTER,
        crate::scene::TextAlign::Right => DT_RIGHT,
    };
    let margin = (look.outline.ceil() as i32) + if look.shadow { (look.size / 18.0).max(1.0).round() as i32 + 2 } else { 1 };
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return Err(tr!("no se pudo dibujar el texto", "could not draw the text").into());
        }
        let weight = if look.bold { 700 } else { 400 };
        let face = windows::core::HSTRING::from(crate::fonts::face_name(&look.font_family));
        let italic = u32::from(look.italic);
        let font = CreateFontW(-(look.size.round() as i32), 0, 0, 0, weight, italic, 0, 0, DEFAULT_CHARSET, OUT_TT_PRECIS, CLIP_DEFAULT_PRECIS, ANTIALIASED_QUALITY, DEFAULT_PITCH.0 as u32, &face);
        let old_font = SelectObject(dc, font.into());
        let mut measure = RECT { left: 0, top: 0, right: MAX_TEXT_SIDE as i32, bottom: 0 };
        let mut units = shown.clone();
        DrawTextW(dc, &mut units, &mut measure, DT_CALCRECT | DT_NOPREFIX | align);
        let tw = (measure.right - measure.left).clamp(1, MAX_TEXT_SIDE as i32 - 2 * margin);
        let th = (measure.bottom - measure.top).clamp(1, MAX_TEXT_SIDE as i32 - 2 * margin);
        let (w, h) = ((tw + 2 * margin) as usize, (th + 2 * margin) as usize);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                // Top-down rows.
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let result = match CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(bitmap) if !bits.is_null() => {
                let old_bitmap = SelectObject(dc, bitmap.into());
                SetBkMode(dc, TRANSPARENT);
                SetTextColor(dc, COLORREF(0x00FF_FFFF));
                let mut place = RECT { left: margin, top: margin, right: margin + tw, bottom: margin + th };
                let mut units = shown;
                DrawTextW(dc, &mut units, &mut place, DT_NOPREFIX | align);
                let _ = GdiFlush();
                // White on black: the brightness is the coverage (GDI leaves alpha alone).
                let pixels = std::slice::from_raw_parts(bits as *const u8, w * h * 4);
                let mask: Vec<u8> = pixels.as_chunks::<4>().0.iter().map(|&[b, g, r, _]| r.max(g).max(b)).collect();
                SelectObject(dc, old_bitmap);
                let _ = DeleteObject(bitmap.into());
                Ok(compose_text(&mask, (w, h), look))
            }
            _ => Err(tr!("no se pudo dibujar el texto", "could not draw the text").into()),
        };
        SelectObject(dc, old_font);
        let _ = DeleteObject(font.into());
        let _ = DeleteDC(dc);
        result
    }
}

/// Texts are drawn with GDI, on Windows only: the Linux recording has no compositor to show them.
#[cfg(not(windows))]
pub fn draw_text(_text: &str, _look: &TextLook) -> Result<Bitmap, String> {
    Err(tr!("las capas de texto solo están disponibles en Windows", "text layers are only available on Windows").into())
}

/// The pictures of the image and text layers, kept while what they show stays the same.
#[derive(Default)]
pub struct OverlayCache {
    /// By item id and canvas height (0 for images, which do not depend on it).
    entries: HashMap<(u64, u32), Entry>,
    files: HashMap<PathBuf, TextFile>,
}

type MakeBitmap = Box<dyn FnOnce() -> Result<Bitmap, String>>;

struct Entry {
    /// What the picture was made from.
    key: String,
    bitmap: Option<Arc<Bitmap>>,
    error: Option<String>,
}

impl OverlayCache {
    /// Looks at the text files of `items` (at most every `TEXT_FILE_POLL`); true if one changed.
    pub fn poll_files<'a>(&mut self, items: impl IntoIterator<Item = &'a SceneItem>, now: Instant) -> bool {
        let mut changed = false;
        let mut wanted = Vec::new();
        for item in items {
            if let LayerKind::Text(TextItem { source: TextSource::File(path), .. }) = &item.kind {
                wanted.push(path.clone());
                changed |= self.files.entry(path.clone()).or_insert_with(|| TextFile::new(path.clone())).poll(now);
            }
        }
        self.files.retain(|path, _| wanted.contains(path));
        changed
    }

    /// The picture of an image or text item on a canvas `canvas_height` pixels high, made now if
    /// what it shows changed.
    pub fn bitmap(&mut self, item: &SceneItem, canvas_height: u32) -> Option<Arc<Bitmap>> {
        let (slot, key, make): (u32, String, MakeBitmap) = match &item.kind {
            LayerKind::Image(image) => {
                let path = image.path.clone();
                (0, format!("image:{}", path.display()), Box::new(move || load_image(&path)))
            }
            LayerKind::Text(text) => {
                let look = TextLook::of(text, canvas_height);
                let content = match &text.source {
                    TextSource::Static(s) => Ok(s.clone()),
                    TextSource::File(path) => {
                        let file = self.files.entry(path.clone()).or_insert_with(|| TextFile::new(path.clone()));
                        file.poll(Instant::now());
                        match &file.error {
                            Some(e) => Err(e.clone()),
                            None => Ok(file.text.clone()),
                        }
                    }
                };
                // With the fonts' generation: a font arriving (downloaded, imported) or leaving
                // changes how the same name draws.
                let key = format!("text:{look:?}:{content:?}:{}", crate::fonts::generation());
                (canvas_height, key, Box::new(move || draw_text(&content?, &look)))
            }
            _ => return None,
        };
        let at = (item.id, slot);
        let entry = self.entries.get(&at);
        if entry.is_none_or(|e| e.key != key) {
            let (bitmap, error) = match make() {
                Ok(b) => (Some(Arc::new(b)), None),
                Err(e) => (None, Some(e)),
            };
            self.entries.insert(at, Entry { key, bitmap, error });
        }
        self.entries.get(&at).and_then(|e| e.bitmap.clone())
    }

    /// Why an item has no picture, if it has none (the error of any canvas height of it).
    pub fn error(&self, id: u64) -> Option<&str> {
        self.entries.iter().find(|((i, _), e)| *i == id && e.error.is_some()).and_then(|(_, e)| e.error.as_deref())
    }

    /// Forgets the pictures of items no longer in any scene.
    pub fn retain(&mut self, ids: &std::collections::HashSet<u64>) {
        self.entries.retain(|(id, _), _| ids.contains(id));
    }

    /// Makes an image's picture again at its next use (the file was chosen again).
    pub fn forget(&mut self, id: u64) {
        self.entries.retain(|(i, _), _| *i != id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_bytes(width: u32, height: u32, color: png::ColorType, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(color);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.write_header().unwrap().write_image_data(data).unwrap();
        out
    }

    #[test]
    fn a_transparent_png_keeps_its_alpha() {
        let data = [255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 0, 10, 20, 30, 40];
        let bitmap = decode_png(std::io::Cursor::new(png_bytes(2, 2, png::ColorType::Rgba, &data))).unwrap();
        assert_eq!((bitmap.width, bitmap.height), (2, 2));
        assert_eq!(bitmap.rgba, data);
        assert_eq!(bitmap.pixel(1, 0), [0, 255, 0, 128]);
        // Grey with alpha, and RGB, become RGBA.
        let ga = decode_png(std::io::Cursor::new(png_bytes(1, 1, png::ColorType::GrayscaleAlpha, &[200, 50]))).unwrap();
        assert_eq!(ga.rgba, [200, 200, 200, 50]);
        let rgb = decode_png(std::io::Cursor::new(png_bytes(1, 1, png::ColorType::Rgb, &[1, 2, 3]))).unwrap();
        assert_eq!(rgb.rgba, [1, 2, 3, 255]);
        assert_ne!(ga.id, rgb.id, "each picture has an id of its own");
    }

    #[test]
    fn a_broken_or_huge_png_is_refused_without_taking_the_memory() {
        assert!(decode_png(std::io::Cursor::new(b"not a png at all".to_vec())).is_err());
        let good = png_bytes(4, 4, png::ColorType::Rgba, &[7; 64]);
        assert!(decode_png(std::io::Cursor::new(good[..good.len() / 2].to_vec())).is_err(), "cut short");
        // A header claiming 100000 × 100000 pixels: its 40 GB are never asked for.
        let mut huge = good.clone();
        huge[16..20].copy_from_slice(&100_000u32.to_be_bytes());
        huge[20..24].copy_from_slice(&100_000u32.to_be_bytes());
        let ihdr_crc = crc32(&huge[12..29]);
        huge[29..33].copy_from_slice(&ihdr_crc.to_be_bytes());
        let e = decode_png(std::io::Cursor::new(huge)).unwrap_err();
        assert!(e.contains("100000"), "{e}");
    }

    /// A picture in another format, made with the `image` crate's encoders.
    fn encoded(format: image::ImageFormat, width: u32, height: u32, color: image::ExtendedColorType, data: &[u8], exif: Option<Vec<u8>>) -> Vec<u8> {
        use image::ImageEncoder;
        let mut out = Vec::new();
        match format {
            image::ImageFormat::Jpeg => {
                let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 100);
                if let Some(exif) = exif {
                    encoder.set_exif_metadata(exif).unwrap();
                }
                encoder.write_image(data, width, height, color).unwrap();
            }
            image::ImageFormat::WebP => image::codecs::webp::WebPEncoder::new_lossless(&mut out).write_image(data, width, height, color).unwrap(),
            image::ImageFormat::Bmp => image::codecs::bmp::BmpEncoder::new(&mut out).write_image(data, width, height, color).unwrap(),
            _ => unreachable!(),
        }
        out
    }

    /// 32×16: red on the left half, blue on the right.
    fn red_and_blue() -> Vec<u8> {
        (0..16).flat_map(|_| (0..32).flat_map(|x| if x < 16 { [255, 0, 0] } else { [0, 0, 255] })).collect()
    }

    fn near(actual: [u8; 4], expected: [u8; 4]) -> bool {
        actual.iter().zip(expected).all(|(&a, e)| a.abs_diff(e) <= 12)
    }

    #[test]
    fn a_jpeg_is_read_with_its_size_and_colours() {
        let jpeg = encoded(image::ImageFormat::Jpeg, 32, 16, image::ExtendedColorType::Rgb8, &red_and_blue(), None);
        assert_eq!(sniff_format(&jpeg), Some(ImageFormat::Jpeg));
        let bitmap = decode_image(std::io::Cursor::new(&jpeg)).unwrap();
        assert_eq!((bitmap.width, bitmap.height, bitmap.rgba.len()), (32, 16, 32 * 16 * 4));
        assert!(near(bitmap.pixel(4, 8), [255, 0, 0, 255]), "{:?}", bitmap.pixel(4, 8));
        assert!(near(bitmap.pixel(28, 8), [0, 0, 255, 255]), "{:?}", bitmap.pixel(28, 8));
        // Grey becomes RGB with no transparency.
        let grey = encoded(image::ImageFormat::Jpeg, 8, 8, image::ExtendedColorType::L8, &[128; 64], None);
        let bitmap = decode_image(std::io::Cursor::new(grey)).unwrap();
        assert!(near(bitmap.pixel(3, 3), [128, 128, 128, 255]), "{:?}", bitmap.pixel(3, 3));
    }

    #[test]
    fn a_jpeg_is_turned_as_its_exif_orientation_says() {
        // Little-endian TIFF with one entry: Orientation (0x0112) = 6, turned 90° clockwise.
        let exif = vec![b'I', b'I', 42, 0, 8, 0, 0, 0, 1, 0, 0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0];
        let jpeg = encoded(image::ImageFormat::Jpeg, 32, 16, image::ExtendedColorType::Rgb8, &red_and_blue(), Some(exif));
        let bitmap = decode_image(std::io::Cursor::new(jpeg)).unwrap();
        assert_eq!((bitmap.width, bitmap.height), (16, 32), "upright");
        assert!(near(bitmap.pixel(8, 4), [255, 0, 0, 255]), "the left side is now on top: {:?}", bitmap.pixel(8, 4));
        assert!(near(bitmap.pixel(8, 28), [0, 0, 255, 255]), "{:?}", bitmap.pixel(8, 28));
    }

    #[test]
    fn webp_and_bmp_are_read_with_their_transparency() {
        let data = [255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 0, 10, 20, 30, 40];
        let webp = encoded(image::ImageFormat::WebP, 2, 2, image::ExtendedColorType::Rgba8, &data, None);
        assert_eq!(sniff_format(&webp), Some(ImageFormat::WebP));
        let bitmap = decode_image(std::io::Cursor::new(webp)).unwrap();
        assert_eq!((bitmap.width, bitmap.height), (2, 2));
        assert_eq!(bitmap.pixel(1, 0), [0, 255, 0, 128]);
        assert_eq!(bitmap.pixel(1, 1), [10, 20, 30, 40]);
        let bmp = encoded(image::ImageFormat::Bmp, 2, 2, image::ExtendedColorType::Rgba8, &data, None);
        assert_eq!(sniff_format(&bmp), Some(ImageFormat::Bmp));
        let bitmap = decode_image(std::io::Cursor::new(bmp)).unwrap();
        assert_eq!(bitmap.rgba, data);
        let rgb = encoded(image::ImageFormat::Bmp, 1, 1, image::ExtendedColorType::Rgb8, &[1, 2, 3], None);
        assert_eq!(decode_image(std::io::Cursor::new(rgb)).unwrap().rgba, [1, 2, 3, 255]);
        // A PNG goes through the same door.
        let png = png_bytes(1, 1, png::ColorType::Rgba, &[9, 8, 7, 6]);
        assert_eq!(sniff_format(&png), Some(ImageFormat::Png));
        assert_eq!(decode_image(std::io::Cursor::new(png)).unwrap().rgba, [9, 8, 7, 6]);
    }

    #[test]
    fn a_file_is_known_by_its_content_not_its_name() {
        let dir = std::env::temp_dir().join(format!("livox-image-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let jpeg = encoded(image::ImageFormat::Jpeg, 32, 16, image::ExtendedColorType::Rgb8, &red_and_blue(), None);
        for name in ["photo.JPG", "photo.jpeg", "really-a-jpeg.png", "no-extension"] {
            let path = dir.join(name);
            std::fs::write(&path, &jpeg).unwrap();
            let bitmap = load_image(&path).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!((bitmap.width, bitmap.height), (32, 16), "{name}");
        }
        let _ = std::fs::remove_dir_all(&dir);
        for ext in ["png", "jpg", "jpeg", "webp", "bmp"] {
            assert!(IMAGE_EXTENSIONS.contains(&ext), "{ext}");
        }
    }

    #[test]
    fn a_broken_or_unknown_picture_is_refused() {
        let _lock = crate::i18n::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::i18n::set(crate::i18n::Language::English);
        let e = decode_image(std::io::Cursor::new(b"GIF89a not ours".to_vec())).unwrap_err();
        assert_eq!(e, "unsupported image format");
        assert!(decode_image(std::io::Cursor::new(Vec::new())).is_err(), "empty");
        let e = decode_image(std::io::Cursor::new([0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3, 4, 5].to_vec())).unwrap_err();
        assert!(e.starts_with("not a valid image"), "{e}");
        assert!(decode_image(std::io::Cursor::new(b"RIFF\0\0\0\0WEBPVP8 junk".to_vec())).is_err());
        assert!(decode_image(std::io::Cursor::new(b"BMjunkjunkjunkjunk".to_vec())).is_err());
        // Cut short: refused or, at worst, read as what is there; never a crash.
        let jpeg = encoded(image::ImageFormat::Jpeg, 32, 16, image::ExtendedColorType::Rgb8, &red_and_blue(), None);
        let _ = decode_image(std::io::Cursor::new(jpeg[..jpeg.len() / 2].to_vec()));
        let webp = encoded(image::ImageFormat::WebP, 2, 2, image::ExtendedColorType::Rgba8, &[1; 16], None);
        assert!(decode_image(std::io::Cursor::new(webp[..webp.len() - 4].to_vec())).is_err());
    }

    #[test]
    fn a_huge_jpeg_or_bmp_is_refused_before_its_pixels_are_taken() {
        let _lock = crate::i18n::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::i18n::set(crate::i18n::Language::English);
        // A JPEG whose frame header claims 60000 × 60000 (3.6 billion pixels).
        let mut jpeg = encoded(image::ImageFormat::Jpeg, 8, 8, image::ExtendedColorType::Rgb8, &[50; 192], None);
        let sof = jpeg.windows(2).position(|w| w == [0xFF, 0xC0]).expect("baseline frame header");
        jpeg[sof + 5..sof + 7].copy_from_slice(&60_000u16.to_be_bytes());
        jpeg[sof + 7..sof + 9].copy_from_slice(&60_000u16.to_be_bytes());
        let e = decode_image(std::io::Cursor::new(jpeg)).unwrap_err();
        assert!(e.contains("60000"), "{e}");
        // A BMP wider than 8192, and one within 8192 a side but with more pixels than 8K.
        let bmp = encoded(image::ImageFormat::Bmp, 2, 2, image::ExtendedColorType::Rgba8, &[7; 16], None);
        for (width, height) in [(9000i32, 10i32), (8000, 8000)] {
            let mut huge = bmp.clone();
            huge[18..22].copy_from_slice(&width.to_le_bytes());
            huge[22..26].copy_from_slice(&height.to_le_bytes());
            let e = decode_image(std::io::Cursor::new(huge)).unwrap_err();
            assert!(e.contains(&format!("{width}×{height}")), "{e}");
        }
        assert!(check_size(MAX_IMAGE_SIDE, 4000).is_ok());
        assert!(check_size(MAX_IMAGE_SIDE + 1, 1).is_err());
        assert!(check_size(8000, 8000).is_err(), "more pixels than an 8K screen");
        assert!(check_size(0, 10).is_err());
    }

    /// The CRC the PNG chunks carry, for the test's hand-made header.
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in bytes {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
            }
        }
        !crc
    }

    #[test]
    fn a_text_file_is_read_again_when_it_changes() {
        let dir = std::env::temp_dir().join(format!("livox-text-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("score.txt");
        std::fs::write(&path, "\u{feff}Home 1 - 0 Away\r\n").unwrap();
        let mut file = TextFile::new(path.clone());
        let t0 = Instant::now();
        assert!(file.poll(t0));
        assert_eq!(file.text, "Home 1 - 0 Away");
        assert!(!file.poll(t0 + TEXT_FILE_POLL * 2), "unchanged");
        std::fs::write(&path, "Home 2 - 0 Away, a longer line").unwrap();
        assert!(!file.poll(t0 + TEXT_FILE_POLL * 2 + Duration::from_millis(10)), "not looked at again so soon");
        assert!(file.poll(t0 + TEXT_FILE_POLL * 4));
        assert_eq!(file.text, "Home 2 - 0 Away, a longer line");
        let generation = file.generation;
        std::fs::remove_file(&path).unwrap();
        assert!(file.poll(t0 + TEXT_FILE_POLL * 6));
        assert!(file.error.is_some() && file.text.is_empty() && file.generation == generation + 1);
        let _ = std::fs::remove_dir(&dir);
        // Notepad's UTF-16.
        assert_eq!(decode_text(&[0xFF, 0xFE, b'h', 0, b'i', 0]), "hi");
    }

    fn look() -> TextLook {
        TextLook::of(&TextItem { font_size: 40.0, outline: 3.0, shadow: true, ..TextItem::default() }, 1080)
    }

    #[test]
    fn the_text_picture_has_an_outline_a_shadow_and_a_box() {
        // A 6×3 mask with one fully covered pixel in the middle.
        let mut mask = vec![0u8; 18];
        mask[9] = 255;
        let plain = TextLook { outline: 0.0, shadow: false, background: None, ..look() };
        let b = compose_text(&mask, (6, 3), &plain);
        assert_eq!((b.width, b.height), (6, 3));
        assert_eq!(b.pixel(3, 1), [255, 255, 255, 255]);
        assert_eq!(b.pixel(0, 0)[3], 0, "clear around the text");
        let outlined = compose_text(&mask, (6, 3), &TextLook { outline: 1.0, outline_color: [0, 0, 0, 255], ..plain.clone() });
        assert_eq!(outlined.pixel(4, 1), [0, 0, 0, 255], "the outline next to the text");
        assert_eq!(outlined.pixel(3, 1), [255, 255, 255, 255], "the text over its outline");
        let boxed = compose_text(&mask, (6, 3), &TextLook { background: Some([0, 0, 255, 128]), padding: 2.0, ..plain });
        assert_eq!((boxed.width, boxed.height), (10, 7));
        assert_eq!(boxed.pixel(5, 3), [255, 255, 255, 255]);
        let corner_inside = boxed.pixel(2, 3);
        assert_eq!(corner_inside, [0, 0, 255, 128], "the half-transparent box");
    }

    #[cfg(windows)]
    #[test]
    fn a_text_is_drawn_with_smooth_edges_and_its_lines() {
        let one = draw_text("LiVox", &look()).unwrap();
        assert!(one.width > 60 && one.height > 30, "{one:?}");
        let alphas: Vec<u8> = one.rgba.as_chunks::<4>().0.iter().map(|p| p[3]).collect();
        assert!(alphas.contains(&255), "some fully covered pixels");
        assert!(alphas.contains(&0), "a clear background");
        assert!(alphas.iter().any(|&a| a > 20 && a < 235), "smoothed edges");
        let two = draw_text("LiVox\nsecond line", &look()).unwrap();
        assert!(two.height > one.height * 3 / 2, "{two:?} vs {one:?}");
        // Empty, it keeps a line's height to be grabbed by.
        let empty = draw_text("", &look()).unwrap();
        assert!(empty.height > 20 && empty.width > 0);
    }

    #[cfg(windows)]
    #[test]
    fn a_text_is_drawn_in_its_font_and_italic() {
        let regular = draw_text("LiVox 123", &look()).unwrap();
        let italic = draw_text("LiVox 123", &TextLook { italic: true, ..look() }).unwrap();
        assert!(italic.rgba.iter().any(|&b| b != 0));
        assert_ne!(italic.rgba, regular.rgba, "italic differs from regular");
        // A monospaced system font: its own shapes and widths.
        let mono = draw_text("LiVox 123", &TextLook { font_family: "Consolas".into(), ..look() }).unwrap();
        assert!(mono.rgba.iter().any(|&b| b != 0));
        assert!(mono.width != regular.width || mono.rgba != regular.rgba, "Consolas differs from Segoe UI");
        // An unknown or empty family still draws (GDI's nearest, or Segoe UI).
        assert!(draw_text("x", &TextLook { font_family: "No Such Font 4711".into(), ..look() }).is_ok());
        assert!(draw_text("x", &TextLook { font_family: String::new(), ..look() }).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn a_text_picture_is_made_again_only_when_it_changes() {
        let mut cache = OverlayCache::default();
        let mut item = SceneItem {
            id: 9,
            name: String::new(),
            visible: true,
            locked: false,
            transform: Default::default(),
            kind: LayerKind::Text(TextItem { source: TextSource::Static("Live".into()), ..TextItem::default() }),
        };
        let a = cache.bitmap(&item, 1080).unwrap();
        let b = cache.bitmap(&item, 1080).unwrap();
        assert_eq!(a.id, b.id, "kept");
        let small = cache.bitmap(&item, 720).unwrap();
        assert!(small.id != a.id && small.height < a.height, "made at the canvas' size");
        if let LayerKind::Text(t) = &mut item.kind {
            t.source = TextSource::Static("Live now".into());
        }
        assert!(cache.bitmap(&item, 720).unwrap().width > small.width);
        // Another font, italic, or a font arriving: drawn again.
        let now = cache.bitmap(&item, 720).unwrap();
        if let LayerKind::Text(t) = &mut item.kind {
            t.font_family = "Consolas".into();
        }
        let consolas = cache.bitmap(&item, 720).unwrap();
        assert_ne!(consolas.id, now.id);
        if let LayerKind::Text(t) = &mut item.kind {
            t.italic = true;
        }
        let italic = cache.bitmap(&item, 720).unwrap();
        assert_ne!(italic.id, consolas.id);
        crate::fonts::changed();
        assert_ne!(cache.bitmap(&item, 720).unwrap().id, italic.id, "a new font may change how the name draws");
        let missing = SceneItem { id: 10, kind: LayerKind::Image(crate::scene::ImageItem { path: "no such file.png".into() }), ..item };
        assert!(cache.bitmap(&missing, 720).is_none());
        assert!(cache.error(10).is_some());
    }

    #[cfg(windows)]
    #[test]
    fn a_text_is_kept_for_each_canvas_height() {
        let mut cache = OverlayCache::default();
        let item = SceneItem {
            id: 9,
            name: String::new(),
            visible: true,
            locked: false,
            transform: Default::default(),
            kind: LayerKind::Text(TextItem { source: TextSource::Static("Live".into()), ..TextItem::default() }),
        };
        let landscape = cache.bitmap(&item, 1080).unwrap();
        let vertical = cache.bitmap(&item, 1920).unwrap();
        assert!(!Arc::ptr_eq(&landscape, &vertical) && vertical.height > landscape.height);
        assert!(Arc::ptr_eq(&landscape, &cache.bitmap(&item, 1080).unwrap()), "alternating heights redraws nothing");
        assert!(Arc::ptr_eq(&vertical, &cache.bitmap(&item, 1920).unwrap()));
        cache.forget(9);
        assert!(!Arc::ptr_eq(&landscape, &cache.bitmap(&item, 1080).unwrap()), "forgotten");
        assert!(!Arc::ptr_eq(&vertical, &cache.bitmap(&item, 1920).unwrap()), "forgotten");
    }
}
