//! Fonts for text layers: the system's, and others downloaded on demand from the free Fontsource
//! catalog (falling back to Google Fonts' own `.ttf` links) or imported from a `.ttf`/`.otf` file.
//!
//! Nothing is bundled in LiVox. Fonts it adds live in `fonts\` next to the settings
//! (`%APPDATA%\livox\fonts`, or beside a portable livox.exe), listed in `installed.json`,
//! and are made known to this process only (`AddFontResourceExW` with `FR_PRIVATE`): no
//! administrator rights, and `C:\Windows\Fonts` is left alone. They are loaded again at start-up.
//!
//! A font's family name is read from the file itself (its `name` table), so the name a text layer
//! asks GDI for is the one the font answers to.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

/// The font of a text layer that names none (and of layers from before fonts could be chosen).
pub const DEFAULT_FAMILY: &str = "Segoe UI";
/// Larger files are not fonts LiVox takes.
pub const MAX_FONT_BYTES: usize = 25 << 20;
/// The catalog is read again after this long (or with Refresh).
pub const CATALOG_MAX_AGE_SECS: u64 = 7 * 24 * 3600;
/// Fontsource's list of every font it has: free, no key.
pub const CATALOG_URL: &str = "https://api.fontsource.org/v1/fonts";
/// GDI keeps at most this many UTF-16 units of a face name (`LF_FACESIZE` less its terminator).
pub const MAX_FACE_UNITS: usize = 31;

/// Counts the fonts added or removed in this run: text pictures carry it, so they are drawn again
/// when a font they may use arrives, while recording or live too.
static GENERATION: AtomicU64 = AtomicU64::new(0);
/// `installed.json` is written by one job at a time.
static MANIFEST_LOCK: Mutex<()> = Mutex::new(());

pub fn generation() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}

pub(crate) fn changed() {
    GENERATION.fetch_add(1, Ordering::Relaxed);
}

/// The family a text layer is drawn with: `family`, or Segoe UI when empty, cut to what GDI keeps.
pub fn face_name(family: &str) -> String {
    let family = family.trim();
    let family = if family.is_empty() { DEFAULT_FAMILY } else { family };
    let mut units = 0;
    family
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= MAX_FACE_UNITS
        })
        .collect()
}

/// Where downloaded and imported fonts are kept.
pub fn fonts_dir() -> Option<PathBuf> {
    Some(crate::config::path()?.with_file_name("fonts"))
}

// ------------------------------------------------------------------ the font files themselves

/// Whether `bytes` start as a TrueType, OpenType or TrueType-collection file does.
pub fn is_font(bytes: &[u8]) -> bool {
    matches!(bytes.get(..4), Some([0, 1, 0, 0] | b"true" | b"OTTO" | b"ttcf"))
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// The family name of a font file (its first font, in a collection), as GDI knows it: the
/// `name` table's family (name 1), else its typographic family (name 16), in Windows' UTF-16 or
/// the Mac's ASCII, English first. A file that is no font, is damaged or is too large is refused.
pub fn family_name(bytes: &[u8]) -> Result<String, String> {
    let bad = || "not a TrueType or OpenType font".to_owned();
    if bytes.len() > MAX_FONT_BYTES {
        return Err(format!("the font file is larger than {} MB", MAX_FONT_BYTES >> 20));
    }
    if !is_font(bytes) {
        return Err(bad());
    }
    // A collection: the first font's table directory.
    let sfnt = if bytes.starts_with(b"ttcf") { u32_at(bytes, 12).ok_or_else(bad)? as usize } else { 0 };
    let tables = u16_at(bytes, sfnt + 4).ok_or_else(bad)? as usize;
    let name = (0..tables)
        .map(|i| sfnt + 12 + i * 16)
        .find(|&at| bytes.get(at..at + 4) == Some(b"name"))
        .ok_or_else(bad)?;
    let (offset, length) = (u32_at(bytes, name + 8).ok_or_else(bad)? as usize, u32_at(bytes, name + 12).ok_or_else(bad)? as usize);
    let table = bytes.get(offset..offset.checked_add(length).ok_or_else(bad)?).ok_or_else(bad)?;
    let count = u16_at(table, 2).ok_or_else(bad)? as usize;
    let strings = u16_at(table, 4).ok_or_else(bad)? as usize;
    // (rank, name): lower is better.
    let mut best: Option<(u32, String)> = None;
    for i in 0..count {
        let at = 6 + i * 12;
        let (Some(platform), Some(encoding), Some(language), Some(id), Some(len), Some(off)) =
            (u16_at(table, at), u16_at(table, at + 2), u16_at(table, at + 4), u16_at(table, at + 6), u16_at(table, at + 8), u16_at(table, at + 10))
        else {
            return Err(bad());
        };
        let rank_id = match id {
            1 => 0,
            16 => 10,
            _ => continue,
        };
        let Some(raw) = table.get(strings + off as usize..strings + off as usize + len as usize) else { continue };
        let (text, rank_platform) = match (platform, encoding) {
            // Windows, Unicode BMP or full: UTF-16BE.
            (3, 1 | 10) | (0, _) => {
                let units: Vec<u16> = raw.as_chunks::<2>().0.iter().map(|&[a, b]| u16::from_be_bytes([a, b])).collect();
                let english = platform == 0 || language == 0x0409;
                (String::from_utf16_lossy(&units), if english { 0 } else { 2 })
            }
            // Mac Roman: ASCII is what it shares with the rest.
            (1, 0) => (raw.iter().map(|&b| if b.is_ascii() { b as char } else { '?' }).collect(), if language == 0 { 1 } else { 3 }),
            _ => continue,
        };
        let text = text.trim_matches(char::from(0)).trim().to_owned();
        if text.is_empty() || text.chars().any(char::is_control) {
            continue;
        }
        let rank = rank_id + rank_platform;
        if best.as_ref().is_none_or(|(r, _)| rank < *r) {
            best = Some((rank, text));
        }
    }
    best.map(|(_, name)| name).ok_or_else(bad)
}

/// A name safe as a file name, from a font's id or family: lower-case letters, digits and dashes.
pub fn safe_stem(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let out: String = out.trim_end_matches('-').chars().take(60).collect();
    if out.is_empty() { "font".to_owned() } else { out }
}

// ------------------------------------------------------------------ the online catalog

/// One font of the Fontsource catalog.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogFont {
    pub id: String,
    pub family: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub weights: Vec<u32>,
    #[serde(default)]
    pub subsets: Vec<String>,
}

/// The catalog as last read, and when (seconds since 1970).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Catalog {
    pub fonts: Vec<CatalogFont>,
    pub fetched_at_unix: u64,
}

fn now_unix() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// The fonts of Fontsource's list (`/v1/fonts`); entries without an id or family are left out.
pub fn parse_catalog(json: &str) -> Result<Vec<CatalogFont>, String> {
    let items: Vec<serde_json::Value> = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let mut fonts: Vec<CatalogFont> = items
        .into_iter()
        .filter_map(|v| serde_json::from_value::<CatalogFont>(v).ok())
        .filter(|f| !f.id.trim().is_empty() && !f.family.trim().is_empty())
        .collect();
    fonts.sort_by_key(|f| f.family.to_lowercase());
    fonts.dedup_by(|a, b| a.id == b.id);
    Ok(fonts)
}

impl Catalog {
    pub fn path(dir: &Path) -> PathBuf {
        dir.join("catalog.json")
    }

    pub fn load(dir: &Path) -> Self {
        std::fs::read_to_string(Self::path(dir)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }

    pub fn save(&self, dir: &Path) -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        write_atomic(&Self::path(dir), serde_json::to_string(self).map_err(|e| e.to_string())?.as_bytes())
    }

    pub fn is_stale(&self) -> bool {
        self.fonts.is_empty() || now_unix().saturating_sub(self.fetched_at_unix) > CATALOG_MAX_AGE_SECS
    }

    /// Reads the catalog from Fontsource and keeps it in `dir`.
    pub fn fetch(dir: &Path) -> Result<Self, String> {
        let json = crate::platform::sys::http_get(CATALOG_URL)?;
        let catalog = Self { fonts: parse_catalog(&json)?, fetched_at_unix: now_unix() };
        if catalog.fonts.is_empty() {
            return Err("the catalog is empty".into());
        }
        catalog.save(dir)?;
        Ok(catalog)
    }
}

/// The weights to download: Regular and Bold where the font has them, else the one nearest 400.
pub fn wanted_weights(available: &[u32]) -> Vec<u32> {
    let mut wanted: Vec<u32> = [400, 700].into_iter().filter(|w| available.contains(w)).collect();
    if !wanted.contains(&400)
        && let Some(&near) = available.iter().min_by_key(|w| (**w as i64 - 400).abs())
        && !wanted.contains(&near)
    {
        wanted.insert(0, near);
    }
    if wanted.is_empty() {
        wanted.push(400);
    }
    wanted
}

/// The `.ttf` link of each wanted weight (normal style) in Fontsource's answer about one font
/// (`/v1/fonts/{id}`): the `latin` subset first, then the font's default one, then any.
pub fn fontsource_ttf_urls(json: &str, weights: &[u32]) -> Vec<(u32, String)> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else { return Vec::new() };
    let default = value.get("defSubset").and_then(|s| s.as_str()).unwrap_or("latin").to_owned();
    let Some(variants) = value.get("variants").and_then(|v| v.as_object()) else { return Vec::new() };
    let mut out = Vec::new();
    for &weight in weights {
        let Some(normal) = variants.get(&weight.to_string()).and_then(|v| v.get("normal")).and_then(|v| v.as_object()) else { continue };
        let ttf = |subset: &str| normal.get(subset).and_then(|s| s.get("url")).and_then(|u| u.get("ttf")).and_then(|u| u.as_str()).map(str::to_owned);
        let url = ttf("latin").or_else(|| ttf(&default)).or_else(|| normal.keys().find_map(|k| ttf(k)));
        if let Some(url) = url.filter(|u| u.starts_with("https://")) {
            out.push((weight, url));
        }
    }
    out
}

/// Google Fonts' CSS address for a family and weights (`css2?family=Bebas+Neue:wght@400;700`).
pub fn google_css_url(family: &str, weights: &[u32]) -> String {
    let mut name = String::new();
    for b in family.trim().bytes() {
        match b {
            b' ' => name.push('+'),
            b if b.is_ascii_alphanumeric() || b"-._~".contains(&b) => name.push(b as char),
            b => name.push_str(&format!("%{b:02X}")),
        }
    }
    let mut weights: Vec<u32> = weights.to_vec();
    weights.sort_unstable();
    weights.dedup();
    if weights.is_empty() || weights == [400] {
        format!("https://fonts.googleapis.com/css2?family={name}")
    } else {
        let list: Vec<String> = weights.iter().map(u32::to_string).collect();
        format!("https://fonts.googleapis.com/css2?family={name}:wght@{}", list.join(";"))
    }
}

/// The `.ttf` links of a Google Fonts stylesheet (what it answers a client that is no browser),
/// with the weight of each `@font-face` (400 when it says none); one per weight.
pub fn css_ttf_urls(css: &str) -> Vec<(u32, String)> {
    let mut out: Vec<(u32, String)> = Vec::new();
    for block in css.split("@font-face").skip(1) {
        let block = block.split('}').next().unwrap_or_default();
        if block.contains("font-style: italic") || block.contains("font-style:italic") {
            continue;
        }
        let weight = block
            .split("font-weight:")
            .nth(1)
            .and_then(|w| w.trim_start().split(|c: char| !c.is_ascii_digit()).next())
            .and_then(|w| w.parse().ok())
            .unwrap_or(400);
        let Some(url) = block.split("url(").skip(1).find_map(|rest| {
            let url = rest.split(')').next()?.trim().trim_matches(['\'', '"']);
            (url.starts_with("https://") && url.to_ascii_lowercase().ends_with(".ttf")).then(|| url.to_owned())
        }) else {
            continue;
        };
        if !out.iter().any(|(w, _)| *w == weight) {
            out.push((weight, url));
        }
    }
    out
}

// ------------------------------------------------------------------ installed fonts

/// Where a font in the fonts folder came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Origin {
    Downloaded,
    Imported,
}

/// A family in the fonts folder and its files (names within the folder).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledFont {
    pub family: String,
    pub files: Vec<String>,
    pub origin: Origin,
    /// The catalog font it was downloaded as.
    #[serde(default)]
    pub id: Option<String>,
}

/// `installed.json`: the fonts LiVox added, by family.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Manifest {
    pub fonts: Vec<InstalledFont>,
}

impl Manifest {
    pub fn path(dir: &Path) -> PathBuf {
        dir.join("installed.json")
    }

    pub fn load(dir: &Path) -> Self {
        std::fs::read_to_string(Self::path(dir)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }

    pub fn save(&self, dir: &Path) -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        write_atomic(&Self::path(dir), serde_json::to_string_pretty(self).map_err(|e| e.to_string())?.as_bytes())
    }

    /// Adds `file` to `family` (made if new).
    pub fn add(&mut self, family: &str, file: &str, origin: Origin, id: Option<&str>) {
        match self.fonts.iter_mut().find(|f| f.family.eq_ignore_ascii_case(family)) {
            Some(font) => {
                if !font.files.iter().any(|f| f.eq_ignore_ascii_case(file)) {
                    font.files.push(file.to_owned());
                }
            }
            None => self.fonts.push(InstalledFont { family: family.to_owned(), files: vec![file.to_owned()], origin, id: id.map(str::to_owned) }),
        }
        self.fonts.sort_by_key(|f| f.family.to_lowercase());
    }

    /// Takes `family` out; its files.
    pub fn remove(&mut self, family: &str) -> Vec<String> {
        let Some(at) = self.fonts.iter().position(|f| f.family.eq_ignore_ascii_case(family)) else { return Vec::new() };
        self.fonts.remove(at).files
    }

    pub fn get(&self, family: &str) -> Option<&InstalledFont> {
        self.fonts.iter().find(|f| f.family.eq_ignore_ascii_case(family))
    }

    /// Whether the catalog font `id` was downloaded.
    pub fn has_id(&self, id: &str) -> bool {
        self.fonts.iter().any(|f| f.id.as_deref() == Some(id))
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let temp = path.with_extension("part");
    std::fs::write(&temp, bytes).and_then(|()| std::fs::rename(&temp, path)).map_err(|e| {
        let _ = std::fs::remove_file(&temp);
        e.to_string()
    })
}

/// Validates `bytes`, writes them as `file` in `dir`, makes the font known to this process and
/// lists it; its family (read from the file, else `fallback`).
fn install(dir: &Path, file: &str, bytes: &[u8], fallback: &str, origin: Origin, id: Option<&str>) -> Result<String, String> {
    let family = match family_name(bytes) {
        Ok(name) => name,
        Err(e) if fallback.trim().is_empty() => return Err(e),
        // A font whose names cannot be read is still a font if it starts as one.
        Err(_) if is_font(bytes) && bytes.len() <= MAX_FONT_BYTES => fallback.trim().to_owned(),
        Err(e) => return Err(e),
    };
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let path = dir.join(file);
    // Replacing a loaded file: let it go first.
    unregister(&path);
    write_atomic(&path, bytes)?;
    if !register(&path) {
        let _ = std::fs::remove_file(&path);
        return Err("Windows did not accept the font".into());
    }
    {
        let _lock = MANIFEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut manifest = Manifest::load(dir);
        manifest.add(&family, file, origin, id);
        manifest.save(dir)?;
    }
    changed();
    Ok(family)
}

/// Downloads the catalog font `font` (Regular and Bold where it has them) into `dir` and makes it
/// usable at once; its family. Fontsource's `.ttf` links first, Google Fonts' when it has none.
pub fn download(font: &CatalogFont, dir: &Path) -> Result<String, String> {
    use crate::platform::sys::{http_get, http_get_bytes};
    let weights = wanted_weights(&font.weights);
    let id = font.id.trim();
    let mut urls = http_get(&format!("{CATALOG_URL}/{id}")).map(|json| fontsource_ttf_urls(&json, &weights)).unwrap_or_default();
    if urls.is_empty() {
        let css = http_get(&google_css_url(&font.family, &weights)).or_else(|_| http_get(&google_css_url(&font.family, &[])))?;
        urls = css_ttf_urls(&css);
    }
    if urls.is_empty() {
        return Err("no .ttf file of this font was found".into());
    }
    let stem = safe_stem(id);
    let mut family = None;
    let mut last_error = String::new();
    for (weight, url) in urls {
        let bytes = match http_get_bytes(&url) {
            Ok(bytes) => bytes,
            Err(e) => {
                last_error = e;
                continue;
            }
        };
        match install(dir, &format!("{stem}-{weight}.ttf"), &bytes, &font.family, Origin::Downloaded, Some(id)) {
            Ok(name) => {
                family.get_or_insert(name);
            }
            Err(e) => last_error = e,
        }
    }
    family.ok_or(last_error)
}

/// Copies the font file `source` into `dir` and makes it usable at once; its family.
pub fn import(source: &Path, dir: &Path) -> Result<String, String> {
    let size = std::fs::metadata(source).map_err(|e| e.to_string())?.len();
    if size > MAX_FONT_BYTES as u64 {
        return Err(format!("the font file is larger than {} MB", MAX_FONT_BYTES >> 20));
    }
    let bytes = std::fs::read(source).map_err(|e| e.to_string())?;
    let family = family_name(&bytes)?;
    let ext = source.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).filter(|e| e == "otf" || e == "ttc").unwrap_or_else(|| "ttf".into());
    let base = safe_stem(source.file_stem().and_then(|s| s.to_str()).unwrap_or(&family));
    let file = (1..)
        .map(|n| if n == 1 { format!("{base}.{ext}") } else { format!("{base}-{n}.{ext}") })
        .find(|f| !dir.join(f).exists() || Manifest::load(dir).get(&family).is_some_and(|i| i.files.contains(f)))
        .expect("a free name");
    install(dir, &file, &bytes, &family, Origin::Imported, None)
}

/// Lets the downloaded or imported `family` go and deletes its files. Text layers using it are
/// drawn with GDI's nearest font from then on.
pub fn remove(family: &str, dir: &Path) -> Result<(), String> {
    let files = {
        let _lock = MANIFEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut manifest = Manifest::load(dir);
        let files = manifest.remove(family);
        manifest.save(dir)?;
        files
    };
    let mut error = None;
    for file in files {
        let path = dir.join(&file);
        unregister(&path);
        if let Err(e) = std::fs::remove_file(&path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            error = Some(e.to_string());
        }
    }
    changed();
    error.map_or(Ok(()), Err)
}

/// At start-up: every font file in the fonts folder made known to this process; how many.
pub fn load_installed() -> usize {
    let Some(dir) = fonts_dir() else { return 0 };
    let Ok(entries) = std::fs::read_dir(&dir) else { return 0 };
    let loaded = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()).is_some_and(|e| ["ttf", "otf", "ttc"].contains(&e.to_ascii_lowercase().as_str())))
        .filter(|p| register(p))
        .count();
    if loaded > 0 {
        changed();
    }
    loaded
}

// ------------------------------------------------------------------ the system's side

/// Makes a font file known to this process only.
#[cfg(windows)]
pub fn register(path: &Path) -> bool {
    use windows::Win32::Graphics::Gdi::{AddFontResourceExW, FR_PRIVATE};
    let wide = windows::core::HSTRING::from(path.as_os_str());
    unsafe { AddFontResourceExW(&wide, FR_PRIVATE, None) > 0 }
}

#[cfg(windows)]
pub fn unregister(path: &Path) -> bool {
    use windows::Win32::Graphics::Gdi::{FR_PRIVATE, RemoveFontResourceExW};
    let wide = windows::core::HSTRING::from(path.as_os_str());
    // Every registration counts: let go of all of them.
    let mut any = false;
    while unsafe { RemoveFontResourceExW(&wide, FR_PRIVATE.0, None) }.as_bool() {
        any = true;
    }
    any
}

/// The font families the system has (and this process added), sorted, without the vertical
/// `@` versions of CJK fonts.
#[cfg(windows)]
pub fn list_system_fonts() -> Vec<String> {
    use windows::Win32::Foundation::LPARAM;
    use windows::Win32::Graphics::Gdi::{CreateCompatibleDC, DEFAULT_CHARSET, DeleteDC, EnumFontFamiliesExW, LOGFONTW, TEXTMETRICW};

    unsafe extern "system" fn add(font: *const LOGFONTW, _: *const TEXTMETRICW, _: u32, list: LPARAM) -> i32 {
        unsafe {
            let names = &mut *(list.0 as *mut Vec<String>);
            let face = &(*font).lfFaceName;
            let len = face.iter().position(|&c| c == 0).unwrap_or(face.len());
            names.push(String::from_utf16_lossy(&face[..len]));
        }
        1
    }
    let mut names: Vec<String> = Vec::new();
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return names;
        }
        let wanted = LOGFONTW { lfCharSet: DEFAULT_CHARSET, ..Default::default() };
        EnumFontFamiliesExW(dc, &wanted, Some(add), LPARAM(&mut names as *mut Vec<String> as isize), 0);
        let _ = DeleteDC(dc);
    }
    tidy_families(names)
}

/// Linux: GDI's private fonts do not exist; text layers are Windows-only. The families fontconfig
/// lists, if it is there.
#[cfg(not(windows))]
pub fn register(_path: &Path) -> bool {
    false
}

#[cfg(not(windows))]
pub fn unregister(_path: &Path) -> bool {
    false
}

#[cfg(not(windows))]
pub fn list_system_fonts() -> Vec<String> {
    let out = std::process::Command::new("fc-list").args([":", "family"]).output();
    let names = out.ok().map(|o| String::from_utf8_lossy(&o.stdout).lines().filter_map(|l| l.split(',').next()).map(str::to_owned).collect()).unwrap_or_default();
    tidy_families(names)
}

/// Sorted, each once, without vertical (`@`) and empty names.
fn tidy_families(mut names: Vec<String>) -> Vec<String> {
    names.retain(|n| !n.trim().is_empty() && !n.starts_with('@'));
    names.sort_by_key(|n| n.to_lowercase());
    names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    names
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A minimal font file: the TrueType header, a table directory with a `name` table holding
    /// `names` (platform, encoding, language, name id, bytes).
    pub(crate) fn font_with_names(magic: &[u8; 4], names: &[(u16, u16, u16, u16, Vec<u8>)]) -> Vec<u8> {
        let mut storage = Vec::new();
        let mut records = Vec::new();
        for (platform, encoding, language, id, bytes) in names {
            for v in [*platform, *encoding, *language, *id, bytes.len() as u16, storage.len() as u16] {
                records.extend_from_slice(&v.to_be_bytes());
            }
            storage.extend_from_slice(bytes);
        }
        let mut table = Vec::new();
        table.extend_from_slice(&0u16.to_be_bytes());
        table.extend_from_slice(&(names.len() as u16).to_be_bytes());
        table.extend_from_slice(&(6 + records.len() as u16).to_be_bytes());
        table.extend(records);
        table.extend(storage);
        let mut file = magic.to_vec();
        file.extend_from_slice(&1u16.to_be_bytes()); // one table
        file.extend_from_slice(&[0; 6]);
        file.extend_from_slice(b"name");
        file.extend_from_slice(&0u32.to_be_bytes()); // checksum
        file.extend_from_slice(&28u32.to_be_bytes()); // offset: 12 + 16
        file.extend_from_slice(&(table.len() as u32).to_be_bytes());
        file.extend(table);
        file
    }

    fn utf16be(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(u16::to_be_bytes).collect()
    }

    #[test]
    fn the_family_name_is_read_from_the_font_file() {
        // Windows UTF-16BE, English, name 1.
        let font = font_with_names(&[0, 1, 0, 0], &[(3, 1, 0x0409, 1, utf16be("Bebas Neue")), (3, 1, 0x0409, 2, utf16be("Regular"))]);
        assert_eq!(family_name(&font).unwrap(), "Bebas Neue");
        // Mac ASCII only, in an OpenType (CFF) file.
        let font = font_with_names(b"OTTO", &[(1, 0, 0, 1, b"Press Start 2P".to_vec())]);
        assert_eq!(family_name(&font).unwrap(), "Press Start 2P");
        // Name 1 is GDI's; English before another language; Windows before Mac.
        let font = font_with_names(
            b"true",
            &[(3, 1, 0x0409, 16, utf16be("Poppins")), (1, 0, 0, 1, b"Poppins Mac".to_vec()), (3, 1, 0x0411, 1, utf16be("ポピンズ")), (3, 1, 0x0409, 1, utf16be("Poppins Medium"))],
        );
        assert_eq!(family_name(&font).unwrap(), "Poppins Medium");
        // Only the typographic family.
        let font = font_with_names(&[0, 1, 0, 0], &[(3, 1, 0x0409, 16, utf16be("Orbitron"))]);
        assert_eq!(family_name(&font).unwrap(), "Orbitron");
    }

    #[test]
    fn a_file_that_is_no_font_is_refused_safely() {
        assert!(family_name(b"").is_err());
        assert!(family_name(b"PK\x03\x04 a zip file").is_err());
        assert!(family_name(b"<html>not found</html>").is_err());
        let good = font_with_names(&[0, 1, 0, 0], &[(3, 1, 0x0409, 1, utf16be("Bangers"))]);
        // Cut anywhere: an error, never a panic.
        for cut in 0..good.len() {
            let _ = family_name(&good[..cut]);
        }
        assert!(family_name(&good[..good.len() - 4]).is_err());
        // A table directory pointing far outside the file.
        let mut wild = good.clone();
        wild[20..24].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(family_name(&wild).is_err());
        // No name table.
        let mut nameless = good.clone();
        nameless[12..16].copy_from_slice(b"cmap");
        assert!(family_name(&nameless).is_err());
        // Too large, whatever it holds.
        let mut huge = good.clone();
        huge.resize(MAX_FONT_BYTES + 1, 0);
        assert!(family_name(&huge).unwrap_err().contains("25"));
        assert!(is_font(b"ttcf....") && is_font(b"OTTO") && !is_font(b"wOF2"));
    }

    #[test]
    fn face_names_fall_back_and_fit_gdi() {
        assert_eq!(face_name(""), "Segoe UI");
        assert_eq!(face_name("  Bebas Neue "), "Bebas Neue");
        let long = "A Very Long Font Family Name Indeed Yes";
        assert_eq!(face_name(long).encode_utf16().count(), 31);
        // A character outside the BMP takes two units and is never cut in half.
        let emoji = format!("{}😀", "x".repeat(30));
        assert_eq!(face_name(&emoji), "x".repeat(30));
    }

    #[test]
    fn the_catalog_and_the_ttf_links_are_read() {
        let json = r#"[
            {"id":"bebas-neue","family":"Bebas Neue","subsets":["latin","latin-ext"],"weights":[400],"styles":["normal"],"category":"display"},
            {"id":"poppins","family":"Poppins","subsets":["latin"],"weights":[100,400,700,900],"category":"sans-serif","license":"OFL-1.1"},
            {"id":"","family":"Nameless"},
            {"family":"No id"},
            {"id":"abel","family":"Abel"}
        ]"#;
        let fonts = parse_catalog(json).unwrap();
        let names: Vec<&str> = fonts.iter().map(|f| f.family.as_str()).collect();
        assert_eq!(names, ["Abel", "Bebas Neue", "Poppins"]);
        assert_eq!(fonts[2].weights, [100, 400, 700, 900]);
        assert!(parse_catalog("{oops").is_err());

        assert_eq!(wanted_weights(&[100, 400, 700, 900]), [400, 700]);
        assert_eq!(wanted_weights(&[400]), [400]);
        assert_eq!(wanted_weights(&[300, 700]), [300, 700]);
        assert_eq!(wanted_weights(&[]), [400]);

        let one = r#"{"id":"bebas-neue","defSubset":"latin","variants":{"400":{"normal":{
            "latin-ext":{"url":{"ttf":"https://cdn.example/latin-ext-400-normal.ttf"}},
            "latin":{"url":{"woff2":"https://cdn.example/latin-400-normal.woff2","ttf":"https://cdn.example/latin-400-normal.ttf"}}},
            "italic":{"latin":{"url":{"ttf":"https://cdn.example/latin-400-italic.ttf"}}}},
            "700":{"normal":{"cyrillic":{"url":{"ttf":"https://cdn.example/cyrillic-700-normal.ttf"}}}}}}"#;
        assert_eq!(
            fontsource_ttf_urls(one, &[400, 700, 900]),
            [(400, "https://cdn.example/latin-400-normal.ttf".to_owned()), (700, "https://cdn.example/cyrillic-700-normal.ttf".to_owned())]
        );
        assert!(fontsource_ttf_urls(r#"{"id":"x"}"#, &[400]).is_empty());
        assert!(fontsource_ttf_urls("not json", &[400]).is_empty());

        let css = "/* latin */\n@font-face {\n  font-family: 'Poppins';\n  font-style: normal;\n  font-weight: 400;\n  src: url(https://fonts.gstatic.com/s/poppins/v22/pxiEyp8kv8JHgFVrFJA.ttf) format('truetype');\n}\n\
                   @font-face {\n  font-family: 'Poppins';\n  font-style: italic;\n  font-weight: 400;\n  src: url(https://fonts.gstatic.com/s/poppins/v22/italic.ttf) format('truetype');\n}\n\
                   @font-face {\n  font-family: 'Poppins';\n  font-style: normal;\n  font-weight: 700;\n  src: url('https://fonts.gstatic.com/s/poppins/v22/pxiByp8kv8JHgFVrLCz7V1s.ttf') format('truetype');\n}\n\
                   @font-face { font-family: 'X'; src: url(https://fonts.gstatic.com/x.woff2) format('woff2'); }";
        assert_eq!(
            css_ttf_urls(css),
            [
                (400, "https://fonts.gstatic.com/s/poppins/v22/pxiEyp8kv8JHgFVrFJA.ttf".to_owned()),
                (700, "https://fonts.gstatic.com/s/poppins/v22/pxiByp8kv8JHgFVrLCz7V1s.ttf".to_owned())
            ]
        );
        assert_eq!(google_css_url("Bebas Neue", &[400]), "https://fonts.googleapis.com/css2?family=Bebas+Neue");
        assert_eq!(google_css_url("Press Start 2P", &[700, 400]), "https://fonts.googleapis.com/css2?family=Press+Start+2P:wght@400;700");
        assert_eq!(google_css_url("Noto Sans & Co", &[]), "https://fonts.googleapis.com/css2?family=Noto+Sans+%26+Co");
    }

    #[test]
    fn cached_files_get_safe_names_and_the_manifest_reads_back() {
        assert_eq!(safe_stem("Bebas Neue"), "bebas-neue");
        assert_eq!(safe_stem("press-start-2p"), "press-start-2p");
        assert_eq!(safe_stem("..\\..\\Windows\\evil:name?"), "windows-evil-name");
        assert_eq!(safe_stem("  "), "font");
        assert_eq!(safe_stem("ポピンズ"), "font");

        let dir = std::env::temp_dir().join(format!("livox-fonts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut manifest = Manifest::default();
        manifest.add("Poppins", "poppins-400.ttf", Origin::Downloaded, Some("poppins"));
        manifest.add("poppins", "poppins-700.ttf", Origin::Downloaded, Some("poppins"));
        manifest.add("Poppins", "poppins-700.ttf", Origin::Downloaded, Some("poppins"));
        manifest.add("Bangers", "bangers.ttf", Origin::Imported, None);
        manifest.save(&dir).unwrap();
        let back = Manifest::load(&dir);
        assert_eq!(back, manifest);
        assert_eq!(back.fonts[0].family, "Bangers", "sorted by family");
        assert_eq!(back.get("POPPINS").unwrap().files, ["poppins-400.ttf", "poppins-700.ttf"]);
        assert!(back.has_id("poppins") && !back.has_id("bangers"));
        let mut back = back;
        assert_eq!(back.remove("Poppins"), ["poppins-400.ttf", "poppins-700.ttf"]);
        assert!(back.remove("Poppins").is_empty());
        back.save(&dir).unwrap();
        assert_eq!(Manifest::load(&dir).fonts.len(), 1);
        std::fs::write(Manifest::path(&dir), "garbage").unwrap();
        assert_eq!(Manifest::load(&dir), Manifest::default(), "a damaged manifest is an empty one");
        // The catalog cache, and its age.
        let catalog = Catalog { fonts: parse_catalog(r#"[{"id":"abel","family":"Abel"}]"#).unwrap(), fetched_at_unix: now_unix() };
        catalog.save(&dir).unwrap();
        assert_eq!(Catalog::load(&dir), catalog);
        assert!(!catalog.is_stale());
        assert!(Catalog { fetched_at_unix: 1, ..catalog }.is_stale());
        assert!(Catalog::default().is_stale());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn importing_refuses_what_is_no_font_and_leaves_nothing_behind() {
        let dir = std::env::temp_dir().join(format!("livox-import-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fake = std::env::temp_dir().join(format!("livox-fake-{}.ttf", std::process::id()));
        std::fs::write(&fake, b"<html>404</html>").unwrap();
        assert!(import(&fake, &dir).is_err());
        assert!(!dir.join("livox-fake.ttf").exists());
        assert!(Manifest::load(&dir).fonts.is_empty());
        let _ = std::fs::remove_file(&fake);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A real font of the system read, made private to this process in a folder of ours, used,
    /// and let go again.
    #[cfg(windows)]
    #[test]
    fn a_font_file_is_imported_privately_and_removed() {
        let windir = std::env::var_os("WINDIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let Some(source) = ["consola.ttf", "arial.ttf", "segoeui.ttf"].iter().map(|f| windir.join("Fonts").join(f)).find(|p| p.exists()) else {
            eprintln!("skipped: no system font file to copy");
            return;
        };
        let expected = family_name(&std::fs::read(&source).unwrap()).unwrap();
        assert!(["Consolas", "Arial", "Segoe UI"].contains(&expected.as_str()), "{expected}");
        let dir = std::env::temp_dir().join(format!("livox-private-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let before = generation();
        assert_eq!(import(&source, &dir).unwrap(), expected);
        assert!(generation() > before, "text pictures are drawn again");
        let manifest = Manifest::load(&dir);
        let installed = manifest.get(&expected).unwrap();
        assert_eq!(installed.origin, Origin::Imported);
        assert!(dir.join(&installed.files[0]).exists());
        assert!(list_system_fonts().iter().any(|f| f == &expected));
        remove(&expected, &dir).unwrap();
        assert!(Manifest::load(&dir).fonts.is_empty());
        assert!(!dir.join(&installed.files[0]).exists(), "its file is deleted");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The whole way, over the network: the catalog, then Bebas Neue (one weight) and Poppins
    /// (Regular and Bold) downloaded, registered and drawn. By hand: `cargo test -- --ignored
    /// fonts_are_downloaded`.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn fonts_are_downloaded_from_the_catalog_and_drawn() {
        let dir = std::env::temp_dir().join(format!("livox-download-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let catalog = Catalog::fetch(&dir).unwrap();
        eprintln!("catalog: {} fonts", catalog.fonts.len());
        assert!(catalog.fonts.len() > 1000);
        for (id, family, files) in [("bebas-neue", "Bebas Neue", 1), ("poppins", "Poppins", 2)] {
            let font = catalog.fonts.iter().find(|f| f.id == id).unwrap();
            assert_eq!(download(font, &dir).unwrap(), family);
            let installed = Manifest::load(&dir).get(family).unwrap().clone();
            eprintln!("{family}: {:?}", installed.files);
            assert_eq!(installed.files.len(), files);
            let look = crate::overlay::TextLook::of(&crate::scene::TextItem { font_family: family.into(), font_size: 40.0, ..Default::default() }, 1080);
            let drawn = crate::overlay::draw_text("LiVox 123", &look).unwrap();
            let segoe = crate::overlay::draw_text("LiVox 123", &crate::overlay::TextLook { font_family: DEFAULT_FAMILY.into(), ..look.clone() }).unwrap();
            assert!(drawn.width != segoe.width || drawn.rgba != segoe.rgba, "{family} is drawn, not Segoe UI");
            remove(family, &dir).unwrap();
        }
        // The fallback: Google Fonts answers a client that is no browser with .ttf links.
        let css = crate::platform::sys::http_get(&google_css_url("Bangers", &[400])).unwrap();
        let urls = css_ttf_urls(&css);
        eprintln!("google: {urls:?}");
        let bytes = crate::platform::sys::http_get_bytes(&urls[0].1).unwrap();
        assert_eq!(family_name(&bytes).unwrap(), "Bangers");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn the_system_fonts_are_listed_without_vertical_names() {
        let fonts = list_system_fonts();
        assert!(fonts.iter().any(|f| f == "Segoe UI"), "{} fonts", fonts.len());
        assert!(!fonts.iter().any(|f| f.starts_with('@')));
        assert!(fonts.windows(2).all(|w| w[0].to_lowercase() <= w[1].to_lowercase()));
    }
}
