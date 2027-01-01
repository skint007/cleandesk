//! Shows the outline on Windows, with a thin window for each edge.

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use cleandesk_proto::Outline as Look;
use tracing::warn;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Shell::{FOLDERID_RoamingAppData, SHGetKnownFolderPath};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::marks::Attempts;
use super::native::{InputDesktop, check, same_area, size_of_area, wide};
use super::outline::Edges;
use crate::service::UserToken;

/// How often to get in front of the others again.
const RAISE: Duration = Duration::from_millis(500);

/// What the signed-in user has chosen. Read with their rights, because we have more.
pub(super) fn read() -> Option<Look> {
    match UserToken::signed_in() {
        UserToken::Token(token) => token.act_as(|| load(token.handle())),
        UserToken::Nobody => None,
        // Then we are that user.
        UserToken::NotAllowed => load(null_mut()),
    }
}

/// From the settings of the user that this token belongs to, or of our own if there is none.
fn load(token: HANDLE) -> Option<Look> {
    let mut path = null_mut();
    // SAFETY: Windows gives us a string that ends with a zero, or none, and it is ours to free.
    let settings = unsafe {
        let found = SHGetKnownFolderPath(&FOLDERID_RoamingAppData, 0, token, &mut path) == S_OK;
        let settings = (found && !path.is_null()).then(|| {
            let length = (0..).take_while(|at| *path.add(*at) != 0).count();
            PathBuf::from(OsString::from_wide(std::slice::from_raw_parts(path, length)))
        });
        CoTaskMemFree(path.cast());
        settings
    };
    Look::load(&settings?.join("cleandesk").join(Look::FILE))
}

pub(super) struct EdgeWindows<F> {
    look: Look,
    /// Where the selected screen is.
    selected: F,
    shown: Option<Shown>,
    /// The login screen and the question for an administrator are on another one.
    desktop: InputDesktop,
    attempts: Attempts,
}

struct Shown {
    area: RECT,
    windows: Vec<Window>,
    /// When they were last put in front of all others.
    raised: Instant,
}

impl<F: FnMut() -> Option<RECT>> EdgeWindows<F> {
    pub fn new(look: Look, selected: F) -> Self {
        let (desktop, attempts) = (InputDesktop::default(), Attempts::default());
        Self { look, selected, shown: None, desktop, attempts }
    }
}

impl<F: FnMut() -> Option<RECT>> Edges for EdgeWindows<F> {
    fn update(&mut self) {
        let area = (self.selected)();
        let wrong = |shown: &Shown| area.is_none_or(|area| !same_area(&shown.area, &area));
        if self.desktop.has_changed() || self.shown.as_ref().is_some_and(wrong) {
            self.shown = None;
            self.desktop.follow();
        }
        if self.shown.is_none()
            && self.attempts.allowed()
            && let Some(area) = area
        {
            match Shown::new(area, &self.look) {
                Ok(shown) => {
                    self.attempts.worked();
                    self.shown = Some(shown);
                }
                Err(e) => self.attempts.failed(&e),
            }
        }
        if let Some(shown) = &mut self.shown {
            shown.stay_in_front();
        }
        // Also draws the windows when they are new.
        // SAFETY: a message has numbers and a handle, and all of them may be zero. Windows fills it in before we pass it on.
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                DispatchMessageW(&msg);
            }
        }
    }
}

impl Shown {
    fn new(area: RECT, look: &Look) -> io::Result<Self> {
        let windows = (0..4).map(|_| Window::new(&area, look.color)).collect::<io::Result<Vec<_>>>()?;
        // They are on that screen already, so this is its scale.
        // SAFETY: the window is there for as long as `windows`.
        let dpi = unsafe { GetDpiForWindow(windows[0].0) }.max(96);
        let thickness = (look.thickness * dpi / 96) as i32;
        // While they are not visible yet, so that the viewer never sees them.
        if let Err(e) = windows.iter().try_for_each(Window::leave_out_of_capture) {
            // Before Windows 10 2004.
            warn!("the viewer sees the outline around the screen as well: {e}");
        }
        for (window, edge) in windows.iter().zip(edges(&area, thickness)) {
            window.show(&edge)?;
        }
        Ok(Self { area, windows, raised: Instant::now() })
    }

    /// Others that stay in front get there when someone uses them, and Windows says nothing about it. Changes nothing
    /// if there are none, because each of ours has its place in the order. The taskbar cannot be passed before
    /// something else is used.
    fn stay_in_front(&mut self) {
        if self.raised.elapsed() < RAISE {
            return;
        }
        self.raised = Instant::now();
        let mut behind = HWND_TOPMOST;
        for window in &self.windows {
            // SAFETY: both windows are there for as long as `self`. The first one is not a window, but a fixed value.
            unsafe { SetWindowPos(window.0, behind, 0, 0, 0, 0, KEEP | SWP_NOMOVE | SWP_NOSIZE) };
            behind = window.0;
        }
    }
}

const KEEP: SET_WINDOW_POS_FLAGS = SWP_NOACTIVATE | SWP_NOOWNERZORDER;

/// The strips along the inside of this area. The upper and the lower one have the corners.
fn edges(area: &RECT, thickness: i32) -> [RECT; 4] {
    let RECT { left, top, right, bottom } = *area;
    [
        RECT { left, top, right, bottom: top + thickness },
        RECT { left, top: bottom - thickness, right, bottom },
        RECT { left, top: top + thickness, right: left + thickness, bottom: bottom - thickness },
        RECT { left: right - thickness, top: top + thickness, right, bottom: bottom - thickness },
    ]
}

/// Filled with one color. Clicks go through it.
struct Window(HWND);

impl Window {
    /// Somewhere on this screen, and not visible yet.
    fn new(screen: &RECT, [r, g, b]: [u8; 3]) -> io::Result<Self> {
        let color = u32::from_le_bytes([r, g, b, 0]);
        // SAFETY: the strings outlive the calls, and the window's own procedure only uses the number that it is given.
        unsafe {
            let class = wide("CleanDeskOutline");
            let mut description: WNDCLASSW = std::mem::zeroed();
            description.lpfnWndProc = Some(procedure);
            description.hInstance = GetModuleHandleW(null());
            description.lpszClassName = class.as_ptr();
            // Fails if it is there already, which is fine. Otherwise creating the window fails.
            RegisterClassW(&description);
            let handle = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class.as_ptr(),
                null(),
                WS_POPUP,
                screen.left,
                screen.top,
                1,
                1,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let window = Self(handle);
            SetWindowLongPtrW(handle, GWLP_USERDATA, color as isize);
            check(SetLayeredWindowAttributes(handle, 0, 255, LWA_ALPHA))?;
            Ok(window)
        }
    }

    fn leave_out_of_capture(&self) -> io::Result<()> {
        // SAFETY: the window is there for as long as `self`, and belongs to this program, which Windows asks for.
        check(unsafe { SetWindowDisplayAffinity(self.0, WDA_EXCLUDEFROMCAPTURE) })
    }

    fn show(&self, edge: &RECT) -> io::Result<()> {
        let (width, height) = size_of_area(edge);
        // SAFETY: the window is there for as long as `self`.
        unsafe {
            check(SetWindowPos(
                self.0,
                HWND_TOPMOST,
                edge.left,
                edge.top,
                width,
                height,
                KEEP | SWP_SHOWWINDOW,
            ))
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: nobody else destroys it. This is the thread that has made it, because a handle is a pointer, which
        // keeps `self` from moving to another one.
        unsafe { DestroyWindow(self.0) };
    }
}

/// Only for Windows to call, for a window of ours.
unsafe extern "system" fn procedure(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: with this message, Windows passes a context to draw with. The brush is ours, and is not selected into it, so
    // it can go right after. All other messages go on to Windows as they came.
    unsafe {
        if message != WM_ERASEBKGND {
            return DefWindowProcW(window, message, wparam, lparam);
        }
        let mut area: RECT = std::mem::zeroed();
        GetClientRect(window, &mut area);
        let brush = CreateSolidBrush(GetWindowLongPtrW(window, GWLP_USERDATA) as COLORREF);
        FillRect(wparam as HDC, &area, brush);
        DeleteObject(brush);
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edges_do_not_overlap() {
        let area = RECT { left: -100, top: 50, right: 200, bottom: 250 };
        let covered: i32 = edges(&area, 10)
            .iter()
            .map(|edge| {
                let (width, height) = size_of_area(edge);
                width * height
            })
            .sum();
        assert_eq!(covered, 300 * 200 - 280 * 180);
    }
}
