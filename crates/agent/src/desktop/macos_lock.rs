//! Locks the Mac's own keyboard and mouse, with an event tap that sees each event before anybody else does.
//!
//! What the viewer does goes through, because [`super::native`] marks it. macOS removes the tap when we end for any
//! reason, and goes on without it if we do not answer in time.
//!
//! While someone is in a password field or on the lock screen, macOS keeps the keyboard from every tap. We could not see
//! Esc then, so the lock ends.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr::{NonNull, null_mut};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use cleandesk_proto::Lockable;
use dispatch2::DispatchQueue;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::*;
use objc2_core_foundation::*;
use objc2_core_graphics::*;

use super::input_lock::filter::{Action, Filter};
use super::input_lock::{Locker, Over, Report};
use super::lock_note;
use super::macos_overlay::{cover, to_image};
use super::native::controls_input;
use crate::lock;

/// In [`CGEventField::EventSourceUserData`] of everything that we send for the viewer.
pub(super) const OURS: i64 = 0x436c_6561_6e44_736b;

/// The `kVK_*` codes of two keys.
const ESC: u32 = 0x35;
const CAPS_LOCK: u32 = 0x39;

/// How often to look whether something has changed, in seconds.
const TICK: f64 = 0.05;
/// How often to look at what takes longer to find out.
const LOOK: Duration = Duration::from_millis(500);
/// The main thread normally shows the note within a few milliseconds.
const SHOW_TIME: Duration = Duration::from_secs(2);
/// How long the note may be missing.
const MISSING: Duration = Duration::from_secs(3);
/// How long to wait for the release of the Esc that has unlocked them.
const LET_GO: Duration = Duration::from_secs(2);

const NOT_ALLOWED: &str = "this Mac has not allowed CleanDesk Agent under System & App Protection Override";

pub(super) struct MacLocker {
    /// Who the note says it was.
    pub who: String,
}

impl Locker for MacLocker {
    fn can(&self) -> Lockable {
        if controls_input(false) { Lockable::KeyboardAndMouse } else { Lockable::Nothing(NOT_ALLOWED.into()) }
    }

    fn hold(&self, report: &Report, over: &Over) -> Result<()> {
        ensure!(!is_input_secure(), SECURE);
        let note = Note::show(&self.who)?;
        if over.is_over() {
            return Ok(());
        }
        let watcher =
            Watcher { filter: RefCell::new(Filter::new(ESC, keys_down())), is_off: Cell::new(false) };
        let tap = Tap::new(&watcher)?;
        report.locked();
        let mut looked = Instant::now();
        let mut unlocked: Option<Instant> = None;
        loop {
            // macOS calls the tap while we wait here.
            // SAFETY: the constant is always there.
            CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, TICK, true);
            if over.is_over() {
                return Ok(());
            }
            if let Some(unlocked) = unlocked {
                if watcher.filter.borrow().is_done() || unlocked.elapsed() >= LET_GO {
                    return Ok(());
                }
                continue;
            }
            if watcher.filter.borrow_mut().unlock(Instant::now()) {
                note.hide();
                report.unlocked_here();
                unlocked = Some(Instant::now());
                continue;
            }
            ensure!(!is_input_secure(), SECURE);
            ensure!(!watcher.is_off.get() && tap.is_on(), "macOS has turned it off");
            if looked.elapsed() >= LOOK {
                looked = Instant::now();
                ensure!(controls_input(false), NOT_ALLOWED);
                note.update();
                ensure!(note.is_shown(), "the screen there does not show how to unlock them any more");
            }
        }
    }
}

const SECURE: &str =
    "a password field or the lock screen is open there, and macOS does not let us see the Esc key then";

/// Whether macOS keeps the keyboard to itself, for example for a password.
fn is_input_secure() -> bool {
    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        fn IsSecureEventInputEnabled() -> u8;
    }
    // SAFETY: takes nothing.
    unsafe { IsSecureEventInputEnabled() != 0 }
}

/// Keys that are held. Caps Lock counts as held for as long as it is on, which says nothing.
fn keys_down() -> impl Iterator<Item = u32> {
    let is_down = |key: &u32| CGEventSource::key_state(CGEventSourceStateID::HIDSystemState, *key as u16);
    (0..128).filter(|key| *key != CAPS_LOCK).filter(is_down)
}

/// What the tap uses.
struct Watcher {
    filter: RefCell<Filter>,
    /// macOS does not ask us any more.
    is_off: Cell<bool>,
}

/// Belongs to the thread that has made it. Gone when dropped.
struct Tap<'a> {
    port: CFRetained<CFMachPort>,
    _watcher: &'a Watcher,
}

impl<'a> Tap<'a> {
    fn new(watcher: &'a Watcher) -> Result<Self> {
        // Everything from a mouse, keyboard or tablet, the keys for sound and the like, and gestures.
        let kinds = (1..=7).chain(10..=12).chain([14]).chain(22..=27).chain(29..=34);
        let mask = kinds.fold(0, |mask, kind| mask | 1 << kind);
        // SAFETY: the watcher outlives the tap, and the callback uses it as what it is.
        let create = |location| unsafe {
            CGEvent::tap_create(
                location,
                CGEventTapPlacement::HeadInsertEventTap,
                CGEventTapOptions::Default,
                mask,
                Some(on_event),
                (&raw const *watcher).cast_mut().cast(),
            )
        };
        // Apple says that the first one is only for root. In practice, the permission is enough, but not for sure.
        let port =
            create(CGEventTapLocation::HIDEventTap).or_else(|| create(CGEventTapLocation::SessionEventTap));
        let tap = Self { port: port.context("macOS does not allow it")?, _watcher: watcher };
        let source = CFMachPort::new_run_loop_source(None, Some(&tap.port), 0);
        let source = source.context("macOS does not allow it")?;
        let run_loop = CFRunLoop::current().context("there is no run loop")?;
        // SAFETY: the constant is always there.
        run_loop.add_source(Some(&source), unsafe { kCFRunLoopDefaultMode });
        Ok(tap)
    }

    fn is_on(&self) -> bool {
        CGEvent::tap_is_enabled(&self.port)
    }
}

impl Drop for Tap<'_> {
    fn drop(&mut self) {
        CGEvent::tap_enable(&self.port, false);
        // Also takes it out of the run loop.
        self.port.invalidate();
    }
}

/// Returns the event, or null if nobody else may see it.
unsafe extern "C-unwind" fn on_event(
    _: CGEventTapProxy,
    kind: CGEventType,
    event: NonNull<CGEvent>,
    watcher: *mut c_void,
) -> *mut CGEvent {
    // SAFETY: that is what `Tap::new` has passed, and it is still there. We are on its thread, because macOS calls us from
    // the run loop that the tap was added to.
    let watcher = unsafe { &*watcher.cast::<Watcher>() };
    if kind == CGEventType::TapDisabledByTimeout || kind == CGEventType::TapDisabledByUserInput {
        watcher.is_off.set(true);
        return event.as_ptr();
    }
    let Ok(mut filter) = watcher.filter.try_borrow_mut() else { return event.as_ptr() };
    // SAFETY: macOS passes a valid event, and keeps it until we have returned.
    let event_ref = unsafe { event.as_ref() };
    let (action, is_ours) = (action(kind, event_ref, &filter), is_ours(event_ref));
    if filter.lets_through(is_ours, action, Instant::now()) { event.as_ptr() } else { null_mut() }
}

fn is_ours(event: &CGEvent) -> bool {
    CGEvent::integer_value_field(Some(event), CGEventField::EventSourceUserData) == OURS
}

fn action(kind: CGEventType, event: &CGEvent, filter: &Filter) -> Action {
    /// No key has a number like this.
    const BUTTONS: u32 = 1000;
    let number = |field| CGEvent::integer_value_field(Some(event), field) as u32;
    let key = || number(CGEventField::KeyboardEventKeycode);
    let button = || BUTTONS + number(CGEventField::MouseEventButtonNumber);
    match kind {
        CGEventType::KeyDown => Action::Press(key()),
        CGEventType::KeyUp => Action::Release(key()),
        // Shift and the like only say that something has changed.
        CGEventType::FlagsChanged if filter.is_down(key()) => Action::Release(key()),
        CGEventType::FlagsChanged => Action::Press(key()),
        CGEventType::LeftMouseDown | CGEventType::RightMouseDown | CGEventType::OtherMouseDown => {
            Action::Press(button())
        }
        CGEventType::LeftMouseUp | CGEventType::RightMouseUp | CGEventType::OtherMouseUp => {
            Action::Release(button())
        }
        _ => Action::Other,
    }
}

thread_local! {
    /// The windows with the note, and the parts of the screens that they were made for. Only used on the main thread.
    static WINDOWS: RefCell<(Vec<CGRect>, Vec<Retained<NSPanel>>)> = const { RefCell::new((Vec::new(), Vec::new())) };
}

/// Says on every screen who has locked the keyboard and how to unlock it, until this is dropped.
struct Note {
    who: String,
    /// When the main thread last had it on a screen.
    seen: Arc<Mutex<Instant>>,
}

impl Note {
    fn show(who: &str) -> Result<Self> {
        let note = Self { who: who.to_owned(), seen: Arc::new(Mutex::new(Instant::now())) };
        let (shown_tx, shown) = channel();
        let who = note.who.clone();
        DispatchQueue::main().exec_async(move || _ = shown_tx.send(put(&who)));
        let count = shown.recv_timeout(SHOW_TIME).unwrap_or(0);
        ensure!(count > 0, "the screen there cannot show how to unlock them");
        Ok(note)
    }

    /// Follows changes of the screens.
    fn update(&self) {
        let (who, seen) = (self.who.clone(), self.seen.clone());
        DispatchQueue::main().exec_async(move || {
            if put(&who) > 0 {
                *lock(&seen) = Instant::now();
            }
        });
    }

    fn is_shown(&self) -> bool {
        lock(&self.seen).elapsed() < MISSING
    }

    fn hide(&self) {
        DispatchQueue::main().exec_async(close);
    }
}

impl Drop for Note {
    fn drop(&mut self) {
        self.hide();
    }
}

fn close() {
    for window in WINDOWS.take().1 {
        window.close();
    }
}

/// Returns how many there are now.
fn put(who: &str) -> usize {
    let main = MainThreadMarker::new().expect("the main queue runs on the main thread");
    let screens = NSScreen::screens(main);
    // Without the menu bar.
    let areas: Vec<CGRect> = screens.iter().map(|screen| screen.visibleFrame()).collect();
    if WINDOWS.with_borrow(|(before, _)| *before != areas) {
        close();
        let windows = screens.iter().zip(&areas).filter_map(|(screen, area)| {
            let scale = screen.backingScaleFactor();
            let picture = lock_note::picture(who, scale as f32)?;
            let image = to_image(picture.data(), picture.width() as usize, picture.height() as usize)?;
            let size = CGSize::new(f64::from(picture.width()) / scale, f64::from(picture.height()) / scale);
            let origin = CGPoint::new(
                area.origin.x + (area.size.width - size.width) / 2.0,
                area.origin.y + area.size.height - size.height,
            );
            let window = cover(main, CGRect::new(origin, size));
            let view = NSImageView::new(main);
            view.setFrame(CGRect::new(CGPoint::ZERO, size));
            view.setImageScaling(NSImageScaling::ScaleAxesIndependently);
            view.setImage(Some(&image));
            window.setContentView(Some(&view));
            window.orderFrontRegardless();
            Some(window)
        });
        let windows = windows.collect();
        WINDOWS.set((areas, windows));
    }
    WINDOWS.with_borrow(|(_, windows)| windows.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_what_is_ours() {
        let event = CGEvent::new_keyboard_event(None, ESC as u16, true).unwrap();
        assert!(!is_ours(&event));
        CGEvent::set_integer_value_field(Some(&event), CGEventField::EventSourceUserData, OURS);
        assert!(is_ours(&event));
        assert_eq!(action(CGEventType::KeyDown, &event, &Filter::new(ESC, [])), Action::Press(ESC));
    }
}
