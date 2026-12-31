//! Keeps the window of a call where everyone sees it.

use anyhow::Result;
use tokio::runtime::Handle;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

use super::native::is_normal_desktop_in_front;

/// From the right edge, and from the bottom, where the note is that someone is connected.
const MARGIN: (i32, i32) = (12, 62);

pub(crate) struct Corner;

impl Corner {
    pub fn new(_: &Handle) -> Result<Self> {
        Ok(Self)
    }

    /// Puts the window where it has to be, above all others. Returns whether someone can see it. To be called again and
    /// again.
    pub fn hold(&self, window: &impl HasWindowHandle) -> bool {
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
            DwmGetWindowAttribute(window, attribute, (&raw mut cloaked).cast(), size_of::<u32>() as u32);
            is_placed
                && IsWindowVisible(window) != 0
                && IsIconic(window) == 0
                && cloaked == 0
                && is_normal_desktop_in_front()
        }
    }
}
