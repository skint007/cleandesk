//! Keeps the window of a call where everyone sees it.

use std::time::Instant;

use anyhow::Result;
use tokio::runtime::Handle;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows_sys::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSGetActiveConsoleSessionId};
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

use super::native::is_normal_desktop_in_front;
use super::windows_lock::is_hidden;

/// From the right edge, and from the bottom, where the note is that names everybody who is connected. This leaves room for
/// the largest one.
const MARGIN: (i32, i32) = (12, 136);

pub(crate) struct Corner;

impl Corner {
    pub fn new(_: &Handle) -> Result<Self> {
        Ok(Self)
    }

    /// Puts the window where it has to be, above all others. Returns when someone could last see it, if they still can. To
    /// be called again and again.
    pub fn hold(&self, window: &impl HasWindowHandle) -> Option<Instant> {
        let now = Instant::now();
        Self::is_seen(window).then_some(now)
    }

    fn is_seen(window: &impl HasWindowHandle) -> bool {
        let Ok(handle) = window.window_handle() else { return false };
        let RawWindowHandle::Win32(handle) = handle.as_raw() else { return false };
        let window = handle.hwnd.get() as HWND;
        // SAFETY: the window belongs to this thread and is there for as long as the handle, and everything that Windows
        // fills in is large enough.
        unsafe {
            if IsIconic(window) != 0 {
                ShowWindow(window, SW_SHOWNOACTIVATE);
            }
            let (mut area, mut now): (RECT, RECT) = std::mem::zeroed();
            if SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut area).cast(), 0) == 0
                || GetWindowRect(window, &mut now) == 0
            {
                return false;
            }
            let scale = |value: i32| value * GetDpiForWindow(window) as i32 / 96;
            let left = area.right - (now.right - now.left) - scale(MARGIN.0);
            let top = area.bottom - (now.bottom - now.top) - scale(MARGIN.1);
            let keep = SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOSIZE;
            let is_placed = SetWindowPos(window, HWND_TOPMOST, left, top, 0, 0, keep) != 0;
            // Such as on another virtual desktop.
            let mut cloaked = 0u32;
            let attribute = DWMWA_CLOAKED as u32;
            let answer =
                DwmGetWindowAttribute(window, attribute, (&raw mut cloaked).cast(), size_of::<u32>() as u32);
            is_placed
                && answer >= 0
                && IsWindowVisible(window) != 0
                && IsIconic(window) == 0
                && cloaked == 0
                && is_normal_desktop_in_front()
                && !is_hidden()
                && has_screen()
        }
    }
}

/// Whether the screen of the computer shows our session, and not that of another user.
fn has_screen() -> bool {
    let mut ours = 0;
    // SAFETY: Windows writes one number there.
    unsafe {
        ProcessIdToSessionId(GetCurrentProcessId(), &mut ours) != 0 && ours == WTSGetActiveConsoleSessionId()
    }
}
