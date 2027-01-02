//! Small windows for the person at the computer: the question whether to let someone in, and the note that
//! someone is connected. Windows' own message box is always light, so these are drawn here.

use std::cell::{Cell, RefCell};
use std::io;
use std::ptr::{null, null_mut};
use std::rc::Rc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::sync::oneshot;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::Diagnostics::Debug::MessageBeep;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};
use windows_sys::Win32::UI::Input::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::native::{check, wide};
use super::{Answer, Question};
use crate::service::UserToken;

const ASK_TIME: Duration = Duration::from_secs(30);
const TIMER: usize = 1;
/// How a note is written. What does not fit into a line is cut off.
const NOTE: DRAW_TEXT_FORMAT = DT_CENTER | DT_NOPREFIX | DT_WORD_ELLIPSIS;
/// The button for [`Answer::Always`]. Not one of the numbers that Windows uses itself.
const IDALWAYS: i32 = 100;

/// The part of a question that is always the same.
pub(super) struct Form {
    /// From right to left, with their widths. The keyboard goes through them in the same order.
    buttons: Vec<(i32, &'static str, i32)>,
    /// See [`Question::only_here`].
    only_here: bool,
}

impl Form {
    /// Whether to let someone in.
    pub fn access() -> Self {
        let buttons = vec![(IDNO, "Decline", 104), (IDYES, "Allow", 104), (IDALWAYS, "Always allow", 124)];
        Self { buttons, only_here: false }
    }

    pub fn new(question: &Question) -> Self {
        Self {
            buttons: vec![(IDNO, question.no, 104), (IDYES, question.yes, 104)],
            only_here: question.only_here,
        }
    }

    /// Not a question.
    fn note() -> Self {
        Self { buttons: Vec::new(), only_here: false }
    }
}

/// Takes a window away when dropped.
pub(super) struct Shown {
    /// Gets the id of the thread once the window is there.
    ready: oneshot::Receiver<u32>,
    /// The id, if [`Self::wait`] has got it already.
    thread: Option<u32>,
    /// Windows gives the id to another thread only after this is gone. Without it, the message that closes our
    /// window could end some other program.
    _thread: JoinHandle<()>,
}

impl Shown {
    /// Runs `show` on a thread of its own, because the message that closes one window must not be there when
    /// the thread shows another.
    pub fn new(show: impl FnOnce(oneshot::Sender<u32>) + Send + 'static) -> Self {
        let (ready_tx, ready) = oneshot::channel();
        Self { ready, thread: None, _thread: std::thread::spawn(move || show(ready_tx)) }
    }

    /// Waits until the window is there, or has failed. Only once, and not for long.
    pub async fn wait(&mut self) {
        let ready = tokio::time::timeout(Duration::from_secs(1), &mut self.ready).await;
        self.thread = ready.ok().and_then(Result::ok);
    }
}

impl Drop for Shown {
    fn drop(&mut self) {
        // If the window is not there yet, the thread now notices that nobody wants it any more.
        self.ready.close();
        if let Some(thread) = self.thread.or_else(|| self.ready.try_recv().ok()) {
            // SAFETY: the message carries no addresses, so it is harmless whoever gets it. For who that is, see `_thread`.
            unsafe { PostThreadMessageW(thread, WM_QUIT, 0, 0) };
        }
    }
}

/// No answer in time means no, and so does taking the window away.
pub(super) fn ask(
    question: &str,
    origin: Option<&str>,
    form: Form,
    ready: oneshot::Sender<u32>,
) -> io::Result<Answer> {
    let deadline = Some(Instant::now() + ASK_TIME);
    let notice = Rc::new(Notice::new(question, origin.unwrap_or_default(), form, deadline));
    let (width, padding, gap) = (notice.scale(440), notice.scale(22), notice.scale(8));
    let button_height = notice.scale(34);
    let text = notice.measure(width - 2 * padding);
    let height = padding + text + notice.scale(20) + button_height + padding;
    // SAFETY: the window belongs to this thread, and is there until the end of the block. The strings end with a zero and
    // outlive the calls that they are for, which copy them. For a child, the menu is the number of the button, not a
    // handle. Windows takes the buttons and the timer away together with the window.
    unsafe {
        let style = WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN;
        let window =
            notice.create(style, WS_EX_TOPMOST | WS_EX_APPWINDOW, (width, height), |frame, area| {
                // In the middle, a little above the center.
                let left = area.left + (area.right - area.left - frame.0) / 2;
                (left, area.top + (area.bottom - area.top - frame.1) * 2 / 5)
            })?;
        let top = height - padding - button_height;
        let mut right = width - padding;
        for (id, label, button_width) in notice.form.buttons.clone() {
            let button_width = notice.scale(button_width);
            let left = right - button_width;
            right = left - gap;
            let button = CreateWindowExW(
                0,
                wide("BUTTON").as_ptr(),
                wide(label).as_ptr(),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_OWNERDRAW as u32,
                left,
                top,
                button_width,
                button_height,
                window.0,
                id as usize as HMENU,
                GetModuleHandleW(null()),
                null(),
            );
            if button.is_null() {
                return Err(io::Error::last_os_error());
            }
        }
        SetTimer(window.0, TIMER, 500, None);
        // Does not take the keyboard away. Someone who is typing would answer without having seen it.
        ShowWindow(window.0, SW_SHOWNOACTIVATE);
        MessageBeep(MB_ICONQUESTION);
        run(&window, ready, notice.form.only_here);
    }
    Ok(notice.answer.get().unwrap_or(Answer::No))
}

/// Shows a few lines above the taskbar until they are taken away.
pub(super) fn announce(text: &str, ready: oneshot::Sender<u32>) -> io::Result<()> {
    let notice = Rc::new(Notice::new(text, "", Form::note(), None));
    let (width, margin) = (notice.scale(340), notice.scale(12));
    let size = (width, notice.measure_note(width).max(notice.scale(16)) + notice.scale(18));
    let extended = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
    let window = notice.create(WS_POPUP | WS_BORDER, extended, size, |frame, area| {
        (area.right - frame.0 - margin, area.bottom - frame.1 - margin)
    })?;
    // SAFETY: the window is there until the end of this function.
    unsafe { ShowWindow(window.0, SW_SHOWNOACTIVATE) };
    run(&window, ready, false);
    Ok(())
}

/// Handles messages until something is answered or the window is taken away. `only_here` is that of the form.
fn run(window: &Window, ready: oneshot::Sender<u32>, only_here: bool) {
    // SAFETY: a message has numbers and a handle, and all of them may be zero. Windows fills it in before we pass it on,
    // and the window is there for as long as we borrow it.
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        // Creates the message queue, so that a quit message cannot arrive too early.
        PeekMessageW(&mut msg, null_mut(), 0, 0, PM_NOREMOVE);
        if ready.send(GetCurrentThreadId()).is_err() {
            return;
        }
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            // Here, because Windows no longer knows it by the time that a button tells us.
            let is_input = matches!(msg.message, WM_KEYFIRST..=WM_KEYLAST | WM_MOUSEFIRST..=WM_MOUSELAST);
            if only_here && is_input && is_injected() {
                continue;
            }
            if IsDialogMessageW(window.0, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

struct Window(HWND);

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: nobody else destroys it. This is the thread that has made it, because a handle is a pointer, which
        // keeps `self` from moving to another one.
        unsafe { DestroyWindow(self.0) };
        NOTICE.set(None);
    }
}

thread_local! {
    /// What is in the window of this thread, which has only one, see [`Shown::new`]. Not kept in the window, where every
    /// program can read it, and those with as many rights as we have can change it.
    static NOTICE: RefCell<Option<Rc<Notice>>> = const { RefCell::new(None) };
}

struct Colors {
    background: COLORREF,
    text: COLORREF,
    faint: COLORREF,
    button: COLORREF,
    outline: COLORREF,
    accent: COLORREF,
}

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

const LIGHT: Colors = Colors {
    background: rgb(249, 249, 249),
    text: rgb(26, 26, 26),
    faint: rgb(96, 96, 96),
    button: rgb(255, 255, 255),
    outline: rgb(190, 190, 190),
    accent: rgb(0, 95, 184),
};
const DARK: Colors = Colors {
    background: rgb(32, 32, 32),
    text: rgb(255, 255, 255),
    faint: rgb(178, 178, 178),
    button: rgb(55, 55, 55),
    outline: rgb(86, 86, 86),
    accent: rgb(96, 205, 255),
};

/// What is in a window. Messages can arrive while another one is being handled, so nobody ever has this for themselves
/// alone.
struct Notice {
    dark: bool,
    dpi: i32,
    text: Vec<u16>,
    origin: String,
    form: Form,
    /// `None` if this is not a question.
    deadline: Option<Instant>,
    answer: Cell<Option<Answer>>,
    font: HFONT,
    small_font: HFONT,
}

impl Notice {
    fn new(text: &str, origin: &str, form: Form, deadline: Option<Instant>) -> Self {
        dpi_aware();
        let dpi = main_screen_dpi();
        let font = |percent: i32, weight: i32| {
            // SAFETY: the structure only has numbers, which may be zero, and stays like that if Windows does not fill it
            // in. It has the size that we say. The font is described completely, and its name ends with a zero.
            unsafe {
                let mut metrics: NONCLIENTMETRICSW = std::mem::zeroed();
                metrics.cbSize = size_of::<NONCLIENTMETRICSW>() as u32;
                let size = metrics.cbSize;
                SystemParametersInfoForDpi(SPI_GETNONCLIENTMETRICS, size, (&raw mut metrics).cast(), 0, dpi);
                let mut font = metrics.lfMessageFont;
                font.lfHeight = font.lfHeight * percent / 100;
                font.lfWeight = weight;
                CreateFontIndirectW(&font)
            }
        };
        let (percent, weight) = if deadline.is_some() { (125, 600) } else { (100, 400) };
        Self {
            dark: prefers_dark(),
            dpi: dpi as i32,
            text: wide(text),
            origin: origin.to_owned(),
            form,
            deadline,
            answer: Cell::new(None),
            font: font(percent, weight),
            small_font: font(100, 400),
        }
    }

    fn scale(&self, value: i32) -> i32 {
        value * self.dpi / 96
    }

    fn colors(&self) -> &'static Colors {
        if self.dark { &DARK } else { &LIGHT }
    }

    fn time_left(&self) -> Duration {
        self.deadline.map_or(Duration::ZERO, |deadline| deadline.saturating_duration_since(Instant::now()))
    }

    /// The small print.
    fn details(&self) -> Vec<u16> {
        let seconds = self.time_left().as_secs_f32().round();
        // The first button is the one for no: "Decline" becomes "Declines in 20 seconds".
        let no = self.form.buttons.first().map_or("", |(_, label, _)| label);
        let time = format!("{no}s in {seconds} seconds");
        wide(&if self.origin.is_empty() { time } else { format!("{}\n{time}", self.origin) })
    }

    /// The height of the text at this width.
    fn measure(&self, width: i32) -> i32 {
        // SAFETY: the context is there until we give it back, on the same thread.
        unsafe {
            let screen = GetDC(null_mut());
            let height =
                self.draw_text(screen, RECT { left: 0, top: 0, right: width, bottom: 0 }, DT_CALCRECT);
            ReleaseDC(null_mut(), screen);
            height
        }
    }

    /// The height of a note, which has no small print.
    fn measure_note(&self, width: i32) -> i32 {
        // SAFETY: the context is there until we give it back, on the same thread, and has its own font again before that.
        // The text ends with a zero, and Windows only measures it.
        unsafe {
            let screen = GetDC(null_mut());
            let before = SelectObject(screen, self.font);
            let mut area = RECT { left: 0, top: 0, right: width, bottom: 0 };
            let height = DrawTextW(screen, self.text.as_ptr(), -1, &mut area, NOTE | DT_CALCRECT);
            SelectObject(screen, before);
            ReleaseDC(null_mut(), screen);
            height
        }
    }

    /// Draws the question and the small print. Returns their height.
    ///
    /// The context has to be one that this thread may draw with, and `extra` must not have `DT_MODIFYSTRING`.
    unsafe fn draw_text(&self, dc: HDC, area: RECT, extra: DRAW_TEXT_FORMAT) -> i32 {
        // SAFETY: both texts end with a zero, which is what -1 stands for, and outlive the calls. Windows only changes
        // them with `DT_MODIFYSTRING`. The fonts are there for as long as `self`, and not in use any
        // more at the end, because the context has the one from before again.
        unsafe {
            let format = DT_WORDBREAK | DT_NOPREFIX | extra;
            let before = SelectObject(dc, self.font);
            SetTextColor(dc, self.colors().text);
            let mut place = area;
            let question = DrawTextW(dc, self.text.as_ptr(), -1, &mut place, format);
            SelectObject(dc, self.small_font);
            SetTextColor(dc, self.colors().faint);
            let gap = self.scale(10);
            let mut place = RECT { top: area.top + question + gap, ..area };
            let details = DrawTextW(dc, self.details().as_ptr(), -1, &mut place, format);
            SelectObject(dc, before);
            question + gap + details
        }
    }

    /// Creates a window with room for `size`. `place` says where, given its outer size and the part of the
    /// main screen that is not covered by the taskbar.
    fn create(
        self: &Rc<Self>,
        style: WINDOW_STYLE,
        extended: WINDOW_EX_STYLE,
        (width, height): (i32, i32),
        place: impl FnOnce((i32, i32), RECT) -> (i32, i32),
    ) -> io::Result<Window> {
        // SAFETY: all structures have only numbers, handles, and a function or none, so they may be zero. The strings end
        // with a zero and outlive the calls that they are for. Windows calls `handle` on this thread, and it is always
        // there, because it is part of the program. Each size is that of what its pointer points to.
        unsafe {
            let class = wide("CleanDeskNotice");
            let mut description: WNDCLASSW = std::mem::zeroed();
            description.lpfnWndProc = Some(handle);
            description.hInstance = GetModuleHandleW(null());
            description.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
            description.lpszClassName = class.as_ptr();
            // Fails if it is there already, which is fine. Otherwise creating the window fails.
            RegisterClassW(&description);

            let mut area: RECT = std::mem::zeroed();
            check(SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut area).cast(), 0))?;
            let mut frame = RECT { left: 0, top: 0, right: width, bottom: height };
            check(AdjustWindowRectExForDpi(&mut frame, style, FALSE, extended, self.dpi as u32))?;
            let outer = (frame.right - frame.left, frame.bottom - frame.top);
            let (left, top) = place(outer, area);
            let window = CreateWindowExW(
                extended,
                class.as_ptr(),
                wide("CleanDesk").as_ptr(),
                style,
                left,
                top,
                outer.0,
                outer.1,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            if window.is_null() {
                return Err(io::Error::last_os_error());
            }
            let window = Window(window);
            let dark = i32::from(self.dark);
            // For the title bar. Older versions of Windows do not know this, and keep a light one.
            let attribute = DWMWA_USE_IMMERSIVE_DARK_MODE as u32;
            DwmSetWindowAttribute(window.0, attribute, (&raw const dark).cast(), size_of::<i32>() as u32);
            NOTICE.set(Some(self.clone()));
            Ok(window)
        }
    }

    /// Only for `WM_PAINT`, with the window that it is for.
    unsafe fn paint(&self, window: HWND) {
        // SAFETY: the structures only have numbers and a handle, which may be zero. We draw between `BeginPaint` and
        // `EndPaint`, and the context has its own font again before that. The text ends with a zero, and Windows only
        // changes it with `DT_MODIFYSTRING`, also if it shortens what it draws.
        unsafe {
            let mut paint: PAINTSTRUCT = std::mem::zeroed();
            let dc = BeginPaint(window, &mut paint);
            fill(dc, &paint.rcPaint, self.colors().background);
            SetBkMode(dc, TRANSPARENT as i32);
            let mut area: RECT = std::mem::zeroed();
            GetClientRect(window, &mut area);
            if self.deadline.is_some() {
                let padding = self.scale(22);
                area = RECT {
                    left: padding,
                    top: padding,
                    right: area.right - padding,
                    bottom: area.bottom - padding,
                };
                self.draw_text(dc, area, 0);
            } else {
                let before = SelectObject(dc, self.font);
                SetTextColor(dc, self.colors().text);
                area.left += self.scale(10);
                area.right -= self.scale(10);
                // In the middle. Windows itself only does that with a single line.
                let height = area.bottom - area.top;
                area.top += (height - self.measure_note(area.right - area.left)).max(0) / 2;
                DrawTextW(dc, self.text.as_ptr(), -1, &mut area, NOTE);
                SelectObject(dc, before);
            }
            EndPaint(window, &paint);
        }
    }

    /// Only for `WM_DRAWITEM`, with what Windows has passed.
    unsafe fn paint_button(&self, item: &DRAWITEMSTRUCT) {
        // SAFETY: the context is there until the message is handled, and has everything of its own again before we
        // delete what we have made. The label ends with a zero and outlives the call.
        unsafe {
            let colors = self.colors();
            let (dc, mut area) = (item.hDC, item.rcItem);
            let state = item.itemState;
            fill(dc, &area, colors.background);
            let focused = state & ODS_FOCUS != 0;
            let pen = CreatePen(
                PS_SOLID,
                self.scale(if focused { 2 } else { 1 }),
                if focused { colors.accent } else { colors.outline },
            );
            let pressed = state & ODS_SELECTED != 0;
            let brush = CreateSolidBrush(if pressed { colors.outline } else { colors.button });
            let before = (SelectObject(dc, pen), SelectObject(dc, brush), SelectObject(dc, self.small_font));
            let corner = self.scale(8);
            RoundRect(dc, area.left, area.top, area.right, area.bottom, corner, corner);
            SetBkMode(dc, TRANSPARENT as i32);
            SetTextColor(dc, colors.text);
            let mut buttons = self.form.buttons.iter();
            let label = buttons.find(|(id, ..)| *id as u32 == item.CtlID).map_or("", |(_, label, _)| label);
            let label = wide(label);
            DrawTextW(dc, label.as_ptr(), -1, &mut area, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            for object in [before.0, before.1, before.2] {
                SelectObject(dc, object);
            }
            DeleteObject(pen);
            DeleteObject(brush);
        }
    }

    fn settle(&self, answer: Answer) {
        // Only the first one counts. A yes can come too late, if the computer was too busy to take the question
        // away in time.
        let answer = if self.time_left().is_zero() { Answer::No } else { answer };
        self.answer.set(self.answer.get().or(Some(answer)));
        // SAFETY: it takes nothing but a number, and only concerns this thread.
        unsafe { PostQuitMessage(0) };
    }
}

impl Drop for Notice {
    fn drop(&mut self) {
        // SAFETY: nobody else has these two, and everyone who draws with them gives the context its own font back.
        unsafe {
            DeleteObject(self.font);
            DeleteObject(self.small_font);
        }
    }
}

/// Whether the click or key that we have just got from Windows comes from a program, as everything that the viewer does.
/// Those that help people, such as the keyboard on the screen, count as real ones for Windows.
fn is_injected() -> bool {
    let mut source = INPUT_MESSAGE_SOURCE { deviceType: IMDT_UNAVAILABLE, originId: IMO_UNAVAILABLE };
    // SAFETY: Windows fills it in.
    unsafe { GetCurrentInputMessageSource(&mut source) != 0 && source.originId == IMO_INJECTED }
}

/// The context has to be one that this thread may draw with.
unsafe fn fill(dc: HDC, area: &RECT, color: COLORREF) {
    // SAFETY: the brush is ours, and is not selected into the context, so it can go right after.
    unsafe {
        let brush = CreateSolidBrush(color);
        FillRect(dc, area, brush);
        DeleteObject(brush);
    }
}

unsafe extern "system" fn handle(window: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let notice = NOTICE.with_borrow(Clone::clone);
    // SAFETY: Windows calls this on the thread of the window, with what belongs to the message. With `WM_DRAWITEM`, that
    // is the address of such a structure, which is there until we return. Windows copies it if another program sends that.
    unsafe {
        let Some(notice) = notice else { return DefWindowProcW(window, msg, wparam, lparam) };
        match msg {
            WM_PAINT => notice.paint(window),
            WM_ERASEBKGND => return 1,
            WM_DRAWITEM => notice.paint_button(&*(lparam as *const DRAWITEMSTRUCT)),
            // Declining is what happens if someone presses a key without looking.
            WM_SETFOCUS => _ = SetFocus(GetDlgItem(window, IDNO)),
            WM_TIMER => {
                if notice.time_left().is_zero() {
                    notice.settle(Answer::No);
                }
                InvalidateRect(window, null(), FALSE);
            }
            WM_CLOSE => notice.settle(Answer::No),
            WM_COMMAND => match (wparam & 0xffff) as i32 {
                IDYES => notice.settle(Answer::Once),
                IDALWAYS => notice.settle(Answer::Always),
                IDNO | IDCANCEL => notice.settle(Answer::No),
                // The Enter key, which is for the button that has the focus.
                IDOK => {
                    let focus = GetFocus();
                    let answer = if focus == GetDlgItem(window, IDYES) {
                        Answer::Once
                    } else if focus == GetDlgItem(window, IDALWAYS) {
                        Answer::Always
                    } else {
                        Answer::No
                    };
                    notice.settle(answer);
                }
                _ => {}
            },
            _ => return DefWindowProcW(window, msg, wparam, lparam),
        }
        0
    }
}

/// Without this, Windows reports scaled-down sizes on high-DPI screens and blurs our windows. Fails if it is
/// already set.
pub(super) fn dpi_aware() {
    // SAFETY: it takes one of a few fixed values, and no address.
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

/// Not the one for the whole system, which stays the same until the user signs out.
fn main_screen_dpi() -> u32 {
    let (mut dpi, mut same) = (96, 96);
    // SAFETY: there is always a main screen, and Windows writes one number to each of the two.
    unsafe {
        let screen = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        GetDpiForMonitor(screen, MDT_EFFECTIVE_DPI, &mut dpi, &mut same);
    }
    dpi
}

/// Whether the signed-in user has chosen dark mode for programs.
pub(super) fn prefers_dark() -> bool {
    match UserToken::signed_in() {
        // The settings of SYSTEM, which we run as, say nothing.
        UserToken::Token(token) => token.act_as(|| {
            let mut settings = null_mut();
            // SAFETY: Windows writes the handle there. It is ours, and closed after its last use.
            unsafe {
                if RegOpenCurrentUser(KEY_READ, &mut settings) != ERROR_SUCCESS {
                    return false;
                }
                let dark = is_dark(settings);
                RegCloseKey(settings);
                dark
            }
        }),
        UserToken::NotAllowed => is_dark(HKEY_CURRENT_USER),
        UserToken::Nobody => false,
    }
}

fn is_dark(settings: HKEY) -> bool {
    let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let mut light = 1u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: both names end with a zero and outlive the call. Windows writes at most `size` bytes, and only a number of
    // this size. It checks the handle.
    let result = unsafe {
        RegGetValueW(
            settings,
            key.as_ptr(),
            wide("AppsUseLightTheme").as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&raw mut light).cast(),
            &mut size,
        )
    };
    result == ERROR_SUCCESS && light == 0
}
