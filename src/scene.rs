//! Scenes: what goes on the recorded picture, layer by layer. A scene is an ordered list of
//! items (the first at the bottom), each a capture, the webcam, a picture or a text, with where it
//! goes on the canvas relative to the canvas size (so it stays in place when the size changes).
//!
//! The platform compositor draws a [`Composition`]: the active scene resolved for one canvas size,
//! with the pictures of images and texts already made (`overlay`). The maths of where each layer
//! lands is here, shared by the compositor and the preview, and tested without a GPU.

use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::camera::{self, CameraConfig, Place};
use crate::config::Region;
use crate::i18n::tr;
use crate::overlay::Bitmap;

/// Scenes that can have a hotkey of their own (Settings › Hotkeys).
pub const SCENE_HOTKEYS: usize = 6;
/// More would not fit the dock usefully, and guards a hand-edited file.
pub const MAX_SCENES: usize = 32;
/// Layers per scene, likewise.
pub const MAX_ITEMS: usize = 64;
/// The smallest share of the canvas an item can be resized to.
pub const MIN_SIZE: f32 = 0.05;
/// Largest an item gets, as a share of the canvas: zoomed in four times.
pub const MAX_SIZE: f32 = 4.0;
/// Texts and borders are sized for a 1080-pixel-high canvas and scale with it.
pub const REFERENCE_HEIGHT: f32 = 1080.0;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Scene {
    pub name: String,
    /// Bottom to top.
    pub items: Vec<SceneItem>,
}

impl Default for Scene {
    fn default() -> Self {
        Self { name: tr!("Escena", "Scene").to_owned(), items: Vec::new() }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SceneItem {
    pub id: u64,
    #[serde(default)]
    pub name: String,
    #[serde(default = "yes")]
    pub visible: bool,
    /// Not moved or resized on the preview.
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub transform: Transform,
    pub kind: LayerKind,
}

fn yes() -> bool {
    true
}

/// Where an item goes, as shares of the canvas (0 to 1): its top-left corner and size, the part
/// of its picture cut off at each side, and how opaque it is.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Transform {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub crop: Crop,
    pub opacity: f32,
}

impl Default for Transform {
    /// The whole canvas.
    fn default() -> Self {
        Self { x: 0.0, y: 0.0, w: 1.0, h: 1.0, crop: Crop::default(), opacity: 1.0 }
    }
}

impl Transform {
    pub fn at(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h, ..Self::default() }.clamped()
    }

    /// Within reason, as in OBS Studio: the size between `MIN_SIZE` and `MAX_SIZE` (zoomed in
    /// past the canvas too), the item free to hang off any edge as long as a strip of it (5 % of
    /// the canvas, or half the item if smaller) stays on the canvas to grab it again. A
    /// hand-edited file may say anything.
    pub fn clamped(self) -> Self {
        let unit = |v: f32, default: f32| if v.is_finite() { v } else { default };
        let w = unit(self.w, 1.0).clamp(MIN_SIZE, MAX_SIZE);
        let h = unit(self.h, 1.0).clamp(MIN_SIZE, MAX_SIZE);
        let (mx, my) = (0.05f32.min(w * 0.5), 0.05f32.min(h * 0.5));
        let x = unit(self.x, 0.0).clamp(mx - w, 1.0 - mx);
        let y = unit(self.y, 0.0).clamp(my - h, 1.0 - my);
        Self { x, y, w, h, crop: self.crop.clamped(), opacity: unit(self.opacity, 1.0).clamp(0.0, 1.0) }
    }

    pub fn rect(&self, (cw, ch): (u32, u32)) -> RectF {
        RectF { x: self.x * cw as f32, y: self.y * ch as f32, w: self.w * cw as f32, h: self.h * ch as f32 }
    }
}

/// Shares of a picture cut off at each side.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Crop {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl Crop {
    /// At least 5 % of the picture is left in each direction.
    pub fn clamped(self) -> Self {
        let unit = |v: f32| if v.is_finite() { v.clamp(0.0, 0.95) } else { 0.0 };
        let (mut c, keep) = (Self { left: unit(self.left), top: unit(self.top), right: unit(self.right), bottom: unit(self.bottom) }, 0.95);
        if c.left + c.right > keep {
            let k = keep / (c.left + c.right);
            (c.left, c.right) = (c.left * k, c.right * k);
        }
        if c.top + c.bottom > keep {
            let k = keep / (c.top + c.bottom);
            (c.top, c.bottom) = (c.top * k, c.bottom * k);
        }
        c
    }

    /// Both crops together: `inner` is a share of what `self` leaves.
    pub fn then(self, inner: Self) -> Self {
        let (w, h) = (1.0 - self.left - self.right, 1.0 - self.top - self.bottom);
        Self {
            left: self.left + inner.left * w,
            right: self.right + inner.right * w,
            top: self.top + inner.top * h,
            bottom: self.bottom + inner.bottom * h,
        }
    }

    /// The part of a `size` picture left, in pixels.
    fn size_of(self, (w, h): (u32, u32)) -> (f32, f32) {
        (w as f32 * (1.0 - self.left - self.right), h as f32 * (1.0 - self.top - self.bottom))
    }

    fn is_none(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum LayerKind {
    Display(CaptureItem),
    Window(CaptureItem),
    Webcam(WebcamItem),
    Image(ImageItem),
    Text(TextItem),
    /// A web page (an alert or widget), drawn by a headless browser with its background clear.
    Browser(BrowserItem),
    /// A phone's screen, from Phone Mirroring's receiver (Android or iPhone).
    PhoneMirror(PhoneMirrorItem),
}

impl LayerKind {
    pub fn is_capture(&self) -> bool {
        matches!(self, Self::Display(_) | Self::Window(_))
    }

    pub fn capture(&self) -> Option<&CaptureItem> {
        match self {
            Self::Display(c) | Self::Window(c) => Some(c),
            _ => None,
        }
    }

    pub fn capture_mut(&mut self) -> Option<&mut CaptureItem> {
        match self {
            Self::Display(c) | Self::Window(c) => Some(c),
            _ => None,
        }
    }

    /// The kind's name, as the Sources dock shows it.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Display(_) => tr!("Captura de pantalla", "Display Capture"),
            Self::Window(_) => tr!("Captura de ventana", "Window Capture"),
            Self::Webcam(_) => tr!("Dispositivo de captura de vídeo", "Video Capture Device"),
            Self::Image(_) => tr!("Imagen", "Image"),
            Self::Text(_) => tr!("Texto", "Text"),
            Self::Browser(_) => tr!("Navegador", "Browser"),
            Self::PhoneMirror(_) => tr!("Duplicación del teléfono", "Phone Mirroring"),
        }
    }
}

/// A phone's screen mirrored into the scene.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PhoneMirrorItem {
    pub fit: Fit,
    /// When the phone turns (portrait to landscape and back) the box turns with it, keeping its
    /// centre and its long side (`refit_for_picture`).
    pub follow_rotation: bool,
    /// The black bars a phone app puts around a screen of another shape (a 20:9 phone in a 16:9
    /// picture) are cut off as they are found (`phone::BarTracker`), before the crop set by hand.
    #[serde(default = "yes")]
    pub auto_crop_black_bars: bool,
}

impl Default for PhoneMirrorItem {
    fn default() -> Self {
        Self { fit: Fit::Contain, follow_rotation: true, auto_crop_black_bars: true }
    }
}

/// A box for a phone's screen on a `canvas`: a portrait phone's shape, 80 % of the canvas high
/// (and no wider than it), at the right of a landscape canvas or centred on a vertical one.
pub fn phone_box(canvas: (u32, u32), picture: (u32, u32)) -> Transform {
    let base = if canvas.0 >= canvas.1 { Transform::at(0.55, 0.1, 0.4, 0.8) } else { Transform::at(0.1, 0.1, 0.8, 0.8) };
    let (pw, ph) = (picture.0.max(1) as f32, picture.1.max(1) as f32);
    let (cw, ch) = (canvas.0.max(1) as f32, canvas.1.max(1) as f32);
    let long = 0.8 * ch;
    let (mut w, mut h) = if ph >= pw { (long * pw / ph, long) } else { (long, long * ph / pw) };
    let k = (0.9 * cw / w).min(1.0);
    (w, h) = (w * k, h * k);
    let r = base.rect(canvas);
    let (cx, cy) = (r.x + r.w / 2.0, r.y + r.h / 2.0);
    let x = (cx - w / 2.0).clamp(0.0, (cw - w).max(0.0));
    let y = (cy - h / 2.0).clamp(0.0, (ch - h).max(0.0));
    Transform { x: x / cw, y: y / ch, w: w / cw, h: h / ch, ..Transform::default() }.clamped()
}

/// The box `t` turned for a phone picture that changed orientation: the picture's shape, the
/// same centre and long side (smaller if it no longer fits the canvas), kept on the canvas. The
/// crop and opacity stay.
pub fn refit_for_picture(t: Transform, canvas: (u32, u32), picture: (u32, u32)) -> Transform {
    let (cw, ch) = (canvas.0.max(1) as f32, canvas.1.max(1) as f32);
    let (pw, ph) = (picture.0.max(1) as f32, picture.1.max(1) as f32);
    let r = t.rect(canvas);
    let long = r.w.max(r.h);
    let (mut w, mut h) = if ph >= pw { (long * pw / ph, long) } else { (long, long * ph / pw) };
    let k = (cw / w).min(ch / h).min(1.0);
    (w, h) = (w * k, h * k);
    let (cx, cy) = (r.x + r.w / 2.0, r.y + r.h / 2.0);
    let x = (cx - w / 2.0).clamp(0.0, (cw - w).max(0.0));
    let y = (cy - h / 2.0).clamp(0.0, (ch - h).max(0.0));
    Transform { x: x / cw, y: y / ch, w: w / cw, h: h / ch, ..t }.clamped()
}

/// How a picture fills the box it is given.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fit {
    /// All of it, as large as fits, centred (bands where the shapes differ). Saved as "Fit", as
    /// it always was.
    #[default]
    #[serde(rename = "Fit")]
    Contain,
    /// The whole box, the picture squashed or stretched if the shapes differ.
    Stretch,
    /// The whole box, the picture's sides cut off where the shapes differ.
    Fill,
}

/// A screen or a window.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureItem {
    /// The source's label, as `capture::list_sources` gives it (a window is found again by its
    /// application when its title changes).
    pub label: String,
    pub cursor: bool,
    /// Record only this part of the source.
    pub region: Option<Region>,
    /// Stretch a source narrower than 16:9 to the 16:9 frame (landscape canvas).
    pub stretch_16_9: bool,
    pub fit: Fit,
    /// A blurred copy of the source fills the canvas behind it (vertical canvas, Fit + Blur).
    pub blur_fill: bool,
    /// Smooth motion blur of the captured picture (only this layer: texts, images, the webcam
    /// and browsers stay sharp).
    pub motion_blur: MotionBlur,
}

impl Default for CaptureItem {
    fn default() -> Self {
        Self { label: String::new(), cursor: true, region: None, stretch_16_9: false, fit: Fit::Contain, blur_fill: false, motion_blur: MotionBlur::default() }
    }
}

/// How the motion blur is made.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MotionBlurMode {
    /// Each picture smeared along the way things move in it, measured against the last one: for
    /// sources at the recording's frame rate (60 FPS games, phone mirroring).
    #[default]
    Directional,
    /// The last few pictures averaged, newest strongest, as a camera's open shutter does: for
    /// sources faster than the recording (120 FPS and up).
    FrameBlend,
}

/// Smooth motion blur of a screen or window capture.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MotionBlur {
    pub enabled: bool,
    pub mode: MotionBlurMode,
    /// How long the smear is, as a share of the way moved in one frame (1: a 360° shutter).
    pub strength: f32,
    /// Directional: taps along the motion (4 to 12). Frame Blend: pictures averaged (2 to 8).
    pub samples: u8,
    /// Only while recording, the replay buffer or a stream runs; the preview stays sharp.
    pub recording_only: bool,
}

impl Default for MotionBlur {
    fn default() -> Self {
        Self { enabled: false, mode: MotionBlurMode::Directional, strength: 0.55, samples: 8, recording_only: false }
    }
}

/// Ready-made motion blur settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MotionPreset {
    Subtle,
    Montage,
    Cinematic,
}

impl MotionPreset {
    pub const ALL: [Self; 3] = [Self::Subtle, Self::Montage, Self::Cinematic];

    pub fn label(self) -> &'static str {
        match self {
            Self::Subtle => tr!("Sutil", "Subtle"),
            Self::Montage => tr!("Montaje", "Montage"),
            Self::Cinematic => tr!("Cinematográfico", "Cinematic"),
        }
    }

    /// Its strength, and its samples in `mode`.
    pub fn settings(self, mode: MotionBlurMode) -> (f32, u8) {
        match (self, mode) {
            (Self::Subtle, MotionBlurMode::Directional) => (0.35, 6),
            (Self::Montage, MotionBlurMode::Directional) => (0.6, 8),
            (Self::Cinematic, MotionBlurMode::Directional) => (0.9, 12),
            (Self::Subtle, MotionBlurMode::FrameBlend) => (0.35, 3),
            (Self::Montage, MotionBlurMode::FrameBlend) => (0.6, 5),
            (Self::Cinematic, MotionBlurMode::FrameBlend) => (0.9, 8),
        }
    }
}

impl MotionBlur {
    /// The samples `mode` takes.
    pub fn sample_range(mode: MotionBlurMode) -> std::ops::RangeInclusive<u8> {
        match mode {
            // Light enough for an entry-level GPU (a GT 1030) under a 3D game; settings with
            // more taps are brought down to 12.
            MotionBlurMode::Directional => 4..=12,
            MotionBlurMode::FrameBlend => 2..=8,
        }
    }

    /// Within range: strength 0 to 1 (the default if not a number), samples within the mode's.
    pub fn clamped(self) -> Self {
        let strength = if self.strength.is_finite() { self.strength.clamp(0.0, 1.0) } else { Self::default().strength };
        let range = Self::sample_range(self.mode);
        Self { strength, samples: self.samples.clamp(*range.start(), *range.end()), ..self }
    }

    /// Whether it is drawn now: on, not nothing, and (if only while recording) with an output
    /// running.
    pub fn active(&self, output_running: bool) -> bool {
        self.enabled && self.strength > 0.0 && (!self.recording_only || output_running)
    }

    pub fn apply_preset(&mut self, preset: MotionPreset) {
        (self.strength, self.samples) = preset.settings(self.mode);
    }

    /// The preset it is set to, if any.
    pub fn preset(&self) -> Option<MotionPreset> {
        MotionPreset::ALL.into_iter().find(|p| {
            let (strength, samples) = p.settings(self.mode);
            (strength - self.strength).abs() < 0.005 && samples == self.samples
        })
    }

    /// Another mode, its samples brought within the new mode's range (the same preset if it was
    /// one).
    pub fn set_mode(&mut self, mode: MotionBlurMode) {
        let preset = self.preset();
        self.mode = mode;
        match preset {
            Some(p) => self.apply_preset(p),
            None => *self = self.clamped(),
        }
    }
}

/// The motion blur's arithmetic, shared by the compositor (Windows) and the tests.
pub mod motion {
    /// The low-resolution pictures motion is measured on are this much smaller.
    pub const DOWNSCALE: u32 = 10;
    /// ... but at least this big.
    pub const MIN_SIDE: u32 = 32;
    /// How far (in low-resolution pixels) a patch is looked for in the last picture: 4 is 40
    /// pixels of the source a frame.
    pub const SEARCH: i32 = 4;
    /// Shorter motion (low-resolution pixels) is no motion: a still HUD stays sharp.
    pub const DEADZONE: f32 = 0.35;
    /// Longest motion kept (low-resolution pixels).
    pub const MAX_LENGTH: f32 = SEARCH as f32;
    /// A patch whose best match is further off than this (mean luma difference) is not found in
    /// the last picture (a scene cut, something new): it gets no blur.
    pub const MATCH_THRESHOLD: f32 = 0.08;
    /// How much of the last motion field is kept, against flicker.
    pub const TEMPORAL: f32 = 0.3;

    /// The size motion is measured at for a `size` source.
    pub fn low_size((w, h): (u32, u32)) -> (u32, u32) {
        ((w / DOWNSCALE).max(MIN_SIDE).min(w.max(1)), (h / DOWNSCALE).max(MIN_SIDE).min(h.max(1)))
    }

    /// Gaussian weights of `taps` samples spread evenly over the smear, the middle strongest;
    /// they add up to 1.
    pub fn tap_weights(taps: usize) -> Vec<f32> {
        let taps = taps.max(1);
        let sigma = 0.35f32;
        let raw: Vec<f32> = (0..taps)
            .map(|i| {
                let t = if taps == 1 { 0.0 } else { i as f32 / (taps - 1) as f32 - 0.5 };
                (-(t * t) / (2.0 * sigma * sigma)).exp()
            })
            .collect();
        let sum: f32 = raw.iter().sum();
        raw.into_iter().map(|w| w / sum).collect()
    }

    /// Weights of the last `frames` pictures, newest first, falling off exponentially (faster
    /// at low strength); they add up to 1.
    pub fn frame_weights(frames: usize, strength: f32) -> Vec<f32> {
        let frames = frames.max(1);
        let decay = 1.6 - 1.45 * strength.clamp(0.0, 1.0);
        let raw: Vec<f32> = (0..frames).map(|age| (-(age as f32) * decay).exp()).collect();
        let sum: f32 = raw.iter().sum();
        raw.into_iter().map(|w| w / sum).collect()
    }

    /// The opacity each picture is drawn with, oldest first, over the ones before it, so the
    /// result is the weighted average (`weights` newest first): a running average.
    pub fn blend_opacities(weights: &[f32]) -> Vec<f32> {
        let mut total = 0.0;
        weights
            .iter()
            .rev()
            .map(|&w| {
                total += w;
                if total > 0.0 { w / total } else { 0.0 }
            })
            .collect()
    }

    /// (`ps_smooth` in the compositor's motion shader does the same on the GPU.)
    #[cfg(test)]
    /// How much of a motion `length` long is kept: none within the deadzone, then shortened by
    /// it, at most `max`.
    pub fn kept_length(length: f32, deadzone: f32, max: f32) -> f32 {
        if length.is_finite() { (length - deadzone).clamp(0.0, max.max(0.0)) } else { 0.0 }
    }

    /// (`ps_smooth` in the compositor's motion shader does the same on the GPU.)
    #[cfg(test)]
    /// A motion vector with its length kept as `kept_length` says.
    pub fn shape_velocity([x, y]: [f32; 2], deadzone: f32, max: f32) -> [f32; 2] {
        let length = (x * x + y * y).sqrt();
        // NaN included: no direction to keep.
        if length.is_nan() || length <= 1e-6 {
            return [0.0, 0.0];
        }
        let k = kept_length(length, deadzone, max) / length;
        [x * k, y * k]
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct WebcamItem {
    pub device: String,
    pub name: String,
    /// Where it goes, keeping the camera's shape (see `camera::overlay_rect`).
    pub place: Place,
    /// Instead of `place`: this box of the canvas, filled (Split Screen on a vertical canvas).
    pub fill: Option<Transform>,
    pub style: WebcamStyle,
}


/// How the webcam's picture is shaped.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WebcamStyle {
    /// Mirrored, as the camera apps show it.
    pub flip_h: bool,
    pub crop: CameraCrop,
    /// Corner rounding, as a share of the shorter side (0.5 is fully round).
    pub corner_radius: f32,
    /// A circle: square, fully round.
    pub circle: bool,
    /// Border thickness in pixels of a 1080-high canvas; 0 for none.
    pub border: f32,
    pub border_color: [u8; 3],
    pub chroma: ChromaKey,
}

impl Default for WebcamStyle {
    fn default() -> Self {
        Self { flip_h: false, crop: CameraCrop::Original, corner_radius: 0.0, circle: false, border: 0.0, border_color: [255, 255, 255], chroma: ChromaKey::default() }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum CameraCrop {
    #[default]
    Original,
    FourThree,
    Square,
    Custom(Crop),
}

impl CameraCrop {
    pub const PRESETS: [Self; 3] = [Self::Original, Self::FourThree, Self::Square];

    pub fn label(self) -> &'static str {
        match self {
            Self::Original => tr!("Original", "Original"),
            Self::FourThree => "4:3",
            Self::Square => "1:1",
            Self::Custom(_) => tr!("Personalizado", "Custom"),
        }
    }
}

impl WebcamStyle {
    /// What is cut off a `camera`-sized picture: the crop asked for, then the centre square for a
    /// circle.
    pub fn crop_for(&self, camera: (u32, u32)) -> Crop {
        let aspect = |ratio: f32| centre_crop(camera, ratio);
        let crop = match self.crop {
            CameraCrop::Original => Crop::default(),
            CameraCrop::FourThree => aspect(4.0 / 3.0),
            CameraCrop::Square => aspect(1.0),
            CameraCrop::Custom(c) => c.clamped(),
        };
        if self.circle {
            let left = crop.size_of(camera);
            crop.then(centre_crop((left.0.round() as u32, left.1.round() as u32), 1.0))
        } else {
            crop
        }
    }
}

/// The crop that leaves the centre of a `size` picture at `ratio` (width / height).
fn centre_crop((w, h): (u32, u32), ratio: f32) -> Crop {
    let (w, h) = (w.max(1) as f32, h.max(1) as f32);
    if w / h > ratio {
        let cut = (1.0 - h * ratio / w) / 2.0;
        Crop { left: cut, right: cut, ..Crop::default() }
    } else {
        let cut = (1.0 - w / ratio / h) / 2.0;
        Crop { top: cut, bottom: cut, ..Crop::default() }
    }
}

/// Green screen, as OBS Studio's Chroma Key filter.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChromaKey {
    pub enabled: bool,
    pub color: [u8; 3],
    /// How close to the key colour is taken out (0 to 1).
    pub similarity: f32,
    /// How softly the edge between taken out and kept goes.
    pub smoothness: f32,
    /// How much of the key colour's tint is taken off what is kept.
    pub spill: f32,
}

impl Default for ChromaKey {
    fn default() -> Self {
        Self { enabled: false, color: [0x00, 0xB1, 0x40], similarity: 0.40, smoothness: 0.08, spill: 0.10 }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ImageItem {
    pub path: PathBuf,
}

/// A web page drawn as a layer: alerts and widgets (Saweria, Sociabuzz, StreamElements,
/// Streamlabs, TikFinity) or a local HTML file, with a clear background (see `browser`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserItem {
    pub url: String,
    /// The page's size, in pixels.
    pub width: u32,
    pub height: u32,
    /// Pictures a second, at most.
    pub fps: u32,
    /// Style added to the page.
    pub css: String,
    /// Its sound is not played (alerts usually have a sound, heard through Desktop Audio).
    pub mute_audio: bool,
    /// The browser is closed while the layer is not shown, to save memory and CPU.
    pub shutdown_when_hidden: bool,
    /// Raised by Refresh: the page is loaded again.
    pub reload_seq: u64,
}

impl Default for BrowserItem {
    fn default() -> Self {
        Self { url: String::new(), width: 800, height: 600, fps: 20, css: String::new(), mute_audio: false, shutdown_when_hidden: true, reload_seq: 0 }
    }
}

impl BrowserItem {
    /// Its size and rate within what the browser source takes.
    pub fn clamped(mut self) -> Self {
        (self.width, self.height, self.fps) = crate::browser::clamp_dimensions(self.width, self.height, self.fps);
        self
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TextItem {
    pub source: TextSource,
    /// Pixels on a 1080-high canvas.
    pub font_size: f32,
    /// The font family (a system font, or one downloaded or imported in the Font Browser).
    /// Layers from before fonts could be chosen are Segoe UI.
    #[serde(default = "default_font_family")]
    pub font_family: String,
    pub bold: bool,
    #[serde(default)]
    pub italic: bool,
    /// RGBA.
    pub color: [u8; 4],
    /// Outline thickness in pixels on a 1080-high canvas; 0 for none.
    pub outline: f32,
    pub outline_color: [u8; 4],
    pub shadow: bool,
    /// A box behind the text (RGBA, its alpha its opacity).
    pub background: Option<[u8; 4]>,
    /// Room around the text inside the box, in pixels on a 1080-high canvas.
    pub padding: f32,
    pub align: TextAlign,
}

fn default_font_family() -> String {
    crate::fonts::DEFAULT_FAMILY.to_owned()
}

impl Default for TextItem {
    fn default() -> Self {
        Self {
            source: TextSource::Static(String::new()),
            font_size: 64.0,
            font_family: default_font_family(),
            bold: true,
            italic: false,
            color: [255, 255, 255, 255],
            outline: 0.0,
            outline_color: [0, 0, 0, 255],
            shadow: true,
            background: None,
            padding: 16.0,
            align: TextAlign::Left,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum TextSource {
    Static(String),
    /// Read from a text file, again whenever it changes (a scoreboard, the song playing).
    File(PathBuf),
}

impl Default for TextSource {
    fn default() -> Self {
        Self::Static(String::new())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TextAlign {
    #[default]
    Left,
    Center,
    Right,
}

/// How the picture goes from one scene to the next.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransitionKind {
    Cut,
    Fade { duration_ms: u32 },
}

impl Default for TransitionKind {
    fn default() -> Self {
        Self::Fade { duration_ms: 250 }
    }
}

impl TransitionKind {
    /// How long the fade takes, if there is one: 50 ms to 5 s.
    pub fn duration(self) -> Option<std::time::Duration> {
        match self {
            Self::Cut => None,
            Self::Fade { duration_ms } => Some(std::time::Duration::from_millis(duration_ms.clamp(50, 5000) as u64)),
        }
    }
}

/// The shape of the recorded picture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CanvasMode {
    /// The source's shape, scaled by the output resolution (Settings › Video), as before scenes.
    #[default]
    Landscape,
    /// 9:16, 720 × 1280 (TikTok LIVE, Shorts).
    Vertical720,
    /// 9:16, 1080 × 1920.
    Vertical1080,
}

impl CanvasMode {
    pub const ALL: [Self; 3] = [Self::Landscape, Self::Vertical720, Self::Vertical1080];

    /// The canvas size, for a vertical canvas; a landscape one follows the source.
    pub fn size(self) -> Option<(u32, u32)> {
        match self {
            Self::Landscape => None,
            Self::Vertical720 => Some((720, 1280)),
            Self::Vertical1080 => Some((1080, 1920)),
        }
    }

    pub fn is_vertical(self) -> bool {
        self != Self::Landscape
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Landscape => tr!("Horizontal (16:9)", "Landscape (16:9)"),
            Self::Vertical720 => tr!("Vertical 9:16 · 720×1280", "Vertical 9:16 · 720×1280"),
            Self::Vertical1080 => tr!("Vertical 9:16 · 1080×1920", "Vertical 9:16 · 1080×1920"),
        }
    }
}

/// Quick layouts of a 16:9 screen on a 9:16 canvas.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum VerticalLayout {
    /// The middle of the screen fills the canvas.
    CropCenter,
    /// All of the screen across the middle, a blurred copy of it above and below.
    #[default]
    FitBlur,
    /// The screen in the top half, the webcam filling the bottom half.
    SplitScreen,
}

impl VerticalLayout {
    pub const ALL: [Self; 3] = [Self::CropCenter, Self::FitBlur, Self::SplitScreen];

    pub fn label(self) -> &'static str {
        match self {
            Self::CropCenter => tr!("Recortar al centro", "Crop Center"),
            Self::FitBlur => tr!("Ajustar + fondo desenfocado", "Fit + Blur Background"),
            Self::SplitScreen => tr!("Pantalla dividida (juego arriba, cámara abajo)", "Split Screen (game top, camera bottom)"),
        }
    }
}

/// Ready-made scenes offered when one is added.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preset {
    Empty,
    Gameplay,
    StartingSoon,
    JustChatting,
    Brb,
}

impl Preset {
    pub const ALL: [Self; 5] = [Self::Empty, Self::Gameplay, Self::StartingSoon, Self::JustChatting, Self::Brb];

    pub fn label(self) -> &'static str {
        match self {
            Self::Empty => tr!("Escena vacía", "Empty Scene"),
            Self::Gameplay => tr!("Juego", "Gameplay"),
            Self::StartingSoon => tr!("Empezamos pronto", "Starting Soon"),
            Self::JustChatting => tr!("Solo charlando", "Just Chatting"),
            Self::Brb => tr!("Ahora vuelvo", "BRB"),
        }
    }
}

impl Scene {
    /// A preset, with the screen `capture` (and the `webcam`) it shows, if any.
    pub fn preset(preset: Preset, capture: Option<&CaptureItem>, webcam: Option<&WebcamItem>, ids: &mut IdSource) -> Self {
        let mut scene = Self { name: preset.label().to_owned(), items: Vec::new() };
        let big_text = |text: &str| TextItem { source: TextSource::Static(text.to_owned()), font_size: 120.0, align: TextAlign::Center, ..TextItem::default() };
        match preset {
            Preset::Empty => {}
            Preset::Gameplay => {
                if let Some(c) = capture {
                    scene.add(ids, LayerKind::Display(c.clone()), Transform::default());
                }
                if let Some(w) = webcam {
                    scene.add(ids, LayerKind::Webcam(w.clone()), Transform::default());
                }
            }
            Preset::StartingSoon => {
                scene.add(ids, LayerKind::Text(big_text(tr!("Empezamos pronto…", "Starting soon…"))), Transform::at(0.2, 0.42, 0.6, 0.16));
            }
            Preset::JustChatting => {
                if let Some(w) = webcam {
                    let mut big = w.clone();
                    big.place = Place { x: 0.5, y: 0.5, width: 0.8 };
                    big.fill = None;
                    scene.add(ids, LayerKind::Webcam(big), Transform::default());
                }
            }
            Preset::Brb => {
                scene.add(ids, LayerKind::Text(big_text(tr!("Ahora vuelvo", "Be right back"))), Transform::at(0.2, 0.42, 0.6, 0.16));
            }
        }
        scene
    }

    /// Adds an item on top; its id.
    pub fn add(&mut self, ids: &mut IdSource, kind: LayerKind, transform: Transform) -> u64 {
        let id = ids.next();
        let name = kind.label().to_owned();
        self.items.push(SceneItem { id, name, visible: true, locked: false, transform: transform.clamped(), kind });
        id
    }

    pub fn find(&self, id: u64) -> Option<&SceneItem> {
        self.items.iter().find(|i| i.id == id)
    }

    pub fn find_mut(&mut self, id: u64) -> Option<&mut SceneItem> {
        self.items.iter_mut().find(|i| i.id == id)
    }

    pub fn remove(&mut self, id: u64) -> Option<SceneItem> {
        let at = self.items.iter().position(|i| i.id == id)?;
        Some(self.items.remove(at))
    }

    /// One step towards the top (`up`) or the bottom; false at the end already.
    pub fn move_item(&mut self, id: u64, up: bool) -> bool {
        let Some(at) = self.items.iter().position(|i| i.id == id) else { return false };
        let to = if up { at + 1 } else { at.wrapping_sub(1) };
        if to >= self.items.len() {
            return false;
        }
        self.items.swap(at, to);
        true
    }

    /// The screen or window it captures: the bottom-most one (one is captured per scene).
    pub fn capture(&self) -> Option<&SceneItem> {
        self.items.iter().find(|i| i.kind.is_capture())
    }

    pub fn capture_mut(&mut self) -> Option<&mut SceneItem> {
        self.items.iter_mut().find(|i| i.kind.is_capture())
    }

    /// Its webcam: the bottom-most one (one camera runs at a time).
    pub fn webcam(&self) -> Option<&WebcamItem> {
        self.items.iter().find_map(|i| match &i.kind {
            LayerKind::Webcam(w) => Some(w),
            _ => None,
        })
    }

    pub fn webcam_item_mut(&mut self) -> Option<&mut SceneItem> {
        self.items.iter_mut().find(|i| matches!(i.kind, LayerKind::Webcam(_)))
    }

    /// Lays out its screen (and webcam) for a canvas: a vertical one with `layout`, or a
    /// landscape one as before scenes (the screen filling it, the webcam at its place).
    pub fn apply_canvas(&mut self, mode: CanvasMode, layout: VerticalLayout) {
        if mode.is_vertical() {
            return self.apply_vertical_layout(layout);
        }
        if let Some(item) = self.capture_mut() {
            item.transform = Transform { opacity: item.transform.opacity, crop: item.transform.crop, ..Transform::default() };
            if let Some(c) = item.kind.capture_mut() {
                (c.fit, c.blur_fill) = (Fit::Contain, false);
            }
        }
        if let Some(LayerKind::Webcam(w)) = self.webcam_item_mut().map(|i| &mut i.kind) {
            w.fill = None;
        }
    }

    /// Lays out its screen (and webcam) on a vertical canvas.
    pub fn apply_vertical_layout(&mut self, layout: VerticalLayout) {
        if let Some(item) = self.capture_mut() {
            let (transform, fit, blur) = match layout {
                VerticalLayout::CropCenter => (Transform::default(), Fit::Fill, false),
                VerticalLayout::FitBlur => (Transform::default(), Fit::Contain, true),
                VerticalLayout::SplitScreen => (Transform::at(0.0, 0.0, 1.0, 0.5), Fit::Fill, false),
            };
            item.transform = Transform { opacity: item.transform.opacity, ..transform };
            if let Some(c) = item.kind.capture_mut() {
                (c.fit, c.blur_fill, c.stretch_16_9) = (fit, blur, false);
            }
        }
        if let Some(LayerKind::Webcam(w)) = self.webcam_item_mut().map(|i| &mut i.kind) {
            w.fill = (layout == VerticalLayout::SplitScreen).then(|| Transform::at(0.0, 0.5, 1.0, 0.5));
        }
    }

    /// The scene drawn on a `canvas`, layer by layer; `bitmap` gives the picture of an image or
    /// text item (none yet: left out).
    pub fn composition(&self, canvas: (u32, u32), mut bitmap: impl FnMut(&SceneItem) -> Option<Arc<Bitmap>>) -> Composition {
        let scale = canvas.1 as f32 / REFERENCE_HEIGHT;
        let capture_id = self.capture().map(|i| i.id);
        let webcam_id = self.items.iter().find(|i| matches!(i.kind, LayerKind::Webcam(_))).map(|i| i.id);
        let mut layers = Vec::new();
        for item in self.items.iter().filter(|i| i.visible) {
            let t = item.transform;
            let base = DrawLayer {
                item: item.id,
                content: Content::Capture,
                frame: Frame::Box { rect: t, fit: Fit::Contain, upscale: true },
                crop: t.crop,
                region: None,
                opacity: t.opacity,
                flip_h: false,
                radius: 0.0,
                circle: false,
                border: 0.0,
                border_color: [255, 255, 255],
                chroma: None,
                blur_fill: false,
                motion_blur: None,
                opaque: true,
                webcam: None,
            };
            let layer = match &item.kind {
                LayerKind::Display(c) | LayerKind::Window(c) if Some(item.id) == capture_id => {
                    // A window filling the canvas is not blown up past its size: its text would
                    // blur. Resized by hand, it follows the box (zoomed in on purpose).
                    let whole = (t.x, t.y, t.w, t.h) == (0.0, 0.0, 1.0, 1.0);
                    let upscale = matches!(item.kind, LayerKind::Display(_)) || !whole;
                    let fit = if c.stretch_16_9 { Fit::Stretch } else { c.fit };
                    let motion_blur = c.motion_blur.enabled.then(|| c.motion_blur.clamped());
                    DrawLayer { frame: Frame::Box { rect: t, fit, upscale }, region: c.region, blur_fill: c.blur_fill, motion_blur, ..base }
                }
                LayerKind::Webcam(w) if Some(item.id) == webcam_id => {
                    let s = &w.style;
                    let frame = match w.fill {
                        Some(fill) => Frame::Box { rect: fill, fit: Fit::Fill, upscale: true },
                        None => Frame::Webcam(w.place),
                    };
                    DrawLayer {
                        content: Content::Camera,
                        frame,
                        crop: Crop::default(),
                        flip_h: s.flip_h,
                        radius: if s.circle { 0.5 } else { s.corner_radius.clamp(0.0, 0.5) },
                        circle: s.circle,
                        border: (s.border.max(0.0) * scale).min(64.0),
                        border_color: s.border_color,
                        chroma: s.chroma.enabled.then_some(s.chroma),
                        webcam: Some(*s),
                        ..base
                    }
                }
                LayerKind::Image(_) => match bitmap(item) {
                    Some(b) => DrawLayer { content: Content::Bitmap(b), opaque: false, ..base },
                    None => continue,
                },
                LayerKind::Browser(_) => match bitmap(item) {
                    // The page fills its box (its picture has the box's shape unless resized).
                    Some(b) => DrawLayer { content: Content::Bitmap(b), frame: Frame::Box { rect: t, fit: Fit::Stretch, upscale: true }, opaque: false, ..base },
                    None => continue,
                },
                LayerKind::PhoneMirror(p) => match bitmap(item) {
                    // The phone's last picture; a phone mirroring a dark screen is still opaque.
                    Some(b) => DrawLayer { content: Content::Bitmap(b), frame: Frame::Box { rect: t, fit: p.fit, upscale: true }, ..base },
                    None => continue,
                },
                LayerKind::Text(_) => match bitmap(item) {
                    // Made at the canvas' scale already: drawn pixel for pixel.
                    Some(b) => DrawLayer { content: Content::Bitmap(b), frame: Frame::At { x: t.x, y: t.y }, crop: Crop::default(), opaque: false, ..base },
                    None => continue,
                },
                _ => continue,
            };
            layers.push(layer);
        }
        Composition { canvas, layers }
    }
}

/// Scenes still named as one is by default, in any language, renamed in the language shown:
/// settings are read (and a first scene made) before the language is set, and the language can
/// change. A name the user typed stays.
pub fn localize_default_names(scenes: &mut [Scene]) {
    let defaults = crate::i18n::every_translation("Escena", "Scene");
    let now = tr!("Escena", "Scene");
    for scene in scenes {
        if scene.name != now && defaults.contains(&scene.name.as_str()) {
            scene.name = now.to_owned();
        }
    }
}

/// Item ids, unique among all scenes.
pub struct IdSource(u64);

impl IdSource {
    pub fn after(scenes: &[Scene]) -> Self {
        Self(scenes.iter().flat_map(|s| &s.items).map(|i| i.id).max().unwrap_or(0))
    }

    pub fn next(&mut self) -> u64 {
        self.0 += 1;
        self.0
    }
}

/// The first scene of settings from before scenes: the source, its options and the webcam as they
/// were.
pub fn migrate(source_label: Option<&str>, cursor: bool, region: Option<Region>, stretch_16_9: bool, camera: Option<&CameraConfig>) -> Scene {
    let mut ids = IdSource(0);
    let mut scene = Scene::default();
    if let Some(label) = source_label {
        let item = CaptureItem { label: label.to_owned(), cursor, region, stretch_16_9, ..CaptureItem::default() };
        scene.add(&mut ids, capture_kind(label, item), Transform::default());
    }
    if let Some(c) = camera {
        scene.add(&mut ids, LayerKind::Webcam(webcam_item(c, WebcamStyle::default())), Transform::default());
    }
    scene
}

/// A display or window capture of the source labelled `label` (windows are labelled
/// "title — app.exe").
pub fn capture_kind(label: &str, item: CaptureItem) -> LayerKind {
    if label.rsplit_once(" — ").is_some_and(|(_, exe)| exe.to_ascii_lowercase().ends_with(".exe")) {
        LayerKind::Window(item)
    } else {
        LayerKind::Display(item)
    }
}

pub fn webcam_item(camera: &CameraConfig, style: WebcamStyle) -> WebcamItem {
    WebcamItem { device: camera.device.clone(), name: camera.name.clone(), place: camera.place, fill: None, style }
}

/// Scenes read from a file: at least one, at most `MAX_SCENES`, items with unique ids.
pub fn within_range(scenes: &mut Vec<Scene>, active: &mut usize) {
    scenes.truncate(MAX_SCENES);
    if scenes.is_empty() {
        scenes.push(Scene::default());
    }
    let mut seen = std::collections::HashSet::new();
    let mut ids = IdSource::after(scenes);
    for scene in scenes.iter_mut() {
        scene.items.truncate(MAX_ITEMS);
        for item in &mut scene.items {
            if !seen.insert(item.id) || item.id == 0 {
                item.id = ids.next();
                seen.insert(item.id);
            }
            item.transform = item.transform.clamped();
            if let LayerKind::Browser(b) = &mut item.kind {
                *b = b.clone().clamped();
            }
        }
    }
    *active = (*active).min(scenes.len() - 1);
}

/// A rectangle in canvas pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}


/// Where a layer lands: `dst` on the canvas, and the part of its picture drawn there (`uv`, as
/// left, top, right, bottom shares; left > right when mirrored).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placed {
    pub dst: RectF,
    pub uv: [f32; 4],
}

/// Where a `content`-sized picture goes in `bounds`, and the part of it shown there (shares).
pub fn place_content(bounds: RectF, (cw, ch): (f32, f32), fit: Fit, upscale: bool) -> (RectF, [f32; 4]) {
    let (cw, ch) = (cw.max(1.0), ch.max(1.0));
    match fit {
        Fit::Stretch => (bounds, [0.0, 0.0, 1.0, 1.0]),
        Fit::Contain => {
            let mut k = (bounds.w / cw).min(bounds.h / ch);
            if !upscale {
                k = k.min(1.0);
            }
            let (w, h) = (cw * k, ch * k);
            (RectF { x: bounds.x + (bounds.w - w) / 2.0, y: bounds.y + (bounds.h - h) / 2.0, w, h }, [0.0, 0.0, 1.0, 1.0])
        }
        Fit::Fill => {
            let (box_ratio, ratio) = (bounds.w / bounds.h.max(1e-3), cw / ch);
            if ratio > box_ratio {
                let shown = box_ratio / ratio;
                (bounds, [(1.0 - shown) / 2.0, 0.0, (1.0 + shown) / 2.0, 1.0])
            } else {
                let shown = ratio / box_ratio;
                (bounds, [0.0, (1.0 - shown) / 2.0, 1.0, (1.0 + shown) / 2.0])
            }
        }
    }
}

/// The scene ready to draw on one canvas.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Composition {
    pub canvas: (u32, u32),
    /// Bottom to top.
    pub layers: Vec<DrawLayer>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Content {
    /// The scene's screen or window.
    Capture,
    Camera,
    /// An image or a text.
    Bitmap(Arc<Bitmap>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Frame {
    Box { rect: Transform, fit: Fit, upscale: bool },
    Webcam(Place),
    /// Pixel for pixel, the top-left corner here (shares of the canvas).
    At { x: f32, y: f32 },
}

#[derive(Clone, Debug, PartialEq)]
pub struct DrawLayer {
    /// The scene item drawn (its id).
    pub item: u64,
    pub content: Content,
    pub frame: Frame,
    pub crop: Crop,
    /// Of a capture: the region recorded, in source pixels.
    pub region: Option<Region>,
    pub opacity: f32,
    pub flip_h: bool,
    /// Corner rounding as a share of the shorter side.
    pub radius: f32,
    pub circle: bool,
    /// Border thickness in canvas pixels.
    pub border: f32,
    pub border_color: [u8; 3],
    pub chroma: Option<ChromaKey>,
    pub blur_fill: bool,
    /// Of the capture: its motion blur, when on.
    pub motion_blur: Option<MotionBlur>,
    /// Its alpha is not looked at (captures and cameras say nothing useful there).
    pub opaque: bool,
    /// The webcam's style, for its crop.
    pub webcam: Option<WebcamStyle>,
}

impl DrawLayer {
    /// What is cut off a `texture`-sized picture of this layer: the region and the crop, the
    /// webcam style's crop, and the last column or row of an odd-sized capture (recordings are
    /// even-sized: it is cut, not scaled, so the picture stays sharp).
    pub fn effective_crop(&self, texture: (u32, u32)) -> Crop {
        let (w, h) = (texture.0.max(1) as f32, texture.1.max(1) as f32);
        let mut crop = match self.region.and_then(|r| r.fit(texture)) {
            Some(r) => Crop { left: r.x as f32 / w, top: r.y as f32 / h, right: 1.0 - (r.x + r.width) as f32 / w, bottom: 1.0 - (r.y + r.height) as f32 / h },
            None if self.content == Content::Capture => Crop { right: (texture.0 & 1) as f32 / w, bottom: (texture.1 & 1) as f32 / h, ..Crop::default() },
            None => Crop::default(),
        };
        if let Some(style) = &self.webcam {
            crop = crop.then(style.crop_for(texture));
        }
        if !self.crop.is_none() {
            crop = crop.then(self.crop);
        }
        crop
    }

    /// Where a `texture`-sized picture of this layer lands on `canvas`, with `crop` cut off
    /// (`effective_crop`).
    pub fn placed(&self, canvas: (u32, u32), texture: (u32, u32), crop: Crop) -> Placed {
        let content = crop.size_of(texture);
        let (dst, inner) = match self.frame {
            Frame::Box { rect, fit, upscale } => place_content(rect.rect(canvas), content, fit, upscale),
            Frame::Webcam(place) => {
                let size = (content.0.round().max(1.0) as u32, content.1.round().max(1.0) as u32);
                let (x, y, w, h) = camera::overlay_rect(canvas, size, place);
                (RectF { x: x as f32, y: y as f32, w: w as f32, h: h as f32 }, [0.0, 0.0, 1.0, 1.0])
            }
            Frame::At { x, y } => (RectF { x: (x * canvas.0 as f32).round(), y: (y * canvas.1 as f32).round(), w: content.0, h: content.1 }, [0.0, 0.0, 1.0, 1.0]),
        };
        let (cw, ch) = (1.0 - crop.left - crop.right, 1.0 - crop.top - crop.bottom);
        let mut uv = [crop.left + inner[0] * cw, crop.top + inner[1] * ch, crop.left + inner[2] * cw, crop.top + inner[3] * ch];
        if self.flip_h {
            uv.swap(0, 2);
        }
        Placed { dst, uv }
    }

    /// Corner radius in pixels for a picture drawn at `dst`.
    pub fn radius_px(&self, dst: RectF) -> f32 {
        self.radius.clamp(0.0, 0.5) * dst.w.min(dst.h)
    }
}

impl Composition {
    /// Only the capture, filling the canvas (its `region` cut out), and the webcam at `webcam`:
    /// what a recording showed before scenes.
    pub fn capture_only(canvas: (u32, u32), region: Option<Region>, stretch: bool, webcam: Option<Place>) -> Self {
        let mut ids = IdSource(0);
        let mut scene = Scene::default();
        let capture = CaptureItem { region, stretch_16_9: stretch, ..CaptureItem::default() };
        scene.add(&mut ids, LayerKind::Display(capture), Transform::default());
        if let Some(place) = webcam {
            scene.add(&mut ids, LayerKind::Webcam(WebcamItem { place, ..WebcamItem::default() }), Transform::default());
        }
        scene.composition(canvas, |_| None)
    }

    /// The capture's layer, if it is drawn.
    pub fn capture_layer(&self) -> Option<&DrawLayer> {
        self.layers.iter().find(|l| l.content == Content::Capture)
    }

    /// The canvas of a landscape recording of a `source`-sized capture, as before scenes: the
    /// region, or the source (widened to 16:9 with Stretch to 16:9), even-sized.
    pub fn landscape_canvas(&self, source: (u32, u32)) -> (u32, u32) {
        let layer = self.capture_layer();
        match layer.and_then(|l| l.region).and_then(|r| r.fit(source)) {
            Some(r) => (r.width, r.height),
            None => {
                let stretch = layer.is_some_and(|l| matches!(l.frame, Frame::Box { fit: Fit::Stretch, .. }));
                crate::config::canvas_size(stretch, source)
            }
        }
    }

    /// The capture's motion blur, when on.
    pub fn motion_blur(&self) -> Option<MotionBlur> {
        self.capture_layer().and_then(|l| l.motion_blur)
    }

    /// The same layers on another canvas size.
    pub fn on_canvas(mut self, canvas: (u32, u32)) -> Self {
        self.canvas = canvas;
        self
    }
}

/// Whether a canvas size can be encoded: even sides, and within H.264 level 4.2's frame size
/// (8192 macroblocks of 16 × 16).
pub fn encodable((w, h): (u32, u32)) -> bool {
    w >= 2 && h >= 2 && w % 2 == 0 && h % 2 == 0 && w.div_ceil(16) * h.div_ceil(16) <= 8192
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.01
    }

    #[test]
    fn a_text_layer_from_before_fonts_is_segoe_ui_and_upright() {
        let old = r#"{"source":{"Static":"Live"},"font_size":48.0,"bold":true,"color":[255,255,255,255],"outline":2.0,"outline_color":[0,0,0,255],"shadow":true,"background":null,"padding":16.0,"align":"Left"}"#;
        let text: TextItem = serde_json::from_str(old).unwrap();
        assert_eq!((text.font_family.as_str(), text.italic, text.font_size), ("Segoe UI", false, 48.0));
        let mut chosen = text.clone();
        (chosen.font_family, chosen.italic) = ("Bebas Neue".into(), true);
        let back: TextItem = serde_json::from_str(&serde_json::to_string(&chosen).unwrap()).unwrap();
        assert_eq!(back, chosen);
        // A phone layer, as saved, and with its options left out.
        let item = r#"{"id":4,"name":"Phone","visible":true,"locked":false,"transform":{"x":0.6,"w":0.3},"kind":{"PhoneMirror":{}}}"#;
        let item: SceneItem = serde_json::from_str(item).unwrap();
        assert_eq!(item.kind, LayerKind::PhoneMirror(PhoneMirrorItem { fit: Fit::Contain, follow_rotation: true, auto_crop_black_bars: true }), "a Stage 1 layer cuts black bars");
        let phone = LayerKind::PhoneMirror(PhoneMirrorItem { fit: Fit::Fill, follow_rotation: false, auto_crop_black_bars: false });
        let back: LayerKind = serde_json::from_str(&serde_json::to_string(&phone).unwrap()).unwrap();
        assert_eq!(back, phone);
        // In a whole scene item, as settings.json holds it.
        let item = r#"{"id":3,"name":"Score","visible":true,"locked":false,"transform":{},"kind":{"Text":{"source":{"Static":"1-0"}}}}"#;
        let item: SceneItem = serde_json::from_str(item).unwrap();
        let LayerKind::Text(t) = item.kind else { panic!("a text layer") };
        assert_eq!((t.font_family.as_str(), t.italic), ("Segoe UI", false));
    }

    fn rect(r: RectF) -> (i32, i32, i32, i32) {
        (r.x.round() as i32, r.y.round() as i32, r.w.round() as i32, r.h.round() as i32)
    }

    #[test]
    fn settings_from_before_scenes_become_one_scene_with_the_source_and_the_webcam() {
        let region = Region { x: 10, y: 20, width: 640, height: 360 };
        let camera = CameraConfig { device: "cam-1".into(), name: "Webcam".into(), place: Place { x: 0.0, y: 1.0, width: 0.25 } };
        let scene = migrate(Some("Display 1 (1920×1080) Generic PnP Monitor"), false, Some(region), true, Some(&camera));
        assert_eq!(scene.items.len(), 2);
        let LayerKind::Display(c) = &scene.items[0].kind else { panic!("{:?}", scene.items[0].kind) };
        assert_eq!((c.label.as_str(), c.cursor, c.region, c.stretch_16_9), ("Display 1 (1920×1080) Generic PnP Monitor", false, Some(region), true));
        let LayerKind::Webcam(w) = &scene.items[1].kind else { panic!() };
        assert_eq!((w.device.as_str(), w.place), ("cam-1", camera.place));
        assert!(scene.items.iter().all(|i| i.visible && !i.locked));
        assert_ne!(scene.items[0].id, scene.items[1].id);
        // A window keeps being a window capture.
        let window = migrate(Some("Minecraft 1.21 — javaw.exe"), true, None, false, None);
        assert!(matches!(window.items[0].kind, LayerKind::Window(_)));
        // Nothing chosen yet: an empty scene.
        assert!(migrate(None, true, None, false, None).items.is_empty());
    }

    #[test]
    fn items_are_added_on_top_and_reordered_hidden_locked_and_removed() {
        let mut ids = IdSource(0);
        let mut scene = Scene::default();
        let a = scene.add(&mut ids, LayerKind::Image(ImageItem::default()), Transform::default());
        let b = scene.add(&mut ids, LayerKind::Text(TextItem::default()), Transform::default());
        let c = scene.add(&mut ids, LayerKind::Image(ImageItem::default()), Transform::default());
        let order = |s: &Scene| s.items.iter().map(|i| i.id).collect::<Vec<_>>();
        assert_eq!(order(&scene), [a, b, c], "bottom to top");
        assert!(scene.move_item(a, true));
        assert_eq!(order(&scene), [b, a, c]);
        assert!(!scene.move_item(c, true), "already on top");
        assert!(!scene.move_item(b, false), "already at the bottom");
        assert!(scene.move_item(c, false));
        assert_eq!(order(&scene), [b, c, a]);
        scene.find_mut(c).unwrap().visible = false;
        scene.find_mut(b).unwrap().locked = true;
        assert_eq!(scene.composition((1920, 1080), |_| Some(Arc::new(Bitmap::solid(4, 4, [1, 2, 3, 255])))).layers.len(), 2, "the hidden one is not drawn");
        assert_eq!(scene.remove(b).map(|i| i.id), Some(b));
        assert_eq!(order(&scene), [c, a]);
        assert_eq!(scene.remove(b), None);
        // Ids stay unique across scenes after a reload.
        let mut scenes = vec![scene.clone(), scene];
        let mut active = 7;
        within_range(&mut scenes, &mut active);
        let all: Vec<u64> = scenes.iter().flat_map(|s| s.items.iter().map(|i| i.id)).collect();
        assert_eq!(all.len(), std::collections::HashSet::<u64>::from_iter(all.clone()).len());
        assert_eq!(active, 1);
    }

    #[test]
    fn a_transform_stays_on_the_canvas() {
        // Off the edges and zoomed in, as in OBS, a strip of it always left on the canvas.
        assert_eq!(Transform::at(0.9, -3.0, 0.5, 2.0), Transform { x: 0.9, y: -1.95, w: 0.5, h: 2.0, ..Transform::default() });
        let wild = Transform { x: f32::NAN, y: 0.5, w: 0.0, h: f32::INFINITY, crop: Crop { left: 0.9, right: 0.9, top: -1.0, bottom: 2.0 }, opacity: 4.0 }.clamped();
        assert!(wild.x == 0.0 && wild.w == MIN_SIZE && wild.h == 1.0 && wild.y == 0.5 && wild.opacity == 1.0, "{wild:?}");
        assert!(wild.crop.left + wild.crop.right <= 0.951 && wild.crop.top + wild.crop.bottom <= 0.951, "{:?}", wild.crop);
        let json = r#"[{"name":"x","items":[{"id":3,"kind":{"Image":{"path":"a.png"}},"transform":{"x":5,"w":-1}}]}]"#;
        let mut scenes: Vec<Scene> = serde_json::from_str(json).unwrap();
        within_range(&mut scenes, &mut 0);
        let t = scenes[0].items[0].transform;
        // Half of the smallest item stays on the canvas.
        assert!(t.x <= 1.0 - MIN_SIZE / 2.0 + 1e-6 && t.w >= MIN_SIZE && scenes[0].items[0].visible, "{t:?}");
    }

    #[test]
    fn a_full_canvas_item_can_be_moved_off_the_edges_and_zoomed_in() {
        let full = Transform::default();
        // Dragged right and up from 100 % × 100 %: it moves, it is not held at (0, 0).
        let moved = Transform { x: 0.3, y: -0.2, ..full }.clamped();
        assert_eq!((moved.x, moved.y, moved.w, moved.h), (0.3, -0.2, 1.0, 1.0));
        // Never all the way off: 5 % stays on the canvas.
        let far = Transform { x: 5.0, y: -5.0, ..full }.clamped();
        assert!((far.x - 0.95).abs() < 1e-6 && (far.y + 0.95).abs() < 1e-6, "{far:?}");
        // Zoomed in up to 400 %, down to 5 %.
        let big = Transform { w: 9.0, h: 2.5, ..full }.clamped();
        assert_eq!((big.w, big.h), (MAX_SIZE, 2.5));
        let small = Transform { w: 0.0001, h: 0.01, ..full }.clamped();
        assert_eq!((small.w, small.h), (MIN_SIZE, MIN_SIZE));
        // A small item keeps half of itself on the canvas.
        let tiny = Transform { x: -1.0, w: 0.06, h: 0.06, ..full }.clamped();
        assert!((tiny.x + 0.03).abs() < 1e-6, "{tiny:?}");
    }

    #[test]
    fn a_resized_window_is_zoomed_with_its_box() {
        let mut ids = IdSource(0);
        let mut scene = Scene::default();
        let id = scene.add(&mut ids, LayerKind::Window(CaptureItem::default()), Transform::default());
        let layer = |scene: &Scene| scene.composition((1920, 1080), |_| None).layers[0].clone();
        // Filling the canvas, an 800×600 window is shown at its size.
        let p = layer(&scene).placed((1920, 1080), (800, 600), Crop::default());
        assert_eq!((p.dst.w, p.dst.h), (800.0, 600.0));
        // Made 150 % by hand, it is zoomed in with its box.
        scene.find_mut(id).unwrap().transform = Transform { x: -0.25, y: -0.25, w: 1.5, h: 1.5, ..Transform::default() };
        let p = layer(&scene).placed((1920, 1080), (800, 600), Crop::default());
        assert_eq!((p.dst.h, p.dst.y), (1620.0, -270.0), "{:?}", p.dst);
    }

    #[test]
    fn the_default_scene_name_follows_the_language() {
        let _language = crate::i18n::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Made before the language was known: Spanish.
        crate::i18n::set(crate::i18n::Language::Spanish);
        let mut scenes = vec![Scene::default(), Scene { name: "Mi escena".into(), items: Vec::new() }];
        crate::i18n::set(crate::i18n::Language::English);
        localize_default_names(&mut scenes);
        assert_eq!((scenes[0].name.as_str(), scenes[1].name.as_str()), ("Scene", "Mi escena"));
        crate::i18n::set(crate::i18n::Language::German);
        localize_default_names(&mut scenes);
        assert_eq!(scenes[0].name, "Szene");
        crate::i18n::set(crate::i18n::Language::Spanish);
    }

    #[test]
    fn fit_is_saved_under_its_old_name() {
        assert_eq!(serde_json::to_string(&Fit::Contain).unwrap(), "\"Fit\"");
        assert_eq!(serde_json::from_str::<Fit>("\"Fit\"").unwrap(), Fit::Contain);
        assert_eq!(serde_json::from_str::<Fit>("\"Fill\"").unwrap(), Fit::Fill);
        assert_eq!(serde_json::from_str::<Fit>("\"Stretch\"").unwrap(), Fit::Stretch);
    }

    #[test]
    fn pictures_fit_fill_or_stretch_their_box() {
        let canvas = RectF { x: 0.0, y: 0.0, w: 1920.0, h: 1080.0 };
        assert_eq!(rect(place_content(canvas, (1280.0, 720.0), Fit::Contain, true).0), (0, 0, 1920, 1080), "enlarged to fill");
        assert_eq!(rect(place_content(canvas, (1280.0, 720.0), Fit::Contain, false).0), (320, 180, 1280, 720), "a window is not enlarged");
        assert_eq!(rect(place_content(canvas, (1080.0, 1080.0), Fit::Contain, true).0), (420, 0, 1080, 1080), "bands at the sides");
        assert_eq!(rect(place_content(canvas, (1350.0, 1080.0), Fit::Stretch, true).0), (0, 0, 1920, 1080));
        let (dst, uv) = place_content(canvas, (1080.0, 1080.0), Fit::Fill, true);
        assert_eq!(rect(dst), (0, 0, 1920, 1080));
        assert!(close(uv[1], 0.21875) && close(uv[3], 0.78125) && uv[0] == 0.0, "{uv:?}");
    }

    fn vertical(layout: VerticalLayout) -> (Scene, Composition) {
        let mut ids = IdSource(0);
        let mut scene = Scene::default();
        scene.add(&mut ids, LayerKind::Display(CaptureItem { label: "Display 1".into(), ..CaptureItem::default() }), Transform::default());
        scene.add(&mut ids, LayerKind::Webcam(WebcamItem::default()), Transform::default());
        scene.apply_vertical_layout(layout);
        let canvas = CanvasMode::Vertical1080.size().unwrap();
        let comp = scene.composition(canvas, |_| None);
        (scene, comp)
    }

    #[test]
    fn a_wide_screen_is_laid_out_on_a_vertical_canvas() {
        let canvas = (1080, 1920);
        let screen = (1920, 1080);
        // Crop Center: the middle 31.6 % of the screen fills the canvas.
        let (_, comp) = vertical(VerticalLayout::CropCenter);
        let l = &comp.layers[0];
        let p = l.placed(canvas, screen, l.effective_crop(screen));
        assert_eq!(rect(p.dst), (0, 0, 1080, 1920));
        assert!(close(p.uv[0], 0.3418) && close(p.uv[2], 0.6582), "{:?}", p.uv);
        // Fit + Blur: all of it across the middle, a blurred copy behind.
        let (_, comp) = vertical(VerticalLayout::FitBlur);
        let l = &comp.layers[0];
        assert!(l.blur_fill);
        assert_eq!(rect(l.placed(canvas, screen, Crop::default()).dst), (0, 656, 1080, 608));
        // Split Screen: the screen filling the top half, the camera the bottom half.
        let (scene, comp) = vertical(VerticalLayout::SplitScreen);
        let (top, camera) = (&comp.layers[0], &comp.layers[1]);
        let p = top.placed(canvas, screen, Crop::default());
        assert_eq!(rect(p.dst), (0, 0, 1080, 960));
        assert!(close(p.uv[0], 0.1836), "{:?}", p.uv);
        let cam = camera.placed(canvas, (1280, 720), Crop::default());
        assert_eq!(rect(cam.dst), (0, 960, 1080, 960));
        // Back to Fit + Blur: the camera goes back to its place.
        let mut scene = scene;
        scene.apply_vertical_layout(VerticalLayout::FitBlur);
        assert!(scene.webcam().unwrap().fill.is_none());
    }

    #[test]
    fn vertical_canvases_are_even_and_within_the_encoders_limits() {
        for mode in [CanvasMode::Vertical720, CanvasMode::Vertical1080] {
            let (w, h) = mode.size().unwrap();
            assert_eq!(w * 16, h * 9, "{mode:?} is 9:16");
            assert!(encodable((w, h)), "{mode:?}");
        }
        assert_eq!(CanvasMode::Landscape.size(), None);
        assert!(!encodable((1081, 1920)) && !encodable((4096, 4096)));
        assert_eq!(CanvasMode::default(), CanvasMode::Landscape, "existing settings keep their canvas");
    }

    #[test]
    fn the_webcam_style_crops_mirrors_and_rounds() {
        let style = WebcamStyle { crop: CameraCrop::Square, flip_h: true, ..WebcamStyle::default() };
        let crop = style.crop_for((1280, 720));
        assert!(close(crop.left, 0.21875) && close(crop.right, 0.21875) && crop.top == 0.0, "{crop:?}");
        let four_three = WebcamStyle { crop: CameraCrop::FourThree, ..WebcamStyle::default() }.crop_for((1280, 720));
        assert!(close(four_three.left, 0.125), "{four_three:?}");
        // A circle is square whatever was asked.
        let circle = WebcamStyle { circle: true, crop: CameraCrop::FourThree, ..WebcamStyle::default() };
        let c = circle.crop_for((1280, 720));
        let left = c.size_of((1280, 720));
        assert!(close(left.0, left.1), "{left:?}");
        let mut ids = IdSource(0);
        let mut scene = Scene::default();
        let item = WebcamItem { style: WebcamStyle { circle: true, flip_h: true, border: 6.0, ..WebcamStyle::default() }, ..WebcamItem::default() };
        scene.add(&mut ids, LayerKind::Webcam(item), Transform::default());
        let comp = scene.composition((1280, 720), |_| None);
        let layer = &comp.layers[0];
        assert_eq!((layer.radius, layer.circle, layer.flip_h), (0.5, true, true));
        assert!(close(layer.border, 4.0), "scaled to the canvas: {}", layer.border);
        let p = layer.placed((1280, 720), (1280, 720), layer.effective_crop((1280, 720)));
        assert!(p.uv[0] > p.uv[2], "mirrored: {:?}", p.uv);
        assert!(close(p.dst.w, p.dst.h), "{:?}", p.dst);
        assert!(close(layer.radius_px(p.dst), p.dst.w / 2.0));
    }

    #[test]
    fn an_odd_sized_capture_loses_its_last_column_instead_of_being_scaled() {
        let layer = DrawLayer {
            item: 1,
            content: Content::Capture,
            frame: Frame::Box { rect: Transform::default(), fit: Fit::Contain, upscale: true },
            crop: Crop::default(),
            region: None,
            opacity: 1.0,
            flip_h: false,
            radius: 0.0,
            circle: false,
            border: 0.0,
            border_color: [0; 3],
            chroma: None,
            blur_fill: false,
            motion_blur: None,
            opaque: true,
            webcam: None,
        };
        let crop = layer.effective_crop((1001, 701));
        let p = layer.placed((1000, 700), (1001, 701), crop);
        assert_eq!(rect(p.dst), (0, 0, 1000, 700));
        assert!(close(p.uv[2] * 1001.0, 1000.0) && close(p.uv[3] * 701.0, 700.0), "{:?}", p.uv);
        // A region is cut out of the source.
        let region = DrawLayer { region: Some(Region { x: 100, y: 50, width: 800, height: 600 }), ..layer };
        let p = region.placed((800, 600), (1920, 1080), region.effective_crop((1920, 1080)));
        assert_eq!(rect(p.dst), (0, 0, 800, 600));
        assert!(close(p.uv[0] * 1920.0, 100.0) && close(p.uv[2] * 1920.0, 900.0), "{:?}", p.uv);
    }

    #[test]
    fn presets_and_transitions_have_sensible_defaults() {
        let mut ids = IdSource(0);
        let capture = CaptureItem { label: "Display 1".into(), ..CaptureItem::default() };
        let gameplay = Scene::preset(Preset::Gameplay, Some(&capture), Some(&WebcamItem::default()), &mut ids);
        assert_eq!(gameplay.items.len(), 2);
        let brb = Scene::preset(Preset::Brb, Some(&capture), None, &mut ids);
        assert!(matches!(brb.items[0].kind, LayerKind::Text(_)) && brb.capture().is_none());
        assert_eq!(TransitionKind::default().duration(), Some(std::time::Duration::from_millis(250)));
        assert_eq!(TransitionKind::Cut.duration(), None);
        assert_eq!(TransitionKind::Fade { duration_ms: 0 }.duration(), Some(std::time::Duration::from_millis(50)));
    }

    #[test]
    fn motion_blur_round_trips_and_old_settings_load_without_it() {
        let item = CaptureItem {
            label: "Display 1".into(),
            motion_blur: MotionBlur { enabled: true, mode: MotionBlurMode::FrameBlend, strength: 0.8, samples: 6, recording_only: true },
            ..CaptureItem::default()
        };
        let json = serde_json::to_string(&item).unwrap();
        assert_eq!(serde_json::from_str::<CaptureItem>(&json).unwrap(), item);
        // Settings from before motion blur: off, with its defaults.
        let old: CaptureItem = serde_json::from_str(r#"{"label":"Display 1","cursor":false,"fit":"Fill","blur_fill":true}"#).unwrap();
        assert_eq!(old.motion_blur, MotionBlur::default());
        assert!(!old.motion_blur.enabled && old.motion_blur.mode == MotionBlurMode::Directional);
        assert_eq!((old.motion_blur.strength, old.motion_blur.samples, old.motion_blur.recording_only), (0.55, 8, false));
        assert!(!old.cursor && old.blur_fill, "the rest as saved");
        // Some of its fields only.
        let partial: MotionBlur = serde_json::from_str(r#"{"enabled":true}"#).unwrap();
        assert_eq!(partial, MotionBlur { enabled: true, ..MotionBlur::default() });
    }

    #[test]
    fn motion_blur_is_kept_within_range() {
        let wild = MotionBlur { strength: 3.0, samples: 200, ..MotionBlur::default() }.clamped();
        assert_eq!((wild.strength, wild.samples), (1.0, 12));
        // Settings saved with 16 taps (before the limit was 12) still load, at 12.
        let older: MotionBlur = serde_json::from_str(r#"{"enabled":true,"samples":16}"#).unwrap();
        assert_eq!(older.clamped().samples, 12);
        let low = MotionBlur { strength: -1.0, samples: 0, ..MotionBlur::default() }.clamped();
        assert_eq!((low.strength, low.samples), (0.0, 4));
        let nan = MotionBlur { strength: f32::NAN, ..MotionBlur::default() }.clamped();
        assert_eq!(nan.strength, 0.55);
        let frames = MotionBlur { mode: MotionBlurMode::FrameBlend, samples: 12, ..MotionBlur::default() }.clamped();
        assert_eq!(frames.samples, 8, "at most 8 pictures");
        let few = MotionBlur { mode: MotionBlurMode::FrameBlend, samples: 1, ..MotionBlur::default() }.clamped();
        assert_eq!(few.samples, 2);
        // Only while recording: off in the preview, on while an output runs.
        let rec = MotionBlur { enabled: true, recording_only: true, ..MotionBlur::default() };
        assert!(!rec.active(false) && rec.active(true));
        assert!(MotionBlur { enabled: true, ..MotionBlur::default() }.active(false));
        assert!(!MotionBlur { enabled: true, strength: 0.0, ..MotionBlur::default() }.active(true));
        assert!(!MotionBlur::default().active(true), "off by default");
    }

    #[test]
    fn motion_presets_set_strength_and_samples_for_each_mode() {
        let mut m = MotionBlur::default();
        for preset in MotionPreset::ALL {
            m.apply_preset(preset);
            assert_eq!(m.preset(), Some(preset));
            assert_eq!(m, m.clamped(), "{preset:?} is within range");
        }
        let taps = MotionPreset::ALL.map(|p| p.settings(MotionBlurMode::Directional).1);
        assert_eq!(taps, [6, 8, 12], "light for an entry-level GPU");
        m.apply_preset(MotionPreset::Montage);
        m.set_mode(MotionBlurMode::FrameBlend);
        assert_eq!((m.preset(), m.samples), (Some(MotionPreset::Montage), 5), "the same preset in the other mode");
        m.strength = 0.42;
        assert_eq!(m.preset(), None);
        m.samples = 8;
        m.set_mode(MotionBlurMode::Directional);
        assert_eq!(m.samples, 8, "kept when within the new range");
        assert!(MotionBlur::default().preset().is_none(), "the default is between presets");
    }

    #[test]
    fn motion_blur_reaches_the_capture_layer_only() {
        let mut ids = IdSource(0);
        let mut scene = Scene::default();
        let blur = MotionBlur { enabled: true, strength: 7.0, ..MotionBlur::default() };
        scene.add(&mut ids, LayerKind::Display(CaptureItem { motion_blur: blur, ..CaptureItem::default() }), Transform::default());
        scene.add(&mut ids, LayerKind::Image(ImageItem::default()), Transform::default());
        let composition = scene.composition((1920, 1080), |_| Some(Arc::new(Bitmap::solid(4, 4, [0; 4]))));
        assert_eq!(composition.layers[0].motion_blur.map(|m| m.strength), Some(1.0), "clamped on its way");
        assert_eq!(composition.layers[1].motion_blur, None, "images stay sharp");
        assert_eq!(composition.motion_blur().map(|m| m.mode), Some(MotionBlurMode::Directional));
        let off = Scene::default().composition((1920, 1080), |_| None);
        assert_eq!(off.motion_blur(), None);
        assert_eq!(Composition::capture_only((64, 64), None, false, None).motion_blur(), None, "off unless turned on");
    }

    #[test]
    fn motion_weights_add_up_and_favour_the_middle_or_the_newest() {
        for taps in [4, 6, 8, 12] {
            let w = motion::tap_weights(taps);
            assert_eq!(w.len(), taps);
            assert!((w.iter().sum::<f32>() - 1.0).abs() < 1e-5);
            assert!((w[0] - w[taps - 1]).abs() < 1e-6, "symmetric");
            assert!(w[taps / 2] > w[0], "the middle strongest");
        }
        assert_eq!(motion::tap_weights(1), vec![1.0]);
        for frames in 2..=8 {
            for strength in [0.0, 0.55, 1.0] {
                let w = motion::frame_weights(frames, strength);
                assert!((w.iter().sum::<f32>() - 1.0).abs() < 1e-5);
                assert!(w.windows(2).all(|p| p[0] > p[1]), "newest strongest: {w:?}");
            }
        }
        let soft = motion::frame_weights(4, 1.0);
        let hard = motion::frame_weights(4, 0.0);
        assert!(soft[3] > hard[3], "more strength, longer trails");
        // Drawing oldest first with these opacities makes the weighted average.
        let w = motion::frame_weights(5, 0.7);
        let opacities = motion::blend_opacities(&w);
        assert_eq!(opacities[0], 1.0, "the oldest covers what was there");
        let values = [10.0f32, 50.0, 90.0, 130.0, 170.0]; // newest first
        let mut acc = 0.0;
        for (value, alpha) in values.iter().rev().zip(&opacities) {
            acc = value * alpha + acc * (1.0 - alpha);
        }
        let expected: f32 = values.iter().zip(&w).map(|(v, w)| v * w).sum();
        assert!((acc - expected).abs() < 1e-3, "{acc} {expected}");
    }

    #[test]
    fn small_motion_is_dropped_and_long_motion_cut_short() {
        use motion::{DEADZONE, MAX_LENGTH, kept_length, shape_velocity};
        assert_eq!(kept_length(0.2, DEADZONE, MAX_LENGTH), 0.0, "a still HUD stays sharp");
        assert_eq!(kept_length(DEADZONE, DEADZONE, MAX_LENGTH), 0.0);
        assert!((kept_length(2.0, DEADZONE, MAX_LENGTH) - (2.0 - DEADZONE)).abs() < 1e-6);
        assert_eq!(kept_length(100.0, DEADZONE, MAX_LENGTH), MAX_LENGTH);
        assert_eq!(kept_length(f32::NAN, DEADZONE, MAX_LENGTH), 0.0);
        assert_eq!(shape_velocity([0.0, 0.0], DEADZONE, MAX_LENGTH), [0.0, 0.0]);
        assert_eq!(shape_velocity([0.1, -0.1], DEADZONE, MAX_LENGTH), [0.0, 0.0]);
        let [x, y] = shape_velocity([30.0, 40.0], DEADZONE, MAX_LENGTH);
        assert!(((x * x + y * y).sqrt() - MAX_LENGTH).abs() < 1e-4 && (x / y - 0.75).abs() < 1e-4, "same direction, clamped");
        assert_eq!(motion::low_size((1920, 1080)), (192, 108));
        assert_eq!(motion::low_size((1366, 768)), (136, 76));
        assert_eq!(motion::low_size((160, 90)), (32, 32), "at least 32");
        assert_eq!(motion::low_size((20, 10)), (20, 10), "never bigger than the source");
    }

    /// A phone's layer starts in a portrait phone's shape, turns with the phone (centre and long
    /// side kept, on the canvas), and is drawn with the phone's last picture, or left out without one.
    #[test]
    fn a_phone_layer_turns_with_the_phone() {
        let canvas = (1920, 1080);
        let start = phone_box(canvas, (1080, 1920));
        let r = start.rect(canvas);
        assert!((r.h / r.w - 1920.0 / 1080.0).abs() < 0.01 && (r.h - 0.8 * 1080.0).abs() < 1.0, "{r:?}");
        assert!(r.x >= 0.0 && r.x + r.w <= 1920.0 + 0.5, "on the canvas");
        let vertical = phone_box((1080, 1920), (1080, 1920)).rect((1080, 1920));
        assert!(vertical.w <= 0.9 * 1080.0 + 0.5 && ((vertical.x + vertical.w / 2.0) - 540.0).abs() < 1.0, "centred on a vertical canvas: {vertical:?}");

        let half = Transform { opacity: 0.5, crop: Crop { left: 0.1, ..Crop::default() }, ..start };
        let turned = refit_for_picture(half, canvas, (1920, 1080));
        let t = turned.rect(canvas);
        assert!((t.w / t.h - 16.0 / 9.0).abs() < 0.01, "{t:?}");
        assert!((t.w - r.h).abs() < 1.0, "the long side kept: {} vs {}", t.w, r.h);
        assert!(t.x >= -0.5 && t.x + t.w <= 1920.5 && t.y >= -0.5 && t.y + t.h <= 1080.5, "kept on the canvas: {t:?}");
        assert_eq!((turned.opacity, turned.crop), (0.5, half.crop), "crop and opacity stay");
        let back = refit_for_picture(turned, canvas, (1080, 1920)).rect(canvas);
        assert!((back.h / back.w - 1920.0 / 1080.0).abs() < 0.01 && (back.h - t.w).abs() < 1.0, "and back: {back:?}");
        // A box too big for the turned picture shrinks to fit the canvas.
        let tall = refit_for_picture(Transform::at(0.0, 0.0, 1.0, 1.0), (1080, 1920), (1920, 1080)).rect((1080, 1920));
        assert!(tall.w <= 1080.5 && (tall.w / tall.h - 16.0 / 9.0).abs() < 0.01, "{tall:?}");

        let mut scene = Scene::default();
        let mut ids = IdSource(0);
        let id = scene.add(&mut ids, LayerKind::PhoneMirror(PhoneMirrorItem::default()), start);
        assert_eq!(scene.find(id).unwrap().name, LayerKind::PhoneMirror(PhoneMirrorItem::default()).label());
        assert!(scene.composition(canvas, |_| None).layers.is_empty(), "no picture yet: left out");
        let picture = Arc::new(Bitmap::new(2, 4, vec![255; 32]));
        let drawn = scene.composition(canvas, |_| Some(picture.clone()));
        let layer = &drawn.layers[0];
        assert_eq!((layer.item, layer.opaque), (id, true));
        assert!(matches!(&layer.content, Content::Bitmap(b) if Arc::ptr_eq(b, &picture)));
        assert!(matches!(layer.frame, Frame::Box { fit: Fit::Contain, .. }));
    }
}
