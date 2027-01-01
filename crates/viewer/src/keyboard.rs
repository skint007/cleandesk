//! Sends physical key presses to the remote computer.
//!
//! egui only reports keys it knows and folds modifiers together, so while a session has the
//! keyboard we take key events from winit before egui sees them.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

#[cfg(windows)]
use cleandesk_chat::alt_numbers::{AltNumbers, Typed};
use cleandesk_proto::{InputEvent, keys};
use eframe::{EframeWinitApplication, UserEvent};
use tokio::sync::mpsc::UnboundedSender;
use winit::application::ApplicationHandler;
use winit::event::{DeviceEvent, DeviceId, ElementState, StartCause, WindowEvent};
use winit::event_loop::ActiveEventLoop;
#[cfg(windows)]
use winit::event_loop::EventLoopBuilder;
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::WindowId;

use crate::Wake;

/// Where key presses go.
#[derive(Default)]
pub enum Target {
    /// To the app's own interface.
    #[default]
    App,
    /// Nowhere, because the user is only watching. Otherwise someone who forgets that and types could
    /// press buttons in the session's bar.
    Nowhere,
    Remote(UnboundedSender<InputEvent>),
}

#[derive(Clone, Default)]
pub struct Grab(Arc<Shared>);

#[derive(Default)]
struct Shared {
    target: Mutex<Target>,
    /// Goes up when the target becomes another one.
    changes: AtomicU64,
    /// The user has given shortcuts back to this computer for now, by tapping Right Ctrl.
    released: AtomicBool,
    /// A key went nowhere since the last look.
    refused: AtomicBool,
    wake: OnceLock<Wake>,
}

impl Grab {
    pub fn set(&self, target: Target) {
        let mut current = self.target();
        let same = match (&*current, &target) {
            (Target::Remote(a), Target::Remote(b)) => a.same_channel(b),
            (a, b) => std::mem::discriminant(a) == std::mem::discriminant(b),
        };
        if same {
            return;
        }
        if let Target::Remote(previous) = &*current {
            let _ = previous.send(InputEvent::ReleaseAll);
            // The next session starts afresh.
            self.0.released.store(false, Ordering::Relaxed);
        }
        *current = target;
        self.0.changes.fetch_add(1, Ordering::Relaxed);
    }

    /// `wake` is called when [`Self::released`] changes or a key was refused.
    pub fn on_change(&self, wake: Wake) {
        let _ = self.0.wake.set(wake);
    }

    /// Whether what somebody types now is for us.
    pub fn is_for_app(&self) -> bool {
        matches!(*self.target(), Target::App)
    }

    pub fn released(&self) -> bool {
        self.0.released.load(Ordering::Relaxed)
    }

    /// Whether the user pressed a key while only watching.
    pub fn take_refused(&self) -> bool {
        self.0.refused.swap(false, Ordering::Relaxed)
    }

    fn set_released(&self, released: bool) {
        if self.0.released.swap(released, Ordering::Relaxed) != released {
            self.wake();
        }
    }

    fn refuse(&self) {
        self.0.refused.store(true, Ordering::Relaxed);
        self.wake();
    }

    fn wake(&self) {
        if let Some(wake) = self.0.wake.get() {
            wake();
        }
    }

    fn target(&self) -> MutexGuard<'_, Target> {
        self.0.target.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn send(&self, event: InputEvent) {
        if let Target::Remote(target) = &*self.target() {
            let _ = target.send(event);
        }
    }
}

/// Shows `typed` what winit does not know, see [`cleandesk_chat::alt_numbers`]. Nothing of it goes to another computer: that
/// gets Alt and the digits, and makes the character itself.
#[cfg(windows)]
pub fn hear_alt_numbers(builder: &mut EventLoopBuilder<UserEvent>, grab: Grab, typed: Typed) {
    use windows_sys::Win32::UI::WindowsAndMessaging::MSG;
    use winit::platform::windows::EventLoopBuilderExtWindows;

    let mut numbers = AltNumbers::default();
    builder.with_msg_hook(move |message| {
        // SAFETY: winit passes the message that it has just got from Windows.
        let message = unsafe { &*message.cast::<MSG>() };
        let character = numbers.hear(message.hwnd as isize, message.message, message.wParam);
        character.map(|character| grab.is_for_app().then(|| typed.add(character))).is_some()
    });
}

/// Wraps the eframe application to see its events first.
pub struct WithKeyboard<'a> {
    pub app: EframeWinitApplication<'a>,
    pub grab: Grab,
    keys: Keys,
    /// [`Shared::changes`] when `keys` was last used.
    changes: u64,
    tap: Tap,
}

impl<'a> WithKeyboard<'a> {
    pub fn new(app: EframeWinitApplication<'a>, grab: Grab) -> Self {
        Self { app, grab, keys: Keys::default(), changes: 0, tap: Tap::default() }
    }
}

/// Recognises a tap on Right Ctrl: pressed and released quickly, with nothing else in between.
#[derive(Default)]
struct Tap(Option<Instant>);

impl Tap {
    const LONGEST: Duration = Duration::from_millis(400);

    fn is_complete(&mut self, code: u16, pressed: bool, repeat: bool) -> bool {
        let started = self.0.take();
        if code != keys::RIGHT_CTRL || repeat {
            return false;
        }
        if pressed {
            self.0 = Some(Instant::now());
            return false;
        }
        started.is_some_and(|started| started.elapsed() < Self::LONGEST)
    }

    /// Right Ctrl is being used together with the mouse.
    fn cancel(&mut self) {
        self.0 = None;
    }
}

/// Keeps track of where a key was pressed. One that was pressed elsewhere, before a session had the
/// keyboard, must not start repeating on the remote computer.
#[derive(Default)]
struct Keys {
    sent: HashSet<u16>,
    elsewhere: HashSet<u16>,
}

impl Keys {
    /// The keys go somewhere else from now on. What is still down belongs to the old place.
    fn moved(&mut self) {
        self.elsewhere.extend(self.sent.drain());
    }

    fn should_send(&mut self, code: u16, pressed: bool, repeat: bool, elsewhere: bool) -> bool {
        if !pressed {
            self.elsewhere.remove(&code);
            return self.sent.remove(&code);
        }
        if !elsewhere && self.sent.contains(&code) {
            return true;
        }
        if repeat || elsewhere || self.elsewhere.contains(&code) {
            // It may have been sent to a session that is over by now.
            self.sent.remove(&code);
            self.elsewhere.insert(code);
            return false;
        }
        self.sent.insert(code)
    }
}

impl ApplicationHandler<UserEvent> for WithKeyboard<'_> {
    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        match &event {
            WindowEvent::KeyboardInput { event: key, is_synthetic, .. } => {
                let pressed = key.state == ElementState::Pressed;
                let code = match key.physical_key {
                    PhysicalKey::Code(code) => evdev(code),
                    PhysicalKey::Unidentified(_) => None,
                };
                let changes = self.grab.0.changes.load(Ordering::Relaxed);
                if std::mem::replace(&mut self.changes, changes) != changes {
                    self.keys.moved();
                }
                let (remote, app) = match &*self.grab.target() {
                    Target::App => (false, true),
                    Target::Nowhere => (false, false),
                    Target::Remote(_) => (true, false),
                };
                // Synthetic presses are keys that were already down when the window got focus.
                let elsewhere = *is_synthetic || !remote;
                if let Some(code) = code
                    && self.keys.should_send(code, pressed, key.repeat, elsewhere)
                {
                    self.grab.send(InputEvent::Key { code, pressed });
                }
                if remote
                    && let Some(code) = code
                    && !is_synthetic
                    && self.tap.is_complete(code, pressed, key.repeat)
                {
                    self.grab.set_released(!self.grab.released());
                }
                if !remote && !app && pressed && !is_synthetic {
                    self.grab.refuse();
                }
                if !app {
                    return;
                }
            }
            WindowEvent::MouseInput { .. } | WindowEvent::MouseWheel { .. } => self.tap.cancel(),
            WindowEvent::Focused(false) => {
                self.keys = Keys::default();
                self.tap = Tap::default();
                self.grab.send(InputEvent::ReleaseAll);
                // The user has got where they wanted. Coming back means working there again.
                self.grab.set_released(false);
            }
            _ => {}
        }
        self.app.window_event(event_loop, id, event);
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.app.resumed(event_loop);
    }

    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
        self.app.new_events(event_loop, cause);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        self.app.user_event(event_loop, event);
    }

    fn device_event(&mut self, event_loop: &ActiveEventLoop, id: DeviceId, event: DeviceEvent) {
        self.app.device_event(event_loop, id, event);
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.app.about_to_wait(event_loop);
    }

    fn suspended(&mut self, event_loop: &ActiveEventLoop) {
        self.app.suspended(event_loop);
    }

    fn exiting(&mut self, event_loop: &ActiveEventLoop) {
        self.app.exiting(event_loop);
    }

    fn memory_warning(&mut self, event_loop: &ActiveEventLoop) {
        self.app.memory_warning(event_loop);
    }
}

fn evdev(code: KeyCode) -> Option<u16> {
    macro_rules! map {
        ($($from:ident => $to:ident),* $(,)?) => {
            match code { $(KeyCode::$from => keys::$to,)* _ => return None }
        };
    }
    Some(map! {
        KeyA => A, KeyB => B, KeyC => C, KeyD => D, KeyE => E, KeyF => F, KeyG => G, KeyH => H,
        KeyI => I, KeyJ => J, KeyK => K, KeyL => L, KeyM => M, KeyN => N, KeyO => O, KeyP => P,
        KeyQ => Q, KeyR => R, KeyS => S, KeyT => T, KeyU => U, KeyV => V, KeyW => W, KeyX => X,
        KeyY => Y, KeyZ => Z,
        Digit0 => NUM_0, Digit1 => NUM_1, Digit2 => NUM_2, Digit3 => NUM_3, Digit4 => NUM_4,
        Digit5 => NUM_5, Digit6 => NUM_6, Digit7 => NUM_7, Digit8 => NUM_8, Digit9 => NUM_9,
        F1 => F1, F2 => F2, F3 => F3, F4 => F4, F5 => F5, F6 => F6, F7 => F7, F8 => F8, F9 => F9,
        F10 => F10, F11 => F11, F12 => F12, F13 => F13, F14 => F14, F15 => F15, F16 => F16,
        F17 => F17, F18 => F18, F19 => F19, F20 => F20, F21 => F21, F22 => F22, F23 => F23,
        F24 => F24,
        ShiftLeft => LEFT_SHIFT, ShiftRight => RIGHT_SHIFT, ControlLeft => LEFT_CTRL,
        ControlRight => RIGHT_CTRL, AltLeft => LEFT_ALT, AltRight => RIGHT_ALT,
        SuperLeft => LEFT_META, SuperRight => RIGHT_META, ContextMenu => MENU,
        Escape => ESC, Tab => TAB, CapsLock => CAPS_LOCK, Space => SPACE, Enter => ENTER,
        Backspace => BACKSPACE, Insert => INSERT, Delete => DELETE, Home => HOME, End => END,
        PageUp => PAGE_UP, PageDown => PAGE_DOWN, ArrowUp => UP, ArrowDown => DOWN,
        ArrowLeft => LEFT, ArrowRight => RIGHT, PrintScreen => PRINT_SCREEN,
        ScrollLock => SCROLL_LOCK, Pause => PAUSE, NumLock => NUM_LOCK,
        Backquote => GRAVE, Minus => MINUS, Equal => EQUAL, BracketLeft => LEFT_BRACE,
        BracketRight => RIGHT_BRACE, Backslash => BACKSLASH, Semicolon => SEMICOLON,
        Quote => APOSTROPHE, Comma => COMMA, Period => DOT, Slash => SLASH,
        IntlBackslash => INTL_BACKSLASH, IntlRo => INTL_RO, IntlYen => INTL_YEN,
        Convert => CONVERT, NonConvert => NON_CONVERT, KanaMode => KANA,
        Numpad0 => KP_0, Numpad1 => KP_1, Numpad2 => KP_2, Numpad3 => KP_3, Numpad4 => KP_4,
        Numpad5 => KP_5, Numpad6 => KP_6, Numpad7 => KP_7, Numpad8 => KP_8, Numpad9 => KP_9,
        NumpadAdd => KP_PLUS, NumpadSubtract => KP_MINUS, NumpadMultiply => KP_ASTERISK,
        NumpadDivide => KP_SLASH, NumpadDecimal => KP_DOT, NumpadEnter => KP_ENTER,
        NumpadEqual => KP_EQUAL, NumpadComma => KP_COMMA,
        AudioVolumeMute => MUTE, AudioVolumeDown => VOLUME_DOWN, AudioVolumeUp => VOLUME_UP,
        MediaTrackNext => NEXT_TRACK, MediaTrackPrevious => PREV_TRACK,
        MediaPlayPause => PLAY_PAUSE, MediaStop => STOP_TRACK,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_tap_on_right_ctrl_counts() {
        let mut tap = Tap::default();
        let mut run = |events: &[(u16, bool, bool)]| {
            events.iter().filter(|(code, pressed, repeat)| tap.is_complete(*code, *pressed, *repeat)).count()
        };
        let (ctrl, c) = (keys::RIGHT_CTRL, keys::C);
        assert_eq!(run(&[(ctrl, true, false), (ctrl, false, false)]), 1);
        assert_eq!(run(&[(ctrl, true, false), (c, true, false), (c, false, false), (ctrl, false, false)]), 0);
        assert_eq!(run(&[(ctrl, true, false), (ctrl, true, true), (ctrl, false, false)]), 0);
        assert_eq!(run(&[(keys::LEFT_CTRL, true, false), (keys::LEFT_CTRL, false, false)]), 0);

        tap.is_complete(ctrl, true, false);
        tap.cancel();
        assert!(!tap.is_complete(ctrl, false, false));
        tap.is_complete(ctrl, true, false);
        std::thread::sleep(Tap::LONGEST);
        assert!(!tap.is_complete(ctrl, false, false));
    }

    #[test]
    fn only_repeats_what_was_pressed_here() {
        let mut held = Keys::default();
        let mut press = |repeat, elsewhere| held.should_send(keys::BACKSPACE, true, repeat, elsewhere);
        // Held down in another window or before the session started. X11 reports the first repeat
        // after that as a new press.
        assert!(!press(false, true));
        assert!(!press(false, false));
        assert!(!press(true, false));
        assert!(!held.should_send(keys::BACKSPACE, false, false, false));
        // Pressed, held and released here.
        assert!(held.should_send(keys::BACKSPACE, true, false, false));
        assert!(held.should_send(keys::BACKSPACE, true, true, false));
        assert!(held.should_send(keys::BACKSPACE, false, false, false));
        // Still held when the session ends and another one starts, with or without a repeat in between.
        assert!(held.should_send(keys::BACKSPACE, true, false, false));
        held.moved();
        assert!(!held.should_send(keys::BACKSPACE, true, true, false));
        assert!(!held.should_send(keys::BACKSPACE, false, false, false));
        assert!(held.should_send(keys::BACKSPACE, true, false, false));
        assert!(!held.should_send(keys::BACKSPACE, true, true, true));
        assert!(!held.should_send(keys::BACKSPACE, true, true, false));
    }
}
