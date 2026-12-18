//! "The Control Room", in matte charcoal: the palette, the egui visuals and the small painted
//! parts every dock and dialog shares (see DESIGN.md). Soft warm-grey surfaces layered by luminance
//! and split by 1 px hairlines; a Rustcord blue fill for the main action; a calm slate blue for
//! selection, focus and what is on; red only for what is going out (LIVE, REC), clipping, mute
//! and errors.

use eframe::egui::{self, Align, Button, Color32, CornerRadius, FontId, Layout, Margin, Rect, RichText, Sense, Stroke, Vec2, pos2, vec2};

// ------------------------------------------------------------------ surfaces, darkest first

/// Behind the preview's canvas and between the docks.
pub(super) const VOID: Color32 = Color32::from_rgb(0x1E, 0x1F, 0x22);
/// Menu bar, status bar, text fields, boxes inside a window.
pub(super) const BASE: Color32 = Color32::from_rgb(0x26, 0x27, 0x2C);
/// The docks' and dialogs' body.
pub(super) const SURFACE: Color32 = Color32::from_rgb(0x2C, 0x2D, 0x31);
/// Dock headers, buttons, the preview's info strip.
pub(super) const RAISED: Color32 = Color32::from_rgb(0x33, 0x34, 0x3A);
/// Hover, and raised controls.
pub(super) const OVERLAY: Color32 = Color32::from_rgb(0x3B, 0x3D, 0x45);
/// Behind the selected row (Scenes, Sources, the Settings page): a neutral slate.
pub(super) const SELECTED: Color32 = Color32::from_rgb(0x3B, 0x3E, 0x48);
/// Every 1 px line.
pub(super) const HAIRLINE: Color32 = Color32::from_rgb(0x43, 0x45, 0x4E);
/// Lines under the pointer, the meter's reference marks, the Settings sidebar's edge.
pub(super) const HAIRLINE_STRONG: Color32 = Color32::from_rgb(0x55, 0x58, 0x63);

// ------------------------------------------------------------------ text

pub(super) const TEXT: Color32 = Color32::from_rgb(0xF2, 0xF3, 0xF5);
pub(super) const TEXT_SECONDARY: Color32 = Color32::from_rgb(0xB5, 0xBA, 0xC1);
/// Scales, disabled controls; never for text that must be read.
pub(super) const TEXT_FAINT: Color32 = Color32::from_rgb(0x80, 0x84, 0x8E);

// ------------------------------------------------------------------ the main action

/// Start Streaming, OK: Rustcord's blue (#337ACA), a shade deeper so white text on it stays
/// above 4.5:1 (4.7:1); kin to the slate blue of the sliders and the selected rows.
pub(super) const PRIMARY_FILL: Color32 = Color32::from_rgb(0x31, 0x75, 0xC5);
pub(super) const PRIMARY_HOVER: Color32 = Color32::from_rgb(0x42, 0x89, 0xDB);
pub(super) const PRIMARY_PRESSED: Color32 = Color32::from_rgb(0x27, 0x62, 0xA8);
/// Text on the primary and red fills.
pub(super) const ON_FILL: Color32 = Color32::WHITE;

// ------------------------------------------------------------------ selection, focus, what is on

/// Soft slate blue: the selected row's bar, the sliders, the selected layer, focus.
pub(super) const ACCENT: Color32 = Color32::from_rgb(0x47, 0x82, 0xD6);
/// Small accent text and badges (FX, MON, the encoder), links.
pub(super) const ACCENT_BRIGHT: Color32 = Color32::from_rgb(0x63, 0x9A, 0xF0);
/// Selected text and the selected entry of a list in a drop-down.
pub(super) const ACCENT_WASH: Color32 = Color32::from_rgb(0x2E, 0x3A, 0x4D);

// ------------------------------------------------------------------ meaning

/// LIVE and REC fills, the preview's edge while going out.
pub(super) const TALLY_RED: Color32 = Color32::from_rgb(0xC9, 0x3B, 0x46);
pub(super) const TALLY_RED_HOVER: Color32 = Color32::from_rgb(0xDA, 0x4A, 0x55);
pub(super) const TALLY_RED_PRESSED: Color32 = Color32::from_rgb(0xA8, 0x2E, 0x38);
/// Red text and dots on the surfaces; the meter's clipping zone.
pub(super) const RED: Color32 = Color32::from_rgb(0xED, 0x5E, 0x68);
/// Behind the mute button while muted, error notes, the meter's dimmed clipping zone.
pub(super) const RED_WASH: Color32 = Color32::from_rgb(0x47, 0x26, 0x2B);
pub(super) const AMBER: Color32 = Color32::from_rgb(0xE5, 0xB0, 0x21);
pub(super) const AMBER_WASH: Color32 = Color32::from_rgb(0x46, 0x3A, 0x1D);
/// The meter's safe zone and a healthy connection.
pub(super) const GREEN: Color32 = Color32::from_rgb(0x43, 0xB5, 0x81);
pub(super) const GREEN_DIM: Color32 = Color32::from_rgb(0x24, 0x3D, 0x31);

/// Shadows of windows and menus: soft, so they do not blacken the charcoal around them.
const WINDOW_SHADOW: egui::Shadow = egui::Shadow { offset: [0, 4], blur: 14, spread: 0, color: Color32::from_black_alpha(80) };
const POPUP_SHADOW: egui::Shadow = egui::Shadow { offset: [0, 2], blur: 8, spread: 0, color: Color32::from_black_alpha(70) };

/// Width of the bar that marks the selected row.
const INDICATOR: f32 = 3.0;

pub(super) fn apply_theme(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.panel_fill = SURFACE;
    v.window_fill = SURFACE;
    v.window_stroke = Stroke::new(1.0, HAIRLINE);
    v.window_corner_radius = CornerRadius::same(6);
    v.menu_corner_radius = CornerRadius::same(4);
    v.window_shadow = WINDOW_SHADOW;
    v.popup_shadow = POPUP_SHADOW;
    v.extreme_bg_color = BASE;
    v.text_edit_bg_color = Some(BASE);
    v.faint_bg_color = RAISED;
    v.selection.bg_fill = ACCENT_WASH;
    v.selection.stroke = Stroke::new(1.0, TEXT);
    v.text_cursor.stroke = Stroke::new(2.0, ACCENT);
    v.hyperlink_color = ACCENT_BRIGHT;
    v.warn_fg_color = AMBER;
    v.error_fg_color = RED;
    v.widgets.noninteractive.bg_fill = SURFACE;
    v.widgets.noninteractive.weak_bg_fill = SURFACE;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, HAIRLINE);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
    for (w, fill, stroke) in [
        (&mut v.widgets.inactive, RAISED, HAIRLINE),
        (&mut v.widgets.hovered, OVERLAY, HAIRLINE_STRONG),
        (&mut v.widgets.active, BASE, ACCENT),
        (&mut v.widgets.open, OVERLAY, ACCENT),
    ] {
        w.bg_fill = fill;
        w.weak_bg_fill = fill;
        w.bg_stroke = Stroke::new(1.0, stroke);
        w.corner_radius = CornerRadius::same(4);
        w.fg_stroke = Stroke::new(1.0, TEXT);
        w.expansion = 0.0;
    }
    ctx.set_visuals(v);
    ctx.global_style_mut(|style| {
        style.spacing.item_spacing = vec2(6.0, 4.0);
        style.spacing.button_padding = vec2(10.0, 4.0);
        style.spacing.interact_size.y = 24.0;
        style.animation_time = 0.12;
        // Status bar, badges and notes: 9 points (egui's) cannot be read at a glance.
        style.text_styles.insert(egui::TextStyle::Small, FontId::proportional(10.5));
        style.text_styles.insert(egui::TextStyle::Monospace, FontId::monospace(11.5));
        style.text_styles.insert(egui::TextStyle::Heading, FontId::proportional(16.0));
    });
    ctx.set_theme(egui::ThemePreference::Dark);
}

/// The frame of every modal (Settings, profiles, questions, the update).
pub(super) fn dialog_frame(margin: i8) -> egui::Frame {
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(6)
        .inner_margin(margin)
        .shadow(WINDOW_SHADOW)
}

/// A box inside a window or dialog (a stream target, a font preview): no fill of its own over
/// the surface, only its hairline, so that no card sits in a card.
pub(super) fn inset_frame() -> egui::Frame {
    egui::Frame::new().fill(BASE).stroke(Stroke::new(1.0, HAIRLINE)).corner_radius(4).inner_margin(6)
}

/// What a button says about itself.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Tone {
    /// The main action: the primary blue fill.
    Primary,
    /// Stopping what goes out: Tally Red.
    Live,
    /// Utilities (Stats, Settings, Exit): no fill until hovered.
    Quiet,
}

/// Runs `add` with the button colours of `tone`, hover and press included (a `Button::fill`
/// would freeze them).
pub(super) fn toned<R>(ui: &mut egui::Ui, tone: Tone, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    ui.scope(|ui| {
        let w = &mut ui.visuals_mut().widgets;
        let (fills, text) = match tone {
            Tone::Primary => ([PRIMARY_FILL, PRIMARY_HOVER, PRIMARY_PRESSED], ON_FILL),
            Tone::Live => ([TALLY_RED, TALLY_RED_HOVER, TALLY_RED_PRESSED], ON_FILL),
            Tone::Quiet => ([Color32::TRANSPARENT, RAISED, BASE], TEXT_SECONDARY),
        };
        for (w, fill) in [(&mut w.inactive, fills[0]), (&mut w.hovered, fills[1]), (&mut w.active, fills[2])] {
            w.bg_fill = fill;
            w.weak_bg_fill = fill;
            w.fg_stroke = Stroke::new(1.0, if tone == Tone::Quiet && fill != fills[0] { TEXT } else { text });
            if tone != Tone::Quiet {
                w.bg_stroke = Stroke::NONE;
            }
        }
        if tone == Tone::Quiet {
            w.inactive.bg_stroke = Stroke::NONE;
        }
        add(ui)
    })
    .inner
}

/// A button of `tone` (OK in a dialog, Download, Log in).
pub(super) fn toned_button(ui: &mut egui::Ui, tone: Tone, text: &str, min: Vec2) -> egui::Response {
    toned(ui, tone, |ui| ui.add(Button::new(text).min_size(min)))
}

/// A dock: hairline box, a tight header with its title, the content below.
pub(super) fn dock(ui: &mut egui::Ui, title: &str, size: Vec2, content: impl FnOnce(&mut egui::Ui)) {
    ui.allocate_ui_with_layout(size, Layout::top_down(Align::Min), |ui| {
        let response = egui::Frame::new().fill(SURFACE).corner_radius(4).show(ui, |ui| {
            ui.set_min_size(size);
            ui.set_max_width(size.x);
            let header = egui::Frame::new().fill(RAISED).corner_radius(CornerRadius { nw: 4, ne: 4, sw: 0, se: 0 }).inner_margin(Margin::symmetric(8, 4)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(title).strong().color(TEXT_SECONDARY));
            });
            let line = header.response.rect;
            ui.painter().hline(line.x_range(), line.bottom() - 0.5, Stroke::new(1.0, HAIRLINE));
            egui::Frame::new().inner_margin(Margin::same(6)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_height(ui.available_height());
                content(ui);
            });
        });
        // Drawn over the box rather than as its stroke, which would make it wider than `size`.
        ui.painter().rect_stroke(response.response.rect, 4, Stroke::new(1.0, HAIRLINE), egui::StrokeKind::Inside);
    });
}

/// The fill behind a row and, when it is the chosen one, the accent bar on its left edge.
pub(super) fn paint_row(ui: &egui::Ui, rect: Rect, selected: bool, hovered: bool) {
    let painter = ui.painter();
    if selected {
        painter.rect_filled(rect, 2, SELECTED);
        painter.rect_filled(Rect::from_min_size(rect.min, vec2(INDICATOR, rect.height())), CornerRadius { nw: 2, sw: 2, ne: 0, se: 0 }, ACCENT);
    } else if hovered {
        painter.rect_filled(rect, 2, RAISED);
    }
}

/// A row of a dock's list: `text` from `indent`, the selected one marked.
pub(super) fn select_row(ui: &mut egui::Ui, text: &str, selected: bool, height: f32, color: Color32) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click());
    paint_row(ui, rect, selected, response.hovered());
    let indent = 10.0;
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), egui::TextStyle::Body.resolve(ui.style()), color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width() - indent * 2.0);
    let galley = ui.painter().layout_job(job);
    ui.painter().galley(pos2(rect.left() + indent, rect.center().y - galley.size().y / 2.0), galley, color);
    response
}

/// A title above a group of settings, with a hairline under it.
pub(super) fn group_title(ui: &mut egui::Ui, title: &str) {
    let response = ui.label(RichText::new(title).strong().color(TEXT));
    let y = response.rect.bottom() + 3.0;
    ui.painter().hline(response.rect.left()..=ui.max_rect().right(), y, Stroke::new(1.0, HAIRLINE));
    ui.add_space(8.0);
}

/// What the preview's tally says.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Tally {
    Standby,
    Live,
    Rec,
    Paused,
    /// Connecting or reconnecting.
    Waiting,
}

/// A pill: a dot (or the pause bars) and `text`, in the colours of `tally`; right-aligned at
/// `right`, vertically centred on `y`. Returns its rect.
pub(super) fn paint_tally(painter: &egui::Painter, right: f32, y: f32, tally: Tally, text: &str) -> Rect {
    let font = FontId::monospace(11.5);
    let (fill, ink) = match tally {
        Tally::Standby => (RAISED, TEXT_SECONDARY),
        Tally::Live | Tally::Rec => (TALLY_RED, ON_FILL),
        Tally::Paused | Tally::Waiting => (AMBER_WASH, AMBER),
    };
    let galley = painter.layout_no_wrap(text.to_owned(), font, ink);
    let mark = 10.0;
    let size = vec2(8.0 + mark + 6.0 + galley.size().x + 9.0, 18.0);
    let rect = Rect::from_min_size(pos2(right - size.x, y - size.y / 2.0), size);
    painter.rect_filled(rect, 9, fill);
    if tally == Tally::Standby {
        painter.rect_stroke(rect, 9, Stroke::new(1.0, HAIRLINE), egui::StrokeKind::Inside);
    }
    let c = pos2(rect.left() + 8.0 + mark / 2.0, rect.center().y);
    match tally {
        Tally::Paused => {
            for dx in [-2.0, 2.0] {
                painter.rect_filled(Rect::from_center_size(c + vec2(dx, 0.0), vec2(2.0, 7.0)), 0, ink);
            }
        }
        Tally::Standby => {
            painter.circle_stroke(c, 3.0, Stroke::new(1.2, ink));
        }
        _ => {
            painter.circle_filled(c, 3.5, ink);
        }
    }
    painter.galley(pos2(c.x + mark / 2.0 + 6.0, rect.center().y - galley.size().y / 2.0), galley, ink);
    rect
}

/// The icons of the docks' toolbars, drawn: the bundled fonts lack them.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Tool {
    Plus,
    Minus,
    Up,
    Down,
    Gear,
    /// More (a device's menu).
    Dots,
}

/// Draws `tool` centred on `c`; `hole` is the colour behind it (the gear's centre).
pub(super) fn paint_tool(painter: &egui::Painter, tool: Tool, c: egui::Pos2, color: Color32, hole: Color32) {
    let s = 5.0;
    let stroke = Stroke::new(1.6, color);
    match tool {
        Tool::Plus => {
            painter.line_segment([c - vec2(s, 0.0), c + vec2(s, 0.0)], stroke);
            painter.line_segment([c - vec2(0.0, s), c + vec2(0.0, s)], stroke);
        }
        Tool::Minus => {
            painter.line_segment([c - vec2(s, 0.0), c + vec2(s, 0.0)], stroke);
        }
        Tool::Up | Tool::Down => {
            // A chevron, sharper than a filled triangle at this size.
            let d = if tool == Tool::Up { -1.0 } else { 1.0 };
            let pts = vec![c + vec2(-s * 0.9, -d * s * 0.45), c + vec2(0.0, d * s * 0.45), c + vec2(s * 0.9, -d * s * 0.45)];
            painter.add(egui::Shape::line(pts, stroke));
        }
        Tool::Gear => {
            for k in 0..8 {
                let a = k as f32 * std::f32::consts::TAU / 8.0;
                let d = vec2(a.cos(), a.sin());
                painter.line_segment([c + d * s * 0.5, c + d * s * 1.1], Stroke::new(2.0, color));
            }
            painter.circle_filled(c, s * 0.72, color);
            painter.circle_filled(c, s * 0.3, hole);
        }
        Tool::Dots => {
            for dx in [-4.0, 0.0, 4.0] {
                painter.circle_filled(c + vec2(dx, 0.0), 1.3, color);
            }
        }
    }
}

const TOOL_SIZE: Vec2 = vec2(24.0, 22.0);

/// A toolbar button with a drawn icon.
pub(super) fn tool_button(ui: &mut egui::Ui, tool: Tool, enabled: bool) -> egui::Response {
    let response = ui.add_enabled(enabled, Button::new("").min_size(TOOL_SIZE));
    let hole = ui.visuals().widgets.style(&response).bg_fill;
    paint_tool(ui.painter(), tool, response.rect.center(), if enabled { TEXT } else { TEXT_FAINT }, hole);
    response
}

/// A toolbar button with a drawn icon that opens a menu.
pub(super) fn tool_menu<R>(ui: &mut egui::Ui, tool: Tool, content: impl FnOnce(&mut egui::Ui) -> R) -> egui::InnerResponse<Option<R>> {
    let (response, inner) = egui::containers::menu::MenuButton::from_button(Button::new("").min_size(TOOL_SIZE)).ui(ui, content);
    let enabled = ui.is_enabled();
    let hole = ui.visuals().widgets.style(&response).bg_fill;
    paint_tool(ui.painter(), tool, response.rect.center(), if enabled { TEXT } else { TEXT_FAINT }, hole);
    egui::InnerResponse::new(inner.map(|i| i.inner), response)
}
