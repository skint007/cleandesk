//! The window at the computer. It is a process of its own that runs as the signed-in user, talks to the agent over
//! its standard input and output, and ends as soon as the agent closes them, also by crashing.

use std::sync::mpsc::Receiver;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context as _, Result};
use cleandesk_chat::{History, Message, Panel};
use cleandesk_proto::{CONTROL_LIMIT, ChatProblem, ChatText, read_msg, write_msg};
use eframe::egui::{self, Context, IconData, UserAttentionType, ViewportBuilder, ViewportCommand};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite, Stdin};
use tokio::process::{Child, Command};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tracing::warn;

use crate::desktop::tray::Status;

/// The first message to the window.
#[derive(Serialize, Deserialize)]
pub(crate) struct Start {
    /// The name of who is connected.
    pub viewer: String,
    /// Whether someone has asked for the window. Otherwise it must not take the keyboard away.
    pub front: bool,
    /// What was written before, also what nobody has seen yet.
    pub history: Vec<Message>,
}

/// Room for the longest [`Start`].
pub(crate) const START_LIMIT: usize = 2 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub(crate) enum ToWindow {
    Show(Message),
    /// Someone wants to see the window that is already open.
    Front,
}

#[derive(Serialize, Deserialize)]
pub(crate) enum FromWindow {
    /// The window is there.
    Ready,
    /// The message with this number is there.
    Shown(u32),
    Wrote(ChatText),
    /// Why there is no window.
    Failed(String),
}

/// The agent's side of a window. The process ends when this is dropped.
pub(crate) struct Window {
    queue: mpsc::Sender<ToWindow>,
    /// Ends when the window does.
    pub said: mpsc::Receiver<FromWindow>,
    process: Box<dyn Running>,
    /// Whether it ever got as far as [`FromWindow::Ready`].
    pub worked: bool,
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

impl Window {
    pub fn new(
        start: Start,
        mut input: impl AsyncWrite + Unpin + Send + 'static,
        mut output: impl AsyncRead + Unpin + Send + 'static,
        process: impl Running + 'static,
    ) -> Self {
        let (queue, mut queued) = mpsc::channel(64);
        // On its own, because the program can take a while until it reads what we say.
        tokio::spawn(async move {
            write_msg(&mut input, &start).await?;
            while let Some(msg) = queued.recv().await {
                write_msg::<ToWindow>(&mut input, &msg).await?;
            }
            anyhow::Ok(())
        });
        let (said_tx, said) = mpsc::channel(32);
        tokio::spawn(async move {
            while let Ok(msg) = read_msg(&mut output, CONTROL_LIMIT).await {
                if said_tx.send(msg).await.is_err() {
                    return;
                }
            }
        });
        Self { queue, said, process: Box::new(process), worked: false }
    }

    /// Starts a process with it.
    pub fn open(start: Start) -> Result<Self, ChatProblem> {
        #[cfg(windows)]
        match crate::service::UserToken::signed_in() {
            // Not SYSTEM, so this process already belongs to the user.
            crate::service::UserToken::NotAllowed => {}
            crate::service::UserToken::Nobody => return Err(ChatProblem::NobodySignedIn),
            crate::service::UserToken::Token(token) => return opened(Self::start_as_user(start, &token)),
        }
        opened(Self::start(start))
    }

    #[cfg(windows)]
    fn start_as_user(start: Start, token: &crate::service::Token) -> Result<Self> {
        let command = format!("\"{}\" chat", std::env::current_exe()?.display());
        let (process, input, output) = crate::service::Process::start_window_as_user(token, &command)?;
        Ok(Self::new(start, input, output, process))
    }

    fn start(start: Start) -> Result<Self> {
        // The same version as we are, also if a package manager has replaced the file in the meantime.
        #[cfg(target_os = "linux")]
        let mut command = Command::new("/proc/self/exe");
        #[cfg(not(target_os = "linux"))]
        let mut command = Command::new(std::env::current_exe()?);
        #[cfg(windows)]
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        command.arg("chat").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped());
        // It would end up in our log, and what a program says when it crashes can have the text in it.
        command.stderr(std::process::Stdio::null());
        let mut child = command.kill_on_drop(true).spawn()?;
        let pipes = child.stdin.take().zip(child.stdout.take());
        let (input, output) = pipes.context("it has no pipes")?;
        Ok(Self::new(start, input, output, child))
    }

    /// Does not wait for a window that hangs. If this gets lost, the window has not said that it is there either.
    pub fn tell(&self, msg: ToWindow) {
        let _ = self.queue.try_send(msg);
    }

    /// To be called before telling it to come to the front.
    pub fn allow_front(&self) {
        self.process.allow_front();
    }
}

fn opened(window: Result<Window>) -> Result<Window, ChatProblem> {
    window.map_err(|e| {
        warn!("could not start the chat window: {e:#}");
        ChatProblem::NoWindow
    })
}

/// The process with the window. Returns only if there is an error before that. Has to run on the main thread.
pub fn run(runtime: &Runtime) -> Result<std::convert::Infallible> {
    let mut input = tokio::io::stdin();
    let start: Start = runtime.block_on(read_msg(&mut input, START_LIMIT))?;
    let (said, mut queue) = mpsc::unbounded_channel();
    let writer = runtime.spawn(async move {
        let mut output = tokio::io::stdout();
        while let Some(msg) = queue.recv().await {
            if write_msg::<FromWindow>(&mut output, &msg).await.is_err() {
                return;
            }
        }
    });
    let (inbox_tx, inbox) = std::sync::mpsc::channel();
    let context = Arc::new(OnceLock::new());
    // Before there is a window, because the agent can end while that is still being made.
    runtime.spawn(listen(input, inbox_tx, context.clone()));

    let mut viewport = ViewportBuilder::default()
        .with_title(format!("Chat with {}", start.viewer))
        .with_app_id("dev.skint007.cleandesk")
        .with_inner_size([360.0, 440.0])
        .with_min_inner_size([260.0, 240.0])
        .with_active(start.front);
    if let Some(icon) = icon() {
        viewport = viewport.with_icon(icon);
    }
    if !start.front {
        viewport = viewport.with_always_on_top();
    }
    let options = eframe::NativeOptions {
        viewport,
        event_loop_builder: Some(prepare(start.front)),
        ..Default::default()
    };
    let result = eframe::run_native(
        "CleanDesk",
        options,
        Box::new({
            let said = said.clone();
            move |cc| {
                if !start.front {
                    #[cfg(target_os = "linux")]
                    stay_in_the_background(cc);
                }
                style(&cc.egui_ctx);
                let _ = context.set(cc.egui_ctx.clone());
                let _ = said.send(FromWindow::Ready);
                let (viewer, history) = (start.viewer, History::default());
                let mut app =
                    App { viewer, history, panel: Panel::default(), inbox, said, raised: !start.front };
                for message in start.history {
                    app.add(message);
                }
                Ok(Box::new(app))
            }
        }),
    );
    if let Err(e) = result {
        let _ = said.send(FromWindow::Failed(e.to_string()));
    }
    // What was written just before closing it still has to go out.
    drop(said);
    let _ = runtime.block_on(async { tokio::time::timeout(Duration::from_secs(1), writer).await });
    // Reading standard input cannot be interrupted, and would keep the process alive.
    std::process::exit(0);
}

/// Passes on what the agent says, and ends the process when the agent is gone.
async fn listen(mut input: Stdin, inbox: std::sync::mpsc::Sender<ToWindow>, window: Arc<OnceLock<Context>>) {
    while let Ok(msg) = read_msg(&mut input, CONTROL_LIMIT).await {
        let _ = inbox.send(msg);
        if let Some(window) = window.get() {
            window.request_repaint();
        }
    }
    if let Some(window) = window.get() {
        window.send_viewport_cmd(ViewportCommand::Close);
        // In good order, if it still can.
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    std::process::exit(0);
}

/// What the system has to know before there is a window.
fn prepare(front: bool) -> eframe::EventLoopBuilderHook {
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
fn stay_in_the_background(cc: &eframe::CreationContext<'_>) {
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

/// The same as in the tray.
fn icon() -> Option<IconData> {
    let picture = Status { online: true, ..Status::default() }.icon(64)?;
    let color = picture.pixels().iter().map(|pixel| pixel.demultiply());
    let rgba = color.flat_map(|c| [c.red(), c.green(), c.blue(), c.alpha()]).collect();
    Some(IconData { rgba, width: picture.width(), height: picture.height() })
}

fn style(ctx: &Context) {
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
fn raise(ctx: &Context, _: &eframe::Frame, above: bool) {
    let level = if above { egui::WindowLevel::AlwaysOnTop } else { egui::WindowLevel::Normal };
    ctx.send_viewport_cmd(ViewportCommand::WindowLevel(level));
}

/// The same command would also show the window again on Windows, which can give it the keyboard.
#[cfg(windows)]
fn raise(_: &Context, frame: &eframe::Frame, above: bool) {
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(handle) = frame.window_handle() else { return };
    let RawWindowHandle::Win32(window) = handle.as_raw() else { return };
    let place = if above { HWND_TOPMOST } else { HWND_NOTOPMOST };
    let keep = SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOMOVE | SWP_NOSIZE;
    // SAFETY: the window belongs to this thread and is there for as long as the frame.
    unsafe { SetWindowPos(window.hwnd.get() as _, place, 0, 0, 0, 0, keep) };
}

struct App {
    viewer: String,
    history: History,
    panel: Panel,
    inbox: Receiver<ToWindow>,
    said: mpsc::UnboundedSender<FromWindow>,
    /// It is above all other windows until someone looks at it.
    raised: bool,
}

impl App {
    fn add(&mut self, message: Message) {
        if !message.own {
            let _ = self.said.send(FromWindow::Shown(message.id));
        }
        self.history.add(message);
    }
}

impl eframe::App for App {
    /// Here, because it also has to happen while the window is hidden.
    fn logic(&mut self, ctx: &Context, frame: &mut eframe::Frame) {
        let focused = ctx.input(|input| input.viewport().focused == Some(true));
        let mut new = false;
        while let Ok(msg) = self.inbox.try_recv() {
            match msg {
                ToWindow::Show(message) => {
                    new |= !message.own;
                    self.add(message);
                }
                ToWindow::Front => {
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(ViewportCommand::Focus);
                }
            }
        }
        if focused {
            if std::mem::take(&mut self.raised) {
                raise(ctx, frame, false);
            }
        } else if new {
            // Visible, but without the keyboard.
            self.raised = true;
            raise(ctx, frame, true);
            ctx.send_viewport_cmd(ViewportCommand::RequestUserAttention(UserAttentionType::Informational));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        let sent = egui::CentralPanel::default()
            .show(ui, |ui| self.panel.show(ui, &self.viewer, &self.history, true))
            .inner;
        if let Some(text) = sent {
            let _ = self.said.send(FromWindow::Wrote(text.clone()));
            let state = cleandesk_chat::State::Shown;
            self.history.add(Message { id: 0, own: true, text, state });
            ui.ctx().request_repaint();
        }
    }
}
