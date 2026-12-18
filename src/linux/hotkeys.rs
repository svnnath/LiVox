//! Global hotkeys through the GlobalShortcuts portal. On Wayland only the desktop sees key
//! presses, so it owns the shortcuts: livox proposes its combinations and the desktop may
//! ask the user to confirm or change them.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::Duration;

use ashpd::desktop::{CreateSessionOptions, Session};
use ashpd::desktop::global_shortcuts::{GlobalShortcuts as Portal, NewShortcut};
use eframe::egui::Key;
use futures_util::StreamExt;
use futures_util::future::{Either, select};

use crate::hotkeys::Binding;

/// Whether `key` can be part of a global hotkey.
pub fn supports(key: Key) -> bool {
    keysym(key).is_some()
}

/// The desktop's shortcuts always need a key besides the modifiers.
pub fn alone(_key: Key) -> bool {
    false
}

/// Only for keys alone, which Linux has not.
pub fn other_key_down() -> bool {
    false
}

/// The key's name in the shortcuts specification (XKB keysym names).
fn keysym(key: Key) -> Option<String> {
    let name = key.name();
    match name.as_bytes() {
        [c] if c.is_ascii_alphabetic() => return Some(name.to_ascii_lowercase()),
        [c] if c.is_ascii_digit() => return Some(name.to_owned()),
        _ => {}
    }
    if name.len() > 1 && name.starts_with('F') && name[1..].parse::<u8>().is_ok() {
        return Some(name.to_owned());
    }
    let named = match key {
        Key::Space => "space",
        Key::Enter => "Return",
        Key::Tab => "Tab",
        Key::Escape => "Escape",
        Key::Backspace => "BackSpace",
        Key::Insert => "Insert",
        Key::Delete => "Delete",
        Key::Home => "Home",
        Key::End => "End",
        Key::PageUp => "Page_Up",
        Key::PageDown => "Page_Down",
        Key::ArrowUp => "Up",
        Key::ArrowDown => "Down",
        Key::ArrowLeft => "Left",
        Key::ArrowRight => "Right",
        _ => return None,
    };
    Some(named.to_owned())
}

/// "Ctrl+Alt+R" as the portal expects it: "CTRL+ALT+r".
fn trigger(text: &str) -> Option<String> {
    let mut parts: Vec<&str> = text.split('+').collect();
    let key = keysym(Key::from_name(parts.pop()?)?)?;
    let mut out = String::new();
    for part in parts {
        out.push_str(match part {
            "Ctrl" => "CTRL+",
            "Alt" => "ALT+",
            "Shift" => "SHIFT+",
            _ => return None,
        });
    }
    out.push_str(&key);
    Some(out)
}

struct State {
    /// Bumped by each `bind`; listeners of older bindings stop.
    generation: AtomicU64,
    enabled: AtomicBool,
    ids: Mutex<Vec<&'static str>>,
    on_key: Box<dyn Fn(usize, bool) + Send + Sync>,
    /// The portal session of the newest binding; it is closed when the next one starts, so
    /// only one session ever reports activations.
    session: Mutex<Option<Arc<Session<Portal>>>>,
    /// Why the newest binding failed, for the UI to show once.
    error: Mutex<Option<String>>,
    /// The bindings (by index) the desktop left without a key, for the UI to take once.
    unassigned: Mutex<Vec<usize>>,
    /// Wakes the listener of the newest binding when a newer one replaces it.
    waker: Mutex<Option<Waker>>,
}

impl State {
    /// Registers the listener's wake-up, or resolves if a newer binding has replaced it.
    fn register_waker(&self, generation: u64, waker: Waker) -> Poll<()> {
        let mut stored = self.waker.lock().unwrap();
        // Recheck under the lock: an old poll may resume after a newer one registered.
        if self.generation.load(Ordering::Acquire) != generation {
            return Poll::Ready(());
        }
        *stored = Some(waker);
        Poll::Pending
    }

    /// Replaces the listeners of earlier bindings; the number of the new one.
    fn supersede(&self) -> u64 {
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(waker) = self.waker.lock().unwrap().take() {
            waker.wake();
        }
        generation
    }
}

/// Resolves once a newer binding replaced the listener of `generation`.
struct Superseded<'a> {
    state: &'a State,
    generation: u64,
}

impl Future for Superseded<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let superseded = || self.state.generation.load(Ordering::Acquire) != self.generation;
        if superseded() {
            return Poll::Ready(());
        }
        self.state.register_waker(self.generation, cx.waker().clone())
    }
}

pub struct GlobalHotkeys {
    state: Arc<State>,
}

impl GlobalHotkeys {
    /// Checks that the desktop offers the portal; `on_key` gets the index (in the last `bind`)
    /// of a shortcut and whether it was pressed (`true`) or let go.
    pub fn new(on_key: impl Fn(usize, bool) + Send + Sync + 'static) -> Result<Self, String> {
        pollster::block_on(Portal::new()).map_err(|e| e.to_string())?;
        Ok(Self {
            state: Arc::new(State {
                generation: AtomicU64::new(0),
                enabled: AtomicBool::new(false),
                ids: Mutex::new(Vec::new()),
                on_key: Box::new(on_key),
                session: Mutex::new(None),
                error: Mutex::new(None),
                unassigned: Mutex::new(Vec::new()),
                waker: Mutex::new(None),
            }),
        })
    }

    /// Proposes the shortcuts to the desktop; returns those that cannot be expressed. The
    /// desktop's answer (and any dialog it shows) comes later, off the UI thread.
    pub fn bind(&mut self, bindings: &[Binding]) -> Vec<String> {
        let generation = self.state.supersede();
        let mut failed = Vec::new();
        let mut shortcuts = Vec::new();
        let mut proposed = Vec::new();
        for binding in bindings {
            match trigger(&binding.text) {
                Some(trigger) => {
                    shortcuts.push(NewShortcut::new(binding.id, binding.description.clone()).preferred_trigger(trigger.as_str()));
                    proposed.push(binding.id);
                }
                None => failed.push(binding.text.clone()),
            }
        }
        *self.state.ids.lock().unwrap() = bindings.iter().map(|b| b.id).collect();
        self.state.unassigned.lock().unwrap().clear();
        self.state.enabled.store(true, Ordering::Release);
        if shortcuts.is_empty() {
            // None left: the desktop must stop taking the old combinations from other apps.
            if let Some(previous) = self.state.session.lock().unwrap().take() {
                thread::spawn(move || pollster::block_on(previous.close()));
            }
        } else {
            let state = self.state.clone();
            thread::spawn(move || {
                // A newer binding closes this one's session, which may fail it: not worth telling.
                if let Err(e) = pollster::block_on(listen(&state, generation, shortcuts, proposed))
                    && state.generation.load(Ordering::Acquire) == generation
                {
                    *state.error.lock().unwrap() = Some(e.to_string());
                }
            });
        }
        failed
    }

    /// Stops acting on the shortcuts (the desktop keeps them until the next `bind`).
    pub fn unbind(&mut self) {
        self.state.enabled.store(false, Ordering::Release);
    }

    /// Why the desktop refused the shortcuts, if it did since the last call.
    pub fn take_error(&self) -> Option<String> {
        self.state.error.lock().unwrap().take()
    }

    /// The bindings (by index in the last `bind`) the desktop left without a key, told once.
    pub fn take_unassigned(&self) -> Vec<usize> {
        std::mem::take(&mut *self.state.unassigned.lock().unwrap())
    }
}

/// The proposed shortcuts the desktop's answer gives no key: left out, or with an empty
/// trigger (the user cleared it in the desktop's dialog, or it is taken).
fn without_a_key<'a>(proposed: &[&'a str], answer: &[(&str, &str)]) -> Vec<&'a str> {
    proposed.iter().copied().filter(|id| !answer.iter().any(|(given, trigger)| given == id && !trigger.is_empty())).collect()
}

/// Whether an event of shortcut `id` at `time` is newer than the last one passed on for it, and
/// so is passed on. Presses and releases come in two streams, and a quick tap can have both
/// waiting at once, in either order: a release overtaken by its press would keep Mic/Aux on.
fn in_order(last: &mut HashMap<String, Duration>, id: &str, time: Duration) -> bool {
    if last.get(id).is_some_and(|&newest| time < newest) {
        return false;
    }
    last.insert(id.to_owned(), time);
    true
}

async fn listen(state: &State, generation: u64, shortcuts: Vec<NewShortcut>, proposed: Vec<&'static str>) -> ashpd::Result<()> {
    let Ok(previous) = take_current_session(&state.session, &state.generation, generation) else { return Ok(()) };
    if let Some(previous) = previous {
        let _ = previous.close().await;
    }
    let portal = Portal::new().await?;
    let session = Arc::new(portal.create_session(CreateSessionOptions::default()).await?);
    {
        let mut stored = state.session.lock().unwrap();
        // A newer binding came meanwhile and found no session to close: this one closes its own,
        // or the desktop would keep its combinations taken until livox exits.
        if state.generation.load(Ordering::Acquire) != generation {
            drop(stored);
            let _ = session.close().await;
            return Ok(());
        }
        *stored = Some(session.clone());
    }
    let pressed = portal.receive_activated().await?.map(|event| (event.shortcut_id().to_owned(), event.timestamp(), true));
    let released = portal.receive_deactivated().await?.map(|event| (event.shortcut_id().to_owned(), event.timestamp(), false));
    let mut events = futures_util::stream::select(pressed, released);
    let bound = portal.bind_shortcuts(&session, &shortcuts, None, Default::default()).await?.response()?;
    let answer: Vec<(&str, &str)> = bound.shortcuts().iter().map(|s| (s.id(), s.trigger_description())).collect();
    let missing = without_a_key(&proposed, &answer);
    {
        // Only for the current binding: `bind` replaces the ids, then clears this, under the
        // same lock order, so an older listener answered late cannot leave its indexes here.
        let ids = state.ids.lock().unwrap();
        if state.generation.load(Ordering::Acquire) == generation && !missing.is_empty() {
            *state.unassigned.lock().unwrap() = missing.iter().filter_map(|id| ids.iter().position(|known| known == id)).collect();
        }
    }
    let mut last = HashMap::new();
    // Until a newer binding replaces this one (and closes its session): waiting for the next
    // activation alone kept the thread, and the stream, until the next shortcut press.
    while let Either::Left((Some((id, time, down)), _)) = select(events.next(), Superseded { state, generation }).await {
        if !state.enabled.load(Ordering::Acquire) || !in_order(&mut last, &id, time) {
            continue;
        }
        let index = state.ids.lock().unwrap().iter().position(|known| *known == id);
        if let Some(index) = index {
            (state.on_key)(index, down);
        }
    }
    Ok(())
}

/// Takes the session to replace only for the current binding. The generation check and the
/// take share the same lock as storing a new session: a late older thread must not close it.
fn take_current_session<T>(session: &Mutex<Option<T>>, current: &AtomicU64, generation: u64) -> Result<Option<T>, ()> {
    let mut stored = session.lock().unwrap();
    if current.load(Ordering::Acquire) != generation {
        return Err(());
    }
    Ok(stored.take())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_listener_cannot_take_the_newer_bindings_session() {
        let current = AtomicU64::new(2);
        // The second listener created its session before the first thread got scheduled.
        let session = Mutex::new(Some("second binding"));
        let late = take_current_session(&session, &current, 1);
        assert!(late.is_err(), "the old listener would close the new session");
        assert_eq!(*session.lock().unwrap(), Some("second binding"));
        // The next current listener still closes that session when replacing it.
        current.store(3, Ordering::Release);
        assert_eq!(take_current_session(&session, &current, 3), Ok(Some("second binding")));
        assert!(session.lock().unwrap().is_none());
        assert_eq!(take_current_session(&session, &current, 3), Ok(None));
    }

    #[test]
    fn hotkeys_become_portal_triggers() {
        assert_eq!(trigger("Ctrl+Alt+R").as_deref(), Some("CTRL+ALT+r"));
        assert_eq!(trigger("Ctrl+Shift+5").as_deref(), Some("CTRL+SHIFT+5"));
        assert_eq!(trigger("F9").as_deref(), Some("F9"));
        assert_eq!(trigger("Alt+PageUp").as_deref(), Some("ALT+Page_Up"));
        assert_eq!(trigger("Hyper+R"), None);
        assert_eq!(trigger(""), None);
    }

    #[test]
    fn a_shortcut_the_desktop_gave_no_key_is_told() {
        let proposed = ["record", "push-to-talk", "pause"];
        // Push-to-talk cleared in the desktop's dialog; pause left out of its answer.
        let answer = [("record", "Ctrl+Alt+R"), ("push-to-talk", "")];
        assert_eq!(without_a_key(&proposed, &answer), ["push-to-talk", "pause"]);
        assert!(without_a_key(&proposed, &[("record", "a"), ("push-to-talk", "b"), ("pause", "c")]).is_empty());
    }

    #[test]
    fn a_release_overtaken_by_its_press_is_dropped() {
        let mut last = HashMap::new();
        // A tap whose release came out of its stream first: the late press is older, dropped.
        assert!(in_order(&mut last, "push-to-talk", Duration::from_millis(120)));
        assert!(!in_order(&mut last, "push-to-talk", Duration::from_millis(100)));
        // The next press is newer; another shortcut keeps its own order.
        assert!(in_order(&mut last, "push-to-talk", Duration::from_millis(300)));
        assert!(in_order(&mut last, "record", Duration::from_millis(50)));
    }

    #[test]
    fn a_late_poll_cannot_replace_the_current_listeners_wake_up() {
        struct Woken(AtomicBool);
        impl std::task::Wake for Woken {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let state = State {
            generation: AtomicU64::new(1),
            enabled: AtomicBool::new(true),
            ids: Mutex::new(Vec::new()),
            on_key: Box::new(|_, _| {}),
            session: Mutex::new(None),
            error: Mutex::new(None),
            unassigned: Mutex::new(Vec::new()),
            waker: Mutex::new(None),
        };
        let old = Arc::new(Woken(AtomicBool::new(false)));
        let current = Arc::new(Woken(AtomicBool::new(false)));
        // The old poll passed its quick generation check, then was descheduled while
        // cloning its waker. The replacement listener registers before it resumes.
        let old_generation = state.generation.load(Ordering::Acquire);
        assert_eq!(state.supersede(), 2);
        let current_waker = Waker::from(current.clone());
        let mut cx = Context::from_waker(&current_waker);
        let mut listener = Superseded { state: &state, generation: 2 };
        assert_eq!(Pin::new(&mut listener).poll(&mut cx), Poll::Pending);
        assert_eq!(state.register_waker(old_generation, Waker::from(old.clone())), Poll::Ready(()));
        assert_eq!(state.supersede(), 3);
        assert!(current.0.load(Ordering::SeqCst), "the current listener was left waiting for a shortcut event");
        assert!(!old.0.load(Ordering::SeqCst), "the retired listener displaced its replacement's wake-up");
        assert_eq!(Pin::new(&mut listener).poll(&mut cx), Poll::Ready(()));
    }

    #[test]
    fn a_replaced_listener_is_woken_at_once() {
        struct Woken(AtomicBool);
        impl std::task::Wake for Woken {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let state = State {
            generation: AtomicU64::new(1),
            enabled: AtomicBool::new(true),
            ids: Mutex::new(Vec::new()),
            on_key: Box::new(|_, _| {}),
            session: Mutex::new(None),
            error: Mutex::new(None),
            unassigned: Mutex::new(Vec::new()),
            waker: Mutex::new(None),
        };
        let woken = Arc::new(Woken(AtomicBool::new(false)));
        let waker = Waker::from(woken.clone());
        let mut cx = Context::from_waker(&waker);
        let mut listener = Superseded { state: &state, generation: 1 };
        assert_eq!(Pin::new(&mut listener).poll(&mut cx), Poll::Pending);
        // Settings closed again: a newer binding. Each one left the last listener's thread (and
        // its stream of activations) waiting until the next shortcut press.
        assert_eq!(state.supersede(), 2);
        assert!(woken.0.load(Ordering::SeqCst), "the replaced listener is not woken");
        assert_eq!(Pin::new(&mut listener).poll(&mut cx), Poll::Ready(()));
    }
}
