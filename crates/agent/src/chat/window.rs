//! The window at the computer, see [`crate::window`].

use std::sync::mpsc::Receiver;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Result;
use cleandesk_chat::{History, Message, Panel};
use cleandesk_proto::{ChatText, Participant, read_msg};
use eframe::egui::{self, Context, UserAttentionType, ViewportBuilder, ViewportCommand};
use serde::{Deserialize, Serialize};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

use crate::window;

/// The first message to the window.
#[derive(Serialize, Deserialize)]
pub(crate) struct Start {
    /// Who is connected.
    pub people: Vec<Participant>,
    /// Whether someone has asked for the window. Otherwise it must not take the keyboard away.
    pub front: bool,
    /// What was written since the last one of them came, also what nobody has seen yet.
    pub history: Vec<Message>,
}

/// Room for the longest [`Start`].
pub(crate) const START_LIMIT: usize = 2 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub(crate) enum ToWindow {
    Show(Message),
    /// Others are connected now. If somebody has come, nothing of what is there may stay except for the messages with
    /// these numbers, because they can see this window too.
    People {
        people: Vec<Participant>,
        keep: Option<Vec<u32>>,
    },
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

pub(crate) type Window = window::Window<ToWindow, FromWindow>;

/// The process with the window. Returns only if there is an error before that. Has to run on the main thread.
pub fn run(runtime: &Runtime) -> Result<std::convert::Infallible> {
    let mut input = tokio::io::stdin();
    let start: Start = runtime.block_on(read_msg(&mut input, START_LIMIT))?;
    let (said, _, writer) = window::spawn_writer(runtime);
    let (inbox_tx, inbox) = std::sync::mpsc::channel();
    let context = Arc::new(OnceLock::new());
    // Before there is a window, because the agent can end while that is still being made.
    runtime.spawn(window::listen(input, inbox_tx, context.clone()));

    let mut viewport = ViewportBuilder::default()
        .with_title(title(&start.people))
        .with_app_id("dev.skint007.cleandesk")
        .with_inner_size([360.0, 440.0])
        .with_min_inner_size([260.0, 240.0])
        .with_active(start.front);
    if let Some(icon) = window::icon() {
        viewport = viewport.with_icon(icon);
    }
    if !start.front {
        viewport = viewport.with_always_on_top();
    }
    let prepare = window::prepare(start.front);
    #[cfg(windows)]
    let typed = cleandesk_chat::alt_numbers::Typed::default();
    #[cfg(windows)]
    let prepare = window::with_alt_numbers(prepare, typed.clone());
    let options = eframe::NativeOptions { viewport, event_loop_builder: Some(prepare), ..Default::default() };
    let result = eframe::run_native(
        "CleanDesk",
        options,
        Box::new({
            let said = said.clone();
            move |cc| {
                if !start.front {
                    #[cfg(target_os = "linux")]
                    window::stay_in_the_background(cc);
                }
                #[cfg(target_os = "macos")]
                window::show_everywhere(cc);
                #[cfg(windows)]
                typed.install(&cc.egui_ctx);
                window::style(&cc.egui_ctx);
                let _ = context.set(cc.egui_ctx.clone());
                let _ = said.send(FromWindow::Ready);
                let mut app = App {
                    people: start.people,
                    history: History::default(),
                    is_cut: false,
                    panel: Panel::default(),
                    inbox,
                    said,
                    raised: !start.front,
                };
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

/// Names can have a comma, so this is only for the title.
fn names(people: &[Participant]) -> String {
    people.iter().map(cleandesk_chat::name_of).collect::<Vec<_>>().join(", ")
}

fn title(people: &[Participant]) -> String {
    format!("Chat with {}", names(people))
}

struct App {
    people: Vec<Participant>,
    history: History,
    /// Something was there that somebody who came later must not read.
    is_cut: bool,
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
                ToWindow::People { people, keep } => {
                    self.people = people;
                    ctx.send_viewport_cmd(ViewportCommand::Title(title(&self.people)));
                    if let Some(keep) = keep {
                        let before = self.history.iter().count();
                        self.history.keep(&keep);
                        self.is_cut |= self.history.iter().count() < before;
                    }
                }
                ToWindow::Front => {
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(ViewportCommand::Focus);
                }
            }
        }
        if focused {
            if std::mem::take(&mut self.raised) {
                window::raise(ctx, frame, false);
            }
        } else if new {
            // Visible, but without the keyboard.
            self.raised = true;
            window::raise(ctx, frame, true);
            ctx.send_viewport_cmd(ViewportCommand::RequestUserAttention(UserAttentionType::Informational));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        let hint = if self.is_cut {
            Some(
                "Somebody else has connected, and could read here what was written before. So it is gone."
                    .into(),
            )
        } else if self.history.iter().next().is_none() {
            let to = names(&self.people);
            Some(format!("Write to {to}. The chat is gone when nobody is connected any more."))
        } else {
            None
        };
        // Nobody but us is at the computer.
        let show = |ui: &mut egui::Ui| self.panel.show(ui, hint.as_deref(), "", &self.history, true);
        let sent = egui::CentralPanel::default().show(ui, show).inner;
        if let Some(text) = sent {
            let _ = self.said.send(FromWindow::Wrote(text.clone()));
            let state = cleandesk_chat::State::Shown;
            self.history.add(Message { id: 0, own: true, by: None, text, state });
            ui.ctx().request_repaint();
        }
    }
}
