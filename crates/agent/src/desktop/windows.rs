//! Windows: GDI for the screen and `SendInput` for input.
//!
//! The service starts us as SYSTEM inside the signed-in session (see [`crate::service`]). That is
//! what allows following the display to the login screen and to administrator prompts, which live on
//! a separate desktop that ordinary programs cannot open.

use std::any::Any;
use std::ffi::c_void;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use cleandesk_proto::{Cursor, InputEvent, MouseButton, Screen, keys};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{info, warn};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::StationsAndDesktops::*;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::Ime::ImmDisableIME;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::outline::Outline;
use super::tray::Tray;
use super::windows_awake::Awake;
use super::windows_lock::WindowsLocker;
use super::windows_notice::{self, Shown};
use super::windows_outline::EdgeWindows;
use super::windows_overlay::Overlay;
use super::{
    Answer, Caller, Clipboard, Desktop, Frame, InputLock, Question, ScreenId, Screens, ScreensBackend,
    clipboard_helper, marks,
};
use crate::video::frame_channel;

const FRAME_TIME: Duration = Duration::from_millis(33);

pub async fn open() -> Result<Desktop> {
    windows_notice::dpi_aware();

    let (frame_tx, frames) = frame_channel();
    let areas = screen_areas();
    // The main screen always starts at the origin.
    let main = areas.iter().find(|(_, area)| (area.left, area.top) == (0, 0)).map(|(id, _)| *id);
    let (screens, backend) = Screens::new(main);
    report_screens(&backend, &areas);
    let screen_for_input = backend.clone();
    let marks = Box::new({
        let screens = backend.clone();
        move |who: &str| {
            let screens = screens.clone();
            let area = move || screens.pick(&screen_areas()).map(|(_, area)| area);
            marks::start(who.to_owned(), move || Ok(Overlay::new(area)))
        }
    });
    let outline = Outline::start({
        let screens = backend.clone();
        move |look| Ok(EdgeWindows::new(look, move || screens.pick(&screen_areas()).map(|(_, area)| area)))
    });
    let awake = Awake::start();
    std::thread::Builder::new().name("capture".into()).spawn(move || {
        let _until_the_end = (awake, outline);
        capture(&frame_tx, &backend);
    })?;
    let (input, mut events) = mpsc::channel(256);
    std::thread::Builder::new().name("input".into()).spawn(move || {
        let mut desktop = InputDesktop::default();
        while let Some(event) = events.blocking_recv() {
            desktop.follow();
            if let Err(e) = inject(event, &screen_for_input) {
                warn!("could not inject input: {e}");
            }
        }
    })?;
    let (clipboard, backend) = Clipboard::new();
    clipboard_helper::start(backend);
    let lock = InputLock::new(WindowsLocker);
    Ok(Desktop { frames, input, clipboard, screens, marks, lock })
}

pub fn show_tray(tray: Tray) {
    super::windows_tray::show(tray);
}

pub async fn ask(caller: &Caller) -> Result<Answer> {
    let (question, origin) = (caller.question(), caller.origin());
    let (answer_tx, answer) = oneshot::channel();
    // Takes the question away when the viewer gives up and drops us.
    let _shown = Shown::new(move |ready| {
        let _ = answer_tx.send(windows_notice::ask(
            &question,
            origin.as_deref(),
            windows_notice::Form::access(),
            ready,
        ));
    });
    answer.await?.context("could not ask for permission at the computer")
}

pub(super) async fn confirm(question: Question) -> Result<bool> {
    let (answer_tx, answer) = oneshot::channel();
    let _shown = Shown::new(move |ready| {
        let form = windows_notice::Form::new(&question);
        let _ = answer_tx.send(windows_notice::ask(&question.text, question.origin.as_deref(), form, ready));
    });
    Ok(answer.await?.context("could not ask at the computer")? == Answer::Once)
}

pub async fn announce(caller: &Caller) -> Box<dyn Any + Send> {
    let text = caller.announcement();
    Box::new(Shown::new(move |ready| {
        if let Err(e) = windows_notice::announce(&text, ready) {
            warn!("could not show who is connected: {e}");
        }
    }))
}

/// Keeps the calling thread on whichever desktop has the display: the normal one, or the secure one
/// used by the login screen and administrator prompts.
pub(super) struct InputDesktop {
    handle: HDESK,
    name: Vec<u16>,
    /// Where the thread was before. Not ours to close.
    before: HDESK,
}

impl Default for InputDesktop {
    fn default() -> Self {
        Self { handle: null_mut(), name: Vec::new(), before: null_mut() }
    }
}

impl InputDesktop {
    /// The desktop that has the display, and its name.
    fn front(access: u32) -> Option<(HDESK, Vec<u16>)> {
        // SAFETY: Windows writes at most as many bytes as we say, which is the size of `name`. The handle is a new one,
        // so nobody else can be using it when we close it.
        unsafe {
            let handle = OpenInputDesktop(0, FALSE, access);
            if handle.is_null() {
                // Not running as SYSTEM and the secure desktop is showing, or a switch in progress.
                return None;
            }
            let mut name = vec![0u16; 64];
            let bytes = size_of_val(name.as_slice()) as u32;
            let named =
                GetUserObjectInformationW(handle, UOI_NAME, name.as_mut_ptr().cast(), bytes, null_mut());
            if named == 0 {
                CloseDesktop(handle);
                return None;
            }
            Some((handle, name))
        }
    }

    /// The same, unless that is the one that we follow already.
    fn other(&self) -> Option<(HDESK, Vec<u16>)> {
        let (handle, name) = Self::front(GENERIC_ALL)?;
        if name == self.name {
            // SAFETY: `front` has opened this one for us, and no thread was put on it.
            unsafe { CloseDesktop(handle) };
            return None;
        }
        Some((handle, name))
    }

    /// Whether the one that we follow still has the display. If Windows does not say, it does not.
    pub fn is_in_front(&self) -> bool {
        let Some((handle, name)) = Self::front(GENERIC_ALL) else { return false };
        // SAFETY: `front` has opened this one for us, and no thread was put on it.
        unsafe { CloseDesktop(handle) };
        name == self.name
    }

    /// Whether the one that we follow is where the programs are.
    pub fn is_normal(&self) -> bool {
        is_normal(&self.name)
    }

    /// Whether [`Self::follow`] has something to do. A thread that has windows cannot follow.
    pub fn has_changed(&self) -> bool {
        let other = self.other();
        if let Some((handle, _)) = &other {
            // SAFETY: `front` has opened this one for us, and no thread was put on it.
            unsafe { CloseDesktop(*handle) };
        }
        other.is_some()
    }

    /// Returns whether the desktop changed.
    pub fn follow(&mut self) -> bool {
        let Some((handle, name)) = self.other() else { return false };
        // SAFETY: both handles are open, and the one that gets closed is not in use any more.
        unsafe {
            if self.handle.is_null() {
                self.before = GetThreadDesktop(GetCurrentThreadId());
                // Nobody types in the windows of such a thread. For those who do, Windows adds a hidden window that it
                // can keep after all others are gone, and then the thread cannot go to another desktop any more.
                ImmDisableIME(0);
            }
            if SetThreadDesktop(handle) == 0 {
                CloseDesktop(handle);
                return false;
            }
            if !self.handle.is_null() {
                CloseDesktop(self.handle);
            }
            self.handle = handle;
            self.name = name;
            true
        }
    }
}

impl Drop for InputDesktop {
    fn drop(&mut self) {
        if self.handle.is_null() {
            return;
        }
        // Windows does not close a desktop that a thread is on, and not even the end of the thread closes it then.
        // SAFETY: the thread's first desktop stays open for as long as the process, and nobody else has our handle.
        let closed = unsafe { SetThreadDesktop(self.before) != 0 && CloseDesktop(self.handle) != 0 };
        if !closed {
            warn!("a desktop stays open: {}", io::Error::last_os_error());
        }
    }
}

fn is_normal(desktop: &[u16]) -> bool {
    String::from_utf16_lossy(desktop).trim_end_matches('\0').eq_ignore_ascii_case("Default")
}

/// Whether the screen shows the desktop where the programs are, and not the lock screen or a question for an
/// administrator. Also works with the rights of a user, who may not even look at the others.
pub(super) fn is_normal_desktop_in_front() -> bool {
    let Some((handle, name)) = InputDesktop::front(DESKTOP_READOBJECTS) else { return false };
    // SAFETY: `front` has opened this one for us, and no thread was put on it.
    unsafe { CloseDesktop(handle) };
    is_normal(&name)
}

/// Where the screens are on the desktop that they form together, from left to right.
pub(super) fn screen_areas() -> Vec<(ScreenId, RECT)> {
    unsafe extern "system" fn add(monitor: HMONITOR, _: HDC, area: *mut RECT, list: LPARAM) -> i32 {
        // SAFETY: Windows passes a valid area, and `list` is the vector below.
        unsafe { (*(list as *mut Vec<(ScreenId, RECT)>)).push((screen_id(monitor), *area)) };
        TRUE
    }
    let mut areas: Vec<(ScreenId, RECT)> = Vec::new();
    // SAFETY: Windows only calls `add` until this returns. We do not touch the vector before that.
    unsafe { EnumDisplayMonitors(null_mut(), null(), Some(add), (&raw mut areas) as LPARAM) };
    areas.sort_by_key(|(_, area)| (area.left, area.top));
    areas
}

/// Made from the name of the output, such as `\\.\DISPLAY2`. The handle is another one after changes.
fn screen_id(monitor: HMONITOR) -> ScreenId {
    // SAFETY: the structure only has numbers, which may be zero. Its size tells Windows that it is the longer one, with
    // room for the name. Windows checks the handle, because a monitor can go away at any time.
    unsafe {
        let mut info: MONITORINFOEXW = std::mem::zeroed();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(monitor, (&raw mut info).cast()) == 0 {
            return monitor as ScreenId;
        }
        let mut hasher = DefaultHasher::new();
        info.szDevice.hash(&mut hasher);
        hasher.finish()
    }
}

fn report_screens(screens: &ScreensBackend, areas: &[(ScreenId, RECT)]) {
    let size = |area| {
        let (width, height) = size_of_area(area);
        Screen { width: width as u32, height: height as u32 }
    };
    screens.report(areas.iter().map(|(id, area)| (*id, size(area))).collect());
}

pub(super) fn size_of_area(area: &RECT) -> (i32, i32) {
    (area.right - area.left, area.bottom - area.top)
}

fn report_pointer(screens: &ScreensBackend, id: ScreenId, area: &RECT) {
    // SAFETY: it has numbers and a handle, and all of them may be zero.
    let mut info: CURSORINFO = unsafe { std::mem::zeroed() };
    info.cbSize = size_of::<CURSORINFO>() as u32;
    // SAFETY: Windows fills in the structure, and its size is set.
    let known = unsafe { GetCursorInfo(&mut info) } != 0 && info.flags & CURSOR_SHOWING != 0;
    let position = (info.ptScreenPos.x - area.left, info.ptScreenPos.y - area.top);
    let (width, height) = size_of_area(area);
    screens.report_pointer(
        id,
        known.then_some((position.0.into(), position.1.into())),
        (width.into(), height.into()),
    );
    // On another screen, it says nothing about this one.
    let here = known && (0..width).contains(&position.0) && (0..height).contains(&position.1);
    screens.report_cursor(if here { shape(info.hCursor) } else { Cursor::default() });
}

/// Programs that use one of the system's cursors all get the same handle.
fn shape(cursor: HCURSOR) -> Cursor {
    let shapes = [
        (IDC_ARROW, Cursor::Arrow),
        (IDC_IBEAM, Cursor::Text),
        (IDC_HAND, Cursor::Hand),
        (IDC_WAIT, Cursor::Wait),
        (IDC_APPSTARTING, Cursor::Progress),
        (IDC_CROSS, Cursor::Cross),
        (IDC_HELP, Cursor::Help),
        (IDC_NO, Cursor::NotAllowed),
        (IDC_SIZEALL, Cursor::Move),
        (IDC_SIZEWE, Cursor::ResizeHorizontal),
        (IDC_SIZENS, Cursor::ResizeVertical),
        (IDC_SIZENWSE, Cursor::ResizeNwSe),
        (IDC_SIZENESW, Cursor::ResizeNeSw),
    ];
    let found = shapes.into_iter().find(|(name, _)| {
        // SAFETY: the name is a number that stands for one of the system's own cursors. These are shared, so there is
        // nothing to free.
        let system = unsafe { LoadCursorW(null_mut(), *name) };
        system == cursor
    });
    found.map(|(_, shape)| shape).unwrap_or_default()
}

/// Publishes the selected screen whenever it changes, until nobody is watching.
fn capture(frames: &watch::Sender<Option<Arc<Frame>>>, screens: &ScreensBackend) {
    let mut desktop = InputDesktop::default();
    let mut screen: Option<ScreenCopy> = None;
    let mut published = None;
    let mut failing = false;
    while !frames.is_closed() {
        let started = Instant::now();
        let changed_desktop = desktop.follow();
        let areas = screen_areas();
        report_screens(screens, &areas);
        let Some((id, area)) = screens.pick(&areas) else {
            std::thread::sleep(FRAME_TIME);
            continue;
        };
        report_pointer(screens, id, &area);
        if changed_desktop || screen.as_ref().is_some_and(|screen| !same_area(&screen.area, &area)) {
            screen = None;
        }
        let result = match &mut screen {
            Some(screen) => Ok(screen),
            None => ScreenCopy::open(area).map(|opened| {
                let (width, height) = size_of_area(&area);
                info!("capturing {width}x{height}");
                screen.insert(opened)
            }),
        }
        .and_then(|screen| screen.grab());
        match result {
            Ok(frame) => {
                failing = false;
                let position = screens.position();
                let unchanged = published == Some(id)
                    && frames.borrow().as_ref().is_some_and(|last| {
                        last.screen == position && last.width == frame.width && last.bgra == frame.bgra
                    });
                if !unchanged {
                    screens.publish(frames, id, frame);
                    published = Some(id);
                }
            }
            Err(e) => {
                // Normal for a moment while Windows switches desktops.
                if !failing {
                    warn!("could not capture the screen, retrying: {e}");
                }
                failing = true;
                screen = None;
            }
        }
        std::thread::sleep(FRAME_TIME.saturating_sub(started.elapsed()));
    }
}

pub(super) fn same_area(a: &RECT, b: &RECT) -> bool {
    (a.left, a.top, a.right, a.bottom) == (b.left, b.top, b.right, b.bottom)
}

/// One screen and a bitmap to copy it into.
struct ScreenCopy {
    area: RECT,
    source: HDC,
    memory: HDC,
    bitmap: HBITMAP,
    pixels: *mut c_void,
}

impl ScreenCopy {
    fn open(area: RECT) -> io::Result<Self> {
        let size = size_of_area(&area);
        // SAFETY: the description is complete, needs no table of colors with 32 bits per pixel, and is only read during
        // the call. Windows refuses a bitmap without a size. Each of the calls copes with a null from the one before,
        // also those in `drop`.
        unsafe {
            let source = GetDC(null_mut());
            let memory = CreateCompatibleDC(source);
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size.0,
                // Negative means the first row is the top one.
                biHeight: -size.1,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..std::mem::zeroed()
            };
            let mut pixels = null_mut();
            let bitmap = CreateDIBSection(memory, &info, DIB_RGB_COLORS, &mut pixels, null_mut(), 0);
            // Dropping this on failure releases whatever was created.
            let screen = Self { area, source, memory, bitmap, pixels };
            if source.is_null() || memory.is_null() || bitmap.is_null() || pixels.is_null() {
                return Err(io::Error::last_os_error());
            }
            SelectObject(memory, bitmap);
            Ok(screen)
        }
    }

    fn grab(&mut self) -> io::Result<Frame> {
        let (width, height) = size_of_area(&self.area);
        // SAFETY: both contexts are open for as long as `self`. The bitmap is this large and lives as long as `self` too;
        // 32-bit rows have no padding. Windows writes nothing more to it after `GdiFlush`, and we do not either while
        // `pixels` is there.
        let pixels = unsafe {
            check(BitBlt(
                self.memory,
                0,
                0,
                width,
                height,
                self.source,
                self.area.left,
                self.area.top,
                SRCCOPY,
            ))?;
            GdiFlush();
            std::slice::from_raw_parts(self.pixels.cast::<u8>(), width as usize * height as usize * 4)
        };
        Frame::from_rows(pixels, width as usize, height as usize, width as usize * 4)
            .ok_or_else(|| io::Error::other("the screen has no size"))
    }
}

impl Drop for ScreenCopy {
    fn drop(&mut self) {
        // SAFETY: all of them are ours, and nobody uses them after this. The bitmap may go once the context that it was
        // selected into is gone. This is the thread that got the context of the screen, because the pointer in `self`
        // keeps it from moving to another one.
        unsafe {
            DeleteDC(self.memory);
            DeleteObject(self.bitmap);
            ReleaseDC(null_mut(), self.source);
        }
    }
}

/// Converts a position on the selected screen to one on the desktop that all screens form.
fn locate(x: u16, y: u16, area: &RECT) -> (i32, i32) {
    // SAFETY: it takes and returns nothing but numbers.
    let (left, top, width, height) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    let axis = |v: u16, from: i32, size: i32, all_from: i32, all: i32| {
        let pixel = f64::from(v) / f64::from(u16::MAX) * f64::from(size - 1) + f64::from(from - all_from);
        (pixel / f64::from((all - 1).max(1)) * f64::from(u16::MAX)).round() as i32
    };
    let size = size_of_area(area);
    (axis(x, area.left, size.0, left, width), axis(y, area.top, size.1, top, height))
}

fn inject(event: InputEvent, screens: &ScreensBackend) -> io::Result<()> {
    let mouse = |dx, dy, data: i32, flags| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx, dy, mouseData: data as _, dwFlags: flags, time: 0, dwExtraInfo: 0 },
        },
    };
    // One wheel notch.
    let notches = |v: f32| (v * 120.0).round() as i32;
    let inputs = match event {
        InputEvent::PointerMove { x, y } => {
            let Some((_, area)) = screens.pick(&screen_areas()) else { return Ok(()) };
            let (x, y) = locate(x, y, &area);
            vec![mouse(x, y, 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK)]
        }
        InputEvent::PointerButton { button, pressed } => {
            let (down, up, data) = match button {
                MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
                MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
                MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
                MouseButton::Back => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 1),
                MouseButton::Forward => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 2),
            };
            vec![mouse(0, 0, data, if pressed { down } else { up })]
        }
        InputEvent::Scroll { dx, dy } => {
            let mut inputs = Vec::new();
            if notches(dy) != 0 {
                // Windows counts up as positive.
                inputs.push(mouse(0, 0, -notches(dy), MOUSEEVENTF_WHEEL));
            }
            if notches(dx) != 0 {
                inputs.push(mouse(0, 0, notches(dx), MOUSEEVENTF_HWHEEL));
            }
            inputs
        }
        InputEvent::Key { code, pressed } => {
            let Some(key) = Key::from_evdev(code) else { return Ok(()) };
            let up = if pressed { 0 } else { KEYEVENTF_KEYUP };
            let (vk, scan, flags) = match key {
                Key::Scan(scan) => (0, scan, KEYEVENTF_SCANCODE),
                Key::Extended(scan) => (0, scan, KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY),
                Key::Virtual(vk) => (vk, 0, 0),
            };
            let ki = KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags | up, time: 0, dwExtraInfo: 0 };
            vec![INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } }]
        }
        InputEvent::ReleaseAll => vec![],
    };
    // SAFETY: the pointer and the number belong to the same list, and each entry has the part of the union filled in that
    // its type stands for.
    let sent = unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), size_of::<INPUT>() as i32) };
    if sent as usize == inputs.len() { Ok(()) } else { Err(io::Error::last_os_error()) }
}

#[derive(Debug, PartialEq, Eq)]
enum Key {
    Scan(u16),
    /// A scan code with the E0 prefix.
    Extended(u16),
    Virtual(u16),
}

impl Key {
    fn from_evdev(code: u16) -> Option<Self> {
        Some(match code {
            // Linux took these numbers from the PC scan codes.
            1..=83 | 86..=88 => Self::Scan(code),
            keys::INTL_RO => Self::Scan(0x73),
            keys::CONVERT => Self::Scan(0x79),
            keys::KANA => Self::Scan(0x70),
            keys::NON_CONVERT => Self::Scan(0x7b),
            keys::INTL_YEN => Self::Scan(0x7d),
            keys::KP_COMMA => Self::Scan(0x7e),
            keys::KP_EQUAL => Self::Scan(0x59),
            keys::F13..=keys::F23 => Self::Scan(0x64 + code - keys::F13),
            keys::F24 => Self::Scan(0x76),
            keys::KP_ENTER => Self::Extended(0x1c),
            keys::RIGHT_CTRL => Self::Extended(0x1d),
            keys::KP_SLASH => Self::Extended(0x35),
            keys::PRINT_SCREEN => Self::Extended(0x37),
            keys::RIGHT_ALT => Self::Extended(0x38),
            keys::HOME => Self::Extended(0x47),
            keys::UP => Self::Extended(0x48),
            keys::PAGE_UP => Self::Extended(0x49),
            keys::LEFT => Self::Extended(0x4b),
            keys::RIGHT => Self::Extended(0x4d),
            keys::END => Self::Extended(0x4f),
            keys::DOWN => Self::Extended(0x50),
            keys::PAGE_DOWN => Self::Extended(0x51),
            keys::INSERT => Self::Extended(0x52),
            keys::DELETE => Self::Extended(0x53),
            keys::LEFT_META => Self::Extended(0x5b),
            keys::RIGHT_META => Self::Extended(0x5c),
            keys::MENU => Self::Extended(0x5d),
            keys::MUTE => Self::Extended(0x20),
            keys::VOLUME_DOWN => Self::Extended(0x2e),
            keys::VOLUME_UP => Self::Extended(0x30),
            keys::NEXT_TRACK => Self::Extended(0x19),
            keys::PREV_TRACK => Self::Extended(0x10),
            keys::PLAY_PAUSE => Self::Extended(0x22),
            keys::STOP_TRACK => Self::Extended(0x24),
            // Its scan code is a sequence that SendInput cannot express.
            keys::PAUSE => Self::Virtual(VK_PAUSE),
            _ => return None,
        })
    }
}

pub(crate) fn check(ok: i32) -> io::Result<()> {
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

pub(crate) fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_codes() {
        assert_eq!(Key::from_evdev(keys::A), Some(Key::Scan(0x1e)));
        assert_eq!(Key::from_evdev(keys::F23), Some(Key::Scan(0x6e)));
        assert_eq!(Key::from_evdev(keys::DELETE), Some(Key::Extended(0x53)));
        assert_eq!(Key::from_evdev(0), None);
    }

    #[test]
    fn a_desktop_is_closed_when_nobody_follows_it_any_more() {
        let mut desktop = InputDesktop::default();
        // Not where there is no screen, or where we may not see what it shows.
        if !desktop.follow() {
            return;
        }
        let handle = desktop.handle;
        let is_open = || {
            let (mut name, mut size) = ([0u16; 64], 0);
            // SAFETY: the buffer has this size, and Windows checks the handle.
            unsafe {
                GetUserObjectInformationW(handle, UOI_NAME, name.as_mut_ptr().cast(), 128, &mut size) != 0
            }
        };
        assert!(is_open());
        drop(desktop);
        assert!(!is_open());
    }

    #[test]
    fn shapes_of_the_pointer() {
        // SAFETY: the names are numbers that stand for the system's own cursors.
        let system = |name| shape(unsafe { LoadCursorW(null_mut(), name) });
        assert_eq!(system(IDC_SIZEWE), Cursor::ResizeHorizontal);
        assert_eq!(system(IDC_IBEAM), Cursor::Text);
        assert_eq!(system(IDC_UPARROW), Cursor::Arrow);
        assert_eq!(shape(null_mut()), Cursor::Arrow);
    }
}
