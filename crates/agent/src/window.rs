//! Windows for whoever is at the computer. Each one is a process of its own that runs as the signed-in user, talks to the
//! agent over its standard input and output, and ends as soon as the agent closes them, also by crashing.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context as _, Result};
#[cfg(windows)]
use cleandesk_chat::alt_numbers::{AltNumbers, Typed};
use cleandesk_proto::{CONTROL_LIMIT, read_msg, write_msg};
use eframe::egui::{self, Context, IconData, ViewportCommand};
use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncWrite, Stdin};
use tokio::process::{Child, Command};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::warn;

use crate::desktop::tray::Status;

/// How many messages to a window can wait.
const WAITING: usize = 256;

/// Why there is no window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Missing {
    /// The computer shows its login screen.
    #[cfg_attr(not(windows), allow(dead_code))]
    NobodySignedIn,
    /// It could not be started.
    Failed,
}

/// The agent's side of a window, which gets and says these messages. The process ends when this is dropped.
pub(crate) struct Window<To, From> {
    queue: mpsc::Sender<To>,
    /// Goes first, and has no limit.
    important: mpsc::UnboundedSender<To>,
    /// Ends when the window does.
    pub said: mpsc::Receiver<From>,
    process: Box<dyn Running>,
}

/// What has to stay for as long as the window.
pub(crate) trait Running: Send {
    /// Windows only lets a program come to the front if the one that the user has clicked on agrees.
    fn allow_front(&self) {}
}

impl Running for Child {}

/// For a window that is only simulated.
impl Running for () {}

#[cfg(windows)]
impl Running for crate::service::Process {
    fn allow_front(&self) {
        self.allow_foreground();
    }
}

impl<To, From> Window<To, From>
where
    To: Serialize + Send + Sync + 'static,
    From: DeserializeOwned + Send + 'static,
{
    pub fn new(
        start: impl Serialize + Send + Sync + 'static,
        mut input: impl AsyncWrite + Unpin + Send + 'static,
        mut output: impl AsyncRead + Unpin + Send + 'static,
        process: impl Running + 'static,
    ) -> Self {
        let (queue, mut queued) = mpsc::channel(WAITING);
        let (important, mut important_queued) = mpsc::unbounded_channel();
        // On its own, because the program can take a while until it reads what we say.
        tokio::spawn(async move {
            write_msg(&mut input, &start).await?;
            loop {
                let msg = tokio::select! {
                    biased;
                    Some(msg) = important_queued.recv() => msg,
                    Some(msg) = queued.recv() => msg,
                    else => return anyhow::Ok(()),
                };
                write_msg::<To>(&mut input, &msg).await?;
            }
        });
        let (said_tx, said) = mpsc::channel(32);
        tokio::spawn(async move {
            let work = async {
                while let Ok(msg) = read_msg(&mut output, CONTROL_LIMIT).await {
                    if said_tx.send(msg).await.is_err() {
                        return;
                    }
                }
            };
            // Closes its side right away when nobody listens any more. A simulated window only ends with that.
            tokio::select! {
                () = said_tx.closed() => {}
                () = work => {}
            }
        });
        Self { queue, important, said, process: Box::new(process) }
    }

    /// Starts a process with it: this program with `command`, which gets `start` first.
    pub async fn open(
        command: &'static str,
        start: impl Serialize + Send + Sync + 'static,
    ) -> Result<Self, Missing> {
        // Windows can take a while for it, for example to check the program for viruses.
        let opened = tokio::task::spawn_blocking(move || Self::open_now(command, start)).await;
        opened.unwrap_or(Err(Missing::Failed))
    }

    fn open_now(command: &str, start: impl Serialize + Send + Sync + 'static) -> Result<Self, Missing> {
        #[cfg(windows)]
        match crate::service::UserToken::signed_in() {
            // Not SYSTEM, so this process already belongs to the user.
            crate::service::UserToken::NotAllowed => {}
            crate::service::UserToken::Nobody => return Err(Missing::NobodySignedIn),
            crate::service::UserToken::Token(token) => {
                return opened(Self::start_as_user(command, start, &token));
            }
        }
        opened(Self::start(command, start))
    }

    #[cfg(windows)]
    fn start_as_user(
        command: &str,
        start: impl Serialize + Send + Sync + 'static,
        token: &crate::service::Token,
    ) -> Result<Self> {
        let command = format!("\"{}\" {command}", std::env::current_exe()?.display());
        let (process, input, output) = crate::service::Process::start_window_as_user(token, &command)?;
        Ok(Self::new(start, input, output, process))
    }

    fn start(command: &str, start: impl Serialize + Send + Sync + 'static) -> Result<Self> {
        let argument = command;
        // The same version as we are, also if a package manager has replaced the file in the meantime.
        #[cfg(target_os = "linux")]
        let mut command = Command::new("/proc/self/exe");
        #[cfg(not(target_os = "linux"))]
        let mut command = Command::new(std::env::current_exe()?);
        #[cfg(windows)]
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        command.arg(argument).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped());
        // It would end up in our log, and what a program says when it crashes can have the text in it.
        command.stderr(std::process::Stdio::null());
        let mut child = command.kill_on_drop(true).spawn()?;
        let pipes = child.stdin.take().zip(child.stdout.take());
        let (input, output) = pipes.context("it has no pipes")?;
        Ok(Self::new(start, input, output, child))
    }

    /// Does not wait for a window that hangs. If this gets lost, the window has not said that it is there either.
    pub fn tell(&self, msg: To) {
        let _ = self.queue.try_send(msg);
    }

    /// The same for what must not get lost. Only for what the viewer cannot cause any number of times.
    pub fn tell_surely(&self, msg: To) {
        let _ = self.important.send(msg);
    }

    /// To be called before telling it to come to the front.
    pub fn allow_front(&self) {
        self.process.allow_front();
    }
}

fn opened<T>(window: Result<T>) -> Result<T, Missing> {
    window.map_err(|e| {
        warn!("could not start a window: {e:#}");
        Missing::Failed
    })
}

/// Sends what the window says to the agent, until all senders are gone. The second one is for what there can be a lot of.
/// It has a limit, and everything else goes first.
pub(crate) fn spawn_writer<T: Serialize + Send + Sync + 'static>(
    runtime: &Runtime,
) -> (mpsc::UnboundedSender<T>, mpsc::Sender<T>, JoinHandle<()>) {
    let (said, mut queue) = mpsc::unbounded_channel();
    let (many, mut many_queued) = mpsc::channel(WAITING);
    let writer = runtime.spawn(async move {
        let mut output = tokio::io::stdout();
        loop {
            let msg = tokio::select! {
                biased;
                Some(msg) = queue.recv() => msg,
                Some(msg) = many_queued.recv() => msg,
                else => return,
            };
            if write_msg::<T>(&mut output, &msg).await.is_err() {
                return;
            }
        }
    });
    (said, many, writer)
}

/// Calls `hear` with everything that the agent says, until the agent is gone.
pub(crate) async fn pass_on<T: DeserializeOwned>(mut input: Stdin, hear: impl Fn(T)) {
    while let Ok(msg) = read_msg(&mut input, CONTROL_LIMIT).await {
        hear(msg);
    }
}

/// Passes on what the agent says, and ends the process when the agent is gone.
pub(crate) async fn listen<T: DeserializeOwned>(
    input: Stdin,
    inbox: std::sync::mpsc::Sender<T>,
    window: Arc<OnceLock<Context>>,
) {
    pass_on(input, |msg| {
        let _ = inbox.send(msg);
        if let Some(window) = window.get() {
            window.request_repaint();
        }
    })
    .await;
    if let Some(window) = window.get() {
        window.send_viewport_cmd(ViewportCommand::Close);
        // In good order, if it still can.
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    std::process::exit(0);
}

/// Shows `typed` what winit does not know, see [`cleandesk_chat::alt_numbers`].
#[cfg(windows)]
pub(crate) fn with_alt_numbers(
    prepare: eframe::EventLoopBuilderHook,
    typed: Typed,
) -> eframe::EventLoopBuilderHook {
    use windows_sys::Win32::UI::WindowsAndMessaging::MSG;
    use winit::platform::windows::EventLoopBuilderExtWindows;

    Box::new(move |builder| {
        prepare(builder);
        let mut numbers = AltNumbers::default();
        builder.with_msg_hook(move |message| {
            // SAFETY: winit passes the message that it has just got from Windows.
            let message = unsafe { &*message.cast::<MSG>() };
            let character = numbers.hear(message.hwnd as isize, message.message, message.wParam);
            character.map(|character| typed.add(character)).is_some()
        });
    })
}

/// What the system has to know before there is a window.
pub(crate) fn prepare(front: bool) -> eframe::EventLoopBuilderHook {
    Box::new(move |_builder| {
        #[cfg(not(target_os = "macos"))]
        let _ = front;
        // On Wayland, a program cannot open a window without taking the keyboard: KDE gives it to every new one. Under
        // X11, which these desktops have for other programs, it can.
        #[cfg(target_os = "linux")]
        if x11rb::connect(None).is_ok() {
            winit::platform::x11::EventLoopBuilderExtX11::with_x11(_builder);
        }
        #[cfg(target_os = "macos")]
        {
            use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
            // No icon in the Dock.
            _builder.with_activation_policy(ActivationPolicy::Accessory);
            _builder.with_activate_ignoring_other_apps(front);
        }
    })
}

/// Says that nobody has asked for this window, so that the desktop does not give it the keyboard. Has to happen
/// before the window is visible. Only possible on X11.
#[cfg(target_os = "linux")]
pub(crate) fn stay_in_the_background(cc: &eframe::CreationContext<'_>) {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, PropMode};
    use x11rb::wrapper::ConnectionExt as _;

    let Ok(handle) = cc.window_handle() else { return };
    let RawWindowHandle::Xlib(window) = handle.as_raw() else { return };
    let attempt = || -> Result<()> {
        let (connection, _) = x11rb::connect(None)?;
        let property = connection.intern_atom(false, b"_NET_WM_USER_TIME")?.reply()?.atom;
        let window = window.window as u32;
        connection
            .change_property32(PropMode::REPLACE, window, property, AtomEnum::CARDINAL, &[0])?
            .check()?;
        connection.flush()?;
        Ok(())
    };
    // Nobody could do anything about it, and the window still works.
    let _ = attempt();
}

/// Makes the window visible also over a program that fills the screen, which has a space of its own on a Mac. Has to
/// happen before the window shows. It does not get the keyboard by that.
#[cfg(target_os = "macos")]
pub(crate) fn show_everywhere(
    window: &impl winit::raw_window_handle::HasWindowHandle,
) -> Option<objc2::rc::Retained<objc2_app_kit::NSWindow>> {
    use objc2_app_kit::{NSView, NSWindowCollectionBehavior};
    use winit::raw_window_handle::RawWindowHandle;

    let RawWindowHandle::AppKit(handle) = window.window_handle().ok()?.as_raw() else { return None };
    // Windows belong to the main thread.
    objc2::MainThreadMarker::new()?;
    // SAFETY: the view is there for as long as the handle, and this is its thread.
    let view: &NSView = unsafe { handle.ns_view.cast().as_ref() };
    let window = view.window()?;
    window.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
    Some(window)
}

/// The same as in the tray.
pub(crate) fn icon() -> Option<IconData> {
    let picture = Status { online: true, ..Status::default() }.icon(64)?;
    let color = picture.pixels().iter().map(|pixel| pixel.demultiply());
    let rgba = color.flat_map(|c| [c.red(), c.green(), c.blue(), c.alpha()]).collect();
    Some(IconData { rgba, width: picture.width(), height: picture.height() })
}

pub(crate) fn style(ctx: &Context) {
    ctx.all_styles_mut(|style| {
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
        style.spacing.interact_size.y = 30.0;
        for (text, size) in
            [(egui::TextStyle::Body, 14.0), (egui::TextStyle::Button, 14.0), (egui::TextStyle::Small, 12.0)]
        {
            style.text_styles.insert(text, egui::FontId::proportional(size));
        }
    });
    // Easier to read than what egui has.
    for (theme, text) in [(egui::Theme::Dark, 228), (egui::Theme::Light, 27)] {
        ctx.style_mut_of(theme, |style| {
            let widgets = &mut style.visuals.widgets;
            for widget in [&mut widgets.noninteractive, &mut widgets.inactive] {
                widget.fg_stroke.color = egui::Color32::from_gray(text);
            }
        });
    }
}

/// Puts the window above all others, or back among them. Never gives it the keyboard.
#[cfg(not(windows))]
pub(crate) fn raise(ctx: &Context, _: &eframe::Frame, above: bool) {
    let level = if above { egui::WindowLevel::AlwaysOnTop } else { egui::WindowLevel::Normal };
    ctx.send_viewport_cmd(ViewportCommand::WindowLevel(level));
}

/// The same command would also show the window again on Windows, which can give it the keyboard.
#[cfg(windows)]
pub(crate) fn raise(_: &Context, frame: &eframe::Frame, above: bool) {
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(handle) = frame.window_handle() else { return };
    let RawWindowHandle::Win32(window) = handle.as_raw() else { return };
    let place = if above { HWND_TOPMOST } else { HWND_NOTOPMOST };
    let keep = SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOMOVE | SWP_NOSIZE;
    // SAFETY: the window belongs to this thread and is there for as long as the frame.
    unsafe { SetWindowPos(window.hwnd.get() as _, place, 0, 0, 0, 0, keep) };
}
