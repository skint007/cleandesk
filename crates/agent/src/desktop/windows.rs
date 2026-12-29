//! Windows: GDI for the screen and `SendInput` for input.
//!
//! The service starts us as SYSTEM inside the signed-in session (see [`crate::service`]). That is
//! what allows following the display to the login screen and to administrator prompts, which live on
//! a separate desktop that ordinary programs cannot open.

use std::any::Any;
use std::ffi::c_void;
use std::io;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use cleandesk_proto::{InputEvent, MouseButton, Screen, keys};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::RemoteDesktop::*;
use windows_sys::Win32::System::StationsAndDesktops::*;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::{Clipboard, Desktop, Frame, Screens, ScreensBackend, clipboard_helper};
use crate::video::frame_channel;

const FRAME_TIME: Duration = Duration::from_millis(33);
const ASK_SECONDS: u32 = 30;

pub async fn open() -> Result<Desktop> {
    // Without this, Windows reports scaled-down sizes on high-DPI screens. Fails if already set.
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };

    let (frame_tx, frames) = frame_channel();
    let (screens, backend) = Screens::new(primary_screen());
    let screen_for_input = backend.clone();
    std::thread::Builder::new().name("capture".into()).spawn(move || capture(&frame_tx, &backend))?;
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
    Ok(Desktop { frames, input, clipboard, screens })
}

pub async fn ask(viewer: &str) -> Result<bool> {
    let text = format!("{viewer} wants to view and control this computer, including its files.\n\nAllow it?");
    let answer = tokio::task::spawn_blocking(move || {
        let (title, text) = (wide("CleanDesk"), wide(&text));
        let mut answer = 0;
        let shown = unsafe {
            WTSSendMessageW(
                WTS_CURRENT_SERVER_HANDLE,
                WTS_CURRENT_SESSION,
                title.as_ptr(),
                // Lengths are in bytes, without the terminator.
                (title.len() as u32 - 1) * 2,
                text.as_ptr(),
                (text.len() as u32 - 1) * 2,
                MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_SYSTEMMODAL,
                ASK_SECONDS,
                &mut answer,
                TRUE,
            )
        };
        check(shown).map(|()| answer)
    });
    Ok(answer.await?.context("could not ask for permission at the computer")? == IDYES)
}

pub async fn announce(viewer: &str) -> Box<dyn Any + Send> {
    let text = format!("{viewer} is connected to this computer");
    let (thread_tx, thread) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        if let Err(e) = show_banner(&text, thread_tx) {
            warn!("could not show who is connected: {e}");
        }
    });
    match thread.await {
        Ok(thread) => Box::new(Banner(thread)),
        Err(_) => Box::new(()),
    }
}

/// Runs `show_banner` on the thread with this id until dropped.
struct Banner(u32);

impl Drop for Banner {
    fn drop(&mut self) {
        unsafe { PostThreadMessageW(self.0, WM_QUIT, 0, 0) };
    }
}

/// Shows a small window above the taskbar until the thread gets `WM_QUIT`.
fn show_banner(text: &str, ready: tokio::sync::oneshot::Sender<u32>) -> io::Result<()> {
    let (class, text) = (wide("STATIC"), wide(text));
    unsafe {
        let mut area: RECT = std::mem::zeroed();
        check(SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut area).cast(), 0))?;
        let dpi = GetDpiForSystem() as i32;
        let scale = |v: i32| v * dpi / 96;
        let (width, height) = (scale(340), scale(32));
        let window = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class.as_ptr(),
            text.as_ptr(),
            // SS_CENTER | SS_CENTERIMAGE | SS_ENDELLIPSIS
            WS_POPUP | WS_BORDER | WS_VISIBLE | 0x1 | 0x200 | 0x4000,
            area.right - width - scale(12),
            area.bottom - height - scale(12),
            width,
            height,
            null_mut(),
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        if window.is_null() {
            return Err(io::Error::last_os_error());
        }
        SendMessageW(window, WM_SETFONT, GetStockObject(DEFAULT_GUI_FONT) as usize, 1);
        let mut msg: MSG = std::mem::zeroed();
        // Creates the message queue, so that a quit message cannot arrive too early.
        PeekMessageW(&mut msg, null_mut(), 0, 0, PM_NOREMOVE);
        if ready.send(GetCurrentThreadId()).is_ok() {
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        DestroyWindow(window);
    }
    Ok(())
}

/// Keeps the calling thread on whichever desktop has the display: the normal one, or the secure one
/// used by the login screen and administrator prompts.
struct InputDesktop {
    handle: HDESK,
    name: Vec<u16>,
}

impl Default for InputDesktop {
    fn default() -> Self {
        Self { handle: null_mut(), name: Vec::new() }
    }
}

impl InputDesktop {
    /// Returns whether the desktop changed.
    fn follow(&mut self) -> bool {
        unsafe {
            let handle = OpenInputDesktop(0, FALSE, GENERIC_ALL);
            if handle.is_null() {
                // Not running as SYSTEM and the secure desktop is showing, or a switch in progress.
                return false;
            }
            let mut name = vec![0u16; 64];
            let bytes = size_of_val(name.as_slice()) as u32;
            let named =
                GetUserObjectInformationW(handle, UOI_NAME, name.as_mut_ptr().cast(), bytes, null_mut());
            if named == 0 || name == self.name || SetThreadDesktop(handle) == 0 {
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
        // The thread is about to end; a desktop in use by a thread cannot be closed, only leaked.
        if !self.handle.is_null() {
            unsafe { CloseDesktop(self.handle) };
        }
    }
}

/// Where the screens are on the desktop that they form together, from left to right.
fn screen_areas() -> Vec<RECT> {
    unsafe extern "system" fn add(_: HMONITOR, _: HDC, area: *mut RECT, list: LPARAM) -> i32 {
        // SAFETY: Windows passes a valid area, and `list` is the vector below.
        unsafe { (*(list as *mut Vec<RECT>)).push(*area) };
        TRUE
    }
    let mut areas: Vec<RECT> = Vec::new();
    unsafe { EnumDisplayMonitors(null_mut(), null(), Some(add), (&raw mut areas) as LPARAM) };
    areas.sort_by_key(|area| (area.left, area.top));
    areas
}

/// The main screen always starts at the origin.
fn primary_screen() -> usize {
    screen_areas().iter().position(|area| (area.left, area.top) == (0, 0)).unwrap_or(0)
}

fn size_of_area(area: &RECT) -> (i32, i32) {
    (area.right - area.left, area.bottom - area.top)
}

fn report_pointer(screens: &ScreensBackend, area: &RECT) {
    let mut info: CURSORINFO = unsafe { std::mem::zeroed() };
    info.cbSize = size_of::<CURSORINFO>() as u32;
    let known = unsafe { GetCursorInfo(&mut info) } != 0 && info.flags & CURSOR_SHOWING != 0;
    let position = (info.ptScreenPos.x - area.left, info.ptScreenPos.y - area.top);
    let (width, height) = size_of_area(area);
    screens.report_pointer(
        known.then_some((position.0.into(), position.1.into())),
        (width.into(), height.into()),
    );
}

/// Publishes the selected screen whenever it changes, until nobody is watching.
fn capture(frames: &watch::Sender<Option<Arc<Frame>>>, screens: &ScreensBackend) {
    let mut desktop = InputDesktop::default();
    let mut screen: Option<ScreenCopy> = None;
    let mut failing = false;
    while !frames.is_closed() {
        let started = Instant::now();
        let changed_desktop = desktop.follow();
        let areas = screen_areas();
        screens.report(
            areas
                .iter()
                .map(size_of_area)
                .map(|(width, height)| Screen { width: width as u32, height: height as u32 })
                .collect(),
        );
        let index = screens.index(areas.len());
        let Some(area) = areas.get(index).copied() else {
            std::thread::sleep(FRAME_TIME);
            continue;
        };
        report_pointer(screens, &area);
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
        .and_then(|screen| screen.grab(index));
        match result {
            Ok(frame) => {
                failing = false;
                let unchanged = frames
                    .borrow()
                    .as_ref()
                    .is_some_and(|last| last.screen == frame.screen && last.bgra == frame.bgra);
                if !unchanged {
                    screens.publish(frames, frame);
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

fn same_area(a: &RECT, b: &RECT) -> bool {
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

    fn grab(&mut self, index: usize) -> io::Result<Frame> {
        let (width, height) = size_of_area(&self.area);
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
            // SAFETY: the bitmap is this large and lives as long as `self`; 32-bit rows have no padding.
            std::slice::from_raw_parts(self.pixels.cast::<u8>(), width as usize * height as usize * 4)
        };
        Frame::from_rows(index, pixels, width as usize, height as usize, width as usize * 4)
            .ok_or_else(|| io::Error::other("the screen has no size"))
    }
}

impl Drop for ScreenCopy {
    fn drop(&mut self) {
        unsafe {
            DeleteDC(self.memory);
            DeleteObject(self.bitmap);
            ReleaseDC(null_mut(), self.source);
        }
    }
}

/// Converts a position on the selected screen to one on the desktop that all screens form.
fn locate(x: u16, y: u16, area: &RECT) -> (i32, i32) {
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
            let areas = screen_areas();
            let Some(area) = screens.pick(&areas) else { return Ok(()) };
            let (x, y) = locate(x, y, area);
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
}
