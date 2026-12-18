//! System tray icon: recording state at a glance and the main actions in its menu.

use eframe::egui;
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::i18n::tr;

/// What the user picked in the tray.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TrayCommand {
    ToggleStream,
    ToggleRecording,
    TogglePause,
    ToggleReplay,
    SaveReplay,
    Screenshot,
    Show,
    Exit,
}

const ITEMS: [(&str, TrayCommand); 8] = [
    ("stream", TrayCommand::ToggleStream),
    ("record", TrayCommand::ToggleRecording),
    ("pause", TrayCommand::TogglePause),
    ("replay", TrayCommand::ToggleReplay),
    ("save_replay", TrayCommand::SaveReplay),
    ("screenshot", TrayCommand::Screenshot),
    ("show", TrayCommand::Show),
    ("exit", TrayCommand::Exit),
];

/// What the tray shows; it is only updated when this changes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct TrayState {
    pub recording: bool,
    pub paused: bool,
    pub replay: bool,
    /// A stream is running, and whether it is still connecting (or reconnecting) to its server.
    pub streaming: bool,
    pub stream_connecting: bool,
    pub language: crate::i18n::Language,
}

/// Which picture the tray shows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum IconKind {
    Idle,
    Replay,
    Recording,
    /// Streaming (recording or not): the colour icon with a red bar along its bottom.
    Live,
}

impl TrayState {
    fn icon(&self) -> IconKind {
        if self.streaming {
            IconKind::Live
        } else if self.recording {
            IconKind::Recording
        } else if self.replay {
            IconKind::Replay
        } else {
            IconKind::Idle
        }
    }

    fn tooltip(&self) -> &'static str {
        match (self.streaming, self.stream_connecting, self.recording, self.paused, self.replay) {
            (true, true, ..) => tr!("LiVox · Conectando la transmisión…", "LiVox · Connecting the stream…"),
            (true, false, true, true, _) => tr!("LiVox · En directo y en pausa", "LiVox · Live & Paused"),
            (true, false, true, false, _) => tr!("LiVox · En directo y grabando", "LiVox · Live & Recording"),
            (true, false, false, ..) => tr!("LiVox · En directo", "LiVox · Live"),
            (false, _, true, true, _) => tr!("LiVox · En pausa", "LiVox · Paused"),
            (false, _, true, false, _) => tr!("LiVox · Grabando", "LiVox · Recording"),
            (false, _, false, _, true) => tr!("LiVox · Búfer de repetición", "LiVox · Replay Buffer"),
            _ => "LiVox",
        }
    }
}

pub struct Tray {
    icon: TrayIcon,
    stream: MenuItem,
    record: MenuItem,
    pause: MenuItem,
    replay: MenuItem,
    save_replay: MenuItem,
    screenshot: MenuItem,
    show: MenuItem,
    exit: MenuItem,
    idle_icon: Icon,
    recording_icon: Icon,
    replay_icon: Icon,
    live_icon: Icon,
    shown: Option<TrayState>,
}

impl Tray {
    /// Creates the icon; menu clicks and left clicks on the icon go to `on_command`.
    pub fn new(
        ctx: &egui::Context,
        rgba: &[u8],
        size: u32,
        on_command: impl Fn(TrayCommand) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let item = |id: &str| MenuItem::with_id(id, "", true, None);
        let (stream, record, pause, replay, save_replay) = (item("stream"), item("record"), item("pause"), item("replay"), item("save_replay"));
        let (screenshot, show, exit) = (item("screenshot"), item("show"), item("exit"));
        let menu = Menu::new();
        let separators = [PredefinedMenuItem::separator(), PredefinedMenuItem::separator(), PredefinedMenuItem::separator()];
        menu.append_items(&[&stream, &separators[0], &record, &pause, &separators[1], &replay, &save_replay, &screenshot, &separators[2], &show, &exit])
            .map_err(|e| e.to_string())?;

        let recording_icon = Icon::from_rgba(rec_badge(rgba, size), size, size).map_err(|e| e.to_string())?;
        let replay_icon = Icon::from_rgba(translucent(rgba), size, size).map_err(|e| e.to_string())?;
        let idle_icon = Icon::from_rgba(desaturate(rgba), size, size).map_err(|e| e.to_string())?;
        let live_icon = Icon::from_rgba(live_badge(rgba, size), size, size).map_err(|e| e.to_string())?;
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_icon(idle_icon.clone())
            .build()
            .map_err(|e| e.to_string())?;

        let on_command = std::sync::Arc::new(on_command);
        let repaint = ctx.clone();
        let on_menu = on_command.clone();
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: MenuEvent| {
            if let Some((_, command)) = ITEMS.iter().find(|(id, _)| event.id == MenuId::new(id)) {
                on_menu(*command);
                repaint.request_repaint();
            }
        })));
        let repaint = ctx.clone();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                on_command(TrayCommand::Show);
                repaint.request_repaint();
            }
        }));

        Ok(Self { icon, stream, record, pause, replay, save_replay, screenshot, show, exit, idle_icon, recording_icon, replay_icon, live_icon, shown: None })
    }

    /// Updates icon, tooltip and menu texts when the state or the language changed.
    pub fn update(&mut self, state: TrayState) {
        if self.shown == Some(state) {
            return;
        }
        self.shown = Some(state);
        let stream = if state.streaming { tr!("Detener transmisión", "Stop Streaming") } else { tr!("Iniciar transmisión", "Start Streaming") };
        self.stream.set_text(stream);
        let record = if state.recording { tr!("Detener Grabación", "Stop Recording") } else { tr!("Iniciar Grabación", "Start Recording") };
        let pause = if state.paused { tr!("Reanudar Grabación", "Resume Recording") } else { tr!("Pausar Grabación", "Pause Recording") };
        self.record.set_text(record);
        self.pause.set_text(pause);
        self.pause.set_enabled(state.recording);
        let replay = if state.replay {
            tr!("Detener búfer de repetición", "Stop Replay Buffer")
        } else {
            tr!("Iniciar búfer de repetición", "Start Replay Buffer")
        };
        self.replay.set_text(replay);
        self.save_replay.set_text(tr!("Guardar repetición", "Save Replay"));
        self.save_replay.set_enabled(state.replay);
        self.screenshot.set_text(tr!("Hacer captura de pantalla", "Take Screenshot"));
        self.show.set_text(tr!("Mostrar LiVox", "Show LiVox"));
        self.exit.set_text(tr!("Salir", "Exit"));
        let _ = self.icon.set_tooltip(Some(state.tooltip()));
        let icon = match state.icon() {
            IconKind::Live => &self.live_icon,
            IconKind::Recording => &self.recording_icon,
            IconKind::Replay => &self.replay_icon,
            IconKind::Idle => &self.idle_icon,
        };
        let _ = self.icon.set_icon(Some(icon.clone()));
    }
}

/// Grey version of the icon for when nothing is being recorded.
fn desaturate(rgba: &[u8]) -> Vec<u8> {
    rgba.as_chunks::<4>()
        .0
        .iter()
        .flat_map(|&[r, g, b, a]| {
            let l = ((r as u32 * 3 + g as u32 * 6 + b as u32) / 10) as u8;
            [l, l, l, a]
        })
        .collect()
}

/// Semi-transparent colour version of the icon for when only the replay buffer is running.
fn translucent(rgba: &[u8]) -> Vec<u8> {
    rgba.as_chunks::<4>()
        .0
        .iter()
        .flat_map(|&[r, g, b, a]| [r, g, b, a / 2])
        .collect()
}

/// The red of the LIVE and REC indicators, and the dark edge that keeps them apart from the
/// icon's own red lens at 16 px.
const BADGE_RED: [u8; 4] = [0xE3, 0x2B, 0x3A, 0xFF];
const BADGE_EDGE: [u8; 4] = [0x13, 0x14, 0x1A, 0xFF];

/// Draws over `rgba` (`size`×`size`) whatever `shape` gives for a point in 0..1 coordinates,
/// 4×4 supersampled so the edges stay smooth without blurring at 16 and 32 px.
fn paint(rgba: &mut [u8], size: u32, shape: impl Fn(f32, f32) -> Option<[u8; 4]>) {
    const SS: u32 = 4;
    let s = size as f32;
    for y in 0..size {
        for x in 0..size {
            let (mut acc, mut hits) = ([0f32; 3], 0u32);
            for sy in 0..SS {
                for sx in 0..SS {
                    let px = (x as f32 + (sx as f32 + 0.5) / SS as f32) / s;
                    let py = (y as f32 + (sy as f32 + 0.5) / SS as f32) / s;
                    if let Some(c) = shape(px, py) {
                        for i in 0..3 {
                            acc[i] += c[i] as f32;
                        }
                        hits += 1;
                    }
                }
            }
            if hits == 0 {
                continue;
            }
            let at = ((y * size + x) * 4) as usize;
            let Some(px) = rgba.get_mut(at..at + 4) else { continue };
            // Coverage over what is there, in premultiplied alpha.
            let cover = hits as f32 / (SS * SS) as f32;
            let below = px[3] as f32 / 255.0;
            let alpha = cover + below * (1.0 - cover);
            for i in 0..3 {
                let top = acc[i] / hits as f32;
                let mixed = top * cover + px[i] as f32 * below * (1.0 - cover);
                px[i] = (mixed / alpha).round().clamp(0.0, 255.0) as u8;
            }
            px[3] = (alpha * 255.0).round() as u8;
        }
    }
}

/// The colour icon with a red dot in its lower right corner, for while recording.
fn rec_badge(rgba: &[u8], size: u32) -> Vec<u8> {
    let mut out = rgba.to_vec();
    // Radius a quarter of the icon and an edge of 1/16: whole pixels at 16 and 32 px.
    let (centre, radius, edge) = (0.75, 0.25, 1.0 / 16.0);
    paint(&mut out, size, |x, y| {
        let d = ((x - centre).powi(2) + (y - centre).powi(2)).sqrt();
        if d <= radius - edge {
            Some(BADGE_RED)
        } else if d <= radius {
            Some(BADGE_EDGE)
        } else {
            None
        }
    });
    out
}

/// The colour icon with a red bar along its bottom, for while streaming (recording or not): told
/// apart from the REC dot at a glance, and never the grey idle icon.
fn live_badge(rgba: &[u8], size: u32) -> Vec<u8> {
    let mut out = rgba.to_vec();
    // The bottom 5/16 of the icon, rounded like its corners, with a dark edge of 1/16.
    let (top, edge, corner) = (11.0 / 16.0, 1.0 / 16.0, 0.16);
    let inside = |x: f32, y: f32, inset: f32| {
        let (x0, x1, y0, y1) = (inset, 1.0 - inset, top + inset, 1.0 - inset);
        if x < x0 || x > x1 || y < y0 || y > y1 {
            return false;
        }
        // Never more than half the bar's height, or the rounding would not fit.
        let r = (corner - inset).clamp(0.0, (y1 - y0) / 2.0);
        let cx = x.clamp(x0 + r, x1 - r);
        let cy = y.clamp(y0 + r, y1 - r);
        (x - cx).powi(2) + (y - cy).powi(2) <= r * r
    };
    paint(&mut out, size, |x, y| {
        if inside(x, y, edge) {
            Some(BADGE_RED)
        } else if inside(x, y, 0.0) {
            Some(BADGE_EDGE)
        } else {
            None
        }
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(streaming: bool, connecting: bool, recording: bool, paused: bool, replay: bool) -> TrayState {
        TrayState { recording, paused, replay, streaming, stream_connecting: connecting, language: crate::i18n::Language::English }
    }

    #[test]
    fn streaming_shows_the_live_icon_and_says_so() {
        let _language = crate::i18n::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::i18n::set(crate::i18n::Language::English);
        let live = state(true, false, false, false, false);
        assert_eq!(live.icon(), IconKind::Live, "live without recording is not the grey idle icon");
        assert_eq!(live.tooltip(), "LiVox · Live");
        assert_eq!(state(true, false, true, false, false).tooltip(), "LiVox · Live & Recording");
        assert_eq!(state(true, false, true, true, true).tooltip(), "LiVox · Live & Paused");
        assert_eq!(state(true, true, true, false, false).tooltip(), "LiVox · Connecting the stream…");
        assert_eq!(state(true, false, true, false, true).icon(), IconKind::Live);
        // Without a stream, as before.
        assert_eq!(state(false, false, true, false, false).icon(), IconKind::Recording);
        assert_eq!(state(false, false, true, false, false).tooltip(), "LiVox · Recording");
        assert_eq!(state(false, false, false, false, true).icon(), IconKind::Replay);
        assert_eq!(state(false, false, false, false, false).icon(), IconKind::Idle);
        assert_eq!(state(false, false, false, false, false).tooltip(), "LiVox");
        assert!(live != state(false, false, false, false, false), "a stream starting updates the tray");
        crate::i18n::set(crate::i18n::Language::Spanish);
    }

    fn pixel(rgba: &[u8], size: u32, x: u32, y: u32) -> &[u8] {
        let at = ((y * size + x) * 4) as usize;
        &rgba[at..at + 4]
    }

    #[test]
    fn rec_and_live_keep_the_colours_and_add_red_marks_told_apart() {
        for size in [16, 32] {
            let rgba: Vec<u8> = (0..size * size).flat_map(|_| [10, 200, 30, 255]).collect();
            let (rec, live) = (rec_badge(&rgba, size), live_badge(&rgba, size));
            for icon in [&rec, &live] {
                assert_eq!(pixel(icon, size, 0, 0), [10, 200, 30, 255], "the top left is the icon itself ({size} px)");
            }
            // REC: a solid red dot in the lower right, nothing in the lower left.
            assert_eq!(pixel(&rec, size, size * 3 / 4, size * 3 / 4), BADGE_RED, "{size} px");
            assert_eq!(pixel(&rec, size, 1, size - 2), [10, 200, 30, 255], "{size} px");
            // LIVE: a red bar across the whole bottom.
            assert_eq!(pixel(&live, size, size / 4, size * 7 / 8), BADGE_RED, "{size} px");
            assert_eq!(pixel(&live, size, size * 3 / 4, size * 7 / 8), BADGE_RED, "{size} px");
            assert_eq!(pixel(&live, size, size / 2, size / 2), [10, 200, 30, 255], "{size} px");
        }
    }

    #[test]
    fn badges_keep_a_transparent_corner_see_through_only_where_not_painted() {
        let size = 32;
        let clear = vec![0u8; (size * size * 4) as usize];
        let live = live_badge(&clear, size);
        assert_eq!(pixel(&live, size, size / 2, size / 4)[3], 0, "above the bar stays transparent");
        assert_eq!(pixel(&live, size, size / 2, size - 3), BADGE_RED);
    }

    #[test]
    fn idle_icon_is_grey_with_the_same_alpha() {
        assert_eq!(desaturate(&[255, 0, 0, 200, 10, 10, 10, 0]), [76, 76, 76, 200, 10, 10, 10, 0]);
    }

    #[test]
    fn replay_icon_keeps_color_with_half_alpha() {
        assert_eq!(translucent(&[255, 0, 0, 200, 10, 20, 30, 0]), [255, 0, 0, 100, 10, 20, 30, 0]);
    }
}
