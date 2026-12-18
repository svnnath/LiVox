//! A drop-down with a search box: the Font row of a text layer and TikTok's Game Tag.
//!
//! `ComboBox` puts everything it shows in one scroll area and closes on any click (unless told
//! otherwise), so a search box in it scrolled away with the list, had the scroll bar over its
//! right edge, and a click into it closed the list. Here the popup is our own: the search box is
//! pinned on top, at the popup's full width, only the list under it scrolls, and only a click
//! outside the popup (or on the button again, or Escape) closes it. The search box has the
//! keyboard as soon as the list opens.

use super::*;
use egui::AtomExt as _;

/// The ids of one search drop-down (global: one of each is on screen at a time).
#[derive(Clone, Copy)]
pub(super) struct SearchIds {
    pub popup: egui::Id,
    pub search: egui::Id,
    focus_pending: egui::Id,
}

impl SearchIds {
    pub fn new(name: &str) -> Self {
        let base = egui::Id::unique(("search combo", name));
        Self { popup: base.with("popup"), search: base.with("search"), focus_pending: base.with("focus") }
    }
}

/// The popup is never narrower than this, however narrow the button.
const MIN_POPUP_WIDTH: f32 = 220.0;

/// The search box at the top of the popup: the text typed so far, and the hint shown while empty.
pub(super) struct SearchBox<'a> {
    pub filter: &'a mut String,
    pub hint: &'a str,
}

/// The drop-down `name`: a button `width` wide showing `selected`, and while open a popup with the
/// `search` box above the list `rows` draws (it is given the filter as typed and returns whether a
/// row was picked: the popup then closes and the filter is cleared).
pub(super) fn search_combo(
    ui: &mut egui::Ui,
    name: &str,
    width: f32,
    selected: &str,
    search: SearchBox<'_>,
    list_height: f32,
    rows: impl FnOnce(&mut egui::Ui, &str) -> bool,
) -> egui::Response {
    let SearchBox { filter, hint } = search;
    let ids = SearchIds::new(name);
    let open = egui::Popup::is_id_open(ui.ctx(), ids.popup);
    let visuals = if open { ui.visuals().widgets.open } else { ui.visuals().widgets.inactive };
    let icon_size = ui.spacing().icon_width;
    let arrow_color = visuals.fg_stroke.color;
    // Built like egui's own combo box button: the text, then the arrow at the right edge.
    let arrow = egui::Atom::paint(vec2(icon_size, icon_size), move |ui, args| {
        let rect = Rect::from_center_size(args.rect.center(), vec2(args.rect.width() * 0.7, args.rect.height() * 0.45));
        ui.painter().add(egui::Shape::rotated_triangle(rect, 0.0, arrow_color));
    })
    .atom_grow(true)
    .atom_align(egui::Align2::RIGHT_CENTER);
    let button = Button::new(selected).right_text(arrow).truncate().selected(open).min_size(vec2(width, 0.0));
    let response = ui.add(button);
    if response.clicked() && !open {
        // Opening: the search box takes the keyboard once it is laid out.
        ui.data_mut(|d| d.insert_temp(ids.focus_pending, true));
    }

    let popup_width = response.rect.width().max(MIN_POPUP_WIDTH);
    let mut picked = false;
    egui::Popup::menu(&response)
        .id(ids.popup)
        .width(popup_width)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            ui.set_width(popup_width);
            let edit = ui.add(egui::TextEdit::singleline(filter).id(ids.search).hint_text(hint).desired_width(ui.available_width()));
            // Not in the popup's first (invisible) pass, where nothing takes input yet.
            if !ui.is_sizing_pass() && ui.data_mut(|d| d.remove_temp::<bool>(ids.focus_pending)).unwrap_or(false) {
                edit.request_focus();
            }
            ui.add_space(2.0);
            egui::ScrollArea::vertical().id_salt(ids.popup.with("list")).max_height(list_height).auto_shrink([false, true]).show(ui, |ui| {
                ui.set_width(ui.available_width());
                picked = rows(ui, filter.as_str());
            });
            if picked {
                ui.close();
            }
        });
    if picked {
        filter.clear();
        ui.data_mut(|d| d.remove_temp::<bool>(ids.focus_pending));
    }
    response
}

/// A row of the list: the whole width, cut short with "…" rather than widening the popup.
pub(super) fn search_row(ui: &mut egui::Ui, selected: bool, text: &str) -> egui::Response {
    ui.add(Button::selectable(selected, text).truncate())
}

/// For tests: headless passes of a UI, and what they drew.
#[cfg(test)]
pub(super) mod testing {
    use super::*;

    pub fn pointer(pos: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE }
    }

    pub fn key(key: egui::Key) -> egui::Event {
        egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE }
    }

    /// The texts drawn in one pass, and where.
    pub fn texts(output: egui::FullOutput) -> Vec<(String, Rect)> {
        let mut texts = Vec::new();
        let mut pending: Vec<egui::Shape> = output.shapes.into_iter().map(|c| c.shape).collect();
        while let Some(shape) = pending.pop() {
            match shape {
                egui::Shape::Vec(inner) => pending.extend(inner),
                egui::Shape::Text(t) => texts.push((t.galley.text().to_owned(), t.visual_bounding_rect())),
                _ => {}
            }
        }
        texts
    }

    /// Drives a UI one pass at a time, with time moving on as it would.
    pub struct Driver<F> {
        pub ctx: egui::Context,
        time: f64,
        ui: F,
        pub drawn: Vec<(String, Rect)>,
    }

    impl<F: FnMut(&egui::Context)> Driver<F> {
        pub fn new(ui: F) -> Self {
            let mut driver = Self { ctx: egui::Context::default(), time: 0.0, ui, drawn: Vec::new() };
            // A few passes: windows and popups size themselves first.
            for _ in 0..3 {
                driver.pass(vec![]);
            }
            driver
        }

        pub fn pass(&mut self, events: Vec<egui::Event>) {
            self.time += 1.0 / 30.0;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1280.0, 800.0))),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let ui = &mut self.ui;
            let mut output = self.ctx.run_ui(input, |root| ui(&root.ctx().clone()));
            output.textures_delta.clear(); // no renderer
            self.drawn = texts(output);
        }

        /// A quick click: moved there, pressed, released in the next pass; then a quiet pass.
        pub fn click(&mut self, at: egui::Pos2) {
            self.pass(vec![egui::Event::PointerMoved(at)]);
            self.pass(vec![pointer(at, true)]);
            self.pass(vec![pointer(at, false)]);
            self.pass(vec![]);
        }

        /// A double click: two quick clicks in a row.
        pub fn double_click(&mut self, at: egui::Pos2) {
            self.pass(vec![egui::Event::PointerMoved(at)]);
            self.pass(vec![pointer(at, true)]);
            self.pass(vec![pointer(at, false)]);
            self.pass(vec![pointer(at, true)]);
            self.pass(vec![pointer(at, false)]);
            self.pass(vec![]);
        }

        /// Pressed at `from`, dragged to `to` and released there (selecting text).
        pub fn drag(&mut self, from: egui::Pos2, to: egui::Pos2) {
            self.pass(vec![egui::Event::PointerMoved(from)]);
            self.pass(vec![pointer(from, true)]);
            self.pass(vec![egui::Event::PointerMoved(from.lerp(to, 0.5))]);
            self.pass(vec![egui::Event::PointerMoved(to)]);
            self.pass(vec![pointer(to, false)]);
            self.pass(vec![]);
        }

        pub fn type_text(&mut self, text: &str) {
            self.pass(vec![egui::Event::Text(text.to_owned())]);
            self.pass(vec![]);
        }

        pub fn press(&mut self, k: egui::Key) {
            self.pass(vec![key(k)]);
            self.pass(vec![]);
        }

        pub fn open(&self, ids: SearchIds) -> bool {
            egui::Popup::is_id_open(&self.ctx, ids.popup)
        }

        pub fn search_focused(&self, ids: SearchIds) -> bool {
            self.ctx.memory(|m| m.has_focus(ids.search))
        }

        pub fn rect_of(&self, id: egui::Id) -> Rect {
            self.ctx.read_response(id).unwrap_or_else(|| panic!("{id:?} is not on screen")).rect
        }

        /// Where `text` was drawn last (the first match, by exact text).
        pub fn text_at(&self, text: &str) -> Option<Rect> {
            self.drawn.iter().find(|(t, _)| t == text).map(|(_, r)| *r)
        }

        pub fn shows(&self, text: &str) -> bool {
            self.text_at(text).is_some()
        }

        /// The mouse wheel turned over `at`, `down` points; and time for the scroll to settle.
        pub fn scroll(&mut self, at: egui::Pos2, down: f32) {
            self.pass(vec![egui::Event::PointerMoved(at)]);
            self.pass(vec![egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: vec2(0.0, -down),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: egui::Modifiers::NONE,
            }]);
            for _ in 0..30 {
                self.pass(vec![]);
            }
        }

        fn close(a: Rect, b: Rect) -> bool {
            (a.min - b.min).length() < 0.5 && (a.max - b.max).length() < 0.5
        }

        /// Opens the drop-down with its button at `button` and goes through what can be done in
        /// its search box (`first_row` is the list's first row before any search): nothing of it
        /// may close the list. Ends with `typed` searched: `kept` shown, `dropped` not.
        pub fn search_box_keeps_the_list_open(&mut self, ids: SearchIds, button: egui::Pos2, first_row: &str, typed: &str, kept: &str, dropped: &str) {
            assert!(!self.open(ids), "closed to begin with");
            self.click(button);
            assert!(self.open(ids), "a click on the button opens the list");
            assert!(self.search_focused(ids), "the search box has the keyboard as soon as the list opens");

            // Pinned on top, as wide as the popup's inside, clear of the list's scroll bar (measured
            // once the popup has found its place under the button).
            for _ in 0..5 {
                self.pass(vec![]);
            }
            let popup = self.rect_of(ids.popup);
            let search = self.rect_of(ids.search);
            let margin = popup.width() - search.width();
            assert!((0.0..=2.0 * 12.0).contains(&margin), "the search box fills the popup's width: {search:?} in {popup:?}");
            assert!(search.top() - popup.top() < 12.0, "the search box is at the top: {search:?} in {popup:?}");
            let row = self.text_at(first_row).unwrap_or_else(|| panic!("'{first_row}' is listed"));
            assert!(row.top() >= search.bottom(), "the list starts under the search box");
            assert!(popup.height() < 420.0, "the list scrolls instead of growing: {popup:?}");

            // The list scrolls under the search box, which stays where it was.
            self.scroll(pos2(popup.center().x, search.bottom() + 80.0), 300.0);
            assert!(self.open(ids), "scrolling keeps the list open");
            let scrolled = self.text_at(first_row).unwrap_or(Rect::NOTHING);
            assert!(scrolled == Rect::NOTHING || scrolled.top() < row.top() - 100.0, "the list scrolled: {row:?} -> {scrolled:?}");
            assert!(Self::close(self.rect_of(ids.search), search), "the search box did not scroll with the list: {search:?} -> {:?}, popup {popup:?} -> {:?}", self.rect_of(ids.search), self.rect_of(ids.popup));
            self.scroll(pos2(popup.center().x, search.bottom() + 80.0), -10_000.0);

            // Clicks, a double click and a drag in the search box: still open, still typing there.
            self.click(search.center());
            assert!(self.open(ids), "a quick click in the search box keeps the list open");
            assert!(self.search_focused(ids));
            self.double_click(search.center());
            assert!(self.open(ids), "a double click in the search box keeps the list open");
            self.drag(search.left_center() + vec2(8.0, 0.0), search.right_center() - vec2(8.0, 0.0));
            assert!(self.open(ids), "selecting in the search box keeps the list open");
            self.click(search.center());

            // Typing, and the keys that edit: still open, and the list follows the search.
            self.type_text(typed);
            assert!(self.open(ids), "typing keeps the list open");
            assert!(self.search_focused(ids), "typing keeps the keyboard in the search box");
            assert!(self.shows(kept) && !self.shows(dropped), "'{typed}' leaves '{kept}' and drops '{dropped}'");
            for k in [egui::Key::ArrowLeft, egui::Key::ArrowRight, egui::Key::Home, egui::Key::End] {
                self.press(k);
                assert!(self.open(ids), "{k:?} keeps the list open");
                assert!(self.search_focused(ids), "{k:?} keeps the keyboard in the search box");
            }
            self.press(egui::Key::Backspace);
            assert!(self.open(ids), "Backspace keeps the list open");
            self.type_text(&typed[typed.len() - 1..]);
            self.pass(vec![key(egui::Key::Space), egui::Event::Text(" ".into())]);
            self.pass(vec![]);
            assert!(self.open(ids), "a space keeps the list open");
            self.press(egui::Key::Backspace);
            assert!(self.open(ids) && self.search_focused(ids));
            assert!(self.shows(kept) && !self.shows(dropped), "the search is '{typed}' again");
        }

        /// A click elsewhere in the window `elsewhere` (not on the popup), the button again, or
        /// Escape: each closes the list.
        pub fn list_closes_cleanly(&mut self, ids: SearchIds, button: egui::Pos2, elsewhere: egui::Pos2) {
            self.click(button);
            assert!(self.open(ids));
            assert!(!self.rect_of(ids.popup).contains(elsewhere), "the test clicks outside the popup");
            self.click(elsewhere);
            assert!(!self.open(ids), "a click outside the list closes it");

            self.click(button);
            assert!(self.open(ids));
            self.press(egui::Key::Escape);
            assert!(!self.open(ids), "Escape closes the list");

            self.click(button);
            assert!(self.open(ids));
            self.click(button);
            assert!(!self.open(ids), "the button closes the list it opened");
        }
    }
}
