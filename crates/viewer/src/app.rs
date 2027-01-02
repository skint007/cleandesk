//! The window. Everything here runs on the UI thread; [`crate::directory`] and [`crate::session`]
//! do the waiting.

#[cfg(test)]
mod control_tests;
mod main_page;
mod settings_page;

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cleandesk_audio::Volume;
use cleandesk_proto::{
    Access, CallState, ControlWish, Device, DeviceId, Everyone, NO_SOUND_IN_CALL, NoControl, Person,
    PersonId, Quality, ServerInfo, ServerToViewer, ViewerToServer, You, net,
};
use eframe::egui::{
    self, Align, Color32, Layout, Rect, RichText, TextureHandle, TextureOptions, Ui, pos2, vec2,
};

use crate::bar::{Action, Bar, Mode, Options, Status};
use crate::call_panel::{Answer, CallPanel};
use crate::chat_panel::ChatPanel;
use crate::clipboard::LocalClipboard;
use crate::control_panel::{self, Content, ControlPanel, Lost};
use crate::directory::{Directory, Event};
use crate::drawing::{Pen, Tool};
use crate::files::Files;
use crate::files_panel;
use crate::keyboard::{Grab, Target};
use crate::people::{self, Notes, other_in_control};
use crate::pointer::{self, Pointer, normalize};
use crate::session::{Phase, Session, Standing};
use crate::shortcuts::Shortcuts;
use crate::sound::Sound;
use crate::updates::{self, News, Updates};
use crate::voice::Call;
use crate::widgets::{note, primary};
use crate::{Settings, Wake, theme, versions, window};
use settings_page::{Code, Form, Joining, Page, State};

/// Of everything that is built into CleanDesk. Made by `packaging/licences/generate.py`.
const LICENCES: &str = include_str!("../../../THIRD-PARTY-LICENCES.txt");

/// How long the explanation stays after a click that does nothing.
const HINT_TIME: Duration = Duration::from_secs(3);
/// And how long the reason why there is no sound.
const PROBLEM_TIME: Duration = Duration::from_secs(8);
/// The same for the lock, which can end while the user looks somewhere else.
const LOCK_HINT_TIME: Duration = Duration::from_secs(8);
/// How long the other side has to say itself that a call is over.
const HANG_UP_TIME: Duration = Duration::from_secs(1);
/// How long a request to the server can take until it is on its way.
const SEND_TIME: Duration = Duration::from_secs(2);
/// How long it says that somebody else has handed over control.
const GOT_IT_TIME: Duration = Duration::from_secs(4);
/// How long the bar stays away after the user has lost control. It can appear just where they are about to click.
const BAR_DELAY: Duration = Duration::from_millis(700);
/// How long the bar is there at first.
const INTRODUCTION: Duration = Duration::from_secs(4);

pub struct App {
    wake: Wake,
    grab: Grab,
    settings_path: PathBuf,
    settings: Option<Settings>,
    form: Form,
    /// `None` while showing the directory.
    page: Option<Page>,
    pages: State,
    joining: Option<Joining>,
    directory: Option<Directory>,
    updates: Option<Updates>,
    link: Link,
    you: Option<You>,
    devices: Vec<Device>,
    people: Vec<Person>,
    /// Only for admins.
    server: Option<ServerInfo>,
    code: Option<Code>,
    /// The computer that we run on, if it is one of them.
    here: Option<DeviceId>,
    /// The computer that was shown as the one that Enter connects to.
    first: Option<DeviceId>,
    /// What the list was last searched for.
    searched: String,
    filter: String,
    /// The computer we asked the server to connect us to.
    requested: Option<Device>,
    notice: Option<String>,
    /// Where the window is, for when it starts again as a new version.
    place: updates::Window,
    /// When the server was last asked for something.
    sent: Cell<Option<Instant>>,
    /// Whether the window was drawn since the last time that we looked.
    drawn: bool,
    /// Why the agent on this computer could not be started, if that is so.
    agent_problem: Receiver<String>,
    dialog: Option<Dialog>,
    remote: Option<Remote>,
    clipboard: LocalClipboard,
    /// `None` once the window is closing.
    shortcuts: Option<Shortcuts>,
    /// From later starts that want to see this window.
    /// `None` once the window is closing.
    requests: Option<window::Requests>,
}

enum Link {
    Connecting,
    Up,
    Down(String),
}

enum Dialog {
    Rename(Device, String),
    Remove(Device),
    Share(DeviceId),
    SetOwner(Device, Option<PersonId>),
    SetAdmin(Person, bool),
    RemovePerson(Person),
    FontLicence,
    /// The lines of [`LICENCES`].
    Licences(Vec<&'static str>),
}

struct Remote {
    name: String,
    /// What the computer runs, if we know that.
    os: String,
    session: Session,
    texture: Option<TextureHandle>,
    /// What the other computer knows about that.
    quality: Option<Quality>,
    /// Every session starts with viewing, so that connecting does not interrupt someone who is using the
    /// computer. With [`Mode::Controlling`], the user wants control, and [`Remote::controls`] says whether they have it.
    mode: Mode,
    pen: Pen,
    /// When the user last tried to do something that needs control.
    refused: Option<Instant>,
    /// Why they did not get control, and since when we know.
    no_control: Option<(String, Instant)>,
    /// They had control, and do not have it any more.
    lost: Option<Lost>,
    turn: Turn,
    control_panel: ControlPanel,
    /// The request that the user has heard of last.
    announced: Option<u64>,
    notes: Notes,
    /// Why the other computer's keyboard and mouse are not locked, and since when we know.
    unlocked: Option<(String, Instant)>,
    pointer: Pointer,
    fullscreen: bool,
    bar: Bar,
    fps: Fps,
    /// What the computer was last told about sharing the clipboard.
    sharing: Option<bool>,
    /// Whether the user was doing something on this computer the last time, and not on the other one.
    away: bool,
    wake: Wake,
    /// Once the user has asked for them. Stays when the panel is closed, so that transfers go on.
    files: Option<Files>,
    show_files: bool,
    chat: ChatPanel,
    /// Whether the user wants to hear what the computer plays. Every session starts without.
    wants_sound: bool,
    /// Only while they do and there is no call.
    sound: Option<Sound>,
    volume: Volume,
    /// Why there is no sound any more, and since when.
    sound_problem: Option<(String, Instant)>,
    /// While both sides want to talk.
    call: Option<Call>,
    /// Since when it cannot go on.
    call_failed: Option<Instant>,
    call_panel: CallPanel,
}

/// What has happened since the user has wanted control the last time.
#[derive(Default)]
struct Turn {
    /// They have asked somebody else for it.
    has_waited: bool,
    /// When they got it.
    got_it: Option<Instant>,
    /// They have said that somebody else may have it.
    hands_over: bool,
}

/// What to say if the agent on this computer could not be started.
fn agent_problem(error: &anyhow::Error) -> String {
    format!("Nobody can connect to this computer, because the agent did not start: {error:#}")
}

/// Waits for the start of the agent without holding up the window.
fn problem_of(agent: JoinHandle<anyhow::Result<bool>>, wake: Wake) -> Receiver<String> {
    let (tx, problem) = channel();
    std::thread::spawn(move || {
        if let Ok(Err(e)) = agent.join() {
            let _ = tx.send(agent_problem(&e));
            wake();
        }
    });
    problem
}

struct Fps {
    since: Instant,
    frames: u64,
    value: u64,
}

impl App {
    /// `agent` starts the one on this computer. `before` is the window of the version before, if this one takes its
    /// place.
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        settings_path: PathBuf,
        grab: Grab,
        agent: JoinHandle<anyhow::Result<bool>>,
        before: Option<updates::Window>,
    ) -> Self {
        theme::apply(&cc.egui_ctx);
        let ctx = cc.egui_ctx.clone();
        let settings = Settings::load(&settings_path);
        let wake: Wake = Arc::new(move || ctx.request_repaint());
        grab.on_change(wake.clone());
        let mut app = Self {
            shortcuts: Some(Shortcuts::new(cc)),
            requests: Some(window::listen(&settings_path, wake.clone())),
            clipboard: LocalClipboard::start(wake.clone()),
            wake: wake.clone(),
            grab,
            settings_path,
            form: Form::new(settings.as_ref()),
            pages: State::default(),
            page: None,
            joining: None,
            settings,
            directory: None,
            updates: None,
            link: Link::Connecting,
            you: None,
            devices: Vec::new(),
            people: Vec::new(),
            server: None,
            code: None,
            here: None,
            first: None,
            searched: String::new(),
            filter: String::new(),
            requested: None,
            notice: before.as_ref().and_then(|before| before.notice.clone()),
            place: before.clone().unwrap_or_default(),
            sent: Cell::default(),
            drawn: true,
            agent_problem: problem_of(agent, wake),
            dialog: None,
            remote: None,
        };
        app.connect();
        if before.is_some_and(|before| before.minimized) {
            cc.egui_ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        }
        app
    }

    fn connect(&mut self) {
        self.link = Link::Connecting;
        self.devices.clear();
        self.people.clear();
        (self.you, self.server, self.code) = (None, None, None);
        self.directory =
            self.settings.clone().map(|settings| Directory::connect(settings, self.wake.clone()));
        // Also if the server refuses us, because a newer version may be what is missing.
        self.updates =
            self.settings.as_ref().map(|settings| Updates::follow(&settings.server, self.wake.clone()));
    }

    fn send(&self, request: ViewerToServer) {
        if let Some(directory) = &self.directory {
            directory.send(request);
            self.sent.set(Some(Instant::now()));
        }
    }

    fn is_admin(&self) -> bool {
        self.you.as_ref().is_some_and(|you| you.admin)
    }

    /// The server has said who we are.
    fn become_one(&mut self, you: You) {
        if self.is_admin() && !you.admin {
            // Not for us any more. What we may still see comes next.
            self.devices.clear();
            self.people.clear();
            (self.server, self.code, self.dialog) = (None, None, None);
        }
        self.you = Some(you);
    }

    fn receive(&mut self) {
        self.finish_joining();
        if let Ok(problem) = self.agent_problem.try_recv() {
            self.notice = Some(problem);
        }
        while let Some(event) = self.directory.as_mut().and_then(|d| d.events.try_recv().ok()) {
            match event {
                Event::Connected(you) => {
                    self.link = Link::Up;
                    self.become_one(you);
                }
                Event::Disconnected(reason) => {
                    self.link = Link::Down(reason);
                    self.requested = None;
                    // What they ask for would get lost. Licences can be read without a server.
                    self.dialog
                        .take_if(|dialog| !matches!(dialog, Dialog::FontLicence | Dialog::Licences(_)));
                }
                Event::Refused(reason) => {
                    self.directory = None;
                    self.link = Link::Down(reason.clone());
                    self.notice = Some(reason);
                    self.page = None;
                    self.dialog = None;
                }
                Event::Message(ServerToViewer::Ping) => {}
                Event::Message(ServerToViewer::Directory(devices)) => {
                    let here = |device: &&Device| {
                        device.address.as_ref().is_some_and(|address| net::is_this_computer(address))
                    };
                    self.here = devices.iter().find(here).map(|device| device.id.clone());
                    self.devices = devices;
                }
                Event::Message(ServerToViewer::You(you)) => self.become_one(you),
                Event::Message(ServerToViewer::People(people)) => self.people = people,
                Event::Message(ServerToViewer::Server(server)) => self.server = Some(server),
                Event::Message(ServerToViewer::Code { purpose, code, minutes }) => {
                    // It becomes part of a command. Whoever has broken into the server must not get to choose what
                    // people run on their computers.
                    if code.is_plain_code() {
                        self.code = Some(Code { purpose, code, minutes });
                    } else {
                        self.notice = Some("The server has sent something that is not a code.".into());
                    }
                }
                Event::Message(ServerToViewer::Rejected(reason)) => self.notice = Some(sentence(&reason)),
                Event::Message(ServerToViewer::ConnectReady { device, address, ticket }) => {
                    if let Some(requested) = self.requested.take_if(|r| r.id == device) {
                        let name = self.settings.as_ref().map(|s| s.name.clone()).unwrap_or_default();
                        let session = Session::open(address, ticket, name, self.wake.clone());
                        self.filter.clear();
                        let mut remote = Remote::new(requested.name, session, self.wake.clone());
                        if let Some(device) = self.devices.iter().find(|other| other.id == device) {
                            remote.os = device.os.clone();
                        }
                        self.remote = Some(remote);
                    }
                }
                Event::Message(ServerToViewer::ConnectFailed { device, reason }) => {
                    if let Some(requested) = self.requested.take_if(|r| r.id == device) {
                        self.notice = Some(format!("Could not connect to {}: {reason}", requested.name));
                    }
                }
            }
        }
    }

    fn show_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.dialog.take() else { return };
        let mut request = None;
        let mut done = false;
        let frame = egui::Frame::popup(&ctx.global_style()).inner_margin(16.0).corner_radius(10.0);
        let modal = egui::Modal::new(egui::Id::unique("dialog")).frame(frame).show(ctx, |ui| {
            ui.set_width(match dialog {
                Dialog::FontLicence => 560.0,
                // Enough for its longest lines.
                Dialog::Licences(_) => 610.0,
                _ => 320.0,
            });
            match &mut dialog {
                Dialog::Rename(device, name) => {
                    ui.heading(format!("Rename {}", device.name));
                    let field = ui.add(egui::TextEdit::singleline(name).desired_width(f32::INFINITY));
                    let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if !enter {
                        field.request_focus();
                    }
                    ui.horizontal(|ui| {
                        let ready = !name.trim().is_empty();
                        if ui.add_enabled(ready, primary("Rename")).clicked() || (ready && enter) {
                            request = Some(ViewerToServer::Rename {
                                device: device.id.clone(),
                                name: name.trim().to_owned(),
                            });
                        }
                        done = ui.button("Cancel").clicked();
                    });
                }
                Dialog::Remove(device) => {
                    ui.heading(format!("Remove {}?", device.name));
                    ui.label("To add it back, you need a new code.");
                    ui.horizontal(|ui| {
                        if ui.button("Remove").clicked() {
                            request = Some(ViewerToServer::Remove { device: device.id.clone() });
                        }
                        done = ui.button("Cancel").clicked();
                    });
                }
                Dialog::Share(id) => {
                    // As it is now, because someone else can be changing it.
                    let Some(device) = self.devices.iter().find(|device| device.id == *id) else {
                        done = true;
                        return;
                    };
                    ui.heading(format!("Share {}", device.name));
                    ui.label("Choose who can connect. Admins always can.");
                    egui::ScrollArea::vertical()
                        .max_height(220.0)
                        .show(ui, |ui| self.show_shares(ui, device));
                    ui.add_space(8.0);
                    done = ui.button("Done").clicked();
                }
                Dialog::SetOwner(device, owner) => {
                    ui.heading(format!("Who owns {}?", device.name));
                    ui.label("The owner can connect and share it.");
                    let name = |id: &Option<PersonId>| {
                        let person = self.people.iter().find(|person| Some(&person.id) == id.as_ref());
                        person.map_or("Nobody", |person| &person.name)
                    };
                    egui::ComboBox::from_id_salt("owner").selected_text(name(owner)).show_ui(ui, |ui| {
                        ui.selectable_value(owner, None, "Nobody");
                        for person in &self.people {
                            ui.selectable_value(owner, Some(person.id.clone()), &person.name);
                        }
                    });
                    ui.horizontal(|ui| {
                        if ui.add(primary("Save")).clicked() {
                            let (device, owner) = (device.id.clone(), owner.clone());
                            request = Some(ViewerToServer::SetOwner { device, owner });
                        }
                        done = ui.button("Cancel").clicked();
                    });
                }
                Dialog::SetAdmin(person, admin) => {
                    let (question, effect, action) = if *admin {
                        let effect = "They can connect to every computer, and manage people and the server.";
                        (format!("Make {} an admin?", person.name), effect, "Make admin")
                    } else {
                        let effect =
                            "They will only see their own and shared computers. Open sessions go on.";
                        (format!("Make {} a member?", person.name), effect, "Make member")
                    };
                    ui.heading(question);
                    ui.label(effect);
                    ui.horizontal(|ui| {
                        if ui.button(action).clicked() {
                            let person = person.id.clone();
                            request = Some(ViewerToServer::SetAdmin { person, admin: *admin });
                        }
                        done = ui.button("Cancel").clicked();
                    });
                }
                Dialog::FontLicence => {
                    ui.heading("Ubuntu font");
                    ui.label(theme::FONT_COPYRIGHT);
                    egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                        ui.label(RichText::new(theme::FONT_LICENCE).monospace().size(12.0));
                    });
                    done = ui.button("Close").clicked();
                }
                Dialog::Licences(lines) => {
                    ui.heading("Licences");
                    let font = egui::FontId::monospace(12.0);
                    let height = ctx.fonts_mut(|fonts| fonts.row_height(&font));
                    let space = (ctx.content_rect().height() - 200.0).max(220.0);
                    ui.scope(|ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        let area = egui::ScrollArea::vertical().auto_shrink(false).max_height(space);
                        // Lays out only the lines that can be seen, because there are thousands.
                        area.show_rows(ui, height, lines.len(), |ui, rows| {
                            for line in &lines[rows] {
                                ui.add(egui::Label::new(RichText::new(*line).font(font.clone())).extend());
                            }
                        });
                    });
                    done = ui.button("Close").clicked();
                }
                Dialog::RemovePerson(person) => {
                    ui.heading(format!("Remove {}?", person.name));
                    ui.label("They need a new invite to come back. Open sessions go on.");
                    ui.horizontal(|ui| {
                        if ui.button("Remove").clicked() {
                            request = Some(ViewerToServer::RemovePerson { person: person.id.clone() });
                        }
                        done = ui.button("Cancel").clicked();
                    });
                }
            }
        });
        if let Some(request) = request {
            self.send(request);
        } else if !done && !modal.should_close() {
            self.dialog = Some(dialog);
        }
    }

    fn show_notice(&mut self, ui: &mut Ui) {
        if let Some(notice) = &self.notice {
            note(ui, true, |ui| _ = ui.add(egui::Label::new(notice).wrap()));
        }
        match self.updates.as_ref().and_then(Updates::news) {
            None => {}
            Some(News::Available(version)) => {
                let text = format!("CleanDesk {version} is available. Update it the way you installed it.");
                note(ui, false, |ui| _ = ui.add(egui::Label::new(text).wrap()));
            }
            Some(News::Installed) => {
                note(ui, false, |ui| {
                    ui.label("A new version of CleanDesk is installed. Restart to use it.");
                    let restart = ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add(primary("Restart now")).clicked()
                    });
                    if restart.inner {
                        self.restart(ui.ctx());
                    }
                });
            }
        }
    }

    /// Remembers where the window is. While it is minimized, the desktop does not say that.
    fn note_place(&mut self, ctx: &egui::Context) {
        // The new window starts without it.
        let zoom = ctx.zoom_factor();
        ctx.input(|input| {
            let (viewport, place) = (input.viewport(), &mut self.place);
            place.minimized = viewport.minimized == Some(true);
            place.focused = viewport.focused == Some(true);
            if place.minimized {
                return;
            }
            place.maximized = viewport.maximized == Some(true);
            if place.maximized || viewport.fullscreen == Some(true) {
                return;
            }
            if let Some(outer) = viewport.outer_rect {
                place.position = Some((outer.min.x * zoom, outer.min.y * zoom));
            }
            // Wayland does not even say how large the window is.
            let size = input.content_rect().size() * zoom;
            place.size = Some((size.x, size.y));
        });
    }

    /// Whether another version is installed by now.
    fn is_updated(&self) -> bool {
        self.updates.as_ref().and_then(Updates::news) == Some(News::Installed)
    }

    /// Whether starting again would interrupt nothing: no session, nothing that is typed, and nothing to read, such as
    /// a code for someone else.
    fn is_idle(&self, ctx: &egui::Context) -> bool {
        self.remote.is_none()
            && self.requested.is_none()
            && self.joining.is_none()
            && self.dialog.is_none()
            && self.page.is_none()
            && (self.filter.is_empty() || !self.place.focused)
            && !egui::Popup::is_any_open(ctx)
            && (self.directory.is_some() || !self.has_unsaved())
            && !(self.place.focused && ctx.text_edit_focused())
            && self.sent.get().is_none_or(|sent| sent.elapsed() > SEND_TIME)
            && !ctx.input(|input| input.viewport().close_requested())
    }

    /// Continues as the version that is installed now.
    fn restart(&self, ctx: &egui::Context) {
        let notice = self.notice.clone().filter(|notice| !versions::is_over_after_update(notice));
        updates::plan_start(updates::Window { notice, ..self.place.clone() });
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn capture_shortcuts(&mut self, on: bool) {
        if let Some(shortcuts) = &mut self.shortcuts {
            shortcuts.capture(on);
        }
    }

    /// Says why the session has ended, if it has. Returns whether that is so.
    fn leave_ended(&mut self, ctx: &egui::Context) -> bool {
        let Some(remote) = &self.remote else { return false };
        self.notice = Some(match remote.session.phase() {
            Phase::Ended(reason) => format!("Disconnected from {}: {reason}", remote.name),
            Phase::OtherVersion(mismatch) => {
                if !mismatch.other_is_older()
                    && let Some(updates) = &self.updates
                {
                    updates.hurry();
                }
                versions::about_computer(mismatch, &remote.name, &remote.os)
            }
            _ => return false,
        });
        self.leave_session(ctx);
        true
    }

    fn leave_session(&mut self, ctx: &egui::Context) {
        self.grab.set(Target::App);
        self.capture_shortcuts(false);
        if self.remote.take().is_some_and(|remote| remote.fullscreen) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        if let Some(token) = self.requests.as_ref().and_then(window::Requests::take) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            if let (Some(shortcuts), Some(token)) = (&mut self.shortcuts, token) {
                shortcuts.raise(token);
            }
        }
        // Here, because it also has to happen while the window is hidden. News would pile up.
        self.receive();
        self.leave_ended(ctx);
        if let Some(remote) = &mut self.remote {
            remote.chat.announce(ctx, &remote.session);
            remote.follow_control(ctx);
            remote.follow_call(ctx);
        }
        self.note_place(ctx);
        // Nothing is drawn while nobody can see the window. On Wayland, that is the only sign of it.
        // With the focus, it is just coming back.
        let hidden = !std::mem::replace(&mut self.drawn, false) && !self.place.focused;
        if self.is_updated() {
            if hidden && self.is_idle(ctx) {
                // Must not come up now.
                self.place.minimized = true;
                self.restart(ctx);
            }
            ctx.request_repaint_after(Duration::from_secs(5));
        }
    }

    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        self.drawn = true;
        let ctx = ui.ctx().clone();
        if let Some(remote) = &mut self.remote {
            let phase = remote.session.phase();
            let saved = self.settings.as_ref();
            let mut options = Options {
                share_clipboard: saved.is_some_and(|s| s.share_clipboard),
                send_shortcuts: saved.is_some_and(|s| s.send_shortcuts),
                can_send_shortcuts: self.shortcuts.as_ref().is_some_and(Shortcuts::supported),
                shortcuts_released: self.grab.released(),
                pinned: saved.is_some_and(|s| s.pin_bar),
                quality: saved.map(|s| s.quality).unwrap_or_default(),
            };
            let leave = remote.show(ui, &phase, &mut options, frame);
            if self.grab.take_refused() {
                remote.refused = Some(Instant::now());
            }
            let controlling = phase == Phase::Active && remote.controls();
            // Then keys are for the chat, also while controlling. The clipboard stays shared meanwhile, because
            // starting to share it again would replace what was copied on the other computer.
            let typing = remote.chat.has_keyboard();
            // Dialog keys must keep working until there is something to see.
            self.grab.set(match phase {
                Phase::Active if typing => Target::App,
                Phase::Active if controlling => Target::Remote(remote.session.input().clone()),
                Phase::Active => Target::Nowhere,
                _ => Target::App,
            });
            if phase == Phase::Active {
                remote.sync_clipboard(&ctx, &mut self.clipboard, controlling && options.share_clipboard);
            }
            self.capture_shortcuts(
                controlling && !typing && options.send_shortcuts && !options.shortcuts_released,
            );
            if let Some(settings) = &mut self.settings
                && (settings.share_clipboard, settings.send_shortcuts, settings.pin_bar, settings.quality)
                    != (options.share_clipboard, options.send_shortcuts, options.pinned, options.quality)
            {
                settings.share_clipboard = options.share_clipboard;
                settings.send_shortcuts = options.send_shortcuts;
                settings.pin_bar = options.pinned;
                settings.quality = options.quality;
                if let Err(e) = settings.save(&self.settings_path) {
                    tracing::warn!("settings were not saved: {e:#}");
                }
            }
            if !self.leave_ended(&ctx) && leave {
                self.leave_session(&ctx);
            }
            return;
        }
        match self.page {
            _ if self.directory.is_none() => {
                let frame = egui::Frame::central_panel(ui.style()).inner_margin(20.0);
                egui::CentralPanel::default().frame(frame).show(ui, |ui| self.show_welcome(ui));
            }
            Some(page) => self.show_settings(ui, page),
            None => self.show_computers(ui),
        }
        self.show_dialog(&ctx);
        // Last, so that a click has done what it does.
        if self.is_updated() && !ctx.input(|input| input.pointer.any_down()) && self.is_idle(&ctx) {
            self.restart(&ctx);
        }
        // Keeps "last seen" current.
        ctx.request_repaint_after(Duration::from_secs(30));
    }

    fn on_exit(&mut self) {
        // It uses the window's connection to the desktop, which is about to close.
        self.shortcuts = None;
        // From here on, a new start needs a window of its own.
        self.requests = None;
    }
}

impl Remote {
    fn new(name: String, session: Session, wake: Wake) -> Self {
        let fps = Fps { since: Instant::now(), frames: 0, value: 0 };
        Self {
            name,
            os: String::new(),
            session,
            texture: None,
            quality: None,
            mode: Mode::Viewing,
            pen: Pen::default(),
            refused: None,
            no_control: None,
            lost: None,
            turn: Turn::default(),
            control_panel: ControlPanel::default(),
            announced: None,
            notes: Notes::default(),
            unlocked: None,
            pointer: Pointer::default(),
            fullscreen: false,
            bar: Bar::new(),
            fps,
            sharing: None,
            away: true,
            wake,
            files: None,
            show_files: false,
            chat: ChatPanel::default(),
            wants_sound: false,
            sound: None,
            volume: Volume::new(1.0),
            sound_problem: None,
            call: None,
            call_failed: None,
            call_panel: CallPanel::new(),
        }
    }

    /// Whether what the user does here goes to the other computer.
    fn controls(&self) -> bool {
        self.mode == Mode::Controlling && self.session.has_control()
    }

    /// Changes what the user does with the other computer. The last thing that it has heard about control is always what
    /// the mode says.
    fn set_mode(&mut self, mode: Mode) {
        if self.mode == Mode::Pointing {
            self.pen.put_away(&mut |mark| self.session.mark(mark));
        }
        if self.mode == Mode::Controlling {
            self.session.lock_input(false);
            self.session.control(ControlWish::GiveUp);
        }
        if mode == Mode::Controlling {
            self.session.control(ControlWish::Take);
        }
        self.mode = mode;
        (self.refused, self.no_control, self.lost) = (None, None, None);
        self.turn = Turn::default();
    }

    /// Whether the user wants control and somebody else still has it.
    fn is_asking(&self, everyone: &Everyone) -> bool {
        self.mode == Mode::Controlling && !self.session.has_control() && other_in_control(everyone).is_some()
    }

    /// Notices who comes and leaves, who asks for control, and when the user has got it or lost it. To be called also
    /// while the window is hidden.
    fn follow_control(&mut self, ctx: &egui::Context) {
        let everyone = self.session.everyone();
        self.notes.follow(&everyone, Instant::now());
        if self.mode != Mode::Controlling {
            return;
        }
        match self.session.standing() {
            Standing::Unknown => {}
            Standing::Waits(_) => self.turn.has_waited = true,
            Standing::Controls => {
                self.turn.got_it.get_or_insert_with(Instant::now);
                // It was too late for that.
                self.turn.hands_over = false;
                let newest = everyone.requests.iter().map(|request| request.number).max();
                if newest > self.announced {
                    self.announced = newest;
                    if ctx.input(|input| input.viewport().focused) != Some(true) {
                        let attention = egui::UserAttentionType::Informational;
                        ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(attention));
                    }
                }
            }
            Standing::Nothing => self.stop_controlling(&everyone),
        }
    }

    /// The user does not have control, or not any more. The other computer knows that already, so it does not have to be
    /// told.
    fn stop_controlling(&mut self, everyone: &Everyone) {
        let why = self.session.take_no_control();
        let turn = std::mem::take(&mut self.turn);
        self.mode = Mode::Viewing;
        (self.refused, self.no_control) = (None, None);
        let other = other_in_control(everyone).map(people::name);
        let now = match &other {
            Some(other) => format!("{other} controls it now."),
            None => "Nobody controls it now.".into(),
        };
        if turn.hands_over {
            let after = "You only watch now, and what you type does nothing there.";
            self.lost =
                Some(Lost::new("You have handed over control".into(), format!("{now} {after}"), true));
        } else if turn.got_it.is_some() {
            let why = why.map_or(now, |why| explain(&why, other.as_deref()));
            let after = "What you type and click does nothing there any more.";
            let title = format!("You no longer control {}", self.name);
            self.lost = Some(Lost::new(title, format!("{why} {after}"), false));
        } else {
            let why = why.map_or(now, |why| explain(&why, other.as_deref()));
            self.no_control = Some((why, Instant::now()));
        }
    }

    /// Asks the user whether somebody else may have control, or shows that they wait for it themselves.
    fn show_control_panel(&mut self, ctx: &egui::Context, place: Rect, everyone: &Everyone) {
        let content = match self.session.standing() {
            _ if self.mode != Mode::Controlling => Content::Nothing,
            Standing::Controls => Content::requests(everyone),
            Standing::Waits(_) => Content::waiting(everyone),
            Standing::Unknown | Standing::Nothing => Content::Nothing,
        };
        match self.control_panel.show(ctx, place, self.bar.height(), &content) {
            None => {}
            Some(control_panel::Answer::HandOver(request)) => {
                self.turn.hands_over = true;
                self.session.control(ControlWish::Answer { request, hand_over: true });
            }
            Some(control_panel::Answer::NotNow(request)) => {
                self.session.control(ControlWish::Answer { request, hand_over: false });
            }
            Some(control_panel::Answer::Cancel) => self.set_mode(Mode::Viewing),
        }
    }

    /// Starts and ends what a call needs. To be called also while the window is hidden.
    fn follow_call(&mut self, ctx: &egui::Context) {
        let state = self.session.call();
        if self.call_panel.update(&state) && ctx.input(|input| input.viewport().focused) != Some(true) {
            let attention = egui::UserAttentionType::Informational;
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(attention));
        }
        if let CallState::On { .. } = state {
            if self.call.is_none() {
                self.call = self.session.talk(self.volume.clone(), self.wake.clone());
            }
            if let Some(problem) = self.call.as_ref().and_then(Call::problem) {
                // Usually the other side has ended it, and is about to say so on the other connection.
                let since = *self.call_failed.get_or_insert_with(Instant::now);
                match HANG_UP_TIME.checked_sub(since.elapsed()) {
                    Some(left) => ctx.request_repaint_after(left),
                    None => self.session.fail_call(problem),
                }
            }
        } else {
            (self.call, self.call_failed) = (None, None);
        }
        self.follow_sound();
    }

    /// Starts and ends the computer's own sound. What it plays includes the user's own voice during a call, so there is
    /// none from the first ring until the other computer has confirmed the end.
    fn follow_sound(&mut self) {
        if let Some(problem) = self.sound.as_ref().and_then(Sound::problem) {
            (self.sound, self.wants_sound) = (None, false);
            self.sound_problem = Some((problem, Instant::now()));
        }
        // Somebody else's call turns it off for everybody.
        if self.has_call() || self.session.is_hanging_up() || self.session.everyone().call.is_some() {
            // Also if they want to hear it only now.
            if self.sound.take().is_some() || (self.wants_sound && self.sound_problem.is_none()) {
                self.sound_problem = Some((NO_SOUND_IN_CALL.into(), Instant::now()));
            }
        } else if self.wants_sound && self.sound.is_none() {
            self.sound_problem = None;
            let start = |source| Sound::start(source, self.volume.clone(), self.wake.clone());
            self.sound = self.session.sound().map(start);
        }
    }

    /// Returns whether the user wants to disconnect.
    fn show(&mut self, ui: &mut Ui, phase: &Phase, options: &mut Options, frame: &eframe::Frame) -> bool {
        let ctx = ui.ctx().clone();
        if let Some(picture) = self.session.take_picture() {
            self.pointer.saw_screen(picture.screen);
            match &mut self.texture {
                Some(texture) => texture.set(picture.image, TextureOptions::LINEAR),
                None => {
                    self.texture = Some(ctx.load_texture("remote", picture.image, TextureOptions::LINEAR));
                }
            }
        }
        self.pointer.follow_screens(&self.session.screens());
        self.fps.update(self.session.frames());

        if self.show_files
            && let Some(files) = &self.files
        {
            let panel = egui::Panel::right("files").default_size(360.0).min_size(300.0);
            let may_send = self.controls();
            self.show_files = !panel.show(ui, |ui| files_panel::show(ui, files, may_send, frame)).inner;
        }
        self.chat.show(ui, &self.session, &self.name);
        let everyone = self.session.everyone();
        let mut place = Rect::NOTHING;
        egui::CentralPanel::default().frame(egui::Frame::new().fill(Color32::BLACK)).show(ui, |ui| {
            place = ui.max_rect();
            match (&self.texture, phase) {
                (Some(texture), Phase::Active) => {
                    let area = ui.available_rect_before_wrap();
                    // Knows when something else is in front, such as the bar.
                    let picture =
                        ui.interact(area, ui.scope_id().with("picture"), egui::Sense::click_and_drag());
                    // Not while a list of the bar is open: a click next to it is meant to close it.
                    let usable =
                        !self.pointer.is_switching(Instant::now()) && !egui::Popup::is_any_open(&ctx);
                    let size = texture.resolution_vec2();
                    let scale = (area.width() / size.x).min(area.height() / size.y);
                    let rect = Rect::from_center_size(area.center(), size * scale);
                    // For each event, because the pointer can already be somewhere else by the end of a frame. The
                    // layer says whether something is in front there. egui itself lets the outermost points of
                    // the bar count for what is behind.
                    // A question that has just gone away still counts as something in front.
                    let gone = self.control_panel.gone(Instant::now());
                    let free = |pos| {
                        usable
                            && rect.contains(pos)
                            && ctx.layer_id_at(pos) == Some(picture.layer_id)
                            && !gone.iter().any(|area| area.contains(pos))
                    };
                    let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                    ui.painter().image(texture.id(), rect, uv, Color32::WHITE);
                    if !self.controls()
                        && let Some(pointer) = self.session.pointer()
                    {
                        paint_pointer(ui, rect, pointer);
                    }
                    if self.controls() {
                        // Taken out first, because `free` needs access to the same state.
                        let (events, latest) = ui.input(|i| (i.events.clone(), i.pointer.latest_pos()));
                        let send = |event| _ = self.session.input().send(event);
                        self.pointer.control(&events, latest, rect, free, send);
                        // The arrow is what it is anyway, unless something here wants another one, such as the edge
                        // of the files.
                        let icon = pointer::icon(self.session.cursor());
                        if icon != egui::CursorIcon::Default && self.pointer.is_there(free) {
                            ctx.set_cursor_icon(icon);
                        }
                    } else {
                        self.pointer.rest(ctx.pointer_latest_pos());
                        if self.mode == Mode::Pointing {
                            self.point(ui, rect, &free);
                            // The picture can be smaller than the screen.
                            let screens = self.session.screens();
                            let width = screens.all.get(screens.selected).map_or(size.x, |s| s.width as f32);
                            self.pen.paint(&ui.painter().with_clip_rect(rect), rect, width, everyone.color());
                        }
                        self.explain_mode(ui, rect, &everyone, &free);
                    }
                    self.welcome_control(ui, rect);
                    let free = self.chat.paint_preview(ui, area, &self.name);
                    self.notes.paint(ui, free, Instant::now());
                    self.explain_silence(ui, rect);
                    self.explain_lock(ui, rect);
                }
                _ => {
                    ui.centered_and_justified(|ui| {
                        let text = match phase {
                            Phase::AwaitingApproval => "Waiting for someone at the computer to allow this",
                            Phase::Connecting => "Connecting",
                            _ => "Waiting for the picture",
                        };
                        ui.label(RichText::new(text).size(16.0).color(Color32::LIGHT_GRAY));
                    });
                }
            }
        });
        if *phase == Phase::Active {
            match self.call_panel.show(&ctx, place, &self.name, self.call.as_ref()) {
                Some(Answer::Accept) => self.session.accept_call(),
                Some(Answer::End) => self.session.end_call(),
                Some(Answer::Mute(on)) => {
                    if let Some(call) = &self.call {
                        call.mute(on);
                    }
                }
                None => {}
            }
        }
        let leave = self.show_bar(&ctx, place, phase, &everyone, options);
        // Once at the start, and then after every change.
        if *phase == Phase::Active && self.quality.replace(options.quality) != Some(options.quality) {
            self.session.choose_quality(options.quality);
        }
        // After the bar, which finds out what was clicked.
        if *phase == Phase::Active {
            self.show_control_panel(&ctx, place, &everyone);
        }
        leave
    }

    /// Whether there is a call, or about to be one.
    fn has_call(&self) -> bool {
        !matches!(self.session.call(), CallState::Off | CallState::Over(_))
    }

    /// Returns whether the user wants to disconnect.
    fn show_bar(
        &mut self,
        ctx: &egui::Context,
        place: Rect,
        phase: &Phase,
        everyone: &Everyone,
        options: &mut Options,
    ) -> bool {
        let active = *phase == Phase::Active;
        if !active {
            // Counts from when there is a picture.
            self.bar.introduce(INTRODUCTION);
        }
        let screens = self.session.screens();
        let status = Status {
            name: &self.name,
            fps: self.fps.value,
            active,
            mode: self.mode,
            asking: self.is_asking(everyone),
            everyone,
            fullscreen: self.fullscreen,
            screens: &screens,
            show_files: self.show_files,
            copying: self.files.as_ref().and_then(Files::copying),
            show_chat: self.chat.is_open(),
            unread: self.chat.unread(&self.session),
            sound: self.wants_sound,
            call: self.has_call(),
            volume: self.volume.get(),
            lock: self.session.lock(),
        };
        match self.bar.show(ctx, place, &status, options, &mut self.pen) {
            None => {}
            Some(Action::Leave) => return true,
            Some(Action::ToggleFullScreen) => {
                self.fullscreen = !self.fullscreen;
                // So that the user knows how to get out again.
                self.bar.introduce(INTRODUCTION);
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
            }
            Some(Action::ToggleFiles) => self.toggle_files(),
            Some(Action::ToggleChat) => {
                self.chat.toggle();
                // Both would leave too little of the picture. Transfers go on.
                self.show_files = false;
            }
            Some(Action::ToggleSound) => {
                self.wants_sound = !self.wants_sound;
                (self.sound, self.sound_problem) = (None, None);
                self.follow_sound();
            }
            Some(Action::ToggleCall) if self.has_call() => self.session.end_call(),
            Some(Action::ToggleCall) => self.session.start_call(),
            Some(Action::SetVolume(volume)) => self.volume.set(volume),
            Some(Action::SetMode(mode)) => self.set_mode(mode),
            Some(Action::Mark(mark)) => {
                self.pen.forget(&mark);
                self.session.mark(mark);
            }
            Some(Action::LockInput(on)) if self.controls() => self.session.lock_input(on),
            Some(Action::LockInput(_) | Action::Refused) => self.refused = Some(Instant::now()),
            Some(Action::SelectScreen(screen)) => {
                self.session.select_screen(screen);
                self.pointer.await_screen(screen, Instant::now());
            }
        }
        false
    }

    fn toggle_files(&mut self) {
        self.show_files = !self.show_files;
        self.chat.close();
        if self.files.is_none() {
            let downloads = downloads(dirs::download_dir(), dirs::home_dir());
            self.files = self.session.files(self.wake.clone(), downloads);
            if let Some(files) = &self.files {
                files.open(None);
            }
        }
    }

    fn sync_clipboard(&mut self, ctx: &egui::Context, local: &mut LocalClipboard, share: bool) {
        // Text from the chat can be copied here too.
        let away = !ctx.input(|i| i.focused) || self.chat.has_keyboard();
        let started = self.sharing.replace(share) != Some(share);
        if started {
            self.session.share_clipboard(share);
            local.new_session();
        }
        // Looking only when the user comes back is enough. Nobody can copy something here while they
        // work on the other computer.
        if share && (started || (!away && self.away)) {
            local.check();
        }
        self.away = away;
        if share && let Some(text) = self.session.take_copied() {
            local.write(text);
        }
        if share && let Some(text) = local.take_new() {
            self.session.send_clipboard(text);
        }
    }

    /// Shows on the other computer what the user points at and draws. `free` is the same as in
    /// [`Pointer::control`].
    fn point(&mut self, ui: &Ui, rect: Rect, free: &dyn Fn(egui::Pos2) -> bool) {
        let session = &self.session;
        let send = &mut |mark| session.mark(mark);
        // Taken out first, because `free` needs access to the same state.
        let (events, pointer) = ui.input(|i| (i.events.clone(), i.pointer.latest_pos()));
        for event in &events {
            match event {
                egui::Event::PointerMoved(pos) => self.pen.move_to(normalize(*pos, rect)),
                egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, .. } => {
                    if !pressed {
                        self.pen.release(send);
                    } else if free(*pos) {
                        self.pen.press(normalize(*pos, rect), send);
                    }
                }
                // The button can be let go somewhere else then, without us hearing of it.
                egui::Event::WindowFocused(false) => self.pen.release(send),
                _ => {}
            }
        }
        let on_picture = pointer.filter(|pos| free(*pos));
        let shown = if self.pen.is_drawing() { pointer } else { on_picture };
        self.pen.update(shown.map(|pos| normalize(pos, rect)), send);
        if on_picture.is_some() && self.pen.tool != Tool::Ping {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
        }
    }

    /// Tells a user who types, or clicks while viewing, why nothing happens.
    fn explain_mode(&mut self, ui: &Ui, rect: Rect, everyone: &Everyone, free: &dyn Fn(egui::Pos2) -> bool) {
        let pressed = ui.input(|i| i.pointer.any_pressed().then(|| i.pointer.interact_pos()).flatten());
        if self.mode == Mode::Viewing && pressed.is_some_and(free) {
            self.refused = Some(Instant::now());
        }
        if let Some(lost) = &mut self.lost {
            // They go on as if nothing had happened, so it has to stay.
            if lost.paint(ui, rect, self.refused.take().is_some()) {
                if lost.age() > BAR_DELAY {
                    self.bar.introduce(BAR_DELAY);
                } else {
                    ui.ctx().request_repaint_after(BAR_DELAY);
                }
                return;
            }
            self.lost = None;
        }
        if let Some((why, at)) = &self.no_control
            && let Some(left) = PROBLEM_TIME.checked_sub(at.elapsed())
        {
            ui.ctx().request_repaint_after(left);
            self.bar.introduce(left);
            return paint_hint(ui, rect, self.hint_place(), why.clone());
        }
        // They are about to have it.
        if self.mode == Mode::Controlling {
            return;
        }
        let Some(left) = self.refused.and_then(|at| HINT_TIME.checked_sub(at.elapsed())) else {
            return;
        };
        ui.ctx().request_repaint_after(left);
        self.bar.introduce(left);
        let doing = if self.mode == Mode::Pointing { "pointing" } else { "viewing" };
        let text = match other_in_control(everyone).map(people::name) {
            Some(other) => format!("{other} has control. Click the arrow above to ask for it."),
            None => format!("You are only {doing}. Click the arrow above to take control."),
        };
        paint_hint(ui, rect, self.hint_place(), text);
    }

    /// Tells the user that somebody has handed over control to them, because that can take a while.
    fn welcome_control(&mut self, ui: &Ui, rect: Rect) {
        if self.turn.has_waited
            && self.controls()
            && let Some(left) = self.turn.got_it.and_then(|at| GOT_IT_TIME.checked_sub(at.elapsed()))
        {
            ui.ctx().request_repaint_after(left);
            paint_hint(ui, rect, self.hint_place(), format!("You control {} now.", self.name));
        }
    }

    /// Tells the user why there is no sound.
    fn explain_silence(&mut self, ui: &Ui, rect: Rect) {
        // One thing at a time.
        if self.refused.is_some_and(|at| at.elapsed() < HINT_TIME) {
            return;
        }
        let Some((problem, at)) = &self.sound_problem else { return };
        let Some(left) = PROBLEM_TIME.checked_sub(at.elapsed()) else { return };
        ui.ctx().request_repaint_after(left);
        self.bar.introduce(left);
        // Those from the system have one already.
        paint_hint(
            ui,
            rect,
            self.hint_place(),
            format!("There is no sound: {}.", problem.trim_end_matches('.')),
        );
    }

    /// How far below the edge a hint goes, so that the bar does not cover it.
    fn hint_place(&self) -> f32 {
        if self.mode == Mode::Pointing { 130.0 } else { 84.0 }
    }

    /// Tells the user when the other computer's keyboard and mouse are not locked although they wanted that.
    fn explain_lock(&mut self, ui: &Ui, rect: Rect) {
        if let Some(reason) = self.session.take_lock_reason() {
            self.unlocked = Some((sentence(&reason), Instant::now()));
        } else if self.session.lock().is_some_and(|lock| lock.locked) {
            // They have locked them again.
            self.unlocked = None;
        }
        if let Some((reason, since)) = &self.unlocked
            && let Some(left) = LOCK_HINT_TIME.checked_sub(since.elapsed())
        {
            ui.ctx().request_repaint_after(left);
            paint_hint(ui, rect, 180.0, reason.clone());
        }
    }
}

/// Why the user does not have control. `other` is who has it.
fn explain(why: &NoControl, other: Option<&str>) -> String {
    let other = other.unwrap_or("Whoever controls this computer");
    match why {
        NoControl::Declined => format!("{other} has said \"not now\"."),
        NoControl::NoAnswer => format!("{other} did not answer."),
        NoControl::TakenOver { by } => {
            format!("{} has taken over control, because you did not answer.", people::short(by))
        }
        NoControl::Given { to } => format!("{} has control now.", people::short(to)),
        NoControl::TooSoon { seconds: 1 } => "You can ask for control again in a second.".into(),
        NoControl::TooSoon { seconds } => format!("You can ask for control again in {seconds} seconds."),
    }
}

/// Shows a text on top of the picture, this far below its edge.
fn paint_hint(ui: &Ui, rect: Rect, below: f32, text: String) {
    let font = egui::FontId::proportional(16.0);
    let text = ui.painter().layout(text, font, Color32::WHITE, rect.width() - 48.0);
    let area = Rect::from_center_size(rect.center_top() + vec2(0.0, below), text.size());
    ui.painter().rect_filled(area.expand2(vec2(12.0, 8.0)), 6.0, Color32::from_black_alpha(210));
    ui.painter().galley(area.min, text, Color32::WHITE);
}

/// Where files from the other computer go. Never the home folder itself: that computer chooses the names, and
/// there are some that a program there would run or trust, such as `.profile`.
fn downloads(chosen: Option<PathBuf>, home: Option<PathBuf>) -> PathBuf {
    let home = home.unwrap_or_default();
    chosen.filter(|folder| *folder != home).unwrap_or_else(|| home.join("Downloads"))
}

impl Fps {
    fn update(&mut self, total: u64) {
        let elapsed = self.since.elapsed().as_secs_f64();
        if elapsed >= 1.0 {
            self.value = ((total - self.frames) as f64 / elapsed).round() as u64;
            self.frames = total;
            self.since = Instant::now();
        }
    }
}

/// Draws the other computer's pointer as an arrow, with its tip at the position.
fn paint_pointer(ui: &Ui, rect: Rect, (x, y): (u16, u16)) {
    let part = |v: u16| f32::from(v) / f32::from(u16::MAX);
    let tip = rect.min + vec2(part(x) * rect.width(), part(y) * rect.height());
    // The arrow in two convex halves, because egui only fills convex shapes.
    let at = |x: f32, y: f32| tip + vec2(x, y);
    let halves = [
        vec![at(0.0, 0.0), at(0.0, 17.0), at(4.0, 13.2)],
        vec![at(0.0, 0.0), at(4.0, 13.2), at(12.0, 12.0)],
        vec![at(3.2, 13.0), at(6.2, 19.4), at(8.8, 18.2), at(6.0, 11.8)],
    ];
    let painter = ui.painter().with_clip_rect(rect);
    for half in &halves {
        let outline = egui::Stroke::new(2.5, Color32::BLACK);
        painter.add(egui::Shape::convex_polygon(half.clone(), Color32::BLACK, outline));
    }
    for half in halves {
        painter.add(egui::Shape::convex_polygon(half, Color32::WHITE, egui::Stroke::NONE));
    }
}

/// Reasons start with a small letter, because they usually come after something else.
pub(crate) fn sentence(reason: &str) -> String {
    let mut chars = reason.chars();
    chars.next().map_or_else(String::new, |first| format!("{}{}.", first.to_uppercase(), chars.as_str()))
}

fn access_label(access: Access) -> &'static str {
    match access {
        Access::Ask => "Ask first",
        Access::Unattended => "Unattended",
    }
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn last_seen(seen: Option<i64>, now: i64) -> String {
    let Some(seen) = seen else { return "Never connected".into() };
    let minutes = (now - seen).max(0) / 60;
    let (count, unit) = match minutes {
        0 => return "Last seen just now".into(),
        1..60 => (minutes, "minute"),
        60..1440 => (minutes / 60, "hour"),
        _ => (minutes / 1440, "day"),
    };
    format!("Last seen {count} {unit}{} ago", if count == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downloads_never_go_to_the_home_folder_itself() {
        let home = || Some(PathBuf::from("/home/anna"));
        assert_eq!(downloads(Some("/data/new".into()), home()), PathBuf::from("/data/new"));
        assert_eq!(downloads(None, home()), PathBuf::from("/home/anna/Downloads"));
        // How people turn the separate folder off.
        assert_eq!(downloads(Some("/home/anna/".into()), home()), PathBuf::from("/home/anna/Downloads"));
    }

    #[test]
    fn reasons_become_sentences() {
        assert_eq!(sentence("only an admin can do this"), "Only an admin can do this.");
        assert_eq!(sentence(""), "");
    }

    #[test]
    fn last_seen_text() {
        assert_eq!(last_seen(None, 0), "Never connected");
        assert_eq!(last_seen(Some(100), 90), "Last seen just now");
        assert_eq!(last_seen(Some(0), 60), "Last seen 1 minute ago");
        assert_eq!(last_seen(Some(0), 7200), "Last seen 2 hours ago");
        assert_eq!(last_seen(Some(0), 86400 * 3), "Last seen 3 days ago");
    }
}
