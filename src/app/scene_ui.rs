//! Scenes in the window: the Scenes and Sources docks, a layer's properties, layers moved and
//! resized on the preview, and the session kept in step with the scene shown: its capture, its
//! webcam and what is drawn (`scene::Composition`), without stopping a recording or a stream.
//!
//! The scene's screen and webcam are also kept in the fields older code works from
//! (`Config::source_label`, `region`, `cursor`, `stretch_16_9`, `camera`): code that changes
//! those fields has the change copied into the scene at the next pass
//! (`sync_legacy_into_scene`), and code that changes the scene's screen or webcam copies it back
//! (`load_scene_into_legacy`).

use super::*;
use crate::capture::{CanvasSetup, VerticalSetup};
use crate::overlay::{OverlayCache, TEXT_FILE_POLL};
use crate::scene::{
    BrowserItem, CameraCrop, CaptureItem, Composition, Content, Crop, Fit, Frame, IdSource, ImageItem, LayerKind, MAX_ITEMS, MotionBlur, MotionBlurMode, MotionPreset, MAX_SCENES, MAX_SIZE, MIN_SIZE, Preset, RectF,
    SCENE_HOTKEYS, Scene, SceneItem, TextAlign, TextItem, TextSource, Transform, TransitionKind, WebcamItem, capture_kind,
};

/// The global hotkey ids of the scenes' hotkeys (the Linux desktop keeps shortcuts by id).
pub(super) const SCENE_HOTKEY_IDS: [&str; SCENE_HOTKEYS] = ["scene-1", "scene-2", "scene-3", "scene-4", "scene-5", "scene-6"];

/// What the window keeps about scenes besides the settings.
#[derive(Default)]
pub(super) struct SceneUi {
    /// The pictures of images and texts.
    pub overlays: OverlayCache,
    /// The browsers of the browser layers that are shown.
    pub browsers: crate::browser::BrowserSources,
    /// What the session was last told to draw.
    pub pushed: Option<Composition>,
    /// What the session's vertical canvas was last told to draw; none while it has none.
    pub pushed_vertical: Option<Composition>,
    /// The item selected in the Sources dock and on the preview.
    pub selected: Option<u64>,
    /// The item whose properties are open.
    pub properties: Option<u64>,
    /// A layer being moved or resized on the preview.
    pub drag: Option<ItemDrag>,
    /// The scene being renamed, and the name typed so far.
    pub renaming: Option<(usize, String)>,
}

pub(super) struct ItemDrag {
    id: u64,
    /// Where it was when the drag started, in canvas pixels.
    from: RectF,
    transform: Transform,
    font_size: f32,
    /// The handle dragged: resizing it rather than moving it.
    resize: Option<Handle>,
    /// How far the pointer has gone, in points.
    moved: Vec2,
}

/// One of the eight handles on the selected layer's box, as in OBS Studio: the edges it moves
/// (-1 the left or top one, 1 the right or bottom one, 0 neither).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Handle {
    x: i8,
    y: i8,
}

impl Handle {
    const ALL: [Self; 8] = [
        Self { x: -1, y: -1 },
        Self { x: 0, y: -1 },
        Self { x: 1, y: -1 },
        Self { x: 1, y: 0 },
        Self { x: 1, y: 1 },
        Self { x: 0, y: 1 },
        Self { x: -1, y: 1 },
        Self { x: -1, y: 0 },
    ];
    /// The square a handle answers to, in points: easier to hit than it is drawn.
    const HIT: f32 = 16.0;
    const DRAWN: f32 = 8.0;

    fn corner(self) -> bool {
        self.x != 0 && self.y != 0
    }

    fn pos(self, r: Rect) -> egui::Pos2 {
        r.center() + vec2(self.x as f32 * r.width(), self.y as f32 * r.height()) / 2.0
    }

    fn cursor(self) -> egui::CursorIcon {
        match (self.x, self.y) {
            (0, _) => egui::CursorIcon::ResizeVertical,
            (_, 0) => egui::CursorIcon::ResizeHorizontal,
            (x, y) if x == y => egui::CursorIcon::ResizeNwSe,
            _ => egui::CursorIcon::ResizeNeSw,
        }
    }

    /// The handle of the box `r` at `p`, the nearest if their squares overlap (a small box).
    fn at(r: Rect, p: egui::Pos2) -> Option<Self> {
        Self::ALL
            .into_iter()
            .map(|h| (h, (h.pos(r) - p).abs()))
            .filter(|(_, d)| d.x <= Self::HIT / 2.0 && d.y <= Self::HIT / 2.0)
            .min_by(|a, b| a.1.length_sq().total_cmp(&b.1.length_sq()))
            .map(|(h, _)| h)
    }
}

/// Quick arrangements of a layer, from its menus and its properties (as OBS's Transform menu).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Arrange {
    /// Back to filling the canvas, uncropped.
    Reset,
    /// As big as fits the canvas with its shape kept, centered.
    Fit,
    /// Centered, its size kept.
    Center,
}

/// Where a layer is on the canvas, in canvas pixels: its box (what is picked and resized), and
/// the size of what it shows (cropped), when known.
#[derive(Clone, Copy, Debug)]
struct LayerRect {
    id: u64,
    rect: RectF,
    content: Option<(f32, f32)>,
}

/// What `scene` draws on `canvas`: images and texts pictured at the canvas's height, browsers and
/// the phone with their latest pictures.
fn compose(scene: &Scene, canvas: (u32, u32), ui: &mut SceneUi, phone: &phone_ui::PhoneUi) -> Composition {
    let frame = phone.frame();
    let (overlays, browsers) = (&mut ui.overlays, &ui.browsers);
    let mut composition = scene.composition(canvas, |item| match item.kind {
        LayerKind::Browser(_) => browsers.bitmap(item.id),
        LayerKind::PhoneMirror(_) => frame.clone(),
        _ => overlays.bitmap(item, canvas.1),
    });
    // A phone layer cutting black bars: the bars first, then the crop set by hand within what
    // is left.
    if let Some(bars) = phone.bars() {
        for layer in &mut composition.layers {
            if let Some(LayerKind::PhoneMirror(p)) = scene.find(layer.item).map(|i| &i.kind)
                && p.auto_crop_black_bars
            {
                layer.crop = bars.then(layer.crop);
            }
        }
    }
    composition
}

impl App {
    /// The changes older code made to the source, its options and the webcam, in the scene.
    pub(super) fn sync_legacy_into_scene(&mut self) {
        let c = &mut self.config;
        let (label, cursor, region, stretch, camera, vertical) = (c.source_label.clone(), c.cursor, c.region, c.stretch_16_9, c.camera.clone(), c.canvas.is_vertical());
        let scene = c.scene_mut();
        if let Some(item) = scene.capture_mut()
            && let Some(old) = item.kind.capture().cloned()
        {
            let mut new = old.clone();
            if let Some(label) = label {
                new.label = label;
            }
            (new.cursor, new.region) = (cursor, region);
            if !vertical {
                new.stretch_16_9 = stretch;
            }
            if new != old {
                item.kind = capture_kind(&new.label.clone(), new);
            }
        }
        if let Some(camera) = camera
            && let Some(LayerKind::Webcam(w)) = scene.webcam_item_mut().map(|i| &mut i.kind)
        {
            (w.device, w.name, w.place) = (camera.device, camera.name, camera.place);
        }
    }

    /// The scene's screen, its options and its webcam, in the fields older code works from.
    pub(super) fn load_scene_into_legacy(&mut self) {
        let scene = self.config.scene().clone();
        let c = &mut self.config;
        match scene.capture().and_then(|i| i.kind.capture()) {
            Some(capture) => {
                c.source_label = Some(capture.label.clone()).filter(|l| !l.is_empty());
                (c.cursor, c.region) = (capture.cursor, capture.region);
                if !c.canvas.is_vertical() {
                    c.stretch_16_9 = capture.stretch_16_9;
                }
            }
            None => (c.source_label, c.region) = (None, None),
        }
        c.camera = scene.webcam().map(|w| CameraConfig { device: w.device.clone(), name: w.name.clone(), place: w.place });
    }

    /// The source the scene's screen or window is, among those there are now.
    fn scene_source(&mut self) -> Option<SourceId> {
        let label = self.config.source_label.clone()?;
        if saved_source(&self.sources, &label).is_none() {
            self.refresh_source_list();
        }
        saved_source(&self.sources, &label).map(|s| s.id)
    }

    /// The session the preview shows: the recording's, or the preview's own.
    pub(super) fn shown_session(&self) -> Option<&Session> {
        self.active_session().or(self.preview.as_ref())
    }

    fn shown_session_mut(&mut self) -> Option<&mut Session> {
        match &mut self.rec {
            RecState::Active { session, .. } => Some(session),
            _ => self.preview.as_mut(),
        }
    }

    /// How big the canvas of a new session is.
    pub(super) fn canvas_setup(&self) -> CanvasSetup {
        #[cfg(windows)]
        {
            if let Some(size) = self.config.canvas.size() {
                return CanvasSetup::Fixed { size, scale: false };
            }
            if self.selected.is_none() {
                return CanvasSetup::Fixed { size: capture::default_canvas(), scale: true };
            }
        }
        CanvasSetup::FromSource
    }

    /// The canvas the scene is drawn on: the session's, or the one it will have.
    pub(super) fn composition_canvas(&self) -> (u32, u32) {
        self.shown_session()
            .and_then(Session::canvas_size)
            .or(self.config.canvas.size())
            .or_else(|| self.texture.as_ref().map(|t| (t.resolution()[0] as u32, t.resolution()[1] as u32)))
            .unwrap_or((1920, 1080))
    }

    /// What the session draws: the scene shown, or only the whole screen while a region is picked
    /// on it.
    pub(super) fn build_composition(&mut self) -> Composition {
        let canvas = self.composition_canvas();
        if self.picking_region {
            return Composition::capture_only(canvas, None, false, None);
        }
        let config = &self.config;
        let scene = config.scene();
        self.scene_ui.overlays.poll_files(&scene.items, Instant::now());
        let all: HashSet<u64> = config.scenes.iter().flat_map(|s| &s.items).map(|i| i.id).collect();
        self.scene_ui.overlays.retain(&all);
        compose(scene, canvas, &mut self.scene_ui, &self.phone)
    }

    /// What the vertical canvas draws: a copy of the scene shown laid out for it. None when
    /// there is no vertical canvas (the main one is vertical) or while a region is picked.
    pub(super) fn build_vertical_composition(&mut self) -> Option<Composition> {
        let canvas = self.vertical_canvas()?;
        if self.picking_region {
            return None;
        }
        // The scene in the settings stays as it is.
        let mut scene = self.config.scene().clone();
        scene.apply_vertical_layout(self.config.vertical_output.layout);
        Some(compose(&scene, canvas, &mut self.scene_ui, &self.phone))
    }

    /// Whether the session draws the vertical canvas: there is one, and it is shown or streamed
    /// (or about to be).
    pub(super) fn vertical_wanted(&self) -> bool {
        self.second_canvas_size().is_some() && (self.config.preview_tab == PreviewTab::Vertical || self.vertical_streamed())
    }

    /// Whether stream targets are sent the vertical canvas, wait for it, or are being started on
    /// it (their encoder is made at the size it is drawn at).
    fn vertical_streamed(&self) -> bool {
        matches!(self.rec, RecState::Active { vertical_live: true, .. }) || !self.stream_ui.vertical_held.is_empty() || self.stream_ui.vertical_starting
    }

    /// The vertical canvas's size: the settings' (none with the main canvas vertical), except
    /// that one streamed keeps its size until the stream stops (a new one applies then).
    pub(super) fn vertical_canvas(&self) -> Option<(u32, u32)> {
        let size = self.second_canvas_size()?;
        Some(match &self.scene_ui.pushed_vertical {
            Some(pushed) if self.vertical_streamed() => pushed.canvas,
            _ => size,
        })
    }

    /// Whether the preview shows the vertical canvas: the Vertical tab, except while a region is
    /// picked (on the landscape picture).
    pub(super) fn vertical_shown(&self) -> bool {
        self.second_canvas_size().is_some() && self.config.preview_tab == PreviewTab::Vertical && !self.picking_region
    }

    /// Keeps the shown session's vertical canvas in step: made while it is wanted, told what to
    /// draw when that changed (faded into over `fade`), shown on the preview on the Vertical tab,
    /// and gone when no longer wanted.
    pub(super) fn sync_vertical(&mut self, fade: Option<Duration>) {
        let shown = self.vertical_shown();
        let Some(session) = self.shown_session() else {
            self.scene_ui.pushed_vertical = None;
            return;
        };
        session.set_preview_vertical(shown);
        // It could not be made (asked for before the first picture): asked for again now.
        if self.scene_ui.pushed_vertical.is_some() && !session.vertical_asked() {
            self.scene_ui.pushed_vertical = None;
        }
        if !self.vertical_wanted() {
            if self.scene_ui.pushed_vertical.take().is_some()
                && let Some(session) = self.shown_session()
            {
                session.set_vertical(None);
            }
            return;
        }
        // While a region is picked, the vertical canvas keeps what it drew.
        let Some(composition) = self.build_vertical_composition() else { return };
        let pushed = self.scene_ui.pushed_vertical.as_ref();
        if pushed == Some(&composition) {
            return;
        }
        let made = pushed.is_some_and(|p| p.canvas == composition.canvas);
        if let Some(session) = self.shown_session() {
            if made {
                session.set_vertical_composition(composition.clone(), fade);
            } else {
                // Made, or made again at its new size.
                session.set_vertical(Some(VerticalSetup { size: composition.canvas, composition: composition.clone() }));
                // It could not be: said, and tried again with the next change, not taken as made
                // (the Vertical tab would show the landscape picture with nothing said).
                if !session.vertical_asked() {
                    let why = stream_ui::vertical_error(tr!("no se pudo crear el lienzo vertical", "the vertical canvas could not be made"));
                    return self.set_status(why, None, true);
                }
            }
        }
        self.scene_ui.pushed_vertical = Some(composition);
    }

    /// Runs a browser for each browser layer that is shown (and for those set to keep running
    /// when hidden), and closes the others.
    pub(super) fn sync_browsers(&mut self) {
        let active = self.config.active_scene.min(self.config.scenes.len().saturating_sub(1));
        let wanted: Vec<(u64, BrowserItem)> = self
            .config
            .scenes
            .iter()
            .enumerate()
            .flat_map(|(n, scene)| scene.items.iter().map(move |item| (n, item)))
            .filter_map(|(n, item)| match &item.kind {
                LayerKind::Browser(b) if !b.shutdown_when_hidden || (n == active && item.visible) => Some((item.id, b.clone())),
                _ => None,
            })
            .collect();
        let ctx = self.ctx.clone();
        self.scene_ui.browsers.sync(&wanted, &ctx);
    }

    /// Tells the session what to draw when the scene changed (an item moved, a text file changed…).
    pub(super) fn push_composition(&mut self, ctx: &egui::Context) {
        self.sync_browsers();
        if self.shown_session().is_none() {
            (self.scene_ui.pushed, self.scene_ui.pushed_vertical) = (None, None);
            return;
        }
        let composition = self.build_composition();
        if self.scene_ui.pushed.as_ref() != Some(&composition) {
            if let Some(session) = self.shown_session() {
                session.set_composition(composition.clone(), None);
            }
            self.scene_ui.pushed = Some(composition);
            // Frame Blend motion blur turned on or off: the capture starts again at the rate it needs.
            if let Some(session) = self.shown_session_mut()
                && session.capture_rate_stale()
                && let Err(e) = session.restart_capture()
            {
                self.set_status(tr!("No se pudo capturar la fuente: {}", "Could not capture the source: {}", e), None, true);
            }
        }
        self.sync_vertical(None);
        if self.config.scene().items.iter().any(|i| matches!(&i.kind, LayerKind::Text(t) if matches!(t.source, TextSource::File(_)))) {
            ctx.request_repaint_after(TEXT_FILE_POLL);
        }
    }

    /// Sends the camera's pictures to the session shown.
    pub(super) fn connect_camera(&self) {
        let Some(camera) = &self.camera else { return };
        #[cfg(windows)]
        {
            let Some(session) = self.shown_session() else {
                *camera.shared.sink.lock().unwrap() = None;
                return;
            };
            let shared = session.shared.clone();
            if let Some(frame) = camera.shared.latest.lock().unwrap().clone() {
                shared.push_camera(&frame);
            }
            *camera.shared.sink.lock().unwrap() = Some(Box::new(move |frame: &CameraFrame| shared.push_camera(frame)));
        }
        #[cfg(target_os = "linux")]
        {
            let Some(session) = self.active_session() else {
                *camera.shared.sink.lock().unwrap() = None;
                return;
            };
            let shared = session.shared.clone();
            *camera.shared.sink.lock().unwrap() = Some(Box::new(move |frame: &CameraFrame| {
                // Scale outside the encoder lock: audio and screen frames wait on it, and audio
                // arriving late made the encoder emit black frames.
                let size = (frame.width, frame.height);
                let Some(rect) = shared.encoder.lock().unwrap().as_ref().and_then(|e| e.overlay_rect(size)) else { return };
                let pixels = camera::resize(&frame.bgra, size, (rect.2, rect.3));
                if let Some(enc) = shared.encoder.lock().unwrap().as_ref() {
                    enc.push_overlay(rect, &pixels);
                }
            }));
        }
    }

    /// Shows scene `n`: its screen is captured, its webcam started and its layers drawn, faded in
    /// as set. While recording or live, the encoder, the file, the replay buffer and the stream go
    /// on.
    pub(super) fn switch_scene(&mut self, ctx: &egui::Context, n: usize) {
        if n >= self.config.scenes.len() || n == self.config.active_scene {
            return;
        }
        #[cfg(target_os = "linux")]
        if self.is_session_active() {
            return self.set_status(tr!("en Linux, la fuente no se puede cambiar mientras se graba", "on Linux, the source cannot be changed while recording"), None, true);
        }
        self.sync_legacy_into_scene();
        let before = (self.selected, self.config.cursor, self.config.camera.as_ref().map(|c| c.device.clone()));
        self.config.active_scene = n;
        (self.scene_ui.selected, self.scene_ui.properties, self.scene_ui.drag, self.picking_region) = (None, None, None, false);
        self.load_scene_into_legacy();
        self.selected = self.scene_source();
        if before.2 != self.config.camera.as_ref().map(|c| c.device.clone()) {
            self.restart_camera(ctx);
        }
        let source_changed = (before.0, before.1) != (self.selected, self.config.cursor);
        self.apply_source_change(ctx, source_changed, self.config.transition.duration());
    }

    /// The scene's screen or window changed (another scene, one added or removed, the cursor):
    /// a recording or stream captures the new one without stopping; otherwise the preview starts
    /// again with it.
    pub(super) fn apply_source_change(&mut self, ctx: &egui::Context, source_changed: bool, fade: Option<Duration>) {
        let live = self.is_session_active();
        if !live && (source_changed || self.preview.is_none()) {
            self.texture = None;
            return self.restart_preview(ctx);
        }
        let composition = self.build_composition();
        let (selected, cursor) = (self.selected, self.config.cursor);
        let mut error = None;
        if let Some(session) = self.shown_session_mut() {
            if source_changed && let Err(e) = session.switch_source(selected, cursor) {
                error = Some(e);
            }
            session.set_composition(composition.clone(), fade);
        }
        self.scene_ui.pushed = Some(composition);
        // The vertical canvas fades to the new scene with the main one.
        self.sync_vertical(fade);
        if let Some(e) = error {
            self.set_status(tr!("No se pudo capturar la fuente: {}", "Could not capture the source: {}", e), None, true);
        }
    }

    /// Makes the source `id` the scene's screen or window, adding one to the scene if it has none.
    pub(super) fn set_scene_capture(&mut self, id: SourceId) {
        let label = self.sources.iter().find(|s| s.id == id).map(|s| s.label.clone()).unwrap_or_default();
        let (cursor, mode, layout) = (self.config.cursor, self.config.canvas, self.config.vertical_layout);
        let scene = self.config.scene_mut();
        let room = scene.items.len() < MAX_ITEMS;
        match scene.capture_mut() {
            Some(item) => {
                let old = item.kind.capture().cloned().unwrap_or_default();
                // A region belongs to the source it was drawn on.
                let new = CaptureItem { label: label.clone(), region: None, ..old };
                item.kind = capture_kind(&label, new);
                item.name = item.kind.label().to_owned();
            }
            None if room => {
                let mut ids = IdSource::after(&self.config.scenes);
                let scene = self.config.scene_mut();
                scene.add(&mut ids, capture_kind(&label, CaptureItem { label: label.clone(), cursor, ..CaptureItem::default() }), Transform::default());
                // Under the overlays.
                let item = scene.items.pop().expect("just added");
                scene.items.insert(0, item);
                scene.apply_canvas(mode, layout);
            }
            None => {}
        }
    }

    /// Makes `device` the scene's webcam, adding one on top if it has none.
    pub(super) fn set_scene_camera(&mut self, ctx: &egui::Context, device: CameraDevice) {
        // Another camera goes where the last one was.
        let place = self.config.camera.as_ref().map_or_else(Place::default, |c| c.place);
        let camera = CameraConfig { device: device.id, name: device.name, place };
        let (mode, layout) = (self.config.canvas, self.config.vertical_layout);
        let mut ids = IdSource::after(&self.config.scenes);
        let scene = self.config.scene_mut();
        let room = scene.items.len() < MAX_ITEMS;
        match scene.webcam_item_mut() {
            Some(item) => {
                if let LayerKind::Webcam(w) = &mut item.kind {
                    (w.device, w.name) = (camera.device.clone(), camera.name.clone());
                }
            }
            None if room => {
                let id = scene.add(&mut ids, LayerKind::Webcam(crate::scene::webcam_item(&camera, Default::default())), Transform::default());
                scene.apply_canvas(mode, layout);
                self.scene_ui.selected = Some(id);
            }
            None => return,
        }
        self.config.camera = Some(camera);
        self.restart_camera(ctx);
    }

    pub(super) fn add_item(&mut self, kind: LayerKind, transform: Transform) -> Option<u64> {
        let mut ids = IdSource::after(&self.config.scenes);
        let scene = self.config.scene_mut();
        if scene.items.len() >= MAX_ITEMS {
            return None;
        }
        let id = scene.add(&mut ids, kind, transform);
        self.scene_ui.selected = Some(id);
        Some(id)
    }

    /// Takes item `id` out of the scene shown, stopping its capture or camera.
    pub(super) fn remove_item(&mut self, ctx: &egui::Context, id: u64) {
        let Some(item) = self.config.scene_mut().remove(id) else { return };
        self.scene_ui.overlays.forget(id);
        if self.scene_ui.selected == Some(id) {
            self.scene_ui.selected = None;
        }
        if self.scene_ui.properties == Some(id) {
            self.scene_ui.properties = None;
        }
        let was_capture = item.kind.is_capture() && self.config.scene().capture().is_none();
        let was_camera = matches!(item.kind, LayerKind::Webcam(_)) && self.config.scene().webcam().is_none();
        self.load_scene_into_legacy();
        if was_camera {
            self.restart_camera(ctx);
        }
        if was_capture {
            self.selected = None;
            self.apply_source_change(ctx, true, None);
        }
    }

    fn scenes_toolbar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let count = self.config.scenes.len();
        let active = self.config.active_scene.min(count - 1);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            let add = ui.add_enabled_ui(count < MAX_SCENES, |ui| {
                let menu = tool_menu(ui, Tool::Plus, |ui| {
                    let mut chosen = None;
                    for preset in Preset::ALL {
                        if ui.button(preset.label()).clicked() {
                            chosen = Some(preset);
                        }
                    }
                    chosen
                });
                menu.response.clone().on_hover_text(tr!("Añadir escena", "Add scene"));
                menu.inner.flatten()
            });
            if let Some(preset) = add.inner {
                let current = self.config.scene().clone();
                let mut ids = IdSource::after(&self.config.scenes);
                let capture = current.capture().and_then(|i| i.kind.capture()).cloned();
                let mut scene = Scene::preset(preset, capture.as_ref(), current.webcam(), &mut ids);
                scene.name = unique_name(&self.config.scenes, &scene.name);
                scene.apply_canvas(self.config.canvas, self.config.vertical_layout);
                self.sync_legacy_into_scene();
                self.config.scenes.push(scene);
                ui.close();
                self.switch_scene(&ctx, count);
            }
            if tool_button(ui, Tool::Minus, count > 1).on_hover_text(tr!("Quitar escena", "Remove scene")).clicked() {
                self.sync_legacy_into_scene();
                self.config.scenes.remove(active);
                // The scene shown is gone: the one after it (or before) is shown, as if switched to.
                let next = active.min(self.config.scenes.len() - 1);
                self.config.active_scene = usize::MAX;
                let before = (self.selected, self.config.cursor, self.config.camera.as_ref().map(|c| c.device.clone()));
                self.config.active_scene = next;
                self.scene_ui = SceneUi { overlays: std::mem::take(&mut self.scene_ui.overlays), ..SceneUi::default() };
                self.load_scene_into_legacy();
                self.selected = self.scene_source();
                if before.2 != self.config.camera.as_ref().map(|c| c.device.clone()) {
                    self.restart_camera(&ctx);
                }
                let changed = (before.0, before.1) != (self.selected, self.config.cursor);
                self.apply_source_change(&ctx, changed, self.config.transition.duration());
            }
            if tool_button(ui, Tool::Up, active > 0).on_hover_text(tr!("Subir", "Move up")).clicked() {
                self.config.scenes.swap(active, active - 1);
                self.config.active_scene = active - 1;
            }
            if tool_button(ui, Tool::Down, active + 1 < count).on_hover_text(tr!("Bajar", "Move down")).clicked() {
                self.config.scenes.swap(active, active + 1);
                self.config.active_scene = active + 1;
            }
        });
        // Bottom up: the transition's choice above the buttons, its name above it.
        let label = |t: TransitionKind| match t {
            TransitionKind::Cut => tr!("Corte", "Cut").to_owned(),
            TransitionKind::Fade { duration_ms } => format!("{} {duration_ms} ms", tr!("Fundido", "Fade")),
        };
        let current = self.config.transition;
        // The kind alone fits a narrow dock; its duration is in the list and the tooltip.
        let kind = match current {
            TransitionKind::Cut => tr!("Corte", "Cut"),
            TransitionKind::Fade { .. } => tr!("Fundido", "Fade"),
        };
        let combo = ComboBox::from_id_salt("transition").width(ui.available_width()).truncate().selected_text(kind).show_ui(ui, |ui| {
            ui.selectable_value(&mut self.config.transition, TransitionKind::Cut, label(TransitionKind::Cut));
            for ms in [150, 250, 500, 1000] {
                let t = TransitionKind::Fade { duration_ms: ms };
                ui.selectable_value(&mut self.config.transition, t, label(t));
            }
        });
        combo.response.on_hover_text(label(current));
        ui.label(RichText::new(tr!("Transición", "Transition")).color(pal().text_secondary));
    }

    pub(super) fn scenes_dock(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            self.scenes_toolbar(ui);
            ui.add_space(2.0);
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                egui::ScrollArea::vertical().id_salt("scenes").auto_shrink([false, false]).show(ui, |ui| {
                    let active = self.config.active_scene;
                    let mut switch = None;
                    for i in 0..self.config.scenes.len() {
                        if let Some((at, name)) = &mut self.scene_ui.renaming
                            && *at == i
                        {
                            let edit = ui.add(egui::TextEdit::singleline(name).desired_width(f32::INFINITY));
                            edit.request_focus();
                            let (enter, escape) = ui.input(|i| (i.key_pressed(egui::Key::Enter), i.key_pressed(egui::Key::Escape)));
                            if escape {
                                self.scene_ui.renaming = None;
                            } else if enter || edit.lost_focus() {
                                let name = name.trim().to_owned();
                                if !name.is_empty() {
                                    self.config.scenes[i].name = name;
                                }
                                self.scene_ui.renaming = None;
                            }
                            continue;
                        }
                        let name = self.config.scenes[i].name.clone();
                        let hotkey = self.config.hotkeys.scene(i).map(|k| format!("  ·  {k}")).unwrap_or_default();
                        let row = scene_row(ui, &format!("{name}{hotkey}"), i == active);
                        if row.double_clicked() {
                            self.scene_ui.renaming = Some((i, name));
                        } else if row.clicked() {
                            switch = Some(i);
                        }
                        row.on_hover_text(tr!("Doble clic para cambiar el nombre", "Double-click to rename"));
                    }
                    if let Some(i) = switch {
                        self.switch_scene(&ctx, i);
                    }
                });
            });
        });
    }

    pub(super) fn sources_dock(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        // The portal's capture cannot change while it records.
        let locked = cfg!(target_os = "linux") && self.is_session_active();
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            ui.add_enabled_ui(!locked, |ui| self.sources_toolbar(ui));
            ui.add_space(2.0);
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                egui::ScrollArea::vertical().id_salt("sources").auto_shrink([false, false]).show(ui, |ui| {
                    let items: Vec<SceneItem> = self.config.scene().items.iter().rev().cloned().collect();
                    if items.is_empty() && self.config.app_audios.is_empty() {
                        ui.label(RichText::new(tr!("No hay ninguna fuente. Pulsa + para añadir una.", "No sources. Press + to add one.")).color(pal().text_secondary));
                    }
                    for item in items {
                        self.source_row(ui, &ctx, &item, locked);
                        ui.add_space(2.0);
                    }
                    // Each application captured on its own, removed one by one.
                    let mut removed = None;
                    for exe in self.config.app_audios.iter().map(|a| a.exe.clone()).collect::<Vec<_>>() {
                        let running = self.channel_input(&ChannelId::App(exe.clone())).is_some();
                        let state = if running { "" } else { tr!(" (no se está ejecutando)", " (not running)") };
                        let row = list_row(ui, &format!("{}  ·  {exe}{state}", tr!("Captura de audio de aplicación", "Application Audio Capture")));
                        if !locked {
                            row.context_menu(|ui| {
                                if ui.button(tr!("Quitar audio de aplicación", "Remove Application Audio")).clicked() {
                                    removed = Some(exe.clone());
                                    ui.close();
                                }
                            });
                        }
                        ui.add_space(2.0);
                    }
                    if let Some(exe) = removed {
                        self.remove_app_audio(&exe);
                    }
                });
            });
        });
    }

    fn source_text(&self, item: &SceneItem) -> String {
        let kind = item.kind.label();
        let detail = match &item.kind {
            LayerKind::Display(c) | LayerKind::Window(c) => {
                let region = c.region.map_or(String::new(), |r| format!(" ({} {}×{})", tr!("región", "region"), r.width, r.height));
                return format!("{kind}{region}  ·  {}", c.label);
            }
            LayerKind::Webcam(w) => w.name.clone(),
            LayerKind::Image(i) => i.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            LayerKind::Text(t) => match &t.source {
                TextSource::Static(text) => text.lines().next().unwrap_or_default().to_owned(),
                TextSource::File(path) => path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            },
            LayerKind::Browser(b) => b.url.clone(),
            LayerKind::PhoneMirror(_) => match self.phone.receiver.as_ref().map(|r| r.state().mirroring) {
                None => tr!("Receptor detenido", "Receiver stopped").to_owned(),
                Some(None) => tr!("Esperando al teléfono…", "Waiting for phone…").to_owned(),
                Some(Some(m)) => m.size.map_or_else(|| m.peer.to_string(), |(w, h)| format!("{w}×{h}")),
            },
        };
        if detail.is_empty() { kind.to_owned() } else { format!("{kind}  ·  {detail}") }
    }

    /// One layer in the Sources dock: its eye and lock, its name; click to select it, double-click
    /// or right-click for its options.
    fn source_row(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, item: &SceneItem, locked: bool) {
        let selected = self.scene_ui.selected == Some(item.id);
        let (rect, row) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::click());
        paint_row(ui, rect, selected, row.hovered());
        let eye = Rect::from_center_size(pos2(rect.left() + 15.0, rect.center().y), vec2(22.0, 22.0));
        let lock = Rect::from_center_size(pos2(rect.left() + 37.0, rect.center().y), vec2(22.0, 22.0));
        let eye_click = ui.interact(eye, row.id.with("eye"), Sense::click()).on_hover_text(tr!("Mostrar u ocultar", "Show or hide"));
        let lock_click = ui.interact(lock, row.id.with("lock"), Sense::click()).on_hover_text(tr!("Bloquear o desbloquear", "Lock or unlock"));
        paint_eye(ui.painter(), eye.center(), item.visible);
        paint_lock(ui.painter(), lock.center(), item.locked);
        let text = self.source_text(item);
        let color = if item.visible { pal().text } else { pal().text_faint };
        let mut job = egui::text::LayoutJob::simple_singleline(text.clone(), egui::TextStyle::Body.resolve(ui.style()), color);
        job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width() - 62.0);
        let galley = ui.painter().layout_job(job);
        ui.painter().galley(pos2(rect.left() + 52.0, rect.center().y - galley.size().y / 2.0), galley, color);
        if eye_click.clicked() {
            if let Some(i) = self.config.scene_mut().find_mut(item.id) {
                i.visible = !i.visible;
            }
        } else if lock_click.clicked() {
            if let Some(i) = self.config.scene_mut().find_mut(item.id) {
                i.locked = !i.locked;
            }
        } else if row.double_clicked() {
            (self.scene_ui.selected, self.scene_ui.properties) = (Some(item.id), Some(item.id));
        } else if row.clicked() {
            self.scene_ui.selected = Some(item.id);
        }
        let error = match &item.kind {
            LayerKind::Webcam(_) => self.camera.as_ref().and_then(|c| c.shared.error.lock().unwrap().clone()).map(|e| tr!("Error de la cámara: {}", "Camera error: {}", e)),
            LayerKind::Browser(_) => match self.scene_ui.browsers.status(item.id) {
                Some(crate::browser::Status::Error(e)) => Some(e),
                _ => None,
            },
            _ => self.scene_ui.overlays.error(item.id).map(|e| tr!("No se pudo cargar: {}", "Could not load: {}", e)),
        };
        let hover = match error {
            Some(e) => format!("{text}\n{e}"),
            None => format!("{text}\n{}", tr!("Clic derecho para ver sus opciones", "Right-click for its options")),
        };
        let row = row.on_hover_text(hover);
        if locked {
            return;
        }
        row.context_menu(|ui| {
            if item.kind.is_capture() && !self.is_session_active() {
                if ui.checkbox(&mut self.config.cursor, tr!("Capturar el cursor", "Capture Cursor")).changed() {
                    self.sync_legacy_into_scene();
                    self.apply_source_change(ctx, true, None);
                }
                if !self.config.canvas.is_vertical() {
                    // Stretch a narrower source to the 16:9 frame, as in OBS's Transform >
                    // Stretch to screen.
                    if ui.checkbox(&mut self.config.stretch_16_9, tr!("Estirar a 16:9", "Stretch to 16:9")).changed() {
                        ctx.request_repaint();
                    }
                    ui.separator();
                    if ui.button(tr!("Seleccionar región…", "Select Region…")).clicked() {
                        self.picking_region = true;
                        ui.close();
                    }
                    let whole = Button::new(tr!("Grabar toda la fuente", "Record Whole Source"));
                    if ui.add_enabled(self.config.region.is_some(), whole).clicked() {
                        self.config.region = None;
                        ui.close();
                    }
                }
                ui.separator();
            }
            ui.menu_button(tr!("Transformar", "Transform"), |ui| {
                self.arrange_menu(ui, item.id);
            });
            if ui.button(tr!("Propiedades", "Properties")).clicked() {
                (self.scene_ui.selected, self.scene_ui.properties) = (Some(item.id), Some(item.id));
                ui.close();
            }
            if ui.button(tr!("Quitar fuente", "Remove source")).clicked() {
                self.remove_item(ctx, item.id);
                ui.close();
            }
        });
    }

    fn sources_toolbar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            let mut camera_choice = None;
            #[cfg_attr(not(windows), allow(unused_mut))]
            let mut app_choice: Option<String> = None;
            #[cfg_attr(not(windows), allow(unused_mut))]
            let mut new_layer = None;
            let mut browser_layer = false;
            let mut phone_layer = false;
            let add = tool_menu(ui, Tool::Plus, |ui| {
                let mut chosen = None;
                // The portal's dialog lets the user pick the screen or window.
                #[cfg(target_os = "linux")]
                if ui.button(tr!("Captura de pantalla o ventana…", "Screen or Window Capture…")).clicked() {
                    capture::forget_choice();
                    chosen = Some(SourceId::Portal);
                }
                #[cfg(windows)]
                ui.menu_button(tr!("Captura de pantalla", "Display Capture"), |ui| {
                    for s in self.sources.iter().filter(|s| matches!(s.id, SourceId::Monitor(_))) {
                        if ui.button(&s.label).clicked() {
                            chosen = Some(s.id);
                        }
                    }
                });
                #[cfg(windows)]
                ui.menu_button(tr!("Captura de ventana", "Window Capture"), |ui| {
                    egui::ScrollArea::vertical().max_height(420.0).show(ui, |ui| {
                        for s in self.sources.iter().filter(|s| matches!(s.id, SourceId::Window(_))) {
                            if ui.add(egui::Button::new(&s.label).truncate()).on_hover_text(&s.label).clicked() {
                                chosen = Some(s.id);
                            }
                        }
                    });
                });
                ui.menu_button(tr!("Dispositivo de captura de vídeo", "Video Capture Device"), |ui| {
                    if self.cameras.is_empty() {
                        ui.label(RichText::new(tr!("No se ha encontrado ninguna cámara", "No camera found")).color(pal().text_secondary));
                    }
                    for device in &self.cameras {
                        if ui.button(&device.name).clicked() {
                            camera_choice = Some(device.clone());
                        }
                    }
                });
                // Images and texts are drawn by the compositor, on Windows.
                #[cfg(windows)]
                {
                    if ui.button(tr!("Imagen", "Image")).clicked() {
                        new_layer = Some(true);
                        ui.close();
                    }
                    if ui.button(tr!("Texto", "Text")).clicked() {
                        new_layer = Some(false);
                        ui.close();
                    }
                }
                // Alerts and widgets (Saweria, Sociabuzz, StreamElements…): Properties opens to paste the link.
                if ui.button(tr!("Fuente de navegador", "Browser Source")).clicked() {
                    browser_layer = true;
                    ui.close();
                }
                // A phone over Wi-Fi or USB tethering, through LiVox's own RTMP receiver.
                if ui.button(tr!("Duplicación del teléfono (Android y iOS)", "Phone Mirroring (Android & iOS)")).clicked() {
                    phone_layer = true;
                    ui.close();
                }
                #[cfg(windows)]
                ui.menu_button(tr!("Captura de audio de aplicación", "Application Audio Capture"), |ui| {
                    egui::ScrollArea::vertical().max_height(420.0).show(ui, |ui| {
                        let full = self.config.app_audios.len() >= crate::config::MAX_APP_AUDIO;
                        if full {
                            ui.label(RichText::new(tr!("Máximo {} aplicaciones.", "At most {} applications.", crate::config::MAX_APP_AUDIO)).small().color(pal().text_secondary));
                        }
                        for app in &self.audio_apps {
                            let text = format!("{}  ·  {}", app.exe, app.title);
                            // Each application once: one already added is ticked.
                            let added = self.config.app_audios.iter().any(|a| a.exe.eq_ignore_ascii_case(&app.exe));
                            let button = egui::Button::selectable(added, &text).truncate();
                            if ui.add_enabled(!added && !full, button).on_hover_text(&text).clicked() {
                                app_choice = Some(app.exe.clone());
                            }
                        }
                    });
                });
                chosen
            });
            // Windows come and go; refresh the list each time the menu opens.
            if add.response.clicked() {
                self.refresh_source_list();
                self.cameras = camera::list_devices();
                self.audio_apps = capture::list_audio_apps();
            }
            if let Some(Some(id)) = add.inner {
                self.select_source(&ctx, id);
                ui.close();
            }
            add.response.on_hover_text(tr!("Añadir fuente", "Add source"));
            if let Some(exe) = app_choice {
                self.add_app_audio(exe);
                ui.close();
            }
            if let Some(device) = camera_choice {
                self.set_scene_camera(&ctx, device);
                ui.close();
            }
            match new_layer {
                Some(true) => {
                    let file = rfd::FileDialog::new().add_filter(tr!("Imágenes (PNG, JPG, WebP, BMP)", "Images (PNG, JPG, WebP, BMP)"), crate::overlay::IMAGE_EXTENSIONS).pick_file();
                    if let Some(path) = file
                        && let Some(id) = self.add_item(LayerKind::Image(ImageItem { path }), Transform::at(0.05, 0.05, 0.3, 0.3))
                    {
                        self.scene_ui.properties = Some(id);
                    }
                }
                Some(false) => {
                    let text = TextItem { source: TextSource::Static(tr!("Texto", "Text").to_owned()), ..TextItem::default() };
                    if let Some(id) = self.add_item(LayerKind::Text(text), Transform::at(0.05, 0.05, 0.3, 0.1)) {
                        self.scene_ui.properties = Some(id);
                    }
                }
                None => {}
            }
            if browser_layer {
                // 800×600 on a 1080p canvas, as the page is drawn.
                let item = BrowserItem::default();
                let (w, h) = (item.width as f32 / 1920.0, item.height as f32 / 1080.0);
                if let Some(id) = self.add_item(LayerKind::Browser(item), Transform::at(0.05, 0.05, w, h)) {
                    (self.scene_ui.selected, self.scene_ui.properties) = (Some(id), Some(id));
                }
            }
            if phone_layer && self.add_phone_layer().is_some() {
                self.start_phone();
                self.open_phone_window();
            }
            let selected = self.scene_ui.selected.filter(|&id| self.config.scene().find(id).is_some());
            if tool_button(ui, Tool::Minus, selected.is_some()).on_hover_text(tr!("Quitar fuente", "Remove source")).clicked()
                && let Some(id) = selected
            {
                self.remove_item(&ctx, id);
            }
            let items = &self.config.scene().items;
            let at = selected.and_then(|id| items.iter().position(|i| i.id == id));
            // The list shows the top layer first: up in the list is up in the scene.
            if tool_button(ui, Tool::Up, at.is_some_and(|at| at + 1 < items.len())).on_hover_text(tr!("Subir", "Move up")).clicked()
                && let Some(id) = selected
            {
                self.config.scene_mut().move_item(id, true);
            }
            let items = &self.config.scene().items;
            if tool_button(ui, Tool::Down, at.is_some_and(|at| at > 0 && at < items.len())).on_hover_text(tr!("Bajar", "Move down")).clicked()
                && let Some(id) = selected
            {
                self.config.scene_mut().move_item(id, false);
            }
            if tool_button(ui, Tool::Gear, selected.is_some()).on_hover_text(tr!("Propiedades", "Properties")).clicked() {
                self.scene_ui.properties = selected;
            }
        });
    }

    /// The layers of the composition shown, bottom to top, where they are on a `size` canvas.
    fn layer_rects(&self, size: (u32, u32)) -> Vec<LayerRect> {
        let Some(composition) = &self.scene_ui.pushed else { return Vec::new() };
        let capture_size = self.shown_session().and_then(Session::capture_size);
        let camera_size = self.camera.as_ref().and_then(|c| c.shared.latest.lock().unwrap().as_ref().map(|f| (f.width, f.height)));
        composition
            .layers
            .iter()
            .filter_map(|l| {
                let texture = match &l.content {
                    Content::Capture => capture_size,
                    Content::Camera => camera_size,
                    Content::Bitmap(b) => Some((b.width, b.height)),
                };
                // A box is picked anywhere in it, the bars beside a fitted picture too.
                let frame = match l.frame {
                    Frame::Box { rect, .. } => Some(rect.rect(size)),
                    _ => None,
                };
                let content = texture.map(|t| {
                    let crop = l.effective_crop(t);
                    let shown = (t.0 as f32 * (1.0 - crop.left - crop.right), t.1 as f32 * (1.0 - crop.top - crop.bottom));
                    (l.placed(size, t, crop).dst, shown)
                });
                let rect = frame.or(content.map(|c| c.0))?;
                Some(LayerRect { id: l.item, rect, content: content.map(|c| c.1).filter(|c| c.0 > 0.0 && c.1 > 0.0) })
            })
            .collect()
    }

    /// Resets, fits or centers item `id`; shown at once.
    pub(super) fn arrange_item(&mut self, ctx: &egui::Context, id: u64, how: Arrange) {
        let size = self.composition_canvas();
        let (cw, ch) = (size.0.max(1) as f32, size.1.max(1) as f32);
        let layer = self.layer_rects(size).into_iter().find(|l| l.id == id);
        let content = layer.and_then(|l| l.content);
        let Some(item) = self.config.scene_mut().find_mut(id) else { return };
        if item.locked {
            return;
        }
        let mut camera_place = None;
        match &mut item.kind {
            LayerKind::Webcam(w) if w.fill.is_none() => {
                w.place = match how {
                    Arrange::Reset => crate::camera::Place::default(),
                    Arrange::Center => crate::camera::Place { x: 0.5, y: 0.5, ..w.place },
                    Arrange::Fit => {
                        // As wide as the canvas, unless that makes it taller than the canvas.
                        let aspect = content.map_or(16.0 / 9.0, |c| c.0 / c.1);
                        crate::camera::Place { x: 0.5, y: 0.5, width: (ch * aspect / cw).min(1.0) }
                    }
                };
                camera_place = Some(w.place);
            }
            LayerKind::Webcam(w) => {
                let fill = w.fill.unwrap_or_default();
                w.fill = Some(arranged(fill, how, content, (cw, ch)));
            }
            LayerKind::Text(_) => {
                // Drawn at its own size: only where it is changes.
                let (tw, th) = layer.map_or((0.0, 0.0), |l| (l.rect.w / cw, l.rect.h / ch));
                let (x, y) = match how {
                    Arrange::Reset => (0.0, 0.0),
                    Arrange::Fit | Arrange::Center => ((1.0 - tw) / 2.0, (1.0 - th) / 2.0),
                };
                item.transform = Transform { x, y, ..item.transform }.clamped();
            }
            _ => item.transform = arranged(item.transform, how, content, (cw, ch)),
        }
        if let Some(place) = camera_place
            && let Some(camera) = &mut self.config.camera
        {
            camera.place = place;
        }
        self.load_scene_into_legacy();
        self.push_composition(ctx);
        ctx.request_repaint();
    }

    /// Reset Transform, Fit to Screen and Center, in a menu; whether one was clicked.
    pub(super) fn arrange_menu(&mut self, ui: &mut egui::Ui, id: u64) -> bool {
        let ctx = ui.ctx().clone();
        for (how, text) in [
            (Arrange::Reset, tr!("Restablecer transformación", "Reset Transform")),
            (Arrange::Fit, tr!("Ajustar a la pantalla", "Fit to Screen")),
            (Arrange::Center, tr!("Centrar", "Center")),
        ] {
            if ui.button(text).clicked() {
                self.arrange_item(&ctx, id, how);
                ui.close();
                return true;
            }
        }
        false
    }

    /// The properties of the layer whose properties are open; every change shows at once, while
    /// recording or live too.
    pub(super) fn properties_window(&mut self, ctx: &egui::Context) {
        let Some(id) = self.scene_ui.properties else { return };
        let Some(before) = self.config.scene().find(id).cloned() else {
            self.scene_ui.properties = None;
            return;
        };
        let mut item = before.clone();
        let mut open = true;
        let mut pick_region = false;
        let mut arrange = None;
        let error = self.scene_ui.overlays.error(id).map(str::to_owned);
        let browser_status = self.scene_ui.browsers.status(id);
        // The fonts a text layer can have: listed before the window borrows the app.
        let fonts = matches!(item.kind, LayerKind::Text(_)).then(|| self.font_choices(ctx));
        let mut browse_fonts = false;
        let mut open_phone = false;
        egui::Window::new(format!("{} · {}", tr!("Propiedades", "Properties"), item.kind.label()))
            .id(egui::Id::unique("layer properties"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(340.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().max_height(ctx.content_rect().height() * 0.7).show(ui, |ui| {
                    egui::Grid::new("layer").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
                        ui.label(tr!("Nombre", "Name"));
                        ui.text_edit_singleline(&mut item.name);
                        ui.end_row();
                        ui.label("");
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut item.visible, tr!("Mostrar u ocultar", "Show or hide"));
                            ui.checkbox(&mut item.locked, tr!("Bloquear o desbloquear", "Lock or unlock"));
                        });
                        ui.end_row();
                        ui.label(tr!("Opacidad", "Opacity"));
                        percent(ui, &mut item.transform.opacity);
                        ui.end_row();
                        if !matches!(item.kind, LayerKind::Webcam(_)) {
                            ui.label(tr!("Posición", "Position"));
                            ui.horizontal(|ui| {
                                percent_in(ui, &mut item.transform.x, POSITION_RANGE);
                                percent_in(ui, &mut item.transform.y, POSITION_RANGE);
                            });
                            ui.end_row();
                        }
                        if !matches!(item.kind, LayerKind::Webcam(_) | LayerKind::Text(_)) {
                            ui.label(tr!("Tamaño", "Size"));
                            ui.horizontal(|ui| {
                                percent_in(ui, &mut item.transform.w, SIZE_RANGE);
                                percent_in(ui, &mut item.transform.h, SIZE_RANGE);
                            });
                            ui.end_row();
                            ui.label(tr!("Recorte", "Crop"));
                            crop_fields(ui, &mut item.transform.crop);
                            ui.end_row();
                        }
                        match &mut item.kind {
                            LayerKind::Display(c) | LayerKind::Window(c) => {
                                ui.label(tr!("Ajuste", "Fit"));
                                let label = |f: Fit| match f {
                                    Fit::Contain => tr!("Ajustar", "Fit").to_owned(),
                                    Fit::Stretch => tr!("Estirar", "Stretch").to_owned(),
                                    Fit::Fill => tr!("Rellenar", "Fill").to_owned(),
                                };
                                combo(ui, "fit", &mut c.fit, &[Fit::Contain, Fit::Fill, Fit::Stretch], label, 160.0);
                                ui.end_row();
                                ui.label("");
                                ui.checkbox(&mut c.cursor, tr!("Capturar el cursor", "Capture Cursor"));
                                ui.end_row();
                                ui.label("");
                                ui.checkbox(&mut c.blur_fill, tr!("Ajustar + fondo desenfocado", "Fit + Blur Background"));
                                ui.end_row();
                                if !self.is_session_active() && !self.config.canvas.is_vertical() {
                                    ui.label("");
                                    ui.checkbox(&mut c.stretch_16_9, tr!("Estirar a 16:9", "Stretch to 16:9"));
                                    ui.end_row();
                                    ui.label("");
                                    ui.horizontal(|ui| {
                                        if ui.button(tr!("Seleccionar región…", "Select Region…")).clicked() {
                                            pick_region = true;
                                        }
                                        if ui.add_enabled(c.region.is_some(), Button::new(tr!("Grabar toda la fuente", "Record Whole Source"))).clicked() {
                                            c.region = None;
                                        }
                                    });
                                    ui.end_row();
                                }
                            }
                            LayerKind::Webcam(w) => webcam_fields(ui, w),
                            LayerKind::Image(i) => {
                                ui.label(tr!("Archivo", "File"));
                                ui.horizontal(|ui| {
                                    let name = i.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                                    ui.add(egui::Label::new(name).truncate()).on_hover_text(i.path.display().to_string());
                                    if ui.button(tr!("Examinar", "Browse")).clicked()
                                        && let Some(path) = rfd::FileDialog::new().add_filter(tr!("Imágenes (PNG, JPG, WebP, BMP)", "Images (PNG, JPG, WebP, BMP)"), crate::overlay::IMAGE_EXTENSIONS).pick_file()
                                    {
                                        i.path = path;
                                    }
                                });
                                ui.end_row();
                            }
                            LayerKind::Text(t) => {
                                if let Some(fonts) = &fonts {
                                    text_fields(ui, t, fonts, &mut browse_fonts);
                                }
                            }
                            LayerKind::Browser(b) => browser_fields(ui, b, browser_status.as_ref(), item.visible),
                            LayerKind::PhoneMirror(p) => {
                                ui.label(tr!("Ajuste", "Fit"));
                                let label = |f: Fit| match f {
                                    Fit::Contain => tr!("Ajustar", "Fit").to_owned(),
                                    Fit::Stretch => tr!("Estirar", "Stretch").to_owned(),
                                    Fit::Fill => tr!("Rellenar", "Fill").to_owned(),
                                };
                                combo(ui, "phone fit", &mut p.fit, &[Fit::Contain, Fit::Fill, Fit::Stretch], label, 160.0);
                                ui.end_row();
                                ui.label("");
                                ui.checkbox(&mut p.follow_rotation, tr!("Girar con el teléfono", "Turn with the phone"))
                                    .on_hover_text(tr!("Al pasar de vertical a horizontal, el cuadro toma la forma de la imagen.", "When the phone turns between portrait and landscape, the box takes the picture's shape."));
                                ui.end_row();
                                ui.label("");
                                ui.checkbox(&mut p.auto_crop_black_bars, tr!("Recortar las barras negras automáticamente", "Auto-crop black bars")).on_hover_text(super::phone_ui::bars_hint());
                                ui.end_row();
                                ui.label("");
                                if ui.button(tr!("Duplicación del teléfono (Android y iOS)…", "Phone Mirroring (Android & iOS)…")).clicked() {
                                    open_phone = true;
                                }
                                ui.end_row();
                            }
                        }
                        if !item.locked {
                            ui.label(tr!("Transformar", "Transform"));
                            ui.horizontal_wrapped(|ui| {
                                if ui.button(tr!("Restablecer transformación", "Reset Transform")).clicked() {
                                    arrange = Some(Arrange::Reset);
                                }
                                if ui.button(tr!("Ajustar a la pantalla", "Fit to Screen")).clicked() {
                                    arrange = Some(Arrange::Fit);
                                }
                                if ui.button(tr!("Centrar", "Center")).clicked() {
                                    arrange = Some(Arrange::Center);
                                }
                            });
                            ui.end_row();
                        }
                    });
                    if let Some(c) = item.kind.capture_mut() {
                        ui.add_space(10.0);
                        motion_blur_fields(ui, &mut c.motion_blur);
                    }
                    if let Some(e) = &error {
                        ui.add_space(4.0);
                        ui.colored_label(pal().red, tr!("No se pudo cargar: {}", "Could not load: {}", e));
                    }
                });
            });
        if !open {
            self.scene_ui.properties = None;
        }
        if pick_region {
            self.picking_region = true;
        }
        if open_phone {
            self.open_phone_window();
        }
        if browse_fonts {
            self.open_font_browser(id);
        }
        if item != before {
            item.transform = item.transform.clamped();
            let cursor_changed = item.kind.capture().map(|c| c.cursor) != before.kind.capture().map(|c| c.cursor);
            if let Some(slot) = self.config.scene_mut().find_mut(id) {
                *slot = item;
            }
            self.load_scene_into_legacy();
            if cursor_changed {
                self.apply_source_change(ctx, true, None);
            }
            // In this frame, not the next one.
            self.push_composition(ctx);
        }
        if let Some(how) = arrange {
            self.arrange_item(ctx, id, how);
        }
    }

    /// The layers on the preview, as in OBS Studio: click one to select it, drag it to move it,
    /// drag one of the eight handles of the selected one to resize it (a corner keeping its
    /// shape, Shift for any shape; a side in one direction). Where the button went down decides
    /// what is dragged, not where the pointer is once it has moved far enough to be a drag.
    /// Locked ones stay where they are. `canvas` is where the canvas is drawn, `size` its size in
    /// pixels.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(super) fn scene_preview(&mut self, ui: &egui::Ui, response: &egui::Response, painter: &egui::Painter, canvas: Rect, size: (u32, u32)) {
        if self.scene_ui.pushed.is_none() {
            self.scene_ui.drag = None;
            return;
        }
        let scale = canvas.width() / size.0.max(1) as f32;
        let to_screen = |r: RectF| Rect::from_min_size(canvas.min + vec2(r.x, r.y) * scale, vec2(r.w, r.h) * scale);
        // Every layer drawn, bottom to top: its item, where it is, and where on the screen.
        let layers: Vec<(u64, RectF, Rect)> = self.layer_rects(size).into_iter().map(|l| (l.id, l.rect, to_screen(l.rect))).collect();
        let scene = self.config.scene();
        let unlocked = |id: u64| scene.find(id).is_some_and(|i| !i.locked);
        let under = |p: egui::Pos2| layers.iter().rev().find(|l| l.2.contains(p)).copied();
        let selected = self.scene_ui.selected.and_then(|id| layers.iter().find(|l| l.0 == id).copied());
        let grabbable = selected.filter(|l| unlocked(l.0));
        let handle_at = |p: egui::Pos2| grabbable.and_then(|l| Handle::at(l.2, p));
        if (response.clicked() || response.secondary_clicked())
            && let Some(p) = response.interact_pointer_pos()
            && handle_at(p).is_none()
        {
            self.scene_ui.selected = under(p).map(|l| l.0);
        }
        if response.drag_started_by(egui::PointerButton::Primary)
            && let Some(p) = ui.input(|i| i.pointer.press_origin()).or(response.interact_pointer_pos())
        {
            let handle = handle_at(p);
            // A handle of the selected layer; else the selected layer if pressed on (even under
            // another one); else the top unlocked layer there.
            let target = if handle.is_some() {
                grabbable
            } else {
                grabbable.filter(|l| l.2.contains(p)).or_else(|| layers.iter().rev().find(|l| l.2.contains(p) && unlocked(l.0)).copied())
            };
            if let Some((id, from, _)) = target
                && let Some(item) = scene.find(id)
            {
                let font_size = if let LayerKind::Text(t) = &item.kind { t.font_size } else { 0.0 };
                self.scene_ui.selected = Some(id);
                self.scene_ui.drag = Some(ItemDrag { id, from, transform: item.transform, font_size, resize: handle, moved: Vec2::ZERO });
            }
        }
        if let Some(drag) = &mut self.scene_ui.drag {
            drag.moved += response.drag_delta();
            let (id, moved) = (drag.id, drag.moved / scale);
            let (from, transform, font_size, resize) = (drag.from, drag.transform, drag.font_size, drag.resize);
            if response.drag_stopped() || !response.dragged() {
                self.scene_ui.drag = None;
            }
            let keep_aspect = !ui.input(|i| i.modifiers.shift);
            self.drag_item(id, from, transform, font_size, resize, moved, size, keep_aspect);
            // The canvas follows the pointer in this frame, and the preview is woken for it.
            self.push_composition(ui.ctx());
        }
        // Outlines: the layer under the pointer, and the selected one with its handles, where
        // they are now.
        let layers: Vec<(u64, RectF, Rect)> = match &self.scene_ui.drag {
            Some(_) => self.layer_rects(size).into_iter().map(|l| (l.id, l.rect, to_screen(l.rect))).collect(),
            None => layers,
        };
        let under = |p: egui::Pos2| layers.iter().rev().find(|l| l.2.contains(p)).copied();
        if let Some(p) = response.hover_pos()
            && self.scene_ui.drag.is_none()
            && let Some(l) = under(p)
            && Some(l.0) != self.scene_ui.selected
        {
            painter.rect_stroke(l.2, 0.0, Stroke::new(1.0, pal().accent_bright.gamma_multiply(0.6)), egui::StrokeKind::Inside);
        }
        let selected = self.scene_ui.selected.and_then(|id| layers.iter().find(|l| l.0 == id).copied());
        let scene = self.config.scene();
        let grabbable = selected.filter(|l| scene.find(l.0).is_some_and(|i| !i.locked));
        if let Some((_, _, rect)) = selected {
            painter.rect_stroke(rect, 0.0, Stroke::new(1.5, pal().accent), egui::StrokeKind::Middle);
        }
        if let Some((_, _, rect)) = grabbable {
            for h in Handle::ALL {
                let square = Rect::from_center_size(h.pos(rect), vec2(Handle::DRAWN, Handle::DRAWN));
                painter.rect_filled(square, 1.0, Color32::WHITE);
                painter.rect_stroke(square, 1.0, Stroke::new(1.0, pal().accent), egui::StrokeKind::Inside);
            }
        }
        let hovered_handle = response.hover_pos().and_then(|p| grabbable.and_then(|l| Handle::at(l.2, p)));
        let cursor = match &self.scene_ui.drag {
            Some(ItemDrag { resize: Some(h), .. }) => Some(h.cursor()),
            Some(_) => Some(egui::CursorIcon::Grabbing),
            None => hovered_handle.map(Handle::cursor).or_else(|| {
                response.hover_pos().and_then(under).filter(|l| scene.find(l.0).is_some_and(|i| !i.locked)).map(|_| egui::CursorIcon::Grab)
            }),
        };
        if let Some(cursor) = cursor {
            ui.ctx().set_cursor_icon(cursor);
        }
    }

    /// Moves item `id`, which was at `from` (canvas pixels), by `moved` pixels; or resizes it by
    /// its `resize` handle, a corner keeping its shape when `keep_aspect`.
    #[allow(clippy::too_many_arguments)]
    fn drag_item(&mut self, id: u64, from: RectF, transform: Transform, font_size: f32, resize: Option<Handle>, moved: Vec2, canvas: (u32, u32), keep_aspect: bool) {
        let (cw, ch) = (canvas.0.max(1) as f32, canvas.1.max(1) as f32);
        let Some(item) = self.config.scene_mut().find_mut(id) else { return };
        match &mut item.kind {
            LayerKind::Webcam(w) if w.fill.is_none() => {
                // The camera keeps its shape, and stays on the canvas.
                let to = resized_rect(from, resize, moved, true, vec2(cw * 0.05, ch * 0.05), vec2(cw, ch));
                let place = crate::camera::Place::at(canvas, (to.x, to.y), (to.w, to.h));
                w.place = place;
                if let Some(camera) = &mut self.config.camera {
                    camera.place = place;
                }
            }
            LayerKind::Webcam(w) => {
                let fill = w.fill.unwrap_or_default();
                w.fill = Some(moved_box(fill, resize, moved, (cw, ch), keep_aspect));
            }
            LayerKind::Text(t) => {
                // Resized, the text gets bigger or smaller, the opposite corner staying put.
                let to = resized_rect(from, resize, moved, true, vec2(2.0, 4.0), vec2(cw * MAX_SIZE, ch * MAX_SIZE));
                if resize.is_some() {
                    t.font_size = (font_size * to.h / from.h.max(1.0)).clamp(6.0, 512.0);
                }
                let (x, y) = if resize.is_some() { (to.x / cw, to.y / ch) } else { (transform.x + moved.x / cw, transform.y + moved.y / ch) };
                item.transform = Transform { x, y, ..transform }.clamped();
            }
            _ => item.transform = moved_box(transform, resize, moved, (cw, ch), keep_aspect),
        }
    }

    /// The scenes' hotkeys in Settings › Hotkeys: rows after the actions' ones.
    pub(super) fn scene_hotkey_names(scenes: &[Scene]) -> Vec<String> {
        (0..SCENE_HOTKEYS).map(|n| match scenes.get(n) {
            Some(scene) => format!("{} ({})", tr!("Cambiar a la escena {}", "Switch to Scene {}", n + 1), scene.name),
            None => tr!("Cambiar a la escena {}", "Switch to Scene {}", n + 1),
        }).collect()
    }
}

/// A box `from` (pixels) moved by `moved` pixels, or resized by dragging `handle` that far: its
/// edges follow the pointer, the opposite ones staying put, between `min` and `max` in size. A
/// corner dragged with `keep_aspect` scales it with its shape kept, by the larger of the two
/// changes.
fn resized_rect(from: RectF, handle: Option<Handle>, moved: Vec2, keep_aspect: bool, min: Vec2, max: Vec2) -> RectF {
    let Some(h) = handle else { return RectF { x: from.x + moved.x, y: from.y + moved.y, ..from } };
    let (mut l, mut t, mut r, mut b) = (from.x, from.y, from.x + from.w, from.y + from.h);
    match h.x {
        -1 => l += moved.x,
        1 => r += moved.x,
        _ => {}
    }
    match h.y {
        -1 => t += moved.y,
        1 => b += moved.y,
        _ => {}
    }
    let (mut w, mut hh) = ((r - l).clamp(min.x, max.x), (b - t).clamp(min.y, max.y));
    if keep_aspect && h.corner() && from.w > 0.0 && from.h > 0.0 {
        let (sx, sy) = (w / from.w, hh / from.h);
        let scale = if (sx - 1.0).abs() >= (sy - 1.0).abs() { sx } else { sy };
        let (lo, hi) = ((min.x / from.w).max(min.y / from.h), (max.x / from.w).min(max.y / from.h));
        let scale = scale.clamp(lo.min(hi), hi);
        (w, hh) = (from.w * scale, from.h * scale);
    }
    let x = if h.x == -1 { from.x + from.w - w } else { from.x };
    let y = if h.y == -1 { from.y + from.h - hh } else { from.y };
    RectF { x, y, w, h: hh }
}

/// A layer's box moved by `moved` pixels, or resized by `handle`, on a `canvas`.
fn moved_box(t: Transform, handle: Option<Handle>, moved: Vec2, (cw, ch): (f32, f32), keep_aspect: bool) -> Transform {
    let from = RectF { x: t.x * cw, y: t.y * ch, w: t.w * cw, h: t.h * ch };
    let (min, max) = (vec2(MIN_SIZE * cw, MIN_SIZE * ch), vec2(MAX_SIZE * cw, MAX_SIZE * ch));
    let to = resized_rect(from, handle, moved, keep_aspect, min, max);
    Transform { x: to.x / cw, y: to.y / ch, w: to.w / cw, h: to.h / ch, ..t }.clamped()
}

/// A layer's box reset, fitted or centered on a `canvas`; `content` is the size of what it
/// shows, its shape for Fit to Screen.
fn arranged(t: Transform, how: Arrange, content: Option<(f32, f32)>, (cw, ch): (f32, f32)) -> Transform {
    match how {
        Arrange::Reset => Transform { opacity: t.opacity, ..Transform::default() },
        Arrange::Center => Transform { x: (1.0 - t.w) / 2.0, y: (1.0 - t.h) / 2.0, ..t }.clamped(),
        Arrange::Fit => {
            let (w, h) = match content {
                Some((w, h)) if w > 0.0 && h > 0.0 => {
                    let scale = (cw / w).min(ch / h);
                    (w * scale / cw, h * scale / ch)
                }
                _ => (1.0, 1.0),
            };
            Transform { x: (1.0 - w) / 2.0, y: (1.0 - h) / 2.0, w, h, ..t }.clamped()
        }
    }
}

/// A name for a new scene not used yet: "Gameplay", then "Gameplay 2"…
fn unique_name(scenes: &[Scene], name: &str) -> String {
    let taken = |n: &str| scenes.iter().any(|s| s.name == n);
    if !taken(name) {
        return name.to_owned();
    }
    (2..).map(|n| format!("{name} {n}")).find(|n| !taken(n)).expect("some number is free")
}

fn scene_row(ui: &mut egui::Ui, text: &str, active: bool) -> egui::Response {
    select_row(ui, text, active, 24.0, pal().text)
}

/// An eye, open while the layer shows; crossed out while it is hidden.
fn paint_eye(painter: &egui::Painter, c: egui::Pos2, open: bool) {
    let color = if open { pal().text_secondary } else { pal().text_faint };
    let stroke = Stroke::new(1.3, color);
    let points: Vec<egui::Pos2> = (0..=16)
        .map(|k| {
            let a = k as f32 / 16.0 * std::f32::consts::TAU;
            c + vec2(a.cos() * 7.0, a.sin() * 3.8)
        })
        .collect();
    painter.add(egui::Shape::closed_line(points, stroke));
    painter.circle_filled(c, 2.2, color);
    if !open {
        painter.line_segment([c + vec2(-6.5, 5.0), c + vec2(6.5, -5.0)], Stroke::new(1.5, color));
    }
}

/// A padlock, shut while the layer is locked.
fn paint_lock(painter: &egui::Painter, c: egui::Pos2, locked: bool) {
    let color = if locked { pal().text } else { pal().text_faint };
    let body = Rect::from_center_size(c + vec2(0.0, 2.0), vec2(9.0, 7.0));
    if locked {
        painter.rect_filled(body, 1.0, color);
    } else {
        painter.rect_stroke(body, 1.0, Stroke::new(1.2, color), egui::StrokeKind::Inside);
    }
    let lift = if locked { 0.0 } else { -2.0 };
    let arc: Vec<egui::Pos2> = (0..=8)
        .map(|k| {
            let a = std::f32::consts::PI + k as f32 / 8.0 * std::f32::consts::PI;
            c + vec2(a.cos() * 3.2, -1.5 + lift + a.sin() * 3.6)
        })
        .collect();
    painter.add(egui::Shape::line(arc, Stroke::new(1.3, color)));
}

/// Where a layer can be, in percent of the canvas: off any edge, as far as three canvases.
const POSITION_RANGE: std::ops::RangeInclusive<f32> = -300.0..=300.0;
/// How big a layer can be, in percent of the canvas: zoomed in four times.
const SIZE_RANGE: std::ops::RangeInclusive<f32> = (MIN_SIZE * 100.0)..=(MAX_SIZE * 100.0);
/// How much of each side can be cropped, in percent.
const CROP_RANGE: std::ops::RangeInclusive<f32> = 0.0..=95.0;

/// The capture's motion blur: on or off, a preset, the mode, how strong, how many samples, and
/// whether only while recording. Greyed out while off, so what it offers stays in sight.
fn motion_blur_fields(ui: &mut egui::Ui, m: &mut MotionBlur) {
    group_title(ui, tr!("Efectos · Desenfoque de movimiento", "Effects · Motion Blur"));
    ui.checkbox(&mut m.enabled, tr!("Desenfoque de movimiento suave", "Smooth Motion Blur"));
    ui.add_space(4.0);
    ui.add_enabled_ui(m.enabled, |ui| {
        egui::Grid::new("motion blur").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
            ui.label(tr!("Preajuste", "Preset"));
            ui.horizontal(|ui| {
                let current = m.preset();
                for preset in MotionPreset::ALL {
                    if ui.selectable_label(current == Some(preset), preset.label()).clicked() {
                        m.apply_preset(preset);
                    }
                }
            });
            ui.end_row();
            ui.label(tr!("Modo", "Mode"));
            let mut mode = m.mode;
            let label = |mode: MotionBlurMode| match mode {
                MotionBlurMode::Directional => tr!("Direccional (60 FPS)", "Directional (60 FPS)").to_owned(),
                MotionBlurMode::FrameBlend => tr!("Mezcla de fotogramas (120+ FPS)", "Frame Blend (120+ FPS)").to_owned(),
            };
            combo(ui, "motion blur mode", &mut mode, &[MotionBlurMode::Directional, MotionBlurMode::FrameBlend], label, 200.0);
            if mode != m.mode {
                m.set_mode(mode);
            }
            ui.end_row();
            ui.label(tr!("Intensidad", "Strength"));
            ui.add(egui::Slider::new(&mut m.strength, 0.0..=1.0).custom_formatter(|v, _| format!("{:.0} %", v * 100.0)).custom_parser(|s| {
                s.trim().trim_end_matches('%').trim().parse::<f64>().ok().map(|v| v / 100.0)
            }));
            ui.end_row();
            match m.mode {
                MotionBlurMode::Directional => {
                    ui.label(tr!("Calidad", "Quality"));
                    ui.horizontal(|ui| {
                        for (samples, name) in [(6, tr!("Rápida", "Fast")), (8, tr!("Equilibrada", "Balanced")), (12, tr!("Alta", "High"))] {
                            if ui.selectable_label(m.samples == samples, format!("{name} ({samples})")).clicked() {
                                m.samples = samples;
                            }
                        }
                    });
                }
                MotionBlurMode::FrameBlend => {
                    ui.label(tr!("Fotogramas", "Frames"));
                    let range = MotionBlur::sample_range(MotionBlurMode::FrameBlend);
                    ui.add(egui::Slider::new(&mut m.samples, range).custom_formatter(|v, _| tr!("{} fotogramas", "{} frames", v as u32)));
                }
            }
            ui.end_row();
            ui.label("");
            ui.checkbox(&mut m.recording_only, tr!("Solo al grabar", "Only while recording")).on_hover_text(tr!(
                "Solo mientras se graba, se emite o corre el búfer de repetición; la vista previa queda nítida.",
                "Only while recording, streaming or the replay buffer runs; the preview stays sharp."
            ));
            ui.end_row();
        });
        ui.add_space(4.0);
        ui.label(
            RichText::new(tr!(
                "Direccional va bien con fuentes a 60 FPS (juegos, ML, espejo del móvil). Mezcla de fotogramas necesita una fuente más rápida que la grabación (120+ FPS).",
                "Directional suits 60 FPS sources (games, ML, phone mirroring). Frame Blend needs a source faster than the recording (120+ FPS)."
            ))
            .small()
            .color(pal().text_faint),
        );
        ui.label(
            RichText::new(tr!(
                "Rinde mejor en una GPU dedicada GTX, RTX, RX o Arc; en una GPU ligera usa Rápida (6).",
                "Runs best on a discrete GTX, RTX, RX or Arc GPU; on a light GPU use Fast (6)."
            ))
            .small()
            .color(pal().text_faint),
        );
    });
    *m = m.clamped();
}

/// A share (0 to 1) edited as a percentage.
fn percent(ui: &mut egui::Ui, value: &mut f32) -> egui::Response {
    percent_in(ui, value, 0.0..=100.0)
}

/// A share edited as a percentage within `range` (in percent).
fn percent_in(ui: &mut egui::Ui, value: &mut f32, range: std::ops::RangeInclusive<f32>) -> egui::Response {
    let mut shown = *value * 100.0;
    let response = ui.add(egui::DragValue::new(&mut shown).range(range).speed(0.5).suffix(" %").max_decimals(1));
    if response.changed() {
        *value = shown / 100.0;
    }
    response
}

fn crop_fields(ui: &mut egui::Ui, crop: &mut Crop) {
    ui.vertical(|ui| {
        ui.horizontal(|ui| {
            ui.label(tr!("Izquierda", "Left"));
            percent_in(ui, &mut crop.left, CROP_RANGE);
            ui.label(tr!("Derecha", "Right"));
            percent_in(ui, &mut crop.right, CROP_RANGE);
        });
        ui.horizontal(|ui| {
            ui.label(tr!("Arriba", "Top"));
            percent_in(ui, &mut crop.top, CROP_RANGE);
            ui.label(tr!("Abajo", "Bottom"));
            percent_in(ui, &mut crop.bottom, CROP_RANGE);
        });
    });
    *crop = crop.clamped();
}

fn webcam_fields(ui: &mut egui::Ui, w: &mut WebcamItem) {
    let s = &mut w.style;
    ui.label("");
    ui.checkbox(&mut s.flip_h, tr!("Espejo horizontal", "Flip Horizontally"));
    ui.end_row();
    ui.label(tr!("Recorte", "Crop"));
    ui.vertical(|ui| {
        let custom = matches!(s.crop, CameraCrop::Custom(_));
        ui.horizontal(|ui| {
            for preset in CameraCrop::PRESETS {
                if ui.selectable_label(s.crop == preset, preset.label()).clicked() {
                    s.crop = preset;
                }
            }
            if ui.selectable_label(custom, CameraCrop::Custom(Crop::default()).label()).clicked() && !custom {
                s.crop = CameraCrop::Custom(Crop::default());
            }
        });
        if let CameraCrop::Custom(crop) = &mut s.crop {
            crop_fields(ui, crop);
        }
    });
    ui.end_row();
    ui.label("");
    ui.checkbox(&mut s.circle, tr!("Círculo", "Circle"));
    ui.end_row();
    if !s.circle {
        ui.label(tr!("Esquinas redondeadas", "Rounded Corners"));
        let mut radius = s.corner_radius * 2.0;
        if percent(ui, &mut radius).changed() {
            s.corner_radius = (radius / 2.0).clamp(0.0, 0.5);
        }
        ui.end_row();
    }
    ui.label(tr!("Borde", "Border"));
    ui.horizontal(|ui| {
        ui.add(egui::DragValue::new(&mut s.border).range(0.0..=40.0).speed(0.2).suffix(" px").max_decimals(1));
        ui.color_edit_button_srgb(&mut s.border_color);
    });
    ui.end_row();
    let k = &mut s.chroma;
    ui.label(tr!("Clave de croma", "Chroma Key"));
    ui.horizontal(|ui| {
        ui.checkbox(&mut k.enabled, "");
        ui.add_enabled_ui(k.enabled, |ui| {
            ui.label(tr!("Color clave", "Key Color"));
            ui.color_edit_button_srgb(&mut k.color);
        });
    });
    ui.end_row();
    if k.enabled {
        for (label, value) in [
            (tr!("Similitud", "Similarity"), &mut k.similarity),
            (tr!("Suavidad", "Smoothness"), &mut k.smoothness),
            (tr!("Reducción de derrame", "Spill Reduction"), &mut k.spill),
        ] {
            ui.label(label);
            ui.add(egui::Slider::new(value, 0.0..=1.0).max_decimals(2));
            ui.end_row();
        }
    }
}

/// A browser layer's page: its address, size, rate, sound, CSS, Refresh and how it is doing.
fn browser_fields(ui: &mut egui::Ui, b: &mut BrowserItem, status: Option<&crate::browser::Status>, visible: bool) {
    use crate::browser::{MAX_FPS, MAX_HEIGHT, MAX_WIDTH, MIN_HEIGHT, MIN_WIDTH, Status};
    ui.label("URL");
    ui.add(egui::TextEdit::singleline(&mut b.url).hint_text("https://saweria.co/widgets/alert?streamKey=…").desired_width(240.0))
        .on_hover_text(tr!("Enlace del widget (Saweria, Sociabuzz, StreamElements…) o file:/// de un HTML local", "Widget link (Saweria, Sociabuzz, StreamElements…) or file:/// of a local HTML"));
    ui.end_row();
    ui.label(tr!("Tamaño", "Size"));
    ui.horizontal(|ui| {
        ui.add(egui::DragValue::new(&mut b.width).range(MIN_WIDTH..=MAX_WIDTH).suffix(" px"));
        ui.label("×");
        ui.add(egui::DragValue::new(&mut b.height).range(MIN_HEIGHT..=MAX_HEIGHT).suffix(" px"));
    });
    ui.end_row();
    ui.label("FPS");
    ui.add(egui::DragValue::new(&mut b.fps).range(1..=MAX_FPS));
    ui.end_row();
    ui.label("");
    ui.checkbox(&mut b.mute_audio, tr!("Silenciar audio", "Mute audio"));
    ui.end_row();
    ui.label("");
    ui.checkbox(&mut b.shutdown_when_hidden, tr!("Cerrar cuando no se ve", "Shutdown when not visible"));
    ui.end_row();
    ui.label("CSS");
    ui.add(egui::TextEdit::multiline(&mut b.css).code_editor().desired_rows(3).desired_width(240.0).hint_text("body { … }"));
    ui.end_row();
    ui.label(tr!("Estado", "Status"));
    ui.horizontal(|ui| {
        if ui.button(tr!("Recargar", "Refresh")).clicked() {
            b.reload_seq = b.reload_seq.wrapping_add(1);
        }
        let invalid = crate::browser::validate_url(&b.url).err();
        let (color, text) = match (invalid, status) {
            (Some(e), _) => (pal().red, e),
            (None, Some(Status::Error(e))) => (pal().red, e.clone()),
            (None, Some(Status::Active)) => (pal().green, tr!("Activo", "Active").to_owned()),
            (None, Some(Status::Loading)) => (pal().amber, tr!("Cargando…", "Loading…").to_owned()),
            (None, None) if !visible => (pal().text_secondary, tr!("Cerrado (oculto)", "Closed (hidden)").to_owned()),
            (None, None) => (pal().text_secondary, "-".to_owned()),
        };
        ui.add(egui::Label::new(RichText::new(text).small().color(color)).wrap());
    });
    ui.end_row();
}

/// The name of the Font row's search drop-down (`search_combo::SearchIds`).
const FONT_COMBO: &str = "text font";

/// The Font row: downloaded and imported fonts first, then the system's, with a search; and
/// Browse Fonts… for the Font Browser (`browse` set when clicked).
fn font_field(ui: &mut egui::Ui, t: &mut TextItem, fonts: &super::font_ui::FontChoices, browse: &mut bool) {
    ui.label(tr!("Fuente", "Font"));
    ui.horizontal(|ui| {
        let browse_text = tr!("Explorar fuentes…", "Browse Fonts…");
        let shown = crate::fonts::face_name(&t.font_family);
        // The search stays as typed while the list is open (and is cleared by a pick).
        let filter_id = egui::Id::unique(FONT_COMBO).with("filter");
        let mut filter: String = ui.data_mut(|d| d.get_temp::<String>(filter_id)).unwrap_or_default();
        let width = fit(ui, 170.0, button_width(ui, browse_text));
        super::search_combo::search_combo(ui, FONT_COMBO, width, &shown, super::search_combo::SearchBox { filter: &mut filter, hint: tr!("Buscar…", "Search…") }, 340.0, |ui, filter| {
            let needle = filter.trim().to_lowercase();
            let hit = |name: &str| needle.is_empty() || name.to_lowercase().contains(&needle);
            let mut picked = false;
            let mut pick = |ui: &mut egui::Ui, name: &str| {
                if super::search_combo::search_row(ui, shown.eq_ignore_ascii_case(name), name).clicked() {
                    t.font_family = name.to_owned();
                    picked = true;
                }
            };
            let installed: Vec<&String> = fonts.installed.iter().filter(|f| hit(f)).collect();
            if !installed.is_empty() {
                ui.label(RichText::new(tr!("Descargadas e importadas", "Downloaded and imported")).small().color(pal().text_secondary));
                for name in installed {
                    pick(ui, name);
                }
                ui.separator();
            }
            ui.label(RichText::new(tr!("Fuentes del sistema", "System fonts")).small().color(pal().text_secondary));
            if fonts.system.is_empty() {
                ui.spinner();
            }
            // Enough to scroll through; the search finds the rest.
            for name in fonts.system.iter().filter(|f| hit(f) && !fonts.installed.iter().any(|i| i.eq_ignore_ascii_case(f))).take(400) {
                pick(ui, name);
            }
            picked
        });
        ui.data_mut(|d| d.insert_temp(filter_id, filter));
        if ui.button(browse_text).clicked() {
            *browse = true;
        }
    });
    ui.end_row();
}

fn text_fields(ui: &mut egui::Ui, t: &mut TextItem, fonts: &super::font_ui::FontChoices, browse: &mut bool) {
    ui.label(tr!("Texto", "Text"));
    ui.vertical(|ui| {
        let from_file = matches!(t.source, TextSource::File(_));
        ui.horizontal(|ui| {
            if ui.radio(!from_file, tr!("Texto fijo", "Static Text")).clicked() && from_file {
                t.source = TextSource::Static(String::new());
            }
            if ui.radio(from_file, tr!("Leer de un archivo .txt", "Read from a .txt file")).clicked()
                && !from_file
                && let Some(path) = rfd::FileDialog::new().add_filter(tr!("Archivos de texto", "Text files"), &["txt"]).pick_file()
            {
                t.source = TextSource::File(path);
            }
        });
        match &mut t.source {
            TextSource::Static(text) => {
                ui.add(egui::TextEdit::multiline(text).desired_rows(3).desired_width(230.0));
            }
            TextSource::File(path) => {
                ui.horizontal(|ui| {
                    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    ui.add(egui::Label::new(name).truncate()).on_hover_text(path.display().to_string());
                    if ui.button(tr!("Examinar", "Browse")).clicked()
                        && let Some(new) = rfd::FileDialog::new().add_filter(tr!("Archivos de texto", "Text files"), &["txt"]).pick_file()
                    {
                        *path = new;
                    }
                });
            }
        }
    });
    ui.end_row();
    font_field(ui, t, fonts, browse);
    ui.label(tr!("Tamaño de fuente", "Font Size"));
    ui.horizontal(|ui| {
        ui.add(egui::DragValue::new(&mut t.font_size).range(6.0..=512.0).speed(0.5).suffix(" px").max_decimals(0));
        ui.checkbox(&mut t.bold, tr!("Negrita", "Bold"));
        ui.checkbox(&mut t.italic, tr!("Cursiva", "Italic"));
        ui.color_edit_button_srgba_unmultiplied(&mut t.color);
    });
    ui.end_row();
    ui.label(tr!("Contorno", "Outline"));
    ui.horizontal(|ui| {
        ui.add(egui::DragValue::new(&mut t.outline).range(0.0..=12.0).speed(0.1).suffix(" px").max_decimals(1));
        ui.color_edit_button_srgba_unmultiplied(&mut t.outline_color);
        ui.checkbox(&mut t.shadow, tr!("Sombra", "Shadow"));
    });
    ui.end_row();
    ui.label(tr!("Fondo", "Background"));
    ui.horizontal(|ui| {
        let mut on = t.background.is_some();
        if ui.checkbox(&mut on, "").changed() {
            t.background = on.then_some([0, 0, 0, 160]);
        }
        if let Some(color) = &mut t.background {
            ui.color_edit_button_srgba_unmultiplied(color);
        }
        ui.label(tr!("Margen", "Padding"));
        ui.add(egui::DragValue::new(&mut t.padding).range(0.0..=200.0).speed(0.5).suffix(" px").max_decimals(0));
    });
    ui.end_row();
    ui.label(tr!("Alineación", "Alignment"));
    ui.horizontal(|ui| {
        for (align, label) in [(TextAlign::Left, tr!("Izquierda", "Left")), (TextAlign::Center, tr!("Centro", "Center")), (TextAlign::Right, tr!("Derecha", "Right"))] {
            if ui.selectable_label(t.align == align, label).clicked() {
                t.align = align;
            }
        }
    });
    ui.end_row();
}

#[cfg(test)]
mod tests {
    use super::*;

    const CANVAS: (f32, f32) = (1920.0, 1080.0);
    const fn handle(x: i8, y: i8) -> Option<Handle> {
        Some(Handle { x, y })
    }
    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-3
    }

    /// The Font row as Properties shows it (a window, a scroll area, the grid), with a
    /// downloaded font and enough system fonts that the list scrolls.
    #[test]
    fn the_font_search_keeps_its_list_open_until_a_font_is_picked() {
        use super::super::search_combo::{SearchIds, testing::Driver};
        let _language = crate::i18n::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::i18n::set(crate::i18n::Language::English);
        let mut system: Vec<String> = ["Arial", "Comic Sans MS", "Consolas", "Segoe UI"].map(String::from).to_vec();
        system.extend((0..120).map(|i| format!("Test Font {i:03}")));
        system.sort();
        let fonts = super::super::font_ui::FontChoices { installed: vec!["Bebas Neue".into()], system: std::sync::Arc::new(system) };
        let text = std::cell::RefCell::new(TextItem::default());
        let browse = std::cell::Cell::new(false);
        let mut d = Driver::new(|ctx: &egui::Context| {
            egui::Window::new("Properties · Text").id(egui::Id::unique("test layer properties")).default_pos(pos2(40.0, 40.0)).default_width(340.0).resizable(false).show(ctx, |ui| {
                egui::ScrollArea::vertical().max_height(560.0).show(ui, |ui| {
                    egui::Grid::new("layer").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
                        ui.label("Name");
                        ui.label("Text 1");
                        ui.end_row();
                        let mut b = browse.get();
                        font_field(ui, &mut text.borrow_mut(), &fonts, &mut b);
                        browse.set(b);
                    });
                });
            });
        });
        let ids = SearchIds::new(FONT_COMBO);
        let button = d.text_at("Segoe UI").expect("the Font row shows Segoe UI").center();
        let label = d.text_at("Font").expect("the Font label").center();

        d.search_box_keeps_the_list_open(ids, button, "Bebas Neue", "cons", "Consolas", "Arial");
        // A font picked: used, the list closed, the search cleared for next time.
        let consolas = d.text_at("Consolas").unwrap().center();
        d.click(consolas);
        assert_eq!(text.borrow().font_family, "Consolas");
        assert!(!d.open(ids), "picking a font closes the list");
        let filter: Option<String> = d.ctx.data(|m| m.get_temp(egui::Id::unique(FONT_COMBO).with("filter")));
        assert_eq!(filter.as_deref().unwrap_or(""), "", "the search is cleared after a pick");
        let button = d.text_at("Consolas").expect("the button shows the font picked").center();
        d.list_closes_cleanly(ids, button, label);
        assert_eq!(text.borrow().font_family, "Consolas", "closing without a pick changes nothing");
        assert!(!browse.get());
        crate::i18n::set(crate::i18n::Language::Spanish);
    }

    #[test]
    fn a_moved_or_resized_box_keeps_a_part_on_the_canvas() {
        let t = Transform::at(0.1, 0.1, 0.5, 0.5);
        let moved = moved_box(t, None, vec2(192.0, 108.0), CANVAS, true);
        assert!(close(moved.x, 0.2) && close(moved.y, 0.2) && moved.w == 0.5, "{moved:?}");
        let resized = moved_box(t, handle(1, 1), vec2(-5000.0, 0.0), CANVAS, false);
        assert!(close(resized.w, MIN_SIZE), "never smaller than the smallest size: {resized:?}");
        let far = moved_box(t, None, vec2(1e5, 1e5), CANVAS, true);
        assert!(close(far.x, 0.95) && close(far.y, 0.95), "5 % stays on the canvas: {far:?}");
    }

    #[test]
    fn a_full_canvas_layer_moves_and_resizes_from_every_handle() {
        let full = Transform::default();
        // Its body: moved, not held at (0, 0).
        let moved = moved_box(full, None, vec2(384.0, -216.0), CANVAS, true);
        assert!(close(moved.x, 0.2) && close(moved.y, -0.2) && moved.w == 1.0 && moved.h == 1.0, "{moved:?}");
        // Bottom-right corner outwards: zoomed in past the canvas, its shape kept.
        let big = moved_box(full, handle(1, 1), vec2(960.0, 100.0), CANVAS, true);
        assert!(close(big.w, 1.5) && close(big.h, 1.5) && big.x == 0.0 && big.y == 0.0, "{big:?}");
        // With Shift (any shape) each axis follows the pointer.
        let free = moved_box(full, handle(1, 1), vec2(960.0, 108.0), CANVAS, false);
        assert!(close(free.w, 1.5) && close(free.h, 1.1), "{free:?}");
        // Top-left corner inwards: smaller, the bottom-right corner staying put.
        let small = moved_box(full, handle(-1, -1), vec2(480.0, 0.0), CANVAS, true);
        assert!(close(small.w, 0.75) && close(small.h, 0.75) && close(small.x + small.w, 1.0) && close(small.y + small.h, 1.0), "{small:?}");
        // The other corners anchor the opposite one.
        let ne = moved_box(full, handle(1, -1), vec2(-960.0, 0.0), CANVAS, true);
        assert!(close(ne.w, 0.5) && close(ne.x, 0.0) && close(ne.y + ne.h, 1.0), "{ne:?}");
        let sw = moved_box(full, handle(-1, 1), vec2(0.0, -540.0), CANVAS, true);
        assert!(close(sw.h, 0.5) && close(sw.y, 0.0) && close(sw.x + sw.w, 1.0), "{sw:?}");
        // Sides: one direction only.
        let left = moved_box(full, handle(-1, 0), vec2(-192.0, 999.0), CANVAS, true);
        assert!(close(left.x, -0.1) && close(left.w, 1.1) && left.h == 1.0 && left.y == 0.0, "{left:?}");
        let right = moved_box(full, handle(1, 0), vec2(-960.0, 0.0), CANVAS, true);
        assert!(close(right.w, 0.5) && right.x == 0.0, "{right:?}");
        let top = moved_box(full, handle(0, -1), vec2(500.0, 108.0), CANVAS, true);
        assert!(close(top.y, 0.1) && close(top.h, 0.9) && top.w == 1.0, "{top:?}");
        let bottom = moved_box(full, handle(0, 1), vec2(0.0, 2160.0), CANVAS, true);
        assert!(close(bottom.h, 3.0) && bottom.y == 0.0, "{bottom:?}");
        // Never past 400 %.
        let huge = moved_box(full, handle(1, 1), vec2(1e6, 1e6), CANVAS, true);
        assert!(close(huge.w, MAX_SIZE) && close(huge.h, MAX_SIZE), "{huge:?}");
    }

    #[test]
    fn the_handle_under_the_pointer_is_found_in_a_wider_square() {
        let r = Rect::from_min_size(pos2(100.0, 100.0), vec2(200.0, 100.0));
        assert_eq!(Handle::at(r, pos2(106.0, 94.0)), handle(-1, -1), "7 points off still hits");
        assert_eq!(Handle::at(r, pos2(200.0, 200.0)), handle(0, 1));
        assert_eq!(Handle::at(r, pos2(303.0, 150.0)), handle(1, 0));
        assert_eq!(Handle::at(r, pos2(200.0, 150.0)), None, "the body");
        assert_eq!(Handle::at(r, pos2(111.0, 100.0)), None);
        // A tiny box: the nearest.
        let tiny = Rect::from_min_size(pos2(0.0, 0.0), vec2(6.0, 6.0));
        assert_eq!(Handle::at(tiny, pos2(6.0, 6.0)), handle(1, 1));
        let cursors: Vec<_> = Handle::ALL.iter().map(|h| h.cursor()).collect();
        use egui::CursorIcon::{ResizeHorizontal as H, ResizeNeSw as NeSw, ResizeNwSe as NwSe, ResizeVertical as V};
        assert_eq!(cursors, [NwSe, V, NeSw, H, NwSe, V, NeSw, H]);
    }

    #[test]
    fn reset_fit_and_center_arrange_a_layer() {
        let t = Transform { x: 0.7, y: -0.3, w: 2.0, h: 0.5, crop: Crop { left: 0.1, ..Crop::default() }, opacity: 0.5 };
        assert_eq!(arranged(t, Arrange::Reset, None, CANVAS), Transform { opacity: 0.5, ..Transform::default() });
        let centered = arranged(t, Arrange::Center, None, CANVAS);
        assert!(close(centered.x, -0.5) && close(centered.y, 0.25) && centered.w == 2.0, "{centered:?}");
        // A 4:3 picture on 16:9: full height, centered, the crop kept.
        let fit = arranged(t, Arrange::Fit, Some((1440.0, 1080.0)), CANVAS);
        assert!(close(fit.h, 1.0) && close(fit.w, 0.75) && close(fit.x, 0.125) && fit.y == 0.0 && fit.crop.left == 0.1, "{fit:?}");
        // A tall phone picture on a vertical canvas, and an unknown one.
        let tall = arranged(t, Arrange::Fit, Some((1080.0, 2400.0)), (1080.0, 1920.0));
        assert!(close(tall.h, 1.0) && close(tall.w, 0.8), "{tall:?}");
        let unknown = arranged(t, Arrange::Fit, None, CANVAS);
        assert!(unknown.x == 0.0 && unknown.w == 1.0 && unknown.h == 1.0, "{unknown:?}");
    }

    #[test]
    fn new_scenes_get_names_not_taken_yet() {
        let scenes = vec![Scene { name: "Gameplay".into(), items: Vec::new() }, Scene { name: "Gameplay 2".into(), items: Vec::new() }];
        assert_eq!(unique_name(&scenes, "BRB"), "BRB");
        assert_eq!(unique_name(&scenes, "Gameplay"), "Gameplay 3");
    }

    #[test]
    fn searching_inside_the_font_dropdown_keeps_it_open_until_a_font_is_picked() {
        let _language = crate::i18n::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::i18n::set(crate::i18n::Language::English);
        let ctx = egui::Context::default();
        let fonts = super::super::font_ui::FontChoices {
            installed: vec!["JetBrains Mono".into()],
            system: vec!["Arial".into(), "Segoe UI".into()].into(),
        };
        let mut item = TextItem::default();
        let pass = |events: Vec<egui::Event>, item: &mut TextItem| -> Vec<(String, egui::Pos2)> {
            let input = egui::RawInput { events, screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(480.0, 500.0))), ..Default::default() };
            let mut browse = false;
            let mut output = ctx.run_ui(input, |ui| {
                egui::Grid::new("font_test").num_columns(2).show(ui, |ui| font_field(ui, item, &fonts, &mut browse));
            });
            output.textures_delta.clear();
            let mut texts = Vec::new();
            let mut pending: Vec<egui::Shape> = output.shapes.into_iter().map(|c| c.shape).collect();
            while let Some(shape) = pending.pop() {
                match shape {
                    egui::Shape::Vec(inner) => pending.extend(inner),
                    egui::Shape::Text(t) => texts.push((t.galley.text().to_owned(), t.visual_bounding_rect().center())),
                    _ => {}
                }
            }
            texts
        };
        let click = |at: egui::Pos2, item: &mut TextItem| {
            let ev = |pressed| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
            pass(vec![egui::Event::PointerMoved(at), ev(true)], item);
            pass(vec![ev(false)], item);
            pass(Vec::new(), item)
        };
        let find = |texts: &[(String, egui::Pos2)], target: &str| texts.iter().find(|(t, _)| t == target).map(|(_, at)| *at);

        let texts = pass(Vec::new(), &mut item);
        let combo = find(&texts, "Segoe UI").expect("font combo button");
        let texts = click(combo, &mut item);
        let search = find(&texts, "Search…").expect("search box inside open dropdown");
        assert!(find(&texts, "Arial").is_some());
        assert!(find(&texts, "JetBrains Mono").is_some());

        // Clicking the search box must keep the dropdown open and allow typing to filter.
        let texts = click(search, &mut item);
        assert!(find(&texts, "Arial").is_some(), "clicking Search closed the dropdown");
        pass(vec![egui::Event::Text("mono".into())], &mut item);
        let texts = pass(Vec::new(), &mut item);
        assert!(find(&texts, "Arial").is_none(), "filter did not hide non-matching fonts");
        let picked = find(&texts, "JetBrains Mono").expect("matching font stayed visible");

        // Picking a font updates the item and closes the dropdown.
        let texts = click(picked, &mut item);
        assert_eq!(item.font_family, "JetBrains Mono");
        assert!(find(&texts, "System fonts").is_none(), "picking a font did not close the dropdown");
    }
}
