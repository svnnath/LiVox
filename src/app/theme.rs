//! The themes (Settings › General), the egui visuals and the small painted parts every dock and
//! dialog shares. Surfaces layered by luminance and split by 1 px hairlines; the theme's primary
//! color for the main action, selection, focus and what is on; red only for what is going out
//! (LIVE, REC), clipping, mute and errors, amber for waiting, green for healthy, in every theme.

use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::config::Theme;
use eframe::egui::{self, Align, Button, Color32, CornerRadius, FontId, Layout, Margin, Rect, RichText, Sense, Stroke, Vec2, pos2, vec2};

/// The colors of one theme (Settings › General). Each role keeps the meaning the old constants
/// had; `pal()` is the one in use.
#[derive(Clone, Copy, Debug)]
pub(super) struct Palette {
    pub dark: bool,
    // ------------------------------------------------------------ surfaces, darkest first (dark)
    /// Behind the preview's canvas and between the docks.
    pub void: Color32,
    /// Menu bar, status bar, text fields, boxes inside a window.
    pub base: Color32,
    /// The docks' and dialogs' body.
    pub surface: Color32,
    /// Dock headers, buttons, the preview's info strip.
    pub raised: Color32,
    /// Hover, and raised controls.
    pub overlay: Color32,
    /// Behind the selected row (Scenes, Sources, the Settings page).
    pub selected: Color32,
    /// Every 1 px line.
    pub hairline: Color32,
    /// Lines under the pointer, the meter's reference marks, the Settings sidebar's edge.
    pub hairline_strong: Color32,
    // ------------------------------------------------------------ text
    pub text: Color32,
    pub text_secondary: Color32,
    /// Scales, disabled controls; never for text that must be read.
    pub text_faint: Color32,
    // ------------------------------------------------------------ the main action
    /// Start Streaming, OK.
    pub primary_fill: Color32,
    pub primary_hover: Color32,
    pub primary_pressed: Color32,
    /// Text on the primary fill: white, or the theme's dark ink where white would not reach 4.5:1.
    pub on_fill: Color32,
    // ------------------------------------------------------------ selection, focus, what is on
    /// The selected row's bar, the sliders, the selected layer, focus.
    pub accent: Color32,
    /// Small accent text and badges (FX, MON, the encoder), links.
    pub accent_bright: Color32,
    /// Selected text and the selected entry of a list in a drop-down.
    pub accent_wash: Color32,
    // ------------------------------------------------------------ meaning, the same in every theme
    /// LIVE and REC fills, the preview's edge while going out (white text on them).
    pub tally_red: Color32,
    pub tally_red_hover: Color32,
    pub tally_red_pressed: Color32,
    /// Red text and dots on the surfaces; the meter's clipping zone.
    pub red: Color32,
    /// Behind the mute button while muted, error notes, the meter's dimmed clipping zone.
    pub red_wash: Color32,
    pub amber: Color32,
    pub amber_wash: Color32,
    /// The meter's safe zone and a healthy connection.
    pub green: Color32,
    pub green_dim: Color32,
}

const fn rgb(hex: u32) -> Color32 {
    Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

/// `a` moved toward `b` by `t` (0 to 1).
fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(m(a.r(), b.r()), m(a.g(), b.g()), m(a.b(), b.b()))
}

/// WCAG 2 contrast ratio of two opaque colors.
pub(super) fn contrast(a: Color32, b: Color32) -> f32 {
    let lum = |c: Color32| {
        let lin = |v: u8| {
            let v = v as f32 / 255.0;
            if v <= 0.040_45 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * lin(c.r()) + 0.7152 * lin(c.g()) + 0.0722 * lin(c.b())
    };
    let (x, y) = (lum(a), lum(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}

/// The owner's tokens for one theme; the rest of a `Palette` is worked out from them.
struct Tokens {
    dark: bool,
    background: u32,
    surface: u32,
    surface_secondary: u32,
    surface_hover: u32,
    border: u32,
    border_active: u32,
    primary: u32,
    primary_hover: u32,
    /// Accent text and links: a lighter tint on dark themes, a deeper one on light.
    accent_text: u32,
    /// The selected row and selected text; `None` blends the primary into the surface.
    wash: Option<u32>,
    text: u32,
    text_secondary: u32,
    text_muted: u32,
}

const MODERN_DARK: Tokens = Tokens {
    dark: true,
    background: 0x101010,
    surface: 0x202020,
    surface_secondary: 0x303030,
    surface_hover: 0x383838,
    border: 0x383838,
    border_active: 0x505050,
    primary: 0x2861FF,
    primary_hover: 0x3865E4,
    accent_text: 0x7895FF,
    wash: None,
    text: 0xF0F0F0,
    text_secondary: 0xC0C0C0,
    text_muted: 0x909090,
};

const MODERN_LIGHT: Tokens = Tokens {
    dark: false,
    background: 0xF2F3F7,
    surface: 0xFFFFFF,
    surface_secondary: 0xF9FAFC,
    surface_hover: 0xF0F2F7,
    border: 0xDDE1EA,
    border_active: 0xC5CCDA,
    primary: 0x2861FF,
    primary_hover: 0x3865E4,
    accent_text: 0x3865E4,
    wash: Some(0xDCE6FF),
    text: 0x171923,
    text_secondary: 0x555B6B,
    text_muted: 0x858B99,
};

const VICE_CITY: Tokens = Tokens {
    dark: true,
    background: 0x181828,
    surface: 0x181838,
    surface_secondary: 0x282838,
    surface_hover: 0x383848,
    border: 0x383848,
    border_active: 0x585868,
    primary: 0xF888E8,
    primary_hover: 0xF878E8,
    accent_text: 0xFFB0F0,
    wash: None,
    text: 0xF8F8F8,
    text_secondary: 0xC8C8D0,
    text_muted: 0x888898,
};

const VICE_CITY_LIGHT: Tokens = Tokens {
    dark: false,
    background: 0xF5F5FA,
    surface: 0xFFFFFF,
    surface_secondary: 0xF9F8FD,
    surface_hover: 0xEEEEF5,
    border: 0xE4E4EF,
    border_active: 0xCFC9E5,
    primary: 0xF878E8,
    primary_hover: 0xEA62D8,
    // The pinks are too light for text on white; the theme's deeper violet reads.
    accent_text: 0x8850D9,
    wash: None,
    text: 0x19192B,
    text_secondary: 0x626276,
    text_muted: 0x9999AA,
};

fn palette_of(t: &Tokens) -> Palette {
    let surface = rgb(t.surface);
    let primary = rgb(t.primary);
    let dark_ink = if t.dark { rgb(t.background) } else { rgb(t.text) };
    let on_fill = if contrast(Color32::WHITE, primary) >= 4.5 { Color32::WHITE } else { dark_ink };
    // Status colors: today's on dark surfaces, deeper shades that read on white.
    let (red, amber, green) = if t.dark { (rgb(0xF2707A), rgb(0xE5B021), rgb(0x43B581)) } else { (rgb(0xC62F3B), rgb(0x946200), rgb(0x1A7F52)) };
    let wash = |c: Color32, dark: f32, light: f32| mix(surface, c, if t.dark { dark } else { light });
    Palette {
        dark: t.dark,
        void: rgb(t.background),
        base: rgb(t.background),
        surface,
        raised: rgb(t.surface_secondary),
        overlay: rgb(t.surface_hover),
        selected: t.wash.map_or_else(|| wash(primary, 0.18, 0.14), rgb),
        hairline: rgb(t.border),
        hairline_strong: rgb(t.border_active),
        text: rgb(t.text),
        text_secondary: rgb(t.text_secondary),
        text_faint: rgb(t.text_muted),
        primary_fill: primary,
        primary_hover: rgb(t.primary_hover),
        primary_pressed: mix(primary, Color32::BLACK, 0.18),
        on_fill,
        accent: primary,
        accent_bright: rgb(t.accent_text),
        accent_wash: t.wash.map_or_else(|| wash(primary, 0.30, 0.22), rgb),
        tally_red: rgb(0xC93B46),
        tally_red_hover: rgb(0xDA4A55),
        tally_red_pressed: rgb(0xA82E38),
        red,
        red_wash: wash(red, 0.22, 0.12),
        amber,
        amber_wash: wash(amber, 0.20, 0.14),
        green,
        green_dim: wash(green, 0.25, 0.16),
    }
}

/// The palette of `theme`.
pub(super) fn palette(theme: Theme) -> Palette {
    palette_of(match theme {
        Theme::ModernDark => &MODERN_DARK,
        Theme::ModernLight => &MODERN_LIGHT,
        Theme::ViceCity => &VICE_CITY,
        Theme::ViceCityLight => &VICE_CITY_LIGHT,
    })
}

static PALETTES: LazyLock<[Palette; 4]> = LazyLock::new(|| Theme::ALL.map(palette));
static CURRENT: AtomicUsize = AtomicUsize::new(0);

/// The palette in use: the theme last given to `apply_theme`.
pub(super) fn pal() -> &'static Palette {
    &PALETTES[CURRENT.load(Ordering::Relaxed)]
}

/// Shadows of windows and menus: soft, so they do not blacken the charcoal around them.
fn window_shadow(p: &Palette) -> egui::Shadow {
    egui::Shadow { offset: [0, 4], blur: 14, spread: 0, color: Color32::from_black_alpha(if p.dark { 80 } else { 28 }) }
}
fn popup_shadow(p: &Palette) -> egui::Shadow {
    egui::Shadow { offset: [0, 2], blur: 8, spread: 0, color: Color32::from_black_alpha(if p.dark { 70 } else { 24 }) }
}

/// Width of the bar that marks the selected row.
const INDICATOR: f32 = 3.0;

/// egui's colors for `p`.
fn visuals(p: &Palette) -> egui::Visuals {
    let mut v = if p.dark { egui::Visuals::dark() } else { egui::Visuals::light() };
    v.panel_fill = p.surface;
    v.window_fill = p.surface;
    v.window_stroke = Stroke::new(1.0, p.hairline);
    v.window_corner_radius = CornerRadius::same(6);
    v.menu_corner_radius = CornerRadius::same(4);
    v.window_shadow = window_shadow(p);
    v.popup_shadow = popup_shadow(p);
    v.extreme_bg_color = p.base;
    v.text_edit_bg_color = Some(p.base);
    v.faint_bg_color = p.raised;
    v.selection.bg_fill = p.accent_wash;
    v.selection.stroke = Stroke::new(1.0, p.text);
    v.text_cursor.stroke = Stroke::new(2.0, p.accent);
    v.hyperlink_color = p.accent_bright;
    v.warn_fg_color = p.amber;
    v.error_fg_color = p.red;
    v.widgets.noninteractive.bg_fill = p.surface;
    v.widgets.noninteractive.weak_bg_fill = p.surface;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.hairline);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.text);
    for (w, fill, stroke) in [
        (&mut v.widgets.inactive, p.raised, p.hairline),
        (&mut v.widgets.hovered, p.overlay, p.hairline_strong),
        (&mut v.widgets.active, p.base, p.accent),
        (&mut v.widgets.open, p.overlay, p.accent),
    ] {
        w.bg_fill = fill;
        w.weak_bg_fill = fill;
        w.bg_stroke = Stroke::new(1.0, stroke);
        w.corner_radius = CornerRadius::same(4);
        w.fg_stroke = Stroke::new(1.0, p.text);
        w.expansion = 0.0;
    }
    v
}

/// Makes `theme` the palette in use and gives egui its colors.
pub(super) fn apply_theme(ctx: &egui::Context, theme: Theme) {
    let index = Theme::ALL.iter().position(|&t| t == theme).unwrap_or_default();
    CURRENT.store(index, Ordering::Relaxed);
    let p = pal();
    let v = visuals(p);
    let preference = if p.dark { egui::Theme::Dark } else { egui::Theme::Light };
    ctx.set_theme(preference);
    ctx.set_visuals_of(preference, v);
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
}

/// The frame of every modal (Settings, profiles, questions, the update).
pub(super) fn dialog_frame(margin: i8) -> egui::Frame {
    egui::Frame::new()
        .fill(pal().surface)
        .stroke(Stroke::new(1.0, pal().hairline))
        .corner_radius(6)
        .inner_margin(margin)
        .shadow(window_shadow(pal()))
}

/// A box inside a window or dialog (a stream target, a font preview): no fill of its own over
/// the surface, only its hairline, so that no card sits in a card.
pub(super) fn inset_frame() -> egui::Frame {
    egui::Frame::new().fill(pal().base).stroke(Stroke::new(1.0, pal().hairline)).corner_radius(4).inner_margin(6)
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
            Tone::Primary => ([pal().primary_fill, pal().primary_hover, pal().primary_pressed], pal().on_fill),
            Tone::Live => ([pal().tally_red, pal().tally_red_hover, pal().tally_red_pressed], pal().on_fill),
            Tone::Quiet => ([Color32::TRANSPARENT, pal().raised, pal().base], pal().text_secondary),
        };
        for (w, fill) in [(&mut w.inactive, fills[0]), (&mut w.hovered, fills[1]), (&mut w.active, fills[2])] {
            w.bg_fill = fill;
            w.weak_bg_fill = fill;
            w.fg_stroke = Stroke::new(1.0, if tone == Tone::Quiet && fill != fills[0] { pal().text } else { text });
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
        let response = egui::Frame::new().fill(pal().surface).corner_radius(4).show(ui, |ui| {
            ui.set_min_size(size);
            ui.set_max_width(size.x);
            let header = egui::Frame::new().fill(pal().raised).corner_radius(CornerRadius { nw: 4, ne: 4, sw: 0, se: 0 }).inner_margin(Margin::symmetric(8, 4)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(title).strong().color(pal().text_secondary));
            });
            let line = header.response.rect;
            ui.painter().hline(line.x_range(), line.bottom() - 0.5, Stroke::new(1.0, pal().hairline));
            egui::Frame::new().inner_margin(Margin::same(6)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_height(ui.available_height());
                content(ui);
            });
        });
        // Drawn over the box rather than as its stroke, which would make it wider than `size`.
        ui.painter().rect_stroke(response.response.rect, 4, Stroke::new(1.0, pal().hairline), egui::StrokeKind::Inside);
    });
}

/// The fill behind a row and, when it is the chosen one, the accent bar on its left edge.
pub(super) fn paint_row(ui: &egui::Ui, rect: Rect, selected: bool, hovered: bool) {
    let painter = ui.painter();
    if selected {
        painter.rect_filled(rect, 2, pal().selected);
        painter.rect_filled(Rect::from_min_size(rect.min, vec2(INDICATOR, rect.height())), CornerRadius { nw: 2, sw: 2, ne: 0, se: 0 }, pal().accent);
    } else if hovered {
        painter.rect_filled(rect, 2, pal().raised);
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
    let response = ui.label(RichText::new(title).strong().color(pal().text));
    let y = response.rect.bottom() + 3.0;
    ui.painter().hline(response.rect.left()..=ui.max_rect().right(), y, Stroke::new(1.0, pal().hairline));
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
        Tally::Standby => (pal().raised, pal().text_secondary),
        Tally::Live | Tally::Rec => (pal().tally_red, pal().on_fill),
        Tally::Paused | Tally::Waiting => (pal().amber_wash, pal().amber),
    };
    let galley = painter.layout_no_wrap(text.to_owned(), font, ink);
    let mark = 10.0;
    let size = vec2(8.0 + mark + 6.0 + galley.size().x + 9.0, 18.0);
    let rect = Rect::from_min_size(pos2(right - size.x, y - size.y / 2.0), size);
    painter.rect_filled(rect, 9, fill);
    if tally == Tally::Standby {
        painter.rect_stroke(rect, 9, Stroke::new(1.0, pal().hairline), egui::StrokeKind::Inside);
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
    paint_tool(ui.painter(), tool, response.rect.center(), if enabled { pal().text } else { pal().text_faint }, hole);
    response
}

/// A toolbar button with a drawn icon that opens a menu.
pub(super) fn tool_menu<R>(ui: &mut egui::Ui, tool: Tool, content: impl FnOnce(&mut egui::Ui) -> R) -> egui::InnerResponse<Option<R>> {
    let (response, inner) = egui::containers::menu::MenuButton::from_button(Button::new("").min_size(TOOL_SIZE)).ui(ui, content);
    let enabled = ui.is_enabled();
    let hole = ui.visuals().widgets.style(&response).bg_fill;
    paint_tool(ui.painter(), tool, response.rect.center(), if enabled { pal().text } else { pal().text_faint }, hole);
    egui::InnerResponse::new(inner.map(|i| i.inner), response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_theme_keeps_text_buttons_and_status_colors_readable() {
        let mut low = Vec::new();
        for theme in Theme::ALL {
            let p = palette(theme);
            let name = theme.name();
            assert!(contrast(p.on_fill, p.primary_fill) >= 4.5, "{name}: text on the main button");
            assert!(contrast(Color32::WHITE, p.tally_red) >= 4.5, "{name}: LIVE / REC");
            for (role, color) in [("text", p.text), ("secondary text", p.text_secondary), ("accent text", p.accent_bright), ("red", p.red), ("amber", p.amber), ("green", p.green)] {
                for (under, back) in [("surface", p.surface), ("base", p.base), ("raised", p.raised)] {
                    let ratio = contrast(color, back);
                    if ratio < 4.5 {
                        low.push(format!("{name}: {role} on {under} is {ratio:.2}:1"));
                    }
                }
            }
            assert!(contrast(p.text, p.selected) >= 4.5, "{name}: the selected row's text");
            assert!(contrast(p.text, p.accent_wash) >= 4.5, "{name}: selected text");
        }
        assert!(low.is_empty(), "{low:#?}");
    }

    #[test]
    fn the_themes_use_the_owners_colors() {
        let vice = palette(Theme::ViceCity);
        assert_eq!((vice.void, vice.surface, vice.primary_fill, vice.text), (rgb(0x181828), rgb(0x181838), rgb(0xF888E8), rgb(0xF8F8F8)));
        assert_eq!(vice.on_fill, rgb(0x181828), "white on the pink is about 2:1");
        let modern = palette(Theme::ModernDark);
        assert_eq!((modern.void, modern.surface, modern.primary_fill, modern.on_fill), (rgb(0x101010), rgb(0x202020), rgb(0x2861FF), Color32::WHITE));
        let light = palette(Theme::ModernLight);
        assert!(!light.dark && light.selected == rgb(0xDCE6FF) && light.hairline == rgb(0xDDE1EA));
        assert!(!palette(Theme::ViceCityLight).dark);
    }

    #[test]
    fn light_themes_get_egui_s_light_visuals() {
        // Through `visuals`, not `apply_theme`: other tests read the palette in use meanwhile.
        let light = visuals(&palette(Theme::ModernLight));
        assert!(!light.dark_mode);
        assert_eq!((light.panel_fill, light.extreme_bg_color), (rgb(0xFFFFFF), rgb(0xF2F3F7)));
        let dark = visuals(&palette(Theme::ViceCity));
        assert!(dark.dark_mode);
        assert_eq!(dark.panel_fill, rgb(0x181838));
    }
}
