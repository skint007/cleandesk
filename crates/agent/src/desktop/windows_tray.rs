//! The icon in the taskbar's corner on Windows. The agent runs as SYSTEM, but on the user's desktop, where it may
//! show one.

use std::cell::{Cell, RefCell};
use std::io;
use std::ptr::{null, null_mut};
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};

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
use crate::{call, lock};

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
        // SAFETY: these messages carry no addresses. Windows checks the handle, in case the window is gone already.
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

thread_local! {
    /// What belongs to the window of this thread. Not kept in the window, where every program can read it, and those
    /// with as many rights as we have can change it.
    static ICON: RefCell<Option<Rc<Icon>>> = const { RefCell::new(None) };
}

/// Windows can call [`handle`] while another call of it is waiting, so nobody ever has this for themselves alone.
struct Icon {
    window: HWND,
    status: Arc<Mutex<Status>>,
    choices: mpsc::UnboundedSender<Choice>,
    image: Cell<HICON>,
    added: Cell<bool>,
    /// Whether an update is waiting for the taskbar.
    updating: Cell<bool>,
    /// What Windows sends when there is a new taskbar, which knows nothing of us.
    new_taskbar: u32,
}

fn run(
    status: Arc<Mutex<Status>>,
    choices: mpsc::UnboundedSender<Choice>,
    ready: tokio::sync::oneshot::Sender<usize>,
) -> io::Result<()> {
    dpi_aware();
    // SAFETY: the structures only have numbers, handles, and a function or none, so they may be zero. The strings end with
    // a zero and outlive the calls that they are for. Windows calls `handle` on this thread, and it is always there,
    // because it is part of the program. The window is ours, and there until the last line.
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
        let icon = Rc::new(Icon::new(window, status, choices, new_taskbar));
        ICON.set(Some(icon.clone()));
        icon.update();
        SetTimer(window, TIMER, 5000, None);
        if ready.send(window as usize).is_ok() {
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                DispatchMessageW(&msg);
            }
        }
        ICON.set(None);
        icon.remove();
        DestroyWindow(window);
    }
    Ok(())
}

impl Icon {
    fn new(
        window: HWND,
        status: Arc<Mutex<Status>>,
        choices: mpsc::UnboundedSender<Choice>,
        new_taskbar: u32,
    ) -> Self {
        let (image, added, updating) = (Cell::new(null_mut()), Cell::new(false), Cell::new(false));
        Self { window, status, choices, image, added, updating, new_taskbar }
    }

    fn description(&self) -> NOTIFYICONDATAW {
        // SAFETY: it only has numbers and handles, and all of them may be zero.
        let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = self.window;
        data.uID = 1;
        data
    }

    /// Shows the current status. Must not be called while that is going on already.
    fn update(&self) {
        self.updating.set(true);
        let status = lock(&self.status).clone();
        let mut data = self.description();
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        data.uCallbackMessage = WM_ICON;
        // With an end, and room for names of any length.
        let tip = wide(&format!("{PROGRAM}: {}", status.title()));
        let length = (tip.len() - 1).min(data.szTip.len() - 1);
        data.szTip[..length].copy_from_slice(&tip[..length]);
        // SAFETY: the description has its size and is only read during the calls. The image from before is ours, and
        // `self` has the new one by the time that it goes.
        unsafe {
            let size = GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForWindow(self.window).max(96));
            let image = status.icon(size.max(16) as u32).map_or(null_mut(), |icon| to_icon(&icon));
            data.hIcon = image;
            // Asks the taskbar rather than remembering whether it has the icon. Windows also announces a new
            // taskbar when only the scaling has changed, and does not add an icon that is still there.
            // Both fail while there is no taskbar, for example before anybody has signed in.
            let added = Shell_NotifyIconW(NIM_MODIFY, &data) != 0 || Shell_NotifyIconW(NIM_ADD, &data) != 0;
            self.added.set(added);
            // Only now, because the taskbar has used the old one until here.
            let before = self.image.replace(image);
            if !before.is_null() {
                DestroyIcon(before);
            }
        }
        self.updating.set(false);
    }

    fn remove(&self) {
        // SAFETY: the description has its size and is only read during the call. The image is ours, and `self` has none
        // any more by the time that it goes.
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &self.description());
            let image = self.image.replace(null_mut());
            if !image.is_null() {
                DestroyIcon(image);
            }
        }
    }
}

/// Makes the menus of this program light or dark. Windows has no official way to ask for that. This one has been
/// there since 2019, and many programs rely on it. Without it, menus are light.
fn theme_menus(dark: bool) {
    const FORCE_DARK: i32 = 2;
    const FORCE_LIGHT: i32 = 3;
    static FUNCTIONS: OnceLock<Option<(SetMode, Flush)>> = OnceLock::new();
    if let Some((set_mode, flush)) = FUNCTIONS.get_or_init(theme_functions) {
        // SAFETY: both only take numbers, and the library that they are in stays loaded.
        unsafe {
            set_mode(if dark { FORCE_DARK } else { FORCE_LIGHT });
            flush();
        }
    }
}

type SetMode = unsafe extern "system" fn(i32) -> i32;
type Flush = unsafe extern "system" fn();

/// They only have numbers, no names.
fn theme_functions() -> Option<(SetMode, Flush)> {
    const SET_PREFERRED_APP_MODE: usize = 135;
    const FLUSH_MENU_THEMES: usize = 136;
    // SAFETY: the library is the one of Windows, whose folder is the only place where we look. Nothing unloads it. Windows
    // does not document the two. But since Windows 10 1809, the first number has had a function that takes one number, and
    // the second one a function that takes nothing, and we only support Windows 11. An address below 65536 stands for a number instead of a name.
    unsafe {
        let library = LoadLibraryExW(wide("uxtheme.dll").as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if library.is_null() {
            return None;
        }
        let set_mode = GetProcAddress(library, SET_PREFERRED_APP_MODE as *const u8)?;
        let flush = GetProcAddress(library, FLUSH_MENU_THEMES as *const u8)?;
        Some((
            std::mem::transmute::<unsafe extern "system" fn() -> isize, SetMode>(set_mode),
            std::mem::transmute::<unsafe extern "system" fn() -> isize, Flush>(flush),
        ))
    }
}

/// Lets the user choose from the menu. Handles other messages in the meantime.
///
/// The window has to belong to this thread.
unsafe fn show_menu(window: HWND, status: &Status) -> Option<Choice> {
    // The user can have changed it since the last time.
    theme_menus(prefers_dark());
    // SAFETY: the menu is ours, and goes after its last use. Windows copies the labels, which end with a zero, and writes
    // to the pointer's position only during that call.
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
        // If the window of a call is in the way, the menu opens beside it, so that the way there does not lead across it.
        let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN;
        let call = call_window(status)
            .map(|area| TPMPARAMS { cbSize: size_of::<TPMPARAMS>() as u32, rcExclude: area });
        let around = call.as_ref().map_or(null(), |call| &raw const *call);
        let chosen = TrackPopupMenuEx(menu, flags, pointer.x, pointer.y, window, around);
        // Microsoft's advice. Otherwise, the next menu can close by itself if it is opened right after this one.
        PostMessageW(window, WM_NULL, 0, 0);
        DestroyMenu(menu);
        match entries.into_iter().nth((chosen as usize).checked_sub(1)?)? {
            Entry::Action { choice, .. } => choice,
            _ => None,
        }
    }
}

/// Where the window of a call is. It says that the microphone is on, so it stays above everything else, also above a menu.
fn call_window(status: &Status) -> Option<RECT> {
    status.connected.iter().filter(|_| status.calling).find_map(|person| {
        let title = wide(&call::window::title(&person.name));
        // SAFETY: the title ends with a zero and outlives the call, and Windows writes to the area only during that.
        // If the window is gone by then, Windows says so.
        unsafe {
            let window = FindWindowW(null(), title.as_ptr());
            let mut area = std::mem::zeroed();
            (!window.is_null() && GetWindowRect(window, &mut area) != 0).then_some(area)
        }
    })
}

unsafe extern "system" fn handle(window: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let icon = ICON.with_borrow(Clone::clone);
    // SAFETY: Windows calls this on the thread of the window. None of what we look at is an address, and the rest goes on
    // to Windows as it came.
    unsafe {
        let Some(icon) = icon else { return DefWindowProcW(window, msg, wparam, lparam) };
        match msg {
            // In the middle of an update, which waits for the taskbar. Only messages that others send get here then, and
            // not those that are posted, so this comes once the update is done.
            WM_ICON | WM_STATUS if icon.updating.get() => _ = PostMessageW(window, msg, wparam, lparam),
            WM_ICON => {
                if matches!((lparam & 0xffff) as u32, WM_LBUTTONUP | WM_RBUTTONUP) {
                    let status = lock(&icon.status).clone();
                    if let Some(choice) = show_menu(window, &status) {
                        let _ = icon.choices.send(choice);
                    }
                }
            }
            WM_STATUS => icon.update(),
            WM_TIMER if !icon.added.get() && !icon.updating.get() => icon.update(),
            WM_CLOSE => PostQuitMessage(0),
            // Later, because this can arrive in the middle of an update too.
            msg if msg == icon.new_taskbar => _ = PostMessageW(window, WM_STATUS, 0, 0),
            _ => return DefWindowProcW(window, msg, wparam, lparam),
        }
        0
    }
}

/// Null if Windows does not take it.
fn to_icon(picture: &Pixmap) -> HICON {
    let (width, height) = (picture.width() as i32, picture.height() as i32);
    // Blue, green, red and alpha, without the colors multiplied by alpha.
    let color = picture.pixels().iter().map(|pixel| pixel.demultiply());
    let pixels: Vec<u8> = color.flat_map(|c| [c.blue(), c.green(), c.red(), c.alpha()]).collect();
    // SAFETY: the description is complete, needs no table of colors with 32 bits per pixel, and is only read during the
    // call. The bitmap has as many bytes as `pixels`, because both have this width and height, and 32-bit rows have no
    // padding. The icon has copies of both bitmaps, so they can go.
    unsafe {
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
        let mut bits = null_mut();
        let color = CreateDIBSection(null_mut(), &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if color.is_null() || bits.is_null() {
            return null_mut();
        }
        std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast(), pixels.len());
        // Not used, because the picture has alpha, but it has to be there.
        let mask = CreateBitmap(width, height, 1, 1, null());
        let parts = ICONINFO { fIcon: TRUE, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
        let icon = CreateIconIndirect(&parts);
        DeleteObject(color);
        DeleteObject(mask);
        icon
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How many of these messages wait for the window.
    fn waiting(window: HWND, msg: u32) -> usize {
        // SAFETY: the window belongs to this thread.
        unsafe {
            let mut found: MSG = std::mem::zeroed();
            std::iter::from_fn(|| (PeekMessageW(&mut found, window, msg, msg, PM_REMOVE) != 0).then_some(()))
                .count()
        }
    }

    #[test]
    fn an_update_is_not_interrupted() {
        // SAFETY: the window belongs to this thread and is there until the end. It is one that only gets messages.
        unsafe {
            let class = wide("STATIC");
            let (parent, none) = (HWND_MESSAGE, null_mut());
            let window =
                CreateWindowExW(0, class.as_ptr(), null(), 0, 0, 0, 0, 0, parent, none, none, null());
            assert!(!window.is_null());
            let (choices, _chosen) = mpsc::unbounded_channel();
            let icon = Rc::new(Icon::new(window, Arc::default(), choices, WM_APP + 9));
            ICON.set(Some(icon.clone()));
            icon.updating.set(true);
            handle(window, WM_ICON, 0, WM_RBUTTONUP as LPARAM);
            handle(window, WM_STATUS, 0, 0);
            handle(window, WM_APP + 9, 0, 0);
            handle(window, WM_TIMER, TIMER, 0);
            // Nothing has happened yet, and nothing is lost.
            assert!(icon.updating.get() && icon.image.get().is_null());
            assert_eq!((waiting(window, WM_ICON), waiting(window, WM_STATUS)), (1, 2));
            icon.updating.set(false);
            handle(window, WM_STATUS, 0, 0);
            assert!(!icon.updating.get() && !icon.image.get().is_null());
            ICON.set(None);
            icon.remove();
            DestroyWindow(window);
        }
    }
}
