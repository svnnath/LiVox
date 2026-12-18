//! Turns the app icon, `assets/icon.png`, into what the executable and the window need.
//!
//! The one source picture is written as a multi-size .ico (for Explorer and the taskbar), as raw
//! RGBA at 64 px (for the window icon) and 32 px (for the tray), and as a 256 px PNG (for the
//! Linux desktop entry), so there is a single source of truth. Each size is an area (box) average
//! of the source, in premultiplied alpha, which keeps the small sizes sharp and free of dark
//! fringes around the transparent corners.

use std::env;
use std::fs;
use std::io::BufReader;
use std::path::PathBuf;

const SOURCE: &str = "assets/icon.png";

/// A square-or-not straight-alpha RGBA picture.
struct Image {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

/// Reads `path` as 8-bit RGBA, whatever colour type the PNG was saved with.
fn load(path: &str) -> Image {
    let file = fs::File::open(path).unwrap_or_else(|e| panic!("open {path}: {e}"));
    let mut decoder = png::Decoder::new(BufReader::new(file));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().unwrap_or_else(|e| panic!("read {path}: {e}"));
    let mut buf = vec![0; reader.output_buffer_size().expect("icon size fits in memory")];
    let info = reader.next_frame(&mut buf).unwrap_or_else(|e| panic!("decode {path}: {e}"));
    let pixels = &buf[..info.buffer_size()];
    let rgba: Vec<u8> = match info.color_type {
        png::ColorType::Rgba => pixels.to_vec(),
        png::ColorType::Rgb => pixels.as_chunks::<3>().0.iter().flat_map(|&[r, g, b]| [r, g, b, 255]).collect(),
        png::ColorType::GrayscaleAlpha => pixels.as_chunks::<2>().0.iter().flat_map(|&[l, a]| [l, l, l, a]).collect(),
        png::ColorType::Grayscale => pixels.iter().flat_map(|&l| [l, l, l, 255]).collect(),
        png::ColorType::Indexed => unreachable!("expanded to RGB(A) by normalize_to_color8"),
    };
    Image { width: info.width, height: info.height, rgba }
}

/// For each destination cell along one axis of `src` → `dst` samples, the source samples it
/// covers and how much of each (weights summing to 1).
fn spans(src: u32, dst: u32) -> Vec<Vec<(usize, f32)>> {
    let scale = src as f64 / dst as f64;
    (0..dst)
        .map(|d| {
            let (start, end) = (d as f64 * scale, (d + 1) as f64 * scale);
            let mut taps = Vec::new();
            let mut s = start.floor() as u32;
            while (s as f64) < end && s < src {
                let cover = (end.min(s as f64 + 1.0) - start.max(s as f64)).max(0.0);
                if cover > 0.0 {
                    taps.push((s as usize, (cover / (end - start)) as f32));
                }
                s += 1;
            }
            taps
        })
        .collect()
}

/// `image` scaled to `size`×`size` by area averaging, as straight-alpha RGBA.
fn render(image: &Image, size: u32) -> Vec<u8> {
    let (w, h) = (image.width as usize, image.height as usize);
    // Premultiplied, so transparent pixels do not darken the edges they are averaged with.
    let pre: Vec<[f32; 4]> = image
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&[r, g, b, a]| {
            let a = a as f32 / 255.0;
            [r as f32 / 255.0 * a, g as f32 / 255.0 * a, b as f32 / 255.0 * a, a]
        })
        .collect();
    let (xs, ys) = (spans(image.width, size), spans(image.height, size));
    // Horizontal pass: h rows of `size` samples.
    let mut rows = vec![[0f32; 4]; h * size as usize];
    for y in 0..h {
        for (dx, taps) in xs.iter().enumerate() {
            let mut acc = [0f32; 4];
            for &(sx, wgt) in taps {
                let p = pre[y * w + sx];
                for c in 0..4 {
                    acc[c] += p[c] * wgt;
                }
            }
            rows[y * size as usize + dx] = acc;
        }
    }
    // Vertical pass, then back to straight alpha.
    let mut out = vec![0u8; (size * size * 4) as usize];
    for (dy, taps) in ys.iter().enumerate() {
        for dx in 0..size as usize {
            let mut acc = [0f32; 4];
            for &(sy, wgt) in taps {
                let p = rows[sy * size as usize + dx];
                for c in 0..4 {
                    acc[c] += p[c] * wgt;
                }
            }
            let i = (dy * size as usize + dx) * 4;
            let a = acc[3].clamp(0.0, 1.0);
            if a > 0.0 {
                for c in 0..3 {
                    out[i + c] = ((acc[c] / a).clamp(0.0, 1.0) * 255.0).round() as u8;
                }
            }
            out[i + 3] = (a * 255.0).round() as u8;
        }
    }
    out
}

/// Encodes the icon at `sizes` as an .ico with 32-bit BMP entries.
fn ico(image: &Image, sizes: &[u32]) -> Vec<u8> {
    let images: Vec<Vec<u8>> = sizes.iter().map(|&size| bmp_entry(size, &render(image, size))).collect();
    let mut out = Vec::new();
    out.extend_from_slice(&[0, 0, 1, 0]);
    out.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * sizes.len() as u32;
    for (&size, data) in sizes.iter().zip(&images) {
        let dim = if size >= 256 { 0 } else { size as u8 };
        out.extend_from_slice(&[dim, dim, 0, 0, 1, 0, 32, 0]);
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += data.len() as u32;
    }
    for data in images {
        out.extend_from_slice(&data);
    }
    out
}

fn bmp_entry(size: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(size as i32).to_le_bytes());
    out.extend_from_slice(&(size as i32 * 2).to_le_bytes()); // colour + mask
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&[0; 24]);
    for y in (0..size).rev() {
        for x in 0..size {
            let i = ((y * size + x) * 4) as usize;
            out.extend_from_slice(&[rgba[i + 2], rgba[i + 1], rgba[i], rgba[i + 3]]);
        }
    }
    let mask_row = size.div_ceil(32) * 4;
    out.resize(out.len() + (mask_row * size) as usize, 0);
    out
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={SOURCE}");
    let image = load(SOURCE);
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    fs::write(out.join("icon64.rgba"), render(&image, 64)).unwrap();
    fs::write(out.join("icon32.rgba"), render(&image, 32)).unwrap();
    let ico_path = out.join("icon.ico");
    fs::write(&ico_path, ico(&image, &[16, 24, 32, 48, 64, 256])).unwrap();
    let png = fs::File::create(out.join("icon256.png")).unwrap();
    let mut encoder = png::Encoder::new(png, 256, 256);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header().unwrap().write_image_data(&render(&image, 256)).unwrap();

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon(ico_path.to_str().unwrap());
        res.set("FileDescription", "LiVox");
        res.set("ProductName", "LiVox");
        res.compile().expect("embed Windows resources");
    }
}
