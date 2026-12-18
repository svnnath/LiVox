//! Global hotkeys through RegisterHotKey (the global-hotkey crate), and a key alone for
//! push-to-talk (Ctrl, Alt, Shift or Caps Lock) through raw input, which RegisterHotKey cannot take.

use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};

use eframe::egui::Key;
use global_hotkey::hotkey::{self, Code, HotKey};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VIRTUAL_KEY, VK_CAPITAL, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_RCONTROL, VK_RMENU, VK_RSHIFT,
};
use windows::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT, RIDEV_INPUTSINK, RIDEV_REMOVE, RIM_TYPEKEYBOARD,
    RegisterRawInputDevices,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE, KillTimer, MSG, PostMessageW,
    RI_KEY_BREAK, RI_KEY_E0, RI_KEY_E1, SetTimer, WINDOW_EX_STYLE, WINDOW_STYLE, WM_INPUT, WM_QUIT, WM_TIMER,
};
use windows::core::w;

use crate::hotkeys::Binding;

/// Whether `key` can be part of a global hotkey.
pub fn supports(key: Key) -> bool {
    code(key).is_some()
}

/// Whether `key` can be a hotkey by itself, for push-to-talk: Ctrl, Alt and Shift on either side,
/// and Caps Lock, which type nothing when held.
pub fn alone(key: Key) -> bool {
    lone_key(key).is_some()
}

/// Whether a key other than Ctrl, Alt, Shift, Windows and Caps Lock is down now, as Windows
/// says: the window may never be told of a key (Ctrl+V with nothing it can paste, a key another
/// application's hotkey takes, numpad * with Ctrl), and a modifier let go before it is no key
/// alone.
pub fn other_key_down() -> bool {
    // Below 0x08 are the mouse buttons. Left out too: the input mode keys of Japanese and Korean
    // keyboards (0x15 to 0x1F but Escape, 0xF0 to 0xF5) and the IME's VK_PROCESSKEY (0xE5),
    // which can stay down for Windows, VK_PACKET (0xE7, typed text) and the gamepad (0xC3 to 0xDA).
    (0x08..=0xFE)
        .filter(|vk| !matches!(vk, 0x10..=0x12 | 0x14 | 0x15..=0x1A | 0x1C..=0x1F | 0x5B | 0x5C | 0xA0..=0xA5 | 0xC3..=0xDA | 0xE5 | 0xE7 | 0xF0..=0xF5))
        .any(|vk| unsafe { GetAsyncKeyState(vk) } < 0)
}

/// A key watched alone, as raw input and Windows name it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct LoneKey {
    scan_code: u16,
    /// Whether raw input sends it with the E0 flag: the right-hand Ctrl and Alt.
    e0: bool,
    /// The key's own code, to ask Windows whether it is down.
    virtual_key: VIRTUAL_KEY,
}

const CTRL: u16 = 0x1D;
const ALT: u16 = 0x38;

fn lone_key(key: Key) -> Option<LoneKey> {
    let (scan_code, e0, virtual_key) = match key {
        Key::ControlLeft => (CTRL, false, VK_LCONTROL),
        Key::ControlRight => (CTRL, true, VK_RCONTROL),
        Key::AltLeft => (ALT, false, VK_LMENU),
        Key::AltRight => (ALT, true, VK_RMENU),
        Key::ShiftLeft => (0x2A, false, VK_LSHIFT),
        Key::ShiftRight => (0x36, false, VK_RSHIFT),
        Key::CapsLock => (0x3A, false, VK_CAPITAL),
        _ => return None,
    };
    Some(LoneKey { scan_code, e0, virtual_key })
}

/// The key of a hotkey that is a key alone ("ControlLeft").
fn lone_key_of(text: &str) -> Option<LoneKey> {
    lone_key(Key::from_name(text)?)
}

/// How long a left Ctrl press waits for the right Alt of AltGr, in milliseconds. Some keyboards
/// (and remote desktops) send AltGr as a left Ctrl and a right Alt; a program with a keyboard hook
/// (Discord, AutoHotkey) can hold the right Alt back a little. Windows' timer makes it 31-47 ms.
const ALTGR_WAIT_MS: u32 = 30;

/// Turns raw key events into presses and releases of the keys watched alone.
struct LoneKeys {
    /// Each key watched and its binding index.
    keys: Vec<(LoneKey, usize)>,
    held: Vec<bool>,
    /// Whether Windows has said a held key is down: some layouts (Korean) give Right Alt and Right
    /// Ctrl other key codes, and then only raw input tells when they are let go.
    seen_down: Vec<bool>,
    /// The time of a left Ctrl press waiting to know whether it is AltGr's.
    waiting: Option<u32>,
    /// The time of the last left Ctrl press passed on once the wait was over, in case AltGr's
    /// right Alt still comes.
    passed: Option<u32>,
    /// Whether the last left Ctrl press was AltGr's: its release is AltGr's too.
    altgr_ctrl: bool,
}

impl LoneKeys {
    fn new(keys: Vec<(LoneKey, usize)>) -> Self {
        let held = vec![false; keys.len()];
        Self { keys, seen_down: held.clone(), held, waiting: None, passed: None, altgr_ctrl: false }
    }

    /// The presses (`true`) and releases to pass on, as binding indexes, for a key event. A held
    /// key repeats its press, which does not count. Pause sends a left Ctrl with the E1 flag, and
    /// the grey arrows and editing keys a Shift with E0 (with Num Lock on, or Shift held): neither
    /// is the key. A watched left Ctrl press waits for the next event, or for `wait_over`: if that
    /// is a right Alt press within `ALTGR_WAIT_MS` of it, both are AltGr, and the left Ctrl is
    /// dropped (or taken back, if the wait was over), with its release. Other releases never wait,
    /// so nothing can leave a key held that was let go.
    fn event(&mut self, scan_code: u16, flags: u16, time: u32) -> Vec<(usize, bool)> {
        let flags = u32::from(flags);
        let e0 = flags & RI_KEY_E0 != 0;
        let down = flags & RI_KEY_BREAK == 0;
        let altgr = |ctrl_time: u32| scan_code == ALT && e0 && down && (0..=ALTGR_WAIT_MS as i32).contains(&(time.wrapping_sub(ctrl_time) as i32));
        let mut out = Vec::new();
        if let Some(ctrl_time) = self.waiting.take() {
            if altgr(ctrl_time) {
                self.altgr_ctrl = true;
            } else {
                out.extend(self.change(CTRL, false, true));
            }
        } else if let Some(ctrl_time) = self.passed.take()
            && altgr(ctrl_time)
        {
            self.altgr_ctrl = true;
            out.extend(self.change(CTRL, false, false));
        }
        if flags & RI_KEY_E1 != 0 {
            return out;
        }
        if scan_code == CTRL
            && !e0
            && let Some(watched) = self.watched(CTRL, false)
        {
            if down {
                if !self.held[watched] {
                    self.altgr_ctrl = false;
                    self.waiting = Some(time);
                }
            } else if !std::mem::take(&mut self.altgr_ctrl) {
                out.extend(self.change(CTRL, false, false));
            }
            return out;
        }
        out.extend(self.change(scan_code, e0, down));
        out
    }

    /// Whether a left Ctrl press waits for `wait_over`.
    fn is_waiting(&self) -> bool {
        self.waiting.is_some()
    }

    /// No right Alt came after the left Ctrl press in time: it was pressed by hand.
    fn wait_over(&mut self) -> Option<(usize, bool)> {
        let time = self.waiting.take()?;
        let change = self.change(CTRL, false, true)?;
        self.passed = Some(time);
        Some(change)
    }

    fn watched(&self, scan_code: u16, e0: bool) -> Option<usize> {
        self.keys.iter().position(|&(key, _)| key.scan_code == scan_code && key.e0 == e0)
    }

    /// The binding index and whether it went down, if the key is watched and this changes it.
    fn change(&mut self, scan_code: u16, e0: bool, down: bool) -> Option<(usize, bool)> {
        let watched = self.watched(scan_code, e0)?;
        if self.held[watched] == down {
            return None;
        }
        self.held[watched] = down;
        self.seen_down[watched] = false;
        Some((self.keys[watched].1, down))
    }

    fn any_held(&self) -> bool {
        self.held.contains(&true)
    }

    /// The binding indexes of held keys that `is_down` says are up although no release came: one
    /// let go on another desktop (a UAC prompt, Ctrl+Alt+Del) never reaches raw input. Only keys
    /// `is_down` has seen down since they were pressed.
    fn missed_releases(&mut self, is_down: impl Fn(LoneKey) -> bool) -> Vec<usize> {
        let mut released = Vec::new();
        for i in 0..self.keys.len() {
            let (key, index) = self.keys[i];
            if !self.held[i] {
                continue;
            }
            if is_down(key) {
                self.seen_down[i] = true;
            } else if self.seen_down[i] {
                self.held[i] = false;
                self.seen_down[i] = false;
                released.push(index);
            }
        }
        released
    }
}

/// Whether Windows says the key is down now.
fn key_is_down(key: LoneKey) -> bool {
    // The top bit is set while the key is down.
    let state = unsafe { GetAsyncKeyState(i32::from(key.virtual_key.0)) };
    state < 0
}

/// How often a held key is checked, in case its release never comes (as global-hotkey does).
const HELD_CHECK_MS: u32 = 50;
/// The listener's timers: the held check, and the AltGr wait.
const HELD_TIMER: usize = 1;
const ALTGR_TIMER: usize = 2;

/// Watches keys alone: Windows sends this thread every key going down or up (raw input, with no
/// hook), only while one is set. Nothing is polled, except a held key every 50 ms until it is let
/// go. Dropping it stops the thread.
struct LoneListener {
    window: isize,
    thread: Option<JoinHandle<()>>,
}

impl LoneListener {
    fn start(keys: Vec<(LoneKey, usize)>, on_key: Arc<dyn Fn(usize, bool) + Send + Sync>) -> Result<Self, String> {
        let (ready, started) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("hotkeys-alone".into())
            .spawn(move || {
                // A message-only window: never shown, it only receives the keyboard's raw input.
                let window = match unsafe { CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), None, WINDOW_STYLE(0), 0, 0, 0, 0, Some(HWND_MESSAGE), None, None, None) } {
                    Ok(window) => window,
                    Err(e) => return drop(ready.send(Err(e.to_string()))),
                };
                // Generic desktop page, keyboard; also while another window has the focus. There is
                // one keyboard registration per process, so this replaces winit's: eframe uses only
                // winit's mouse device events (check that again when updating eframe or winit).
                let keyboard = RAWINPUTDEVICE { usUsagePage: 1, usUsage: 6, dwFlags: RIDEV_INPUTSINK, hwndTarget: window };
                if let Err(e) = unsafe { RegisterRawInputDevices(&[keyboard], size_of::<RAWINPUTDEVICE>() as u32) } {
                    let _ = unsafe { DestroyWindow(window) };
                    return drop(ready.send(Err(e.to_string())));
                }
                let _ = ready.send(Ok(window.0 as isize));
                let mut keys = LoneKeys::new(keys);
                let mut message = MSG::default();
                while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
                    let (was_held, was_waiting) = (keys.any_held(), keys.is_waiting());
                    if message.message == WM_INPUT
                        && let Some((scan_code, flags)) = read_key(message.lParam)
                    {
                        for (index, down) in keys.event(scan_code, flags, message.time) {
                            on_key(index, down);
                        }
                    } else if message.message == WM_TIMER && message.wParam.0 == ALTGR_TIMER {
                        if let Some((index, down)) = keys.wait_over() {
                            on_key(index, down);
                        }
                    } else if message.message == WM_TIMER && message.wParam.0 == HELD_TIMER {
                        for index in keys.missed_releases(key_is_down) {
                            on_key(index, false);
                        }
                    }
                    // A timer of its own for the AltGr wait, started again for each left Ctrl.
                    if keys.is_waiting() {
                        if message.message == WM_INPUT {
                            let _ = unsafe { SetTimer(Some(window), ALTGR_TIMER, ALTGR_WAIT_MS, None) };
                        }
                    } else if was_waiting {
                        let _ = unsafe { KillTimer(Some(window), ALTGR_TIMER) };
                    }
                    match (was_held, keys.any_held()) {
                        (false, true) => drop(unsafe { SetTimer(Some(window), HELD_TIMER, HELD_CHECK_MS, None) }),
                        (true, false) => drop(unsafe { KillTimer(Some(window), HELD_TIMER) }),
                        _ => {}
                    }
                    // The window's own procedure frees the input's data.
                    unsafe { DispatchMessageW(&message) };
                }
                let remove = RAWINPUTDEVICE { usUsagePage: 1, usUsage: 6, dwFlags: RIDEV_REMOVE, hwndTarget: HWND::default() };
                let _ = unsafe { RegisterRawInputDevices(&[remove], size_of::<RAWINPUTDEVICE>() as u32) };
                let _ = unsafe { DestroyWindow(window) };
            })
            .map_err(|e| e.to_string())?;
        match started.recv() {
            Ok(Ok(window)) => Ok(Self { window, thread: Some(thread) }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err("the key listener ended".into()),
        }
    }
}

impl Drop for LoneListener {
    fn drop(&mut self) {
        // Wait for the thread only if it was told to stop; otherwise it is left to itself.
        let told = unsafe { PostMessageW(Some(HWND(self.window as _)), WM_QUIT, WPARAM(0), LPARAM(0)) }.is_ok();
        if let Some(thread) = self.thread.take()
            && told
        {
            let _ = thread.join();
        }
    }
}

/// The scan code and flags of a keyboard's raw input, or `None` for any other device.
fn read_key(input: LPARAM) -> Option<(u16, u16)> {
    let mut data = RAWINPUT::default();
    let mut size = size_of::<RAWINPUT>() as u32;
    let read = unsafe {
        GetRawInputData(HRAWINPUT(input.0 as _), RID_INPUT, Some(&mut data as *mut RAWINPUT as _), &mut size, size_of::<RAWINPUTHEADER>() as u32)
    };
    if read == u32::MAX || data.header.dwType != RIM_TYPEKEYBOARD.0 {
        return None;
    }
    let keyboard = unsafe { data.data.keyboard };
    Some((keyboard.MakeCode, keyboard.Flags))
}

/// Parses "Ctrl+Alt+R" into a hotkey that can be registered.
fn parse(text: &str) -> Option<HotKey> {
    let mut parts: Vec<&str> = text.split('+').collect();
    let key = Key::from_name(parts.pop()?)?;
    let mut mods = hotkey::Modifiers::empty();
    for part in parts {
        mods |= match part {
            "Ctrl" => hotkey::Modifiers::CONTROL,
            "Alt" => hotkey::Modifiers::ALT,
            "Shift" => hotkey::Modifiers::SHIFT,
            _ => return None,
        };
    }
    Some(HotKey::new((!mods.is_empty()).then_some(mods), code(key)?))
}

fn code(key: Key) -> Option<Code> {
    // Named differently in egui and in keyboard-types.
    let renamed = match key {
        Key::ArrowUp => Some(Code::ArrowUp),
        Key::ArrowDown => Some(Code::ArrowDown),
        Key::ArrowLeft => Some(Code::ArrowLeft),
        Key::ArrowRight => Some(Code::ArrowRight),
        Key::Equals => Some(Code::Equal),
        Key::OpenBracket => Some(Code::BracketLeft),
        Key::CloseBracket => Some(Code::BracketRight),
        Key::Backtick => Some(Code::Backquote),
        _ => None,
    };
    if renamed.is_some() {
        return renamed;
    }
    let name = key.name();
    let code = match name.as_bytes() {
        [c] if c.is_ascii_uppercase() => format!("Key{name}"),
        [c] if c.is_ascii_digit() => format!("Digit{name}"),
        _ => name.to_owned(),
    };
    code.parse().ok()
}

pub struct GlobalHotkeys {
    manager: GlobalHotKeyManager,
    /// Registered hotkeys and the index of their binding, shared with the event handler.
    bound: Arc<Mutex<Vec<(HotKey, usize)>>>,
    on_key: Arc<dyn Fn(usize, bool) + Send + Sync>,
    /// Watches the keys bound alone, while there are any.
    lone: Option<LoneListener>,
}

impl GlobalHotkeys {
    /// Starts listening; `on_key` gets the index (in the last `bind`) of a hotkey and whether it
    /// was pressed (`true`) or let go. Letting go is noticed by checking the key every 50 ms,
    /// only while it is held.
    pub fn new(on_key: impl Fn(usize, bool) + Send + Sync + 'static) -> Result<Self, String> {
        let manager = GlobalHotKeyManager::new().map_err(|e| e.to_string())?;
        let bound: Arc<Mutex<Vec<(HotKey, usize)>>> = Arc::default();
        let handler_bound = bound.clone();
        let on_key: Arc<dyn Fn(usize, bool) + Send + Sync> = Arc::new(on_key);
        let handler_on_key = on_key.clone();
        GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
            let index = handler_bound.lock().unwrap().iter().find(|(hotkey, _)| hotkey.id() == event.id).map(|(_, i)| *i);
            if let Some(index) = index {
                handler_on_key(index, event.state == HotKeyState::Pressed);
            }
        }));
        Ok(Self { manager, bound, on_key, lone: None })
    }

    /// Replaces the registered hotkeys; returns the ones that could not be registered.
    pub fn bind(&mut self, bindings: &[Binding]) -> Vec<String> {
        self.unbind();
        let mut bound = Vec::new();
        let mut failed = Vec::new();
        let mut lone = Vec::new();
        for (index, binding) in bindings.iter().enumerate() {
            // A key alone only for push-to-talk, even if settings.json gives one to another hotkey.
            if [crate::hotkeys::PUSH_TO_TALK, crate::hotkeys::PUSH_TO_TALK_2].contains(&binding.id)
                && let Some(key) = lone_key_of(&binding.text)
            {
                lone.push((key, index));
                continue;
            }
            match parse(&binding.text) {
                Some(hotkey) if self.manager.register(hotkey).is_ok() => bound.push((hotkey, index)),
                _ => failed.push(binding.text.clone()),
            }
        }
        *self.bound.lock().unwrap() = bound;
        if !lone.is_empty() {
            let texts: Vec<String> = lone.iter().map(|&(_, index)| bindings[index].text.clone()).collect();
            match LoneListener::start(lone, self.on_key.clone()) {
                Ok(listener) => self.lone = Some(listener),
                Err(_) => failed.extend(texts),
            }
        }
        failed
    }

    /// Registration happens in `bind`, which reports failures itself.
    pub fn take_error(&self) -> Option<String> {
        None
    }

    /// Every registered hotkey has its key (see `bind`).
    pub fn take_unassigned(&self) -> Vec<usize> {
        Vec::new()
    }

    /// Releases every hotkey, so the combinations reach the focused window again.
    pub fn unbind(&mut self) {
        self.lone = None;
        let bound = std::mem::take(&mut *self.bound.lock().unwrap());
        let hotkeys: Vec<HotKey> = bound.iter().map(|(hotkey, _)| *hotkey).collect();
        let _ = self.manager.unregister_all(&hotkeys);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "presses Left Shift and F24, run by hand: cargo test another_key_held_down_is_seen -- --ignored"]
    fn another_key_held_down_is_seen() {
        use windows::Win32::UI::Input::KeyboardAndMouse::{INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VK_F24};
        let send = |key: VIRTUAL_KEY, up: bool| {
            let flags = if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) };
            let input = INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: key, dwFlags: flags, ..Default::default() } } };
            unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        assert!(!other_key_down(), "a key is down before the test");
        send(VK_LSHIFT, false);
        let shift_alone = other_key_down();
        send(VK_F24, false);
        let with_f24 = other_key_down();
        send(VK_F24, true);
        let f24_let_go = other_key_down();
        send(VK_LSHIFT, true);
        assert_eq!((shift_alone, with_f24, f24_let_go, other_key_down()), (false, true, false, false));
    }

    #[test]
    fn text_round_trips_to_a_registrable_hotkey() {
        let expected = HotKey::new(Some(hotkey::Modifiers::CONTROL | hotkey::Modifiers::ALT), Code::KeyR);
        assert_eq!(parse("Ctrl+Alt+R"), Some(expected));
        assert_eq!(parse("Ctrl+Shift+5"), Some(HotKey::new(Some(hotkey::Modifiers::CONTROL | hotkey::Modifiers::SHIFT), Code::Digit5)));
        assert_eq!(parse("F9"), Some(HotKey::new(None, Code::F9)));
        // Keys egui and keyboard-types name differently.
        assert_eq!(parse("Ctrl+Alt+Up"), Some(HotKey::new(Some(hotkey::Modifiers::CONTROL | hotkey::Modifiers::ALT), Code::ArrowUp)));
        for key in [Key::ArrowDown, Key::ArrowLeft, Key::ArrowRight, Key::Equals, Key::OpenBracket, Key::CloseBracket, Key::Backtick] {
            assert!(supports(key), "{key:?}");
        }
    }

    #[test]
    fn ctrl_alt_shift_and_caps_lock_can_be_hotkeys_alone() {
        let key = |text| lone_key_of(text).map(|k| (k.scan_code, k.e0));
        assert_eq!(key("ControlLeft"), Some((0x1D, false)));
        assert_eq!(key("ControlRight"), Some((0x1D, true)));
        assert_eq!(key("AltLeft"), Some((0x38, false)));
        assert_eq!(key("AltRight"), Some((0x38, true)));
        assert_eq!(key("ShiftLeft"), Some((0x2A, false)));
        assert_eq!(key("ShiftRight"), Some((0x36, false)));
        assert_eq!(key("CapsLock"), Some((0x3A, false)));
        assert_eq!(key("Ctrl+Alt+R"), None);
        assert_eq!(key("F9"), None);
        assert!(alone(Key::ControlLeft) && alone(Key::AltRight) && alone(Key::ShiftRight) && alone(Key::CapsLock));
        assert!(!alone(Key::F9) && !alone(Key::Space) && !alone(Key::Escape));
    }

    const E0: u16 = RI_KEY_E0 as u16;
    const E1: u16 = RI_KEY_E1 as u16;
    const UP: u16 = RI_KEY_BREAK as u16;

    fn watching(keys: &[Key]) -> LoneKeys {
        LoneKeys::new(keys.iter().map(|&k| (lone_key(k).unwrap(), 6)).collect())
    }

    #[test]
    fn a_key_alone_goes_down_once_and_up_once() {
        let mut keys = watching(&[Key::AltRight]);
        assert_eq!(keys.event(0x38, E0, 0), vec![(6, true)], "Right Alt pressed");
        assert_eq!(keys.event(0x38, E0, 30), vec![], "held: Windows repeats the press");
        // A left Ctrl, and a left Alt (no E0), are other keys.
        assert_eq!(keys.event(0x1D, 0, 60), vec![]);
        assert!(!keys.is_waiting(), "a left Ctrl not watched does not wait");
        assert_eq!(keys.event(0x38, 0, 90), vec![]);
        assert_eq!(keys.event(0x38, E0 | UP, 120), vec![(6, false)], "let go");
        assert_eq!(keys.event(0x38, E0 | UP, 150), vec![]);
    }

    #[test]
    fn the_left_and_right_keys_are_told_apart() {
        let mut keys = watching(&[Key::ShiftLeft, Key::CapsLock, Key::ControlRight]);
        // Left Ctrl, Pause (E1 then Num Lock's code), the Shift the grey arrows send (E0), and
        // Right Shift.
        for (code, flags) in [(0x1D, 0), (0x1D, UP), (0x1D, E1), (0x45, 0), (0x2A, E0), (0x2A, E0 | UP), (0x36, 0)] {
            assert_eq!(keys.event(code, flags, 0), vec![], "{code:#x} {flags:#x}");
        }
        assert_eq!(keys.event(0x1D, E0, 0), vec![(6, true)], "Right Ctrl pressed");
        assert_eq!(keys.event(0x1D, E0 | UP, 0), vec![(6, false)]);
        assert_eq!(keys.event(0x2A, 0, 0), vec![(6, true)], "Left Shift pressed");
        assert_eq!(keys.event(0x2A, UP, 0), vec![(6, false)]);
        assert_eq!(keys.event(0x3A, 0, 0), vec![(6, true)], "Caps Lock pressed");
        assert_eq!(keys.event(0x3A, UP, 0), vec![(6, false)]);
    }

    #[test]
    fn a_left_ctrl_press_waits_for_the_next_key_or_the_wait_to_end() {
        let mut keys = watching(&[Key::ControlLeft]);
        assert_eq!(keys.event(0x1D, 0, 100), vec![], "waits");
        assert!(keys.is_waiting());
        assert_eq!(keys.wait_over(), Some((6, true)), "no right Alt came: pressed by hand");
        assert!(!keys.is_waiting());
        assert_eq!(keys.event(0x1D, 0, 400), vec![], "held: the repeated press does not wait");
        assert!(!keys.is_waiting());
        assert_eq!(keys.event(0x1D, UP, 500), vec![(6, false)], "a release does not wait");
        // A quick tap: the release passes the press on before it.
        assert_eq!(keys.event(0x1D, 0, 600), vec![]);
        assert_eq!(keys.event(0x1D, UP, 610), vec![(6, true), (6, false)]);
        // Pressed, then another key or Pause (E1 1D) at once: the press is passed on first.
        assert_eq!(keys.event(0x1D, 0, 700), vec![]);
        assert_eq!(keys.event(0x1E, 0, 700), vec![(6, true)]);
        assert_eq!(keys.event(0x1D, UP, 800), vec![(6, false)]);
        assert_eq!(keys.event(0x1D, 0, 900), vec![]);
        assert_eq!(keys.event(0x1D, E1, 900), vec![(6, true)]);
        assert!(!keys.is_waiting());
    }

    #[test]
    fn the_left_ctrl_of_altgr_is_not_a_left_ctrl() {
        let mut keys = watching(&[Key::ControlLeft]);
        // AltGr: a left Ctrl, then the right Alt at the same time; then both let go.
        assert_eq!(keys.event(0x1D, 0, 500), vec![]);
        assert_eq!(keys.event(0x38, E0, 500), vec![]);
        assert!(!keys.is_waiting());
        assert_eq!(keys.event(0x1D, UP, 900), vec![], "AltGr's release");
        assert_eq!(keys.event(0x38, E0 | UP, 900), vec![]);
        assert!(!keys.any_held());
        // A program's keyboard hook held the right Alt back past the wait: the press is taken back.
        assert_eq!(keys.event(0x1D, 0, 1000), vec![]);
        assert_eq!(keys.wait_over(), Some((6, true)));
        assert_eq!(keys.event(0x38, E0, 1010), vec![(6, false)]);
        assert_eq!(keys.event(0x1D, UP, 1400), vec![]);
        assert_eq!(keys.event(0x38, E0 | UP, 1400), vec![]);
        assert!(!keys.any_held());
        // A left Ctrl pressed by hand before a left Alt, a right Alt pressed later, or a right Alt
        // let go, is a left Ctrl.
        for (flags, time) in [(0, 2000), (E0, 2100), (E0 | UP, 2000)] {
            let mut keys = watching(&[Key::ControlLeft]);
            assert_eq!(keys.event(0x1D, 0, 2000), vec![]);
            assert_eq!(keys.event(0x38, flags, time), vec![(6, true)], "{flags:#x} {time}");
            assert_eq!(keys.event(0x1D, UP, 2500), vec![(6, false)]);
        }
        // Ctrl and Right Alt let go together: the release is never held back.
        let mut keys = watching(&[Key::ControlLeft]);
        assert_eq!(keys.event(0x1D, 0, 3000), vec![]);
        assert_eq!(keys.wait_over(), Some((6, true)));
        assert_eq!(keys.event(0x38, E0, 3040), vec![]);
        assert_eq!(keys.event(0x1D, UP, 3070), vec![(6, false)]);
        assert_eq!(keys.event(0x38, E0 | UP, 3075), vec![]);
        assert!(!keys.any_held());
        // AltGr held: its repeated left Ctrl and right Alt are AltGr's too.
        let mut keys = watching(&[Key::ControlLeft]);
        for time in [4000, 4500, 4530] {
            assert_eq!(keys.event(0x1D, 0, time), vec![]);
            assert_eq!(keys.event(0x38, E0, time), vec![]);
        }
        assert_eq!(keys.event(0x1D, UP, 4600), vec![]);
        // Windows' own AltGr Ctrl, which comes with the right Alt's code, does not wait.
        assert_eq!(keys.event(0x38, E0, 5000), vec![]);
        assert!(!keys.is_waiting());
        // A lost AltGr release does not swallow the next left Ctrl's.
        let mut keys = watching(&[Key::ControlLeft]);
        assert_eq!(keys.event(0x1D, 0, 6000), vec![]);
        assert_eq!(keys.event(0x38, E0, 6000), vec![]);
        assert_eq!(keys.event(0x1D, 0, 7000), vec![]);
        assert_eq!(keys.wait_over(), Some((6, true)));
        assert_eq!(keys.event(0x1D, UP, 7200), vec![(6, false)]);
    }

    #[test]
    fn a_key_alone_let_go_out_of_sight_is_let_go() {
        let mut keys = LoneKeys::new(vec![(lone_key(Key::AltRight).unwrap(), 6), (lone_key(Key::ControlRight).unwrap(), 2)]);
        assert!(!keys.any_held());
        assert_eq!(keys.event(0x38, E0, 0), vec![(6, true)]);
        assert!(keys.any_held());
        // Windows has not said it is down yet (another layout may give it another key code).
        assert_eq!(keys.missed_releases(|_| false), Vec::<usize>::new());
        assert_eq!(keys.missed_releases(|key| key.virtual_key == VK_RMENU), Vec::<usize>::new(), "still down");
        // Let go on another desktop: no release came, but Windows says it is up.
        assert_eq!(keys.missed_releases(|_| false), vec![6]);
        assert!(!keys.any_held());
        assert_eq!(keys.event(0x38, E0, 0), vec![(6, true)], "the next press counts");
    }

    #[test]
    fn invalid_text_is_rejected() {
        assert_eq!(parse(""), None);
        assert_eq!(parse("Ctrl+Alt+"), None);
        assert_eq!(parse("Hyper+R"), None);
    }
}
