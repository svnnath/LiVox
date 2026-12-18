//! The Font Browser: the system's fonts, those downloaded or imported, and Fontsource's free
//! catalog to download from, for the text layer whose properties opened it (`crate::fonts`).

use std::collections::HashMap;
use std::sync::Arc;

use super::*;
use crate::fonts::{self, Catalog, CatalogFont, Manifest, Origin};
use crate::scene::{LayerKind, TextItem};

/// What the browser lists.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum Filter {
    #[default]
    All,
    Downloaded,
    System,
    Display,
    SansSerif,
    Serif,
    Handwriting,
    Monospace,
}

impl Filter {
    const ALL: [Self; 8] = [Self::All, Self::Downloaded, Self::System, Self::Display, Self::SansSerif, Self::Serif, Self::Handwriting, Self::Monospace];

    fn label(self) -> &'static str {
        match self {
            Self::All => tr!("Todas", "All"),
            Self::Downloaded => tr!("Descargadas", "Downloaded"),
            Self::System => tr!("Sistema", "System"),
            Self::Display => tr!("Decorativas", "Display"),
            Self::SansSerif => "Sans-Serif",
            Self::Serif => "Serif",
            Self::Handwriting => tr!("Manuscritas", "Handwriting"),
            Self::Monospace => tr!("Monoespaciadas", "Monospace"),
        }
    }

    /// The catalog category it shows, for the category filters.
    fn category(self) -> Option<&'static str> {
        match self {
            Self::Display => Some("display"),
            Self::SansSerif => Some("sans-serif"),
            Self::Serif => Some("serif"),
            Self::Handwriting => Some("handwriting"),
            Self::Monospace => Some("monospace"),
            _ => None,
        }
    }
}

/// A row of the list.
#[derive(Clone, Copy)]
enum Row {
    /// A family in `installed.json`, by index.
    Installed(usize),
    /// A system font, by index.
    System(usize),
    /// A catalog font, by index.
    Catalog(usize),
}

/// What a click asked for, done once the window is drawn.
enum Action {
    Use(String),
    Download(CatalogFont),
    Remove(String),
    Import,
    Refresh,
}

/// A sample of a font, drawn with GDI as text layers are.
struct Preview {
    family: String,
    generation: u64,
    texture: Option<egui::TextureHandle>,
}

/// A font download on its way: the layer to apply it to, and the result to come.
type PendingDownload = (Option<u64>, mpsc::Receiver<Result<String, String>>);

/// The Font Browser's state, and the work it has going on in the background.
#[derive(Default)]
pub(super) struct FontUi {
    open: bool,
    /// The text layer its fonts are applied to.
    target: Option<u64>,
    search: String,
    filter: Filter,
    catalog: Option<Catalog>,
    catalog_job: Option<mpsc::Receiver<Result<Catalog, String>>>,
    catalog_error: Option<String>,
    system: Option<Arc<Vec<String>>>,
    system_job: Option<mpsc::Receiver<Vec<String>>>,
    manifest: Option<Manifest>,
    /// By catalog id: the layer to apply it to, and the result to come.
    downloads: HashMap<String, PendingDownload>,
    errors: HashMap<String, String>,
    /// The family shown in the preview (the row clicked last).
    preview_family: Option<String>,
    preview: Option<Preview>,
    status: Option<(String, bool)>,
}

/// The fonts a text layer's Font row lists: downloaded and imported ones, then the system's.
pub(super) struct FontChoices {
    pub installed: Vec<String>,
    pub system: Arc<Vec<String>>,
}

impl FontUi {
    fn manifest(&mut self) -> &Manifest {
        self.manifest.get_or_insert_with(|| fonts::fonts_dir().map(|d| Manifest::load(&d)).unwrap_or_default())
    }

    /// The system's fonts, listed once in the background; empty until then.
    fn system(&mut self, ctx: &egui::Context) -> Arc<Vec<String>> {
        if let Some(job) = &self.system_job
            && let Ok(list) = job.try_recv()
        {
            self.system = Some(Arc::new(list));
            self.system_job = None;
        }
        if self.system.is_none() && self.system_job.is_none() {
            let (tx, rx) = mpsc::channel();
            let ctx = ctx.clone();
            let _ = thread::Builder::new().name("list-fonts".into()).spawn(move || {
                let _ = tx.send(fonts::list_system_fonts());
                ctx.request_repaint();
            });
            self.system_job = Some(rx);
        }
        self.system.clone().unwrap_or_default()
    }

    pub fn choices(&mut self, ctx: &egui::Context) -> FontChoices {
        let installed = self.manifest().fonts.iter().map(|f| f.family.clone()).collect();
        FontChoices { installed, system: self.system(ctx) }
    }

    /// The catalog: the cached one, read again from Fontsource when older than a week (or asked).
    fn catalog(&mut self, ctx: &egui::Context, refresh: bool) {
        if let Some(job) = &self.catalog_job {
            match job.try_recv() {
                Ok(Ok(catalog)) => {
                    (self.catalog, self.catalog_error, self.catalog_job) = (Some(catalog), None, None);
                }
                Ok(Err(e)) => (self.catalog_error, self.catalog_job) = (Some(e), None),
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => self.catalog_job = None,
            }
        }
        let Some(dir) = fonts::fonts_dir() else { return };
        let catalog = self.catalog.get_or_insert_with(|| Catalog::load(&dir));
        let stale = catalog.is_stale() && self.catalog_error.is_none();
        if (refresh || stale) && self.catalog_job.is_none() {
            let (tx, rx) = mpsc::channel();
            let ctx = ctx.clone();
            let _ = thread::Builder::new().name("font-catalog".into()).spawn(move || {
                let _ = tx.send(Catalog::fetch(&dir));
                ctx.request_repaint();
            });
            (self.catalog_job, self.catalog_error) = (Some(rx), None);
        }
    }

    /// The rows the search and filter leave, in order: downloaded, system, then the catalog.
    fn rows(&self, system: &[String]) -> Vec<Row> {
        let needle = self.search.trim().to_lowercase();
        let hit = |name: &str| needle.is_empty() || name.to_lowercase().contains(&needle);
        let manifest = self.manifest.as_ref();
        let installed = manifest.map_or(&[][..], |m| m.fonts.as_slice());
        let catalog = self.catalog.as_ref().map_or(&[][..], |c| c.fonts.as_slice());
        let is_installed = |family: &str| installed.iter().any(|f| f.family.eq_ignore_ascii_case(family));
        let mut rows = Vec::new();
        if matches!(self.filter, Filter::All | Filter::Downloaded) {
            rows.extend(installed.iter().enumerate().filter(|(_, f)| hit(&f.family)).map(|(i, _)| Row::Installed(i)));
        }
        if matches!(self.filter, Filter::All | Filter::System) {
            rows.extend(system.iter().enumerate().filter(|(_, f)| hit(f) && !is_installed(f)).map(|(i, _)| Row::System(i)));
        }
        let category = self.filter.category();
        if self.filter == Filter::All || category.is_some() {
            let downloaded = |id: &str| manifest.is_some_and(|m| m.has_id(id));
            rows.extend(
                catalog
                    .iter()
                    .enumerate()
                    // Under All, downloaded ones are listed once, above.
                    .filter(|(_, f)| category.is_none_or(|c| f.category == c) && hit(&f.family) && !(category.is_none() && downloaded(&f.id)))
                    .map(|(i, _)| Row::Catalog(i)),
            );
        }
        rows
    }
}

impl App {
    /// Opens the Font Browser for the text layer `id`.
    pub(super) fn open_font_browser(&mut self, id: u64) {
        let family = self.config.scenes.iter().flat_map(|s| &s.items).find(|i| i.id == id).and_then(|i| match &i.kind {
            LayerKind::Text(t) => Some(t.font_family.clone()),
            _ => None,
        });
        self.font_ui.open = true;
        self.font_ui.target = Some(id);
        self.font_ui.preview_family = family;
    }

    /// The fonts a text layer can be given, for its Properties.
    pub(super) fn font_choices(&mut self, ctx: &egui::Context) -> FontChoices {
        self.font_ui.choices(ctx)
    }

    /// Gives the text layer `id` (in whichever scene) the font `family`.
    fn apply_font(&mut self, id: u64, family: &str) {
        for scene in &mut self.config.scenes {
            if let Some(item) = scene.find_mut(id)
                && let LayerKind::Text(t) = &mut item.kind
            {
                t.font_family = family.to_owned();
            }
        }
        self.font_ui.preview_family = Some(family.to_owned());
    }

    /// Downloads that finished: the font is used by the layer it was downloaded for.
    fn poll_font_downloads(&mut self) {
        let mut done = Vec::new();
        for (id, (target, rx)) in &self.font_ui.downloads {
            match rx.try_recv() {
                Ok(result) => done.push((id.clone(), *target, result)),
                Err(mpsc::TryRecvError::Disconnected) => done.push((id.clone(), *target, Err(tr!("la descarga se detuvo", "the download stopped").to_owned()))),
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        for (id, target, result) in done {
            self.font_ui.downloads.remove(&id);
            match result {
                Ok(family) => {
                    self.font_ui.errors.remove(&id);
                    self.font_ui.manifest = None;
                    if let Some(target) = target {
                        self.apply_font(target, &family);
                    }
                    self.font_ui.status = Some((tr!("La fuente «{}» está lista.", "Font '{}' is ready.", family), false));
                }
                Err(e) => {
                    let text = tr!("No se pudo descargar la fuente: {}", "Could not download the font: {}", e);
                    self.font_ui.errors.insert(id, text);
                }
            }
        }
    }

    /// The Font Browser window, while open.
    pub(super) fn font_browser_window(&mut self, ctx: &egui::Context) {
        self.poll_font_downloads();
        if !self.font_ui.open {
            return;
        }
        self.font_ui.catalog(ctx, false);
        let system = self.font_ui.system(ctx);
        self.font_ui.manifest();
        let current = self.font_ui.target.and_then(|id| self.config.scenes.iter().flat_map(|s| &s.items).find(|i| i.id == id)).and_then(|i| match &i.kind {
            LayerKind::Text(t) => Some((t.font_family.clone(), t.italic)),
            _ => None,
        });
        let in_use: String = current.as_ref().map(|(f, _): &(String, bool)| fonts::face_name(f)).unwrap_or_default();
        let preview_family = self.font_ui.preview_family.clone().unwrap_or_else(|| in_use.clone());
        let preview = self.font_preview(ctx, &preview_family, current.as_ref().is_some_and(|c| c.1));
        let rows = self.font_ui.rows(&system);
        let mut open = true;
        let mut action = None;
        let ui_state = &mut self.font_ui;
        egui::Window::new(tr!("Explorador de fuentes", "Font Browser"))
            .id(egui::Id::unique("font browser"))
            .open(&mut open)
            .collapsible(false)
            .default_size(vec2(520.0, 560.0))
            .min_width(420.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let import = tr!("Importar .ttf/.otf…", "Import .ttf/.otf…");
                    let refresh = tr!("Actualizar catálogo", "Refresh Catalog");
                    let room = button_width(ui, import) + button_width(ui, refresh) + 2.0 * ui.spacing().item_spacing.x;
                    ui.add(egui::TextEdit::singleline(&mut ui_state.search).hint_text(tr!("Buscar fuentes…", "Search fonts…")).desired_width((ui.available_width() - room).max(120.0)));
                    if ui.button(import).clicked() {
                        action = Some(Action::Import);
                    }
                    if ui.add_enabled(ui_state.catalog_job.is_none(), Button::new(refresh)).clicked() {
                        action = Some(Action::Refresh);
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    for filter in Filter::ALL {
                        if ui.selectable_label(ui_state.filter == filter, filter.label()).clicked() {
                            ui_state.filter = filter;
                        }
                    }
                });
                ui.horizontal(|ui| {
                    let count = ui_state.catalog.as_ref().map_or(0, |c| c.fonts.len());
                    if ui_state.catalog_job.is_some() {
                        ui.spinner();
                        ui.label(RichText::new(tr!("Cargando el catálogo de fuentes…", "Loading the font catalog…")).small().color(pal().text_secondary));
                    } else if let Some(e) = &ui_state.catalog_error {
                        ui.add(egui::Label::new(RichText::new(tr!("No se pudo cargar el catálogo de fuentes (¿sin conexión?): {}", "The font catalog could not be loaded (offline?): {}", e)).small().color(pal().red)).wrap());
                    } else {
                        ui.label(RichText::new(tr!("{} fuentes disponibles", "{} fonts available", count)).small().color(pal().text_secondary));
                    }
                });
                if let Some((text, error)) = &ui_state.status {
                    ui.add(egui::Label::new(RichText::new(text).small().color(if *error { pal().red } else { pal().green })).wrap());
                }
                ui.separator();
                // The preview, drawn by GDI as the layer will be.
                inset_frame().show(ui, |ui| {
                    ui.set_min_height(64.0);
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new(&preview_family).small().color(pal().text_secondary));
                    match &preview {
                        Some(texture) => {
                            let size = texture.resolution_vec2();
                            let scale = (ui.available_width() / size.x).min(1.0);
                            ui.image((texture.id(), size * scale));
                        }
                        None => {
                            ui.label(RichText::new(tr!("Sin vista previa", "No preview")).color(pal().text_secondary));
                        }
                    }
                });
                ui.separator();
                if rows.is_empty() {
                    ui.label(RichText::new(tr!("Ninguna fuente coincide.", "No fonts match.")).color(pal().text_secondary));
                    return;
                }
                let row_height = ui.spacing().interact_size.y + 4.0;
                egui::ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, row_height, rows.len(), |ui, range| {
                    for row in &rows[range] {
                        font_row(ui, ui_state, &system, *row, &in_use, row_height, &mut action);
                    }
                });
            });
        if !open {
            self.font_ui.open = false;
        }
        match action {
            Some(Action::Use(family)) => {
                if let Some(id) = self.font_ui.target {
                    self.apply_font(id, &family);
                }
            }
            Some(Action::Download(font)) => self.download_font(ctx, font),
            Some(Action::Remove(family)) => {
                let Some(dir) = fonts::fonts_dir() else { return };
                self.font_ui.status = Some(match fonts::remove(&family, &dir) {
                    Ok(()) => (tr!("Fuente «{}» eliminada.", "Font '{}' deleted.", family), false),
                    Err(e) => (tr!("No se pudo eliminar la fuente: {}", "Could not delete the font: {}", e), true),
                });
                self.font_ui.manifest = None;
            }
            Some(Action::Import) => self.import_font(),
            Some(Action::Refresh) => self.font_ui.catalog(ctx, true),
            None => {}
        }
    }

    fn download_font(&mut self, ctx: &egui::Context, font: CatalogFont) {
        let Some(dir) = fonts::fonts_dir() else { return };
        if self.font_ui.downloads.contains_key(&font.id) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        let id = font.id.clone();
        let _ = thread::Builder::new().name("font-download".into()).spawn(move || {
            let _ = tx.send(fonts::download(&font, &dir));
            ctx.request_repaint();
        });
        self.font_ui.errors.remove(&id);
        self.font_ui.downloads.insert(id, (self.font_ui.target, rx));
    }

    fn import_font(&mut self) {
        let Some(dir) = fonts::fonts_dir() else { return };
        let Some(path) = rfd::FileDialog::new().add_filter(tr!("Archivos de fuente", "Font files"), &["ttf", "otf", "ttc"]).pick_file() else { return };
        match fonts::import(&path, &dir) {
            Ok(family) => {
                self.font_ui.manifest = None;
                if let Some(id) = self.font_ui.target {
                    self.apply_font(id, &family);
                }
                self.font_ui.status = Some((tr!("La fuente «{}» está lista.", "Font '{}' is ready.", family), false));
            }
            Err(e) => self.font_ui.status = Some((tr!("No se pudo importar la fuente: {}", "Could not import the font: {}", e), true)),
        }
    }

    /// A sample of `family` drawn as a text layer, kept until the family or the fonts change.
    fn font_preview(&mut self, ctx: &egui::Context, family: &str, italic: bool) -> Option<egui::TextureHandle> {
        let generation = fonts::generation();
        let key = format!("{family}{}", if italic { "/i" } else { "" });
        if self.font_ui.preview.as_ref().is_none_or(|p| p.family != key || p.generation != generation) {
            let item = TextItem {
                source: crate::scene::TextSource::Static(String::new()),
                font_family: family.to_owned(),
                italic,
                font_size: 34.0,
                shadow: false,
                bold: false,
                ..TextItem::default()
            };
            let look = crate::overlay::TextLook::of(&item, crate::scene::REFERENCE_HEIGHT as u32);
            let texture = crate::overlay::draw_text(PREVIEW_TEXT, &look).ok().map(|bitmap| {
                let image = egui::ColorImage::from_rgba_unmultiplied([bitmap.width as usize, bitmap.height as usize], &bitmap.rgba);
                ctx.load_texture("font preview", image, egui::TextureOptions::LINEAR)
            });
            self.font_ui.preview = Some(Preview { family: key, generation, texture });
        }
        self.font_ui.preview.as_ref().and_then(|p| p.texture.clone())
    }
}

/// The preview's sample: letters, digits and signs a stream title or score uses.
const PREVIEW_TEXT: &str = "LiVox LIVE · AaBbCc 0123456789 !?";

/// One row: the font's name (click it to preview), its kind, and what can be done with it.
fn font_row(ui: &mut egui::Ui, state: &mut FontUi, system: &[String], row: Row, in_use: &str, height: f32, action: &mut Option<Action>) {
    let manifest = state.manifest.as_ref();
    let catalog = state.catalog.as_ref();
    // (family to use, shown name, kind, removable, catalog font)
    let (family, shown, kind, removable, font): (Option<String>, String, String, bool, Option<&CatalogFont>) = match row {
        Row::Installed(i) => {
            let Some(f) = manifest.and_then(|m| m.fonts.get(i)) else { return };
            let kind = match f.origin {
                Origin::Downloaded => tr!("Descargada", "Downloaded"),
                Origin::Imported => tr!("Importada", "Imported"),
            };
            (Some(f.family.clone()), f.family.clone(), kind.to_owned(), true, None)
        }
        Row::System(i) => {
            let Some(f) = system.get(i) else { return };
            (Some(f.clone()), f.clone(), tr!("Sistema", "System").to_owned(), false, None)
        }
        Row::Catalog(i) => {
            let Some(f) = catalog.and_then(|c| c.fonts.get(i)) else { return };
            let installed = manifest.and_then(|m| m.fonts.iter().find(|x| x.id.as_deref() == Some(f.id.as_str())));
            (installed.map(|x| x.family.clone()), f.family.clone(), f.category.clone(), installed.is_some(), Some(f))
        }
    };
    let used = family.as_deref().is_some_and(|f| f.eq_ignore_ascii_case(in_use));
    ui.allocate_ui_with_layout(vec2(ui.available_width(), height), Layout::left_to_right(Align::Center), |ui| {
        let name = ui.add(egui::Button::selectable(state.preview_family.as_deref() == family.as_deref() && family.is_some(), RichText::new(&shown).strong()).truncate());
        if name.clicked()
            && let Some(f) = &family
        {
            state.preview_family = Some(f.clone());
        }
        ui.label(RichText::new(kind).small().color(pal().text_secondary));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if let Some(f) = &family {
                if removable && ui.small_button("×").on_hover_text(tr!("Eliminar esta fuente", "Delete this font")).clicked() {
                    *action = Some(Action::Remove(f.clone()));
                }
                let text = if used { tr!("En uso", "In use") } else { tr!("Usar", "Use") };
                let clicked = if used { toned_button(ui, Tone::Primary, text, Vec2::ZERO) } else { ui.button(text) }.clicked();
                if clicked {
                    *action = Some(Action::Use(f.clone()));
                }
            } else if let Some(font) = font {
                if state.downloads.contains_key(&font.id) {
                    ui.label(RichText::new(tr!("Descargando…", "Downloading…")).small());
                    ui.spinner();
                } else {
                    if ui.button(tr!("Descargar y usar", "Download & Use")).clicked() {
                        *action = Some(Action::Download(font.clone()));
                    }
                    if let Some(e) = state.errors.get(&font.id) {
                        ui.label(RichText::new("!").color(pal().red).strong()).on_hover_text(e);
                    }
                }
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_is_filtered_by_name_and_kind() {
        let mut state = FontUi {
            catalog: Some(Catalog { fonts: crate::fonts::parse_catalog(r#"[{"id":"bebas-neue","family":"Bebas Neue","category":"display"},{"id":"poppins","family":"Poppins","category":"sans-serif"},{"id":"vt323","family":"VT323","category":"monospace"}]"#).unwrap(), fetched_at_unix: 1 }),
            manifest: Some(Manifest::default()),
            ..FontUi::default()
        };
        state.manifest.as_mut().unwrap().add("Poppins", "poppins-400.ttf", Origin::Downloaded, Some("poppins"));
        let system = vec!["Consolas".to_owned(), "Segoe UI".to_owned(), "Poppins".to_owned()];
        let kinds = |rows: Vec<Row>| rows.iter().map(|r| match r {
            Row::Installed(i) => format!("i{i}"),
            Row::System(i) => format!("s{i}"),
            Row::Catalog(i) => format!("c{i}"),
        }).collect::<Vec<_>>();
        // All: the downloaded Poppins once (not again as a system or catalog font).
        assert_eq!(kinds(state.rows(&system)), ["i0", "s0", "s1", "c0", "c2"]);
        state.search = "  POP ".into();
        assert_eq!(kinds(state.rows(&system)), ["i0"]);
        state.search = "bebas".into();
        assert_eq!(kinds(state.rows(&system)), ["c0"]);
        state.search.clear();
        state.filter = Filter::Downloaded;
        assert_eq!(kinds(state.rows(&system)), ["i0"]);
        state.filter = Filter::System;
        assert_eq!(kinds(state.rows(&system)), ["s0", "s1"]);
        state.filter = Filter::SansSerif;
        assert_eq!(kinds(state.rows(&system)), ["c1"], "a category lists downloaded ones too");
        state.filter = Filter::Monospace;
        assert_eq!(kinds(state.rows(&system)), ["c2"]);
    }
}
