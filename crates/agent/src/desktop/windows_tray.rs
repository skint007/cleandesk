//! The icon in the taskbar's corner on Windows. The agent runs as SYSTEM, but on the user's desktop, where it may
//! show one.

use std::io;
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex};

use tiny_skia::Pixmap;
use tokio::sync::mpsc;
use tracing::warn;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::*;
use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::native::wide;
use super::tray::{Choice, Entry, PROGRAM, Status, Tray};
use super::windows_notice::{dpi_aware, prefers_dark};
use crate::lock;

/// From the taskbar, about the pointer on our icon.
const WM_ICON: u32 = WM_APP + 1;
/// There is a new status.
const WM_STATUS: u32 = WM_APP + 2;
const TIMER: usize = 1;

/// Shows the icon for as long as there is a status.
pub(super) fn show(mut tray: Tray) {
    let status = Arc::new(Mutex::new(tray.status.borrow_and_update().clone()));
    let (window_tx, window) = tokio::sync::oneshot::channel();
    std::thread::spawn({
        let status = status.clone();
        move || {
            if let Err(e) = run(status, tray.choices, window_tx) {
                warn!("there is no icon in the taskbar: {e}");
            }
        }
    });
    tokio::spawn(async move {
        // A number, because pointers cannot be sent between threads.
        let Ok(window) = window.await else { return };
        let post = |msg| unsafe { PostMessageW(window as HWND, msg, 0, 0) };
        while tray.status.changed().await.is_ok() {
            let new = tray.status.borrow_and_update().clone();
            if new.closing {
                // Windows would keep the icon until someone points at it.
                break;
            }
            *lock(&status) = new;
            post(WM_STATUS);
        }
        post(WM_CLOSE);
    });
}

struct Icon {
    window: HWND,
    status: Arc<Mutex<Status>>,
    choices: mpsc::UnboundedSender<Choice>,
    image: HICON,
    added: bool,
    /// What Windows sends when there is a new taskbar, which knows nothing of us.
    new_taskbar: u32,
}

fn run(
    status: Arc<Mutex<Status>>,
    choices: mpsc::UnboundedSender<Choice>,
    ready: tokio::sync::oneshot::Sender<usize>,
) -> io::Result<()> {
    dpi_aware();
    unsafe {
        let class = wide("CleanDeskTray");
        let mut description: WNDCLASSW = std::mem::zeroed();
        description.lpfnWndProc = Some(handle);
        description.hInstance = GetModuleHandleW(null());
        description.lpszClassName = class.as_ptr();
        RegisterClassW(&description);
        // Never visible. It has to be a normal one, because others do not hear of a new taskbar.
        let window = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class.as_ptr(),
            wide("CleanDesk").as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        if window.is_null() {
            return Err(io::Error::last_os_error());
        }
        let new_taskbar = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
        // Programs with more rights do not get messages from the taskbar otherwise.
        for msg in [WM_ICON, new_taskbar] {
            ChangeWindowMessageFilterEx(window, msg, MSGFLT_ALLOW, null_mut());
        }
        let mut icon = Icon { window, status, choices, image: null_mut(), added: false, new_taskbar };
        icon.update();
        // Only used through this pointer from here on, until it is taken back.
        SetWindowLongPtrW(window, GWLP_USERDATA, (&raw mut icon) as isize);
        SetTimer(window, TIMER, 5000, None);
        if ready.send(window as usize).is_ok() {
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                DispatchMessageW(&msg);
            }
        }
        SetWindowLongPtrW(window, GWLP_USERDATA, 0);
        icon.remove();
        DestroyWindow(window);
    }
    Ok(())
}

impl Icon {
    fn description(&self) -> NOTIFYICONDATAW {
        let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = self.window;
        data.uID = 1;
        data
    }

    /// Shows the current status.
    fn update(&mut self) {
        let status = lock(&self.status).clone();
        let mut data = self.description();
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        data.uCallbackMessage = WM_ICON;
        // With an end, and room for names of any length.
        let tip = wide(&format!("{PROGRAM}: {}", status.title()));
        let length = (tip.len() - 1).min(data.szTip.len() - 1);
        data.szTip[..length].copy_from_slice(&tip[..length]);
        unsafe {
            let size = GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForWindow(self.window).max(96));
            let image = status.icon(size.max(16) as u32).map_or(null_mut(), |icon| to_icon(&icon));
            data.hIcon = image;
            // Asks the taskbar rather than remembering whether it has the icon. Windows also announces a new
            // taskbar when only the scaling has changed, and does not add an icon that is still there.
            // Both fail while there is no taskbar, for example before anybody has signed in.
            self.added = Shell_NotifyIconW(NIM_MODIFY, &data) != 0 || Shell_NotifyIconW(NIM_ADD, &data) != 0;
            // Only now, because the taskbar has used the old one until here.
            if !self.image.is_null() {
                DestroyIcon(self.image);
            }
            self.image = image;
        }
    }

    fn remove(&mut self) {
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &self.description());
            if !self.image.is_null() {
                DestroyIcon(self.image);
            }
        }
    }
}

/// Makes the menus of this program light or dark. Windows has no official way to ask for that. This one has been
/// there since 2019, and many programs rely on it. Without it, menus are light.
fn theme_menus(dark: bool) {
    const SET_PREFERRED_APP_MODE: usize = 135;
    const FLUSH_MENU_THEMES: usize = 136;
    const FORCE_DARK: i32 = 2;
    const FORCE_LIGHT: i32 = 3;
    unsafe {
        let library = LoadLibraryExW(wide("uxtheme.dll").as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if library.is_null() {
            return;
        }
        let set_mode = GetProcAddress(library, SET_PREFERRED_APP_MODE as *const u8);
        let flush = GetProcAddress(library, FLUSH_MENU_THEMES as *const u8);
        if let (Some(set_mode), Some(flush)) = (set_mode, flush) {
            // SAFETY: the signatures that these two have.
            let set_mode: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(set_mode);
            let flush: unsafe extern "system" fn() = std::mem::transmute(flush);
            set_mode(if dark { FORCE_DARK } else { FORCE_LIGHT });
            flush();
        }
    }
}

/// Lets the user choose from the menu. Handles other messages in the meantime.
unsafe fn show_menu(window: HWND, status: &Status) -> Option<Choice> {
    // The user can have changed it since the last time.
    theme_menus(prefers_dark());
    unsafe {
        let menu = CreatePopupMenu();
        let entries = status.menu();
        for (index, entry) in entries.iter().enumerate() {
            let (flags, label) = match entry {
                Entry::Separator => (MF_SEPARATOR, ""),
                Entry::Text(label) => (MF_STRING | MF_GRAYED, label.as_str()),
                Entry::Action { label, chosen, choice } => {
                    let checked = if *chosen == Some(true) { MF_CHECKED } else { 0 };
                    let possible = if choice.is_some() { 0 } else { MF_GRAYED };
                    (MF_STRING | checked | possible, label.as_str())
                }
            };
            // `&` would underline the letter after it.
            AppendMenuW(menu, flags, index + 1, wide(&label.replace('&', "&&")).as_ptr());
        }
        let mut pointer = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pointer);
        // Without this, the menu stays open when the user clicks somewhere else.
        SetForegroundWindow(window);
        let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN;
        let chosen = TrackPopupMenuEx(menu, flags, pointer.x, pointer.y, window, null());
        DestroyMenu(menu);
        match entries.into_iter().nth((chosen as usize).checked_sub(1)?)? {
            Entry::Action { choice, .. } => choice,
            _ => None,
        }
    }
}

unsafe extern "system" fn handle(window: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        // SAFETY: set by `run` to an icon that outlives the window and is only used on this thread. The menu
        // handles messages while it is open, so no reference is kept across it.
        let icon = GetWindowLongPtrW(window, GWLP_USERDATA) as *mut Icon;
        if icon.is_null() {
            return DefWindowProcW(window, msg, wparam, lparam);
        }
        match msg {
            WM_ICON => {
                if matches!((lparam & 0xffff) as u32, WM_LBUTTONUP | WM_RBUTTONUP) {
                    let status = lock(&(*icon).status).clone();
                    if let Some(choice) = show_menu(window, &status) {
                        let _ = (*icon).choices.send(choice);
                    }
                }
            }
            WM_STATUS => (*icon).update(),
            WM_TIMER if !(*icon).added => (*icon).update(),
            WM_CLOSE => PostQuitMessage(0),
            // Later, because this can arrive in the middle of an update, which waits for the taskbar.
            msg if msg == (*icon).new_taskbar => _ = PostMessageW(window, WM_STATUS, 0, 0),
            _ => return DefWindowProcW(window, msg, wparam, lparam),
        }
        0
    }
}

/// Null if Windows does not take it.
fn to_icon(picture: &Pixmap) -> HICON {
    let size = picture.width() as i32;
    // Blue, green, red and alpha, without the colors multiplied by alpha.
    let color = picture.pixels().iter().map(|pixel| pixel.demultiply());
    let pixels: Vec<u8> = color.flat_map(|c| [c.blue(), c.green(), c.red(), c.alpha()]).collect();
    unsafe {
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size,
            // From top to bottom.
            biHeight: -size,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        };
        let mut bits = null_mut();
        let color = CreateDIBSection(null_mut(), &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if color.is_null() || bits.is_null() {
            return null_mut();
        }
        // SAFETY: the bitmap has this size.
        std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast(), pixels.len());
        // Not used, because the picture has alpha, but it has to be there.
        let mask = CreateBitmap(size, size, 1, 1, null());
        let parts = ICONINFO { fIcon: TRUE, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
        let icon = CreateIconIndirect(&parts);
        DeleteObject(color);
        DeleteObject(mask);
        icon
    }
}
