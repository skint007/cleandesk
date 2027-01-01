//! Locks the computer's own keyboard and mouse on Windows, with hooks that see each event before anybody else does.
//!
//! What the viewer does goes through, because Windows marks everything that a program sends. The hooks are gone when we
//! end for any reason, and Windows goes on without them if we do not answer in time.
//!
//! They only work on the desktop where the programs are. Ctrl+Alt+Del cannot be caught, and what it opens is on another
//! desktop, as are the login screen and the question for an administrator. When one of these shows, the lock is over.

use std::cell::RefCell;
use std::io;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use cleandesk_proto::Lockable;
use tiny_skia::Pixmap;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromRect};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SESSION, WTS_SESSIONSTATE_UNLOCK, WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW,
    WTSSessionInfoEx,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
};
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE, VK_XBUTTON2};
use windows_sys::Win32::UI::Shell::{QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::input_lock::filter::{Action, Filter};
use super::input_lock::{Locker, Over, Report};
use super::lock_note;
use super::marks::{Area, Surface};
use super::native::{InputDesktop, check, same_area, screen_areas, size_of_area};
use super::windows_overlay::Overlay;

/// How often to look whether something has changed.
const TICK: Duration = Duration::from_millis(50);
/// How often to set the hooks again. Windows can remove one that was too slow, without telling us. This also gets us in
/// front of those that other programs have set since, which could keep Esc from us.
const RENEW: Duration = Duration::from_secs(1);
/// How long the note may be missing.
const MISSING: Duration = Duration::from_secs(3);
/// How long to wait for the release of the Esc that has unlocked them.
const LET_GO: Duration = Duration::from_secs(2);

const ELSEWHERE: &str = "Windows shows something of its own there, such as the login screen, the question for an \
                         administrator or what Ctrl+Alt+Del opens";

pub(super) struct WindowsLocker {
    /// Who the note says it was.
    pub who: String,
}

impl Locker for WindowsLocker {
    fn can(&self) -> Lockable {
        // The rest only matters when it starts, because it changes.
        Lockable::KeyboardAndMouse
    }

    fn hold(&self, report: &Report, over: &Over) -> Result<()> {
        let mut desktop = InputDesktop::default();
        desktop.follow();
        ensure!(desktop.is_normal() && desktop.is_in_front(), ELSEWHERE);
        let mut notes = Notes::new(&self.who);
        ensure!(notes.update() && !is_hidden(), "the screen there cannot show how to unlock them");
        if over.is_over() {
            return Ok(());
        }
        // Everything that the viewer does waits for us too.
        // SAFETY: this handle always stands for the thread that uses it, and does not have to be closed.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) };
        let mut _hooks = Hooks::set().context("Windows does not allow it")?;
        FILTER.set(Some(Filter::new(VK_ESCAPE.into(), keys_down())));
        let _timer = Timer::start()?;
        report.locked();
        let mut renewed = Instant::now();
        let mut unlocked: Option<Instant> = None;
        loop {
            // Windows calls the hooks while we wait here.
            // SAFETY: a message has numbers and a handle, and all of them may be zero.
            let mut msg: MSG = unsafe { std::mem::zeroed() };
            // SAFETY: Windows fills in the message.
            ensure!(unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } > 0, "Windows has ended it");
            // SAFETY: the message is the one that Windows has just filled in, and nobody has changed it.
            unsafe { DispatchMessageW(&msg) };
            if over.is_over() {
                return Ok(());
            }
            if let Some(unlocked) = unlocked {
                if with_filter(|filter| filter.is_done()) != Some(false) || unlocked.elapsed() >= LET_GO {
                    return Ok(());
                }
                continue;
            }
            if with_filter(|filter| filter.unlock(Instant::now())) == Some(true) {
                notes.shown.clear();
                report.unlocked_here();
                unlocked = Some(Instant::now());
                continue;
            }
            ensure!(desktop.is_in_front(), ELSEWHERE);
            if renewed.elapsed() >= RENEW {
                renewed = Instant::now();
                // The ones before go away once these are there.
                _hooks = Hooks::set().context("Windows does not allow it any more")?;
                ensure!(
                    notes.update() && !is_hidden(),
                    "the screen there does not show how to unlock them any more"
                );
            }
        }
    }
}

/// Whether something covers every window, also those in front: a game that has the screen for itself, a screen saver, or
/// the picture that Windows shows while the screen is locked. That one is on the same desktop as the programs, until someone wants to sign
/// in.
pub(super) fn is_hidden() -> bool {
    let (mut state, mut has_saver) = (0, FALSE);
    // SAFETY: Windows writes one number to each.
    let result = unsafe {
        SystemParametersInfoW(SPI_GETSCREENSAVERRUNNING, 0, (&raw mut has_saver).cast(), 0);
        SHQueryUserNotificationState(&mut state)
    };
    (result >= 0 && state == QUNS_RUNNING_D3D_FULL_SCREEN) || has_saver != FALSE || !is_unlocked()
}

/// Whether Windows says that our session is not locked. If it does not say, that counts as locked.
fn is_unlocked() -> bool {
    let (mut info, mut size) = (null_mut(), 0);
    // SAFETY: Windows returns this structure for this question, and it is there until we free it.
    unsafe {
        let session = WTS_CURRENT_SESSION;
        if WTSQuerySessionInformationW(null_mut(), session, WTSSessionInfoEx, &mut info, &mut size) == 0 {
            return false;
        }
        let answer = info.cast::<WTSINFOEXW>();
        let is_unlocked = size as usize >= size_of::<WTSINFOEXW>()
            && (*answer).Level == 1
            && (*answer).Data.WTSInfoExLevel1.SessionFlags as u32 == WTS_SESSIONSTATE_UNLOCK;
        WTSFreeMemory(info.cast());
        is_unlocked
    }
}

thread_local! {
    /// The hooks get nothing from us, but Windows calls them on the thread that has set them.
    static FILTER: RefCell<Option<Filter>> = const { RefCell::new(None) };
}

/// `None` if there is no lock. Never panics, because Windows is what calls us.
fn with_filter<R>(act: impl FnOnce(&mut Filter) -> R) -> Option<R> {
    FILTER.with(|filter| filter.try_borrow_mut().ok()?.as_mut().map(act))
}

/// Keys that are held. Buttons of the mouse need no care, because Windows does not repeat them.
fn keys_down() -> impl Iterator<Item = u32> {
    let after_the_buttons = u32::from(VK_XBUTTON2) + 1;
    // SAFETY: it takes and returns nothing but a number.
    (after_the_buttons..255).filter(|key| unsafe { GetAsyncKeyState(*key as i32) } < 0)
}

/// Both hooks, until this is dropped.
struct Hooks {
    _keyboard: Hook,
    _mouse: Hook,
}

struct Hook(HHOOK);

impl Hooks {
    fn set() -> io::Result<Self> {
        let set = |kind, procedure| {
            // SAFETY: the procedures are the right ones for these kinds and always there.
            let hook = unsafe { SetWindowsHookExW(kind, Some(procedure), GetModuleHandleW(null()), 0) };
            if hook.is_null() { Err(io::Error::last_os_error()) } else { Ok(Hook(hook)) }
        };
        Ok(Self { _keyboard: set(WH_KEYBOARD_LL, on_key)?, _mouse: set(WH_MOUSE_LL, on_mouse)? })
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        // SAFETY: `Hooks::set` got this hook, and nobody else has it. If Windows has removed it already, this only fails.
        unsafe { UnhookWindowsHookEx(self.0) };
    }
}

fn lets_through(is_injected: bool, action: Action) -> bool {
    with_filter(|filter| filter.lets_through(is_injected, action, Instant::now())).unwrap_or(true)
}

/// Only for Windows to call, as a hook of the kind `WH_KEYBOARD_LL`.
unsafe extern "system" fn on_key(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: with this code, Windows passes the address of such a structure, which is there until we return. The next
    // hook gets exactly what we got.
    unsafe {
        if code == HC_ACTION as i32 {
            let event = &*(lparam as *const KBDLLHOOKSTRUCT);
            let is_up = event.flags & LLKHF_UP != 0;
            let action = if is_up { Action::Release(event.vkCode) } else { Action::Press(event.vkCode) };
            if !lets_through(event.flags & (LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED) != 0, action) {
                return 1;
            }
        }
        CallNextHookEx(null_mut(), code, wparam, lparam)
    }
}

/// Only for Windows to call, as a hook of the kind `WH_MOUSE_LL`.
unsafe extern "system" fn on_mouse(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    /// No key has a number like this.
    const BUTTONS: u32 = 1000;
    // SAFETY: with this code, Windows passes the address of such a structure, which is there until we return. The next
    // hook gets exactly what we got.
    unsafe {
        if code == HC_ACTION as i32 {
            let event = &*(lparam as *const MSLLHOOKSTRUCT);
            let other_button = BUTTONS + 3 + (event.mouseData >> 16);
            let action = match wparam as u32 {
                WM_LBUTTONDOWN => Action::Press(BUTTONS),
                WM_LBUTTONUP => Action::Release(BUTTONS),
                WM_RBUTTONDOWN => Action::Press(BUTTONS + 1),
                WM_RBUTTONUP => Action::Release(BUTTONS + 1),
                WM_MBUTTONDOWN => Action::Press(BUTTONS + 2),
                WM_MBUTTONUP => Action::Release(BUTTONS + 2),
                WM_XBUTTONDOWN => Action::Press(other_button),
                WM_XBUTTONUP => Action::Release(other_button),
                _ => Action::Other,
            };
            if !lets_through(event.flags & (LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED) != 0, action) {
                return 1;
            }
        }
        CallNextHookEx(null_mut(), code, wparam, lparam)
    }
}

/// Wakes the thread regularly until this is dropped.
struct Timer(usize);

impl Timer {
    fn start() -> io::Result<Self> {
        // SAFETY: without a window and a function, it only sends messages to this thread.
        let timer = unsafe { SetTimer(null_mut(), 0, TICK.as_millis() as u32, None) };
        check((timer != 0).into())?;
        Ok(Self(timer))
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        // SAFETY: it takes nothing but the number of a timer, and only knows those of this thread.
        unsafe { KillTimer(null_mut(), self.0) };
    }
}

type Place = Box<dyn FnMut() -> Option<RECT>>;

/// Says on every screen who has locked the keyboard and how to unlock it.
struct Notes<'a> {
    who: &'a str,
    /// The screens that they are for.
    screens: Vec<RECT>,
    shown: Vec<Note>,
    /// When one of them was last there.
    seen: Instant,
}

struct Note {
    overlay: Overlay<Place>,
    picture: Pixmap,
    /// The number of the window that shows the picture already.
    window: Option<u32>,
}

impl<'a> Notes<'a> {
    fn new(who: &'a str) -> Self {
        Self { who, screens: Vec::new(), shown: Vec::new(), seen: Instant::now() - MISSING }
    }

    /// Puts them where they belong, in front of everything else. Returns false if there was none for too long.
    fn update(&mut self) -> bool {
        let screens: Vec<RECT> = screen_areas().into_iter().map(|(_, area)| area).collect();
        let is_same = screens.len() == self.screens.len()
            && screens.iter().zip(&self.screens).all(|(now, before)| same_area(now, before));
        if !is_same {
            self.shown = screens.iter().filter_map(|screen| Note::new(self.who, screen)).collect();
            self.screens = screens;
        }
        for note in &mut self.shown {
            if note.show() {
                self.seen = Instant::now();
            }
        }
        self.seen.elapsed() < MISSING
    }
}

impl Note {
    fn new(who: &str, screen: &RECT) -> Option<Self> {
        let (mut dpi, mut same) = (96, 96);
        // SAFETY: Windows reads the area and writes one number to each of the others, all during the calls.
        unsafe {
            let monitor = MonitorFromRect(screen, MONITOR_DEFAULTTONEAREST);
            GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut same);
        }
        let picture = lock_note::picture(who, dpi as f32 / 96.0)?;
        let (width, height) = (picture.width() as i32, picture.height() as i32);
        let left = screen.left + (size_of_area(screen).0 - width) / 2;
        let place = RECT { left, top: screen.top, right: left + width, bottom: screen.top + height };
        let place: Place = Box::new(move || Some(place));
        Some(Self { overlay: Overlay::new(place), picture, window: None })
    }

    /// Returns whether it is there.
    fn show(&mut self) -> bool {
        let Some(place) = self.overlay.prepare() else { return false };
        if self.window.replace(place.window) != Some(place.window) {
            let all = Area { left: 0, top: 0, right: self.picture.width(), bottom: self.picture.height() };
            self.overlay.present(&self.picture, all);
        }
        self.overlay.poll(&self.picture);
        self.overlay.raise();
        self.overlay.is_presented()
    }
}
