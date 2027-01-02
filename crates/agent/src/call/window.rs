//! The window at the computer that shows that the microphone is on, see [`crate::window`]. Its process is also what
//! records and plays. So the microphone cannot be on without it.
//!
//! The window stays in a corner above all others, and cannot be minimized. While it cannot be seen for some other
//! reason, such as a locked screen, the microphone is off.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use cleandesk_audio::{News, Send, Switch, Voice, Volume};
use cleandesk_proto::{Microphone, SoundMsg, read_msg};
use eframe::egui::{self, Color32, Context, RichText, ViewportBuilder, ViewportCommand};
use serde::{Deserialize, Serialize};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

use crate::desktop::Corner;
use crate::{lock, window};

/// The first message to the window.
#[derive(Serialize, Deserialize)]
pub(crate) struct Start {
    /// The name of who is connected.
    pub viewer: String,
}

pub(crate) const START_LIMIT: usize = 16 * 1024;

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum ToWindow {
    /// The viewer wants to talk too. Until then, the window says that it is calling them.
    Accepted,
    /// There is someone to hear the microphone. Someone at the computer has agreed to that before this window came, but
    /// can have turned it off in here since.
    Connected,
    /// They have agreed to turn it on again.
    TurnOn,
    /// How things are with the microphone of the viewer.
    Theirs(Microphone),
    Sound(SoundMsg),
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum FromWindow {
    /// The window is there, and can be seen.
    Shown,
    /// How things are with the microphone here.
    Microphone(Microphone),
    /// Someone has clicked on that. It can be the viewer, so this has to be asked first.
    TurnOn,
    HangUp,
    Sound(SoundMsg),
    /// Why this cannot go on.
    Failed(String),
}

pub(crate) type Window = window::Window<ToWindow, FromWindow>;

/// What the system calls the window. It is not written anywhere.
pub(crate) fn title(viewer: &str) -> String {
    format!("Call with {viewer}")
}

/// How often to look whether everything is as it should be.
const LOOK: Duration = Duration::from_millis(200);
/// If the window was not seen for this long, it is hidden. Also how long the microphone stays on if this process gets
/// stuck.
const HIDDEN: Duration = Duration::from_millis(1000);
/// The call ends if it stays hidden for this long.
const GONE: Duration = Duration::from_secs(60);
/// At first. The height follows from what it says.
const SIZE: egui::Vec2 = egui::vec2(330.0, 90.0);
const MARGIN: egui::Margin = egui::Margin::symmetric(14, 12);
const BORDER: f32 = 2.0;
const HANG_UP: Color32 = Color32::from_rgb(168, 50, 45);
const RECORDING: Color32 = Color32::from_rgb(225, 62, 54);

/// Decides whether the microphone is on.
#[derive(Default)]
struct Guard {
    switch: Switch,
    /// Someone at the computer has agreed to it, and has not turned it off since.
    allowed: bool,
    muted: bool,
    /// Someone here has hung up. Nothing turns it on any more.
    is_over: bool,
    /// The window says that it is on. It has to do that first.
    announced: bool,
    /// When the window could last be seen.
    seen: Option<Instant>,
    /// Whether it works, if that is known yet.
    works: Option<Result<(), String>>,
}

impl Guard {
    /// There is someone to hear it. That does not turn it on again after someone here has turned it off.
    fn connected(&mut self) {
        self.allowed = !self.muted && !self.is_over;
    }

    /// Only after someone here has said yes to that.
    fn turn_on(&mut self) {
        if !self.is_over {
            (self.allowed, self.muted) = (true, false);
        }
    }

    fn mute(&mut self) {
        (self.allowed, self.muted, self.announced) = (false, true, false);
        self.switch.set(false);
    }

    fn hang_up(&mut self) {
        self.is_over = true;
        self.mute();
    }

    /// Turns the microphone on or off. Has to be called often, because it only stays on for a moment.
    fn update(&mut self) -> Microphone {
        let left = self.seen.map_or(Duration::ZERO, |seen| HIDDEN.saturating_sub(seen.elapsed()));
        if self.allowed && !left.is_zero() {
            if self.announced {
                self.switch.keep_on(left);
            }
            return match &self.works {
                None => Microphone::Starting,
                Some(Ok(())) => Microphone::On,
                Some(Err(why)) => Microphone::Broken(why.clone()),
            };
        }
        self.switch.set(false);
        match (self.muted, self.allowed) {
            (true, _) => Microphone::Muted,
            (false, true) => Microphone::Broken(
                "the screen there does not show that it is on, for example because it is locked".into(),
            ),
            (false, false) => Microphone::Starting,
        }
    }
}

/// The process with the window. Returns only if there is an error before that. Has to run on the main thread.
pub fn run(runtime: &Runtime) -> Result<std::convert::Infallible> {
    let mut input = tokio::io::stdin();
    let start: Start = runtime.block_on(read_msg(&mut input, START_LIMIT))?;
    let (said, sound, writer) = window::spawn_writer(runtime);
    let context = Arc::new(OnceLock::new());
    let shared = Arc::new(Mutex::new(Shared::default()));
    // Before there is a window, because the agent can end while that is still being made. The microphone goes off with
    // the process, so that does not wait for the window.
    runtime.spawn({
        let (shared, said) = (shared.clone(), said.clone());
        async move {
            // Not in the window, because voices cannot wait until it is drawn.
            window::pass_on(input, |msg| hear(msg, &shared, &said, &sound)).await;
            std::process::exit(0);
        }
    });
    std::thread::spawn({
        let (shared, said, context) = (shared.clone(), said.clone(), context.clone());
        move || watch(&shared, &said, &context)
    });

    let mut viewport = ViewportBuilder::default()
        .with_title(title(&start.viewer))
        .with_app_id("dev.skint007.cleandesk")
        .with_inner_size(SIZE)
        .with_resizable(false)
        // Nothing to close, minimize or move it with.
        .with_decorations(false)
        .with_taskbar(false)
        .with_active(false)
        // On X11, this keeps the desktop from doing any of that.
        .with_override_redirect(true)
        .with_always_on_top();
    if let Some(icon) = window::icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        event_loop_builder: Some(window::prepare(false)),
        ..Default::default()
    };
    let (corner, still_shared) = (Corner::new(runtime.handle()), shared.clone());
    let result = corner.map_err(|e| format!("{e:#}")).and_then(|corner| {
        let app = |cc: &eframe::CreationContext<'_>| {
            #[cfg(target_os = "macos")]
            window::show_everywhere(cc);
            window::style(&cc.egui_ctx);
            let _ = context.set(cc.egui_ctx.clone());
            let app = App {
                viewer: start.viewer,
                corner,
                shared,
                said: said.clone(),
                was_shown: false,
                says_on: false,
                height: SIZE.y,
            };
            Ok(Box::new(app) as Box<dyn eframe::App>)
        };
        eframe::run_native("CleanDesk", options, Box::new(app)).map_err(|e| e.to_string())
    });
    // It can also be closed without the button, for example with Alt+F4. Nobody can see any more that it is on.
    lock(&still_shared).guard.hang_up();
    let _ = said.send(match result {
        Ok(()) => FromWindow::HangUp,
        Err(e) => FromWindow::Failed(format!("the window for the call did not open there: {e}")),
    });
    // The other thread still has one of these, so the writer does not end by itself.
    let _ = runtime.block_on(async { tokio::time::timeout(Duration::from_millis(300), writer).await });
    std::process::exit(0);
}

/// Keeps the microphone as it should be, on a thread of its own, because the system does not call hidden windows. If
/// this gets stuck, the microphone goes off too.
fn watch(shared: &Mutex<Shared>, said: &mpsc::UnboundedSender<FromWindow>, window: &OnceLock<Context>) {
    let mut before = Microphone::default();
    loop {
        let (now, seen) = {
            let guard = &mut lock(shared).guard;
            (guard.update(), guard.seen)
        };
        if now != before {
            before = now.clone();
            let _ = said.send(FromWindow::Microphone(now));
        }
        if seen.is_some_and(|seen| seen.elapsed() > GONE) {
            let _ = said.send(FromWindow::Failed("nobody there could see the call any more".into()));
        }
        if let Some(window) = window.get() {
            window.request_repaint();
        }
        std::thread::sleep(LOOK);
    }
}

/// What the window shows and the connection to the agent changes.
#[derive(Default)]
struct Shared {
    guard: Guard,
    /// Once the viewer has accepted too.
    voice: Option<Voice>,
    /// The microphone of the viewer.
    theirs: Microphone,
}

/// Does what the agent says.
fn hear(
    msg: ToWindow,
    all: &Arc<Mutex<Shared>>,
    said: &mpsc::UnboundedSender<FromWindow>,
    sound: &mpsc::Sender<FromWindow>,
) {
    // If there is no room, it gets lost. Both sides get over that.
    let send = |sound: &mpsc::Sender<FromWindow>, msg| _ = sound.try_send(FromWindow::Sound(msg));
    let mut shared = lock(all);
    match msg {
        ToWindow::Accepted => {
            let tell = {
                let (said, sound, all) = (said.clone(), sound.clone(), all.clone());
                move |news| match news {
                    News::Send(Send::Packet(packet)) => send(&sound, SoundMsg::Packet(packet)),
                    News::Send(Send::Quiet) => send(&sound, SoundMsg::Quiet),
                    News::Microphone(result) => {
                        lock(&all).guard.works = Some(result.map_err(|e| format!("{e:#}")));
                    }
                    News::Failed(e) => {
                        let reason = format!("your voice cannot be played there: {e:#}");
                        let _ = said.send(FromWindow::Failed(reason));
                    }
                }
            };
            match Voice::start(Volume::new(1.0), shared.guard.switch.clone(), tell) {
                Ok(voice) => shared.voice = Some(voice),
                Err(e) => _ = said.send(FromWindow::Failed(format!("{e:#}"))),
            }
        }
        ToWindow::Connected => shared.guard.connected(),
        ToWindow::TurnOn => shared.guard.turn_on(),
        ToWindow::Theirs(theirs) => shared.theirs = theirs,
        ToWindow::Sound(msg) => {
            let Some(voice) = &shared.voice else { return };
            match msg {
                SoundMsg::Packet(packet) => {
                    // One that is broken is left out. Not confirming it would count as a slow connection.
                    let _ = voice.packet(&packet);
                    send(sound, SoundMsg::Ack);
                }
                SoundMsg::Quiet => voice.quiet(),
                SoundMsg::Ack => voice.confirmed(),
                SoundMsg::Ping | SoundMsg::Failed(_) => {}
            }
        }
    }
}

struct App {
    viewer: String,
    corner: Corner,
    shared: Arc<Mutex<Shared>>,
    said: mpsc::UnboundedSender<FromWindow>,
    was_shown: bool,
    /// Whether the last picture says that the microphone is on.
    says_on: bool,
    height: f32,
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &Context, frame: &mut eframe::Frame) {
        if let Some(seen) = self.corner.hold(frame) {
            {
                let guard = &mut lock(&self.shared).guard;
                guard.seen = Some(seen);
                // It can have been turned off since.
                guard.announced = self.says_on && guard.allowed;
            }
            if !std::mem::replace(&mut self.was_shown, true) {
                let _ = self.said.send(FromWindow::Shown);
            }
        }
        ctx.request_repaint_after(LOOK);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        let viewer = &self.viewer;
        let (is_calling, is_on, is_muted, problem, theirs) = {
            let shared = lock(&self.shared);
            let guard = &shared.guard;
            let problem = guard.works.clone().and_then(Result::err);
            (shared.voice.is_none(), guard.allowed, guard.muted, problem, shared.theirs.clone())
        };
        // Before it is, and also while it does not work, because it can start to at any time.
        self.says_on = is_on;
        let text = match problem {
            Some(why) if is_on => format!("Your microphone is on, but {viewer} cannot hear you: {why}."),
            _ if is_on => format!("Your microphone is on. {viewer} can hear you."),
            _ if is_calling => format!("Calling {viewer}. Your microphone is still off."),
            _ if is_muted => "Your microphone is off.".into(),
            _ => "Connecting. Your microphone is still off.".into(),
        };
        let theirs = match &theirs {
            Microphone::Muted => Some(format!("{viewer} has turned off their microphone.")),
            // Not why, because the viewer can say anything there, such as that the microphone here is off.
            Microphone::Broken(_) => {
                Some(format!("You cannot hear {viewer}, because their microphone does not work."))
            }
            Microphone::Starting | Microphone::On => None,
        };
        let border = if is_on { RECORDING } else { ui.visuals().weak_text_color() };
        let frame = egui::Frame::central_panel(ui.style())
            .inner_margin(MARGIN)
            .stroke(egui::Stroke::new(BORDER, border));
        let contents = egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            ui.horizontal(|ui| {
                let (dot, _) = ui.allocate_exact_size(egui::vec2(14.0, 18.0), egui::Sense::hover());
                if is_on {
                    ui.painter().circle_filled(dot.center(), 6.0, RECORDING);
                } else {
                    ui.painter().circle_stroke(dot.center(), 5.0, egui::Stroke::new(1.5, border));
                }
                ui.add(egui::Label::new(RichText::new(text).strong()).wrap());
            });
            if let Some(theirs) = theirs {
                ui.add(egui::Label::new(theirs).wrap());
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if is_muted {
                    if ui.button("Turn on microphone").clicked() {
                        let _ = self.said.send(FromWindow::TurnOn);
                    }
                } else if !is_calling && ui.button("Turn off microphone").clicked() {
                    lock(&self.shared).guard.mute();
                }
                let label = RichText::new(if is_calling { "Cancel" } else { "Hang up" });
                let button = egui::Button::new(label.color(Color32::WHITE)).fill(HANG_UP);
                if ui.add(button).clicked() {
                    // The microphone first, whatever happens to the rest.
                    lock(&self.shared).guard.hang_up();
                    ui.ctx().send_viewport_cmd(ViewportCommand::Close);
                }
            });
            ui.min_rect().height()
        });
        // A reason can be long.
        let height = (contents.inner + MARGIN.sum().y + 2.0 * BORDER).ceil();
        if height != self.height {
            self.height = height;
            ui.ctx().send_viewport_cmd(ViewportCommand::InnerSize(egui::vec2(SIZE.x, height)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_microphone_is_only_on_while_that_shows() {
        let mut guard = Guard { seen: Some(Instant::now()), announced: true, ..Guard::default() };
        guard.works = Some(Ok(()));
        let is_on = |guard: &mut Guard| {
            let microphone = guard.update();
            assert_eq!(guard.switch.is_on(), microphone == Microphone::On);
            guard.switch.is_on()
        };
        // Nobody listens yet.
        assert!(!is_on(&mut guard));
        // It is turned off before that, so it stays off.
        guard.mute();
        guard.connected();
        assert!(!is_on(&mut guard));
        guard.turn_on();
        // The window has to say so first.
        guard.update();
        assert!(!guard.switch.is_on());
        guard.announced = true;
        assert!(is_on(&mut guard));
        guard.mute();
        assert!(!guard.switch.is_on() && !is_on(&mut guard));
        guard.turn_on();
        guard.announced = true;
        assert!(is_on(&mut guard));

        // Nobody can see the window for a while.
        guard.seen = Some(Instant::now() - HIDDEN);
        assert!(!is_on(&mut guard) && matches!(guard.update(), Microphone::Broken(_)));
        guard.seen = Some(Instant::now());
        assert!(is_on(&mut guard));
        // Whatever turns it on and off is stuck.
        std::thread::sleep(HIDDEN);
        assert!(!guard.switch.is_on());

        // Someone has hung up. What was on its way until then does not count.
        guard.seen = Some(Instant::now());
        assert!(is_on(&mut guard));
        guard.hang_up();
        guard.turn_on();
        guard.connected();
        guard.announced = true;
        assert!(!guard.switch.is_on() && !is_on(&mut guard));
    }
}
