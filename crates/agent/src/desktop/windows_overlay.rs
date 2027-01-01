//! Shows marks on Windows, in a window that covers the screen and that clicks pass through.

use std::io;
use std::ptr::{null, null_mut};

use tiny_skia::Pixmap;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::marks::{Area, Areas, Attempts, Place, Surface};
use super::native::wide;

pub(super) struct Overlay<F> {
    /// Where the selected screen is.
    selected: F,
    window: Option<Window>,
    /// Counts them.
    windows: u32,
    attempts: Attempts,
}

struct Window {
    handle: HWND,
    area: RECT,
    place: Place,
    dc: HDC,
    bitmap: HBITMAP,
    before: HGDIOBJ,
    /// The bitmap's contents, 4 bytes per pixel from the top left.
    pixels: *mut u8,
    /// What Windows did not show yet, because it did not let us.
    owed: Areas,
}

impl<F: FnMut() -> Option<RECT>> Overlay<F> {
    pub fn new(selected: F) -> Self {
        Self { selected, window: None, windows: 0, attempts: Attempts::default() }
    }

    /// Puts it in front of others that want to stay in front.
    pub fn raise(&self) {
        if let Some(window) = &self.window {
            let keep = SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOMOVE | SWP_NOSIZE;
            // SAFETY: the window is there for as long as we have it.
            unsafe { SetWindowPos(window.handle, HWND_TOPMOST, 0, 0, 0, 0, keep) };
        }
    }

    /// Whether Windows shows everything that it got from us.
    pub fn is_presented(&self) -> bool {
        self.window.as_ref().is_some_and(|window| window.owed.is_empty())
    }
}

impl<F: FnMut() -> Option<RECT>> Surface for Overlay<F> {
    fn prepare(&mut self) -> Option<Place> {
        let Some(area) = (self.selected)() else {
            self.hide();
            return None;
        };
        let same =
            |a: &RECT| (a.left, a.top, a.right, a.bottom) == (area.left, area.top, area.right, area.bottom);
        if self.window.as_ref().is_some_and(|window| !same(&window.area)) {
            self.window = None;
        }
        if self.window.is_none() && self.attempts.allowed() {
            self.windows += 1;
            match Window::new(area, self.windows) {
                Ok(window) => {
                    self.attempts.worked();
                    self.window = Some(window);
                }
                Err(e) => self.attempts.failed(&e),
            }
        }
        self.window.as_ref().map(|window| window.place)
    }

    fn present(&mut self, canvas: &Pixmap, changed: &[Area]) {
        if let Some(window) = &mut self.window {
            for area in changed {
                window.copy(canvas, *area);
            }
            window.update(changed);
        }
    }

    fn poll(&mut self, _canvas: &Pixmap) {
        if let Some(window) = &mut self.window {
            window.update(&[]);
        }
        // Other programs that send something to all windows would have to wait for ours.
        // SAFETY: a message has numbers and a handle, and all of them may be zero. Windows fills it in before we pass it on.
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                DispatchMessageW(&msg);
            }
        }
    }

    fn hide(&mut self) {
        self.window = None;
    }
}

impl Window {
    fn new(area: RECT, number: u32) -> io::Result<Self> {
        let (width, height) = (area.right - area.left, area.bottom - area.top);
        // SAFETY: the structures only have numbers, handles, and a function or none, so they may be zero. The strings end
        // with a zero and outlive the calls that they are for. The description of the bitmap is complete, and needs no
        // table of colors with 32 bits per pixel. What is there already goes with `window` if something fails.
        unsafe {
            let class = wide("CleanDeskOverlay");
            let mut description: WNDCLASSW = std::mem::zeroed();
            description.lpfnWndProc = Some(DefWindowProcW);
            description.hInstance = GetModuleHandleW(null());
            description.lpszClassName = class.as_ptr();
            // Fails if it is there already, which is fine. Otherwise creating the window fails.
            RegisterClassW(&description);
            let handle = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class.as_ptr(),
                null(),
                WS_POPUP,
                area.left,
                area.top,
                width,
                height,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let place = Place {
                screen: (area.left, area.top),
                window: number,
                width: width as u32,
                height: height as u32,
                scale: GetDpiForWindow(handle).max(96) as f32 / 96.0,
            };
            let dc = CreateCompatibleDC(null_mut());
            // From here on, dropping it cleans up.
            let mut window = Self {
                handle,
                area,
                place,
                dc,
                bitmap: null_mut(),
                before: null_mut(),
                pixels: null_mut(),
                owed: Areas::default(),
            };
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                // From top to bottom.
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..std::mem::zeroed()
            };
            let mut pixels = null_mut();
            window.bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut pixels, null_mut(), 0);
            if window.bitmap.is_null() || pixels.is_null() {
                return Err(io::Error::last_os_error());
            }
            window.pixels = pixels.cast();
            window.before = SelectObject(dc, window.bitmap);
            // All of it is transparent so far.
            window.update(&[Area { left: 0, top: 0, right: width as u32, bottom: height as u32 }]);
            ShowWindow(handle, SW_SHOWNOACTIVATE);
            Ok(window)
        }
    }

    fn copy(&mut self, canvas: &Pixmap, area: Area) {
        let row = self.place.width as usize * 4;
        // SAFETY: the bitmap has this size and lives as long as we do. Only this thread uses it, and Windows
        // is not reading it, because `update` waits until it is done.
        let pixels = unsafe {
            GdiFlush();
            std::slice::from_raw_parts_mut(self.pixels, row * self.place.height as usize)
        };
        for y in area.top as usize..area.bottom as usize {
            let line = y * row + area.left as usize * 4..y * row + area.right as usize * 4;
            let from = canvas.data()[line.clone()].as_chunks::<4>().0;
            for (to, [r, g, b, a]) in pixels[line].as_chunks_mut::<4>().0.iter_mut().zip(from) {
                *to = [*b, *g, *r, *a];
            }
        }
    }

    /// Shows these parts, and what is still owed. Fails for a moment while Windows shows something of its own, such as the
    /// question for an administrator.
    fn update(&mut self, changed: &[Area]) {
        let mut areas = std::mem::take(&mut self.owed);
        areas.extend(changed.iter().copied());
        for area in areas.iter() {
            if !self.show(area) {
                self.owed.add(*area);
            }
        }
    }

    /// Returns whether Windows has taken it.
    fn show(&self, changed: &Area) -> bool {
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let size = SIZE { cx: self.place.width as i32, cy: self.place.height as i32 };
        let origin = POINT { x: 0, y: 0 };
        let dirty = RECT {
            left: changed.left as i32,
            top: changed.top as i32,
            right: changed.right as i32,
            bottom: changed.bottom as i32,
        };
        let info = UPDATELAYEREDWINDOWINFO {
            cbSize: size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
            hdcDst: null_mut(),
            pptDst: null(),
            psize: &size,
            hdcSrc: self.dc,
            pptSrc: &origin,
            crKey: 0,
            pblend: &blend,
            dwFlags: ULW_ALPHA,
            prcDirty: &dirty,
        };
        // SAFETY: everything that the structure points to is above and outlives the call. The window is there for as long
        // as `self`, and so is the context, which has the bitmap.
        unsafe { UpdateLayeredWindowIndirect(self.handle, &info) != 0 }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: nobody else has any of these. The context gets its own bitmap back first, so that ours is not in use any
        // more. This is the thread that has made the window, because the pointers in `self` keep it from moving to
        // another one.
        unsafe {
            DestroyWindow(self.handle);
            if !self.before.is_null() {
                SelectObject(self.dc, self.before);
            }
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap);
            }
            DeleteDC(self.dc);
        }
    }
}
