//! The window. Everything here runs on the UI thread; [`crate::directory`] and [`crate::session`]
//! do the waiting.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cleandesk_proto::{Access, Device, InputEvent, MouseButton, Secret, ServerToViewer, ViewerToServer};
use eframe::egui::{
    self, Align, Color32, Layout, Rect, RichText, TextureHandle, TextureOptions, Ui, pos2, vec2,
};

use crate::bar::{Action, Bar, Mode, Options, Status};
use crate::clipboard::LocalClipboard;
use crate::directory::{Directory, Event};
use crate::drawing::{Pen, Tool};
use crate::files::Files;
use crate::files_panel;
use crate::keyboard::{Grab, Target};
use crate::session::{Phase, Session};
use crate::shortcuts::Shortcuts;
use crate::{Settings, Wake};

/// How long the explanation stays after a click that does nothing.
const HINT_TIME: Duration = Duration::from_secs(3);
/// How long the bar is there at first.
const INTRODUCTION: Duration = Duration::from_secs(4);

pub struct App {
    wake: Wake,
    grab: Grab,
    settings_path: PathBuf,
    settings: Option<Settings>,
    form: Form,
    /// Showing the settings form rather than the directory.
    editing: bool,
    directory: Option<Directory>,
    link: Link,
    admin: bool,
    devices: Vec<Device>,
    filter: String,
    /// The computer we asked the server to connect us to.
    requested: Option<Device>,
    notice: Option<String>,
    dialog: Option<Dialog>,
    remote: Option<Remote>,
    clipboard: LocalClipboard,
    /// `None` once the window is closing.
    shortcuts: Option<Shortcuts>,
}

enum Link {
    Connecting,
    Up,
    Down(String),
}

#[derive(Default)]
struct Form {
    server: String,
    token: String,
    name: String,
}

enum Dialog {
    Rename(Device, String),
    Remove(Device),
}

struct Remote {
    name: String,
    session: Session,
    texture: Option<TextureHandle>,
    /// Every session starts with viewing, so that connecting does not interrupt someone who is using the
    /// computer.
    mode: Mode,
    pen: Pen,
    /// When the user last tried to do something that needs control.
    refused: Option<Instant>,
    /// The screen that the user just chose, and when. Until it is visible, clicks do not count: they
    /// would be meant for the old picture, but land on the new screen.
    awaited_screen: Option<(usize, Instant)>,
    last_pointer: Option<(u16, u16)>,
    /// Where the pointer was at the end of the last frame.
    pointer: Option<egui::Pos2>,
    /// Buttons that are down because of a press on the picture.
    held_buttons: Vec<egui::PointerButton>,
    fullscreen: bool,
    bar: Bar,
    fps: Fps,
    /// What the computer was last told about sharing the clipboard.
    sharing: Option<bool>,
    focused: bool,
    wake: Wake,
    /// Once the user has asked for them. Stays when the panel is closed, so that transfers go on.
    files: Option<Files>,
    show_files: bool,
}

struct Fps {
    since: Instant,
    frames: u64,
    value: u64,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, settings_path: PathBuf, grab: Grab) -> Self {
        cc.egui_ctx.all_styles_mut(|style| {
            style.spacing.button_padding = vec2(12.0, 6.0);
            style.spacing.item_spacing = vec2(8.0, 8.0);
            style.spacing.interact_size.y = 30.0;
            // The icons of a session's bar are explained this way.
            style.interaction.tooltip_delay = 0.15;
        });
        let ctx = cc.egui_ctx.clone();
        let settings = Settings::load(&settings_path);
        let wake: Wake = Arc::new(move || ctx.request_repaint());
        grab.on_change(wake.clone());
        let mut app = Self {
            shortcuts: Some(Shortcuts::new(cc)),
            clipboard: LocalClipboard::start(wake.clone()),
            wake,
            grab,
            settings_path,
            form: Form {
                server: settings.as_ref().map(|s| s.server.clone()).unwrap_or_default(),
                token: String::new(),
                name: settings.as_ref().map(|s| s.name.clone()).unwrap_or_default(),
            },
            editing: settings.is_none(),
            settings,
            directory: None,
            link: Link::Connecting,
            admin: false,
            devices: Vec::new(),
            filter: String::new(),
            requested: None,
            notice: None,
            dialog: None,
            remote: None,
        };
        app.connect();
        app
    }

    fn connect(&mut self) {
        self.link = Link::Connecting;
        self.devices.clear();
        self.directory =
            self.settings.clone().map(|settings| Directory::connect(settings, self.wake.clone()));
    }

    fn send(&self, request: ViewerToServer) {
        if let Some(directory) = &self.directory {
            directory.send(request);
        }
    }

    fn receive(&mut self) {
        while let Some(event) = self.directory.as_mut().and_then(|d| d.events.try_recv().ok()) {
            match event {
                Event::Connected { admin } => {
                    self.link = Link::Up;
                    self.admin = admin;
                }
                Event::Disconnected(reason) => {
                    self.link = Link::Down(reason);
                    self.requested = None;
                }
                Event::Refused(reason) => {
                    self.directory = None;
                    self.link = Link::Down(reason.clone());
                    self.notice = Some(reason);
                    self.editing = true;
                }
                Event::Message(ServerToViewer::Ping) => {}
                Event::Message(ServerToViewer::Directory(devices)) => self.devices = devices,
                Event::Message(ServerToViewer::Rejected(reason)) => self.notice = Some(reason),
                Event::Message(ServerToViewer::ConnectReady { device, address, ticket }) => {
                    if let Some(requested) = self.requested.take_if(|r| r.id == device) {
                        let name = self.settings.as_ref().map(|s| s.name.clone()).unwrap_or_default();
                        let session = Session::open(address, ticket, name, self.wake.clone());
                        self.remote = Some(Remote::new(requested.name, session, self.wake.clone()));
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

    fn show_settings(&mut self, ui: &mut Ui) {
        ui.add_space(ui.available_height() * 0.15);
        ui.vertical_centered(|ui| {
            ui.set_max_width(360.0);
            ui.heading("Connect to your server");
            ui.add_space(12.0);
            self.show_notice(ui);
            ui.with_layout(Layout::top_down_justified(Align::Min), |ui| {
                let label = ui.label("Server");
                ui.add(egui::TextEdit::singleline(&mut self.form.server).hint_text("Name or address"))
                    .labelled_by(label.id);
                let label = ui.label("Access token");
                let hint = if self.settings.is_some() { "Leave empty to keep the current one" } else { "" };
                ui.add(egui::TextEdit::singleline(&mut self.form.token).password(true).hint_text(hint))
                    .labelled_by(label.id);
                ui.weak("Create one on the server with: cleandesk-server add-viewer NAME --admin");
                let label = ui.label("Your name");
                ui.add(egui::TextEdit::singleline(&mut self.form.name).hint_text("Optional").char_limit(40))
                    .labelled_by(label.id);
                ui.weak("Shown to people when you ask to connect to their computer");
                ui.add_space(8.0);

                let token = match self.form.token.trim() {
                    "" => self.settings.as_ref().map(|s| s.token.clone()),
                    token => Some(Secret::from(token.to_owned())),
                };
                let ready = !self.form.server.trim().is_empty() && token.is_some();
                let submit = ui.add_enabled(ready, primary_button("Connect")).clicked()
                    || (ready && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                if submit && let Some(token) = token {
                    let server = self.form.server.trim().to_owned();
                    let saved = self.settings.take();
                    let settings = Settings {
                        name: self.form.name.trim().to_owned(),
                        server: server.clone(),
                        token: token.clone(),
                        ..saved.unwrap_or_else(|| Settings::new(server, token))
                    };
                    self.notice = settings
                        .save(&self.settings_path)
                        .err()
                        .map(|e| format!("Settings were not saved: {e:#}"));
                    self.settings = Some(settings);
                    self.form.token.clear();
                    self.editing = false;
                    self.connect();
                }
                if self.directory.is_some() && ui.button("Cancel").clicked() {
                    self.editing = false;
                    self.notice = None;
                }
            });
        });
    }

    fn show_directory(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.heading("Computers");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Settings").clicked() {
                    self.editing = true;
                    self.notice = None;
                }
                ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("Filter").desired_width(180.0));
            });
        });
        self.show_notice(ui);
        match &self.link {
            Link::Up => {}
            Link::Connecting => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Connecting to the server");
                });
                return;
            }
            Link::Down(reason) => {
                banner(ui, &format!("Server connection lost, retrying. {reason}"));
            }
        }
        if self.devices.is_empty() {
            if matches!(self.link, Link::Up) && !self.admin {
                ui.add_space(24.0);
                ui.label("No computers have been shared with you yet.");
            } else if matches!(self.link, Link::Up) {
                ui.add_space(24.0);
                ui.label("No computers yet. To add one:");
                ui.label(RichText::new("1. On the server:   cleandesk-server enroll-code").monospace());
                ui.label(
                    RichText::new("2. On the computer: cleandesk-agent enroll --server SERVER --code CODE")
                        .monospace(),
                );
            }
            return;
        }

        let filter = self.filter.trim().to_lowercase();
        let shown: Vec<Device> = self
            .devices
            .iter()
            .filter(|d| d.name.to_lowercase().contains(&filter) || d.os.to_lowercase().contains(&filter))
            .cloned()
            .collect();
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            if shown.is_empty() {
                ui.label("No computer matches the filter.");
            }
            for (title, online) in [("Connectable", true), ("Offline", false)] {
                let group: Vec<_> = shown.iter().filter(|d| d.online == online).collect();
                if group.is_empty() {
                    continue;
                }
                ui.add_space(8.0);
                ui.label(RichText::new(format!("{title} ({})", group.len())).strong());
                for device in group {
                    self.show_device(ui, device);
                }
            }
        });
    }

    fn show_device(&mut self, ui: &mut Ui, device: &Device) {
        let link_up = matches!(self.link, Link::Up);
        egui::Frame::group(ui.style()).inner_margin(12.0).show(ui, |ui| {
            ui.horizontal(|ui| {
                let (dot, _) = ui.allocate_exact_size(vec2(12.0, 12.0), egui::Sense::hover());
                if device.online {
                    ui.painter().circle_filled(dot.center(), 5.0, online_color(ui));
                } else {
                    let stroke = egui::Stroke::new(1.5, ui.visuals().weak_text_color());
                    ui.painter().circle_stroke(dot.center(), 4.5, stroke);
                }
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(RichText::new(&device.name).strong().size(15.0));
                    let status =
                        if device.online { "Online".to_owned() } else { last_seen(device.last_seen, now()) };
                    ui.weak(format!("{status} · {}", device.os));
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if self.requested.as_ref().is_some_and(|r| r.id == device.id) {
                        ui.spinner();
                    }
                    let can_connect = device.online && link_up && self.requested.is_none();
                    if ui.add_enabled(can_connect, primary_button("Connect")).clicked() {
                        self.notice = None;
                        self.requested = Some(device.clone());
                        self.send(ViewerToServer::Connect { device: device.id.clone() });
                    }
                    if self.admin {
                        self.show_device_controls(ui, device, link_up);
                    } else {
                        ui.weak(access_label(device.access));
                    }
                });
            });
        });
    }

    fn show_device_controls(&mut self, ui: &mut Ui, device: &Device, enabled: bool) {
        ui.add_enabled_ui(enabled, |ui| {
            ui.menu_button("Edit", |ui| {
                if ui.button("Rename").clicked() {
                    self.dialog = Some(Dialog::Rename(device.clone(), device.name.clone()));
                    ui.close();
                }
                if ui.button("Remove from directory").clicked() {
                    self.dialog = Some(Dialog::Remove(device.clone()));
                    ui.close();
                }
            });
            if device.locked {
                let label = egui::Button::new("Ask first").min_size(vec2(130.0, 0.0));
                ui.add_enabled(false, label)
                    .on_disabled_hover_text("Chosen at that computer. Only someone there can change it.");
                return;
            }
            let mut access = device.access;
            egui::ComboBox::from_id_salt(&device.id)
                .selected_text(access_label(access))
                .width(130.0)
                .show_ui(ui, |ui| {
                    for option in [Access::Ask, Access::Unattended] {
                        ui.selectable_value(&mut access, option, access_label(option));
                    }
                });
            if access != device.access {
                self.send(ViewerToServer::SetAccess { device: device.id.clone(), access });
            }
        });
    }

    fn show_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.dialog.take() else { return };
        let mut request = None;
        let mut done = false;
        let modal = egui::Modal::new(egui::Id::unique("dialog")).show(ctx, |ui| {
            ui.set_width(320.0);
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
                        if ui.add_enabled(ready, primary_button("Rename")).clicked() || (ready && enter) {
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
                    ui.label("It can no longer be reached. To add it back, enrol it again with a new code.");
                    ui.horizontal(|ui| {
                        if ui.button("Remove").clicked() {
                            request = Some(ViewerToServer::Remove { device: device.id.clone() });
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
            banner(ui, notice);
        }
    }

    fn capture_shortcuts(&mut self, on: bool) {
        if let Some(shortcuts) = &mut self.shortcuts {
            shortcuts.capture(on);
        }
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
    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        self.receive();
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
            };
            let leave = remote.show(ui, &phase, &mut options, frame);
            if self.grab.take_refused() {
                remote.refused = Some(Instant::now());
            }
            let controlling = phase == Phase::Active && remote.mode == Mode::Controlling;
            // Dialog keys must keep working until there is something to see.
            self.grab.set(match phase {
                Phase::Active if controlling => Target::Remote(remote.session.input().clone()),
                Phase::Active => Target::Nowhere,
                _ => Target::App,
            });
            if phase == Phase::Active {
                remote.sync_clipboard(&ctx, &mut self.clipboard, controlling && options.share_clipboard);
            }
            self.capture_shortcuts(controlling && options.send_shortcuts && !options.shortcuts_released);
            if let Some(settings) = &mut self.settings
                && (settings.share_clipboard, settings.send_shortcuts, settings.pin_bar)
                    != (options.share_clipboard, options.send_shortcuts, options.pinned)
            {
                settings.share_clipboard = options.share_clipboard;
                settings.send_shortcuts = options.send_shortcuts;
                settings.pin_bar = options.pinned;
                if let Err(e) = settings.save(&self.settings_path) {
                    tracing::warn!("settings were not saved: {e:#}");
                }
            }
            if let Phase::Ended(reason) = phase {
                let name = self.remote.as_ref().map(|remote| remote.name.as_str()).unwrap_or_default();
                self.notice = Some(format!("Disconnected from {name}: {reason}"));
                self.leave_session(&ctx);
            } else if leave {
                self.leave_session(&ctx);
            }
            return;
        }
        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(ui.style()).inner_margin(20.0))
            .show(ui, |ui| if self.editing { self.show_settings(ui) } else { self.show_directory(ui) });
        self.show_dialog(&ctx);
        // Keeps "last seen" current.
        ctx.request_repaint_after(Duration::from_secs(30));
    }

    fn on_exit(&mut self) {
        // It uses the window's connection to the desktop, which is about to close.
        self.shortcuts = None;
    }
}

impl Remote {
    fn new(name: String, session: Session, wake: Wake) -> Self {
        let fps = Fps { since: Instant::now(), frames: 0, value: 0 };
        Self {
            name,
            session,
            texture: None,
            mode: Mode::Viewing,
            pen: Pen::default(),
            refused: None,
            awaited_screen: None,
            last_pointer: None,
            pointer: None,
            held_buttons: Vec::new(),
            fullscreen: false,
            bar: Bar::new(),
            fps,
            sharing: None,
            focused: false,
            wake,
            files: None,
            show_files: false,
        }
    }

    /// Returns whether the user wants to disconnect.
    fn show(&mut self, ui: &mut Ui, phase: &Phase, options: &mut Options, frame: &eframe::Frame) -> bool {
        let ctx = ui.ctx().clone();
        if let Some(picture) = self.session.take_picture() {
            self.awaited_screen = self.awaited_screen.filter(|(screen, _)| *screen != picture.screen);
            let image = egui::ColorImage::from_rgba_premultiplied(picture.size, &picture.rgba);
            match &mut self.texture {
                Some(texture) => texture.set(image, TextureOptions::LINEAR),
                None => self.texture = Some(ctx.load_texture("remote", image, TextureOptions::LINEAR)),
            }
        }
        self.fps.update(self.session.frames());

        if self.show_files
            && let Some(files) = &self.files
        {
            let panel = egui::Panel::right("files").default_size(360.0).min_size(300.0);
            self.show_files = !panel.show(ui, |ui| files_panel::show(ui, files, frame)).inner;
        }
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
                    let usable = !self.is_switching_screen() && !egui::Popup::is_any_open(&ctx);
                    let size = texture.resolution_vec2();
                    let scale = (area.width() / size.x).min(area.height() / size.y);
                    let rect = Rect::from_center_size(area.center(), size * scale);
                    // For each event, because the pointer can already be somewhere else by the end of a frame. The
                    // layer says whether something is in front there. egui itself lets the outermost points of
                    // the bar count for what is behind.
                    let free =
                        |pos| usable && rect.contains(pos) && ctx.layer_id_at(pos) == Some(picture.layer_id);
                    let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                    ui.painter().image(texture.id(), rect, uv, Color32::WHITE);
                    if self.mode != Mode::Controlling
                        && let Some(pointer) = self.session.pointer()
                    {
                        paint_pointer(ui, rect, pointer);
                    }
                    if self.mode == Mode::Controlling {
                        self.send_pointer(ui, rect, &free);
                    } else {
                        // The first movement after taking control always counts, and buttons were let go.
                        self.last_pointer = None;
                        self.pointer = ctx.pointer_latest_pos();
                        self.held_buttons.clear();
                        if self.mode == Mode::Pointing {
                            self.point(ui, rect, &free);
                        }
                        self.explain_mode(ui, rect, &free);
                    }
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
        self.show_bar(&ctx, place, phase, options)
    }

    /// Returns whether the user wants to disconnect.
    fn show_bar(&mut self, ctx: &egui::Context, place: Rect, phase: &Phase, options: &mut Options) -> bool {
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
            fullscreen: self.fullscreen,
            screens: &screens,
            show_files: self.show_files,
            copying: self.files.as_ref().and_then(Files::copying),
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
            Some(Action::SetMode(mode)) => {
                if self.mode == Mode::Pointing {
                    self.pen.put_away(&mut |mark| self.session.mark(mark));
                }
                self.mode = mode;
                self.refused = None;
            }
            Some(Action::Mark(mark)) => self.session.mark(mark),
            Some(Action::SelectScreen(screen)) => {
                self.session.select_screen(screen);
                self.awaited_screen = Some((screen, Instant::now()));
                // Where it was on the old screen says nothing about the new one.
                self.last_pointer = None;
            }
        }
        false
    }

    fn toggle_files(&mut self) {
        self.show_files = !self.show_files;
        if self.files.is_none() {
            let downloads = dirs::download_dir().or_else(dirs::home_dir).unwrap_or_default();
            self.files = self.session.files(self.wake.clone(), downloads);
            if let Some(files) = &self.files {
                files.open(None);
            }
        }
    }

    /// Gives up waiting after a while, in case that screen cannot be shown.
    fn is_switching_screen(&self) -> bool {
        self.awaited_screen.is_some_and(|(_, since)| since.elapsed() < Duration::from_secs(3))
    }

    fn sync_clipboard(&mut self, ctx: &egui::Context, local: &mut LocalClipboard, share: bool) {
        let focused = ctx.input(|i| i.focused);
        let started = self.sharing.replace(share) != Some(share);
        if started {
            self.session.share_clipboard(share);
            local.new_session();
        }
        // Looking only when the user comes back is enough. Nobody can copy something here while they
        // work on the other computer.
        if share && (started || (focused && !self.focused)) {
            local.check();
        }
        self.focused = focused;
        if share && let Some(text) = self.session.take_copied() {
            local.write(text);
        }
        if share && let Some(text) = local.take_new() {
            self.session.send_clipboard(text);
        }
    }

    /// Shows on the other computer what the user points at and draws. `free` is the same as in
    /// [`Self::send_pointer`].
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
    fn explain_mode(&mut self, ui: &Ui, rect: Rect, free: &dyn Fn(egui::Pos2) -> bool) {
        let pressed = ui.input(|i| i.pointer.any_pressed().then(|| i.pointer.interact_pos()).flatten());
        if self.mode == Mode::Viewing && pressed.is_some_and(free) {
            self.refused = Some(Instant::now());
        }
        let Some(left) = self.refused.and_then(|at| HINT_TIME.checked_sub(at.elapsed())) else {
            return;
        };
        ui.ctx().request_repaint_after(left);
        self.bar.introduce(left);
        let doing = if self.mode == Mode::Pointing { "pointing" } else { "viewing" };
        let text = format!("You are only {doing}. Click the arrow in the bar above to take control.");
        let font = egui::FontId::proportional(16.0);
        let text = ui.painter().layout(text, font, Color32::WHITE, rect.width() - 48.0);
        let area = Rect::from_center_size(
            rect.center_top() + vec2(0.0, if self.mode == Mode::Pointing { 130.0 } else { 84.0 }),
            text.size(),
        );
        ui.painter().rect_filled(area.expand2(vec2(12.0, 8.0)), 6.0, Color32::from_black_alpha(210));
        ui.painter().galley(area.min, text, Color32::WHITE);
    }

    /// `free` says whether a position is on the picture with nothing on top.
    fn send_pointer(&mut self, ui: &Ui, rect: Rect, free: &dyn Fn(egui::Pos2) -> bool) {
        let send = |event| _ = self.session.input().send(event);
        // Taken out first, because `free` needs access to the same state.
        let (events, latest) = ui.input(|i| (i.events.clone(), i.pointer.latest_pos()));
        // Where it is at each event.
        let mut pointer = self.pointer;
        let mut last_pointer = self.last_pointer;
        let mut held_buttons = std::mem::take(&mut self.held_buttons);
        // Something in front was clicked. Until that has had its effect, which can be that the user gives up
        // control, only what is held can still be let go.
        let mut over = false;
        let mut move_to = |pos| {
            let target = normalize(pos, rect);
            if last_pointer.replace(target) != Some(target) {
                send(InputEvent::PointerMove { x: target.0, y: target.1 });
            }
        };
        for event in &events {
            match event {
                egui::Event::PointerMoved(pos) | egui::Event::PointerButton { pos, .. } => {
                    pointer = Some(*pos)
                }
                egui::Event::PointerGone => pointer = None,
                _ => {}
            }
            match event {
                egui::Event::PointerMoved(pos) if !over && (free(*pos) || !held_buttons.is_empty()) => {
                    move_to(*pos);
                }
                egui::Event::PointerButton { pos, button, pressed, .. } => {
                    // A release belongs to its press, wherever it happens. One from a click on the
                    // bar must not move the remote pointer.
                    let held = held_buttons.iter().position(|held| held == button);
                    if let Some(index) = held {
                        held_buttons.remove(index);
                    }
                    let counts = if *pressed { !over && free(*pos) } else { held.is_some() };
                    if *pressed && counts {
                        held_buttons.push(*button);
                    }
                    over |= !*pressed && held.is_none();
                    if counts {
                        move_to(*pos);
                        let button = match button {
                            egui::PointerButton::Primary => MouseButton::Left,
                            egui::PointerButton::Secondary => MouseButton::Right,
                            egui::PointerButton::Middle => MouseButton::Middle,
                            egui::PointerButton::Extra1 => MouseButton::Back,
                            egui::PointerButton::Extra2 => MouseButton::Forward,
                        };
                        send(InputEvent::PointerButton { button, pressed: *pressed });
                    }
                }
                egui::Event::MouseWheel { unit, delta, .. } if !over && pointer.is_some_and(free) => {
                    let notches = match unit {
                        egui::MouseWheelUnit::Line => *delta,
                        egui::MouseWheelUnit::Point => *delta / 40.0,
                        egui::MouseWheelUnit::Page => *delta * 10.0,
                    };
                    if notches != egui::Vec2::ZERO {
                        // The remote pointer can be somewhere else, for example on the screen before.
                        if let Some(pos) = pointer {
                            move_to(pos);
                        }
                        send(InputEvent::Scroll { dx: -notches.x, dy: -notches.y });
                    }
                }
                _ => {}
            }
        }
        self.pointer = latest;
        self.last_pointer = last_pointer;
        self.held_buttons = held_buttons;
    }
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

/// Position within `rect`, scaled so that the edges are 0 and `u16::MAX`.
fn normalize(pos: egui::Pos2, rect: Rect) -> (u16, u16) {
    let relative = (pos - rect.min) / rect.size();
    let scale = |v: f32| (v.clamp(0.0, 1.0) * f32::from(u16::MAX)).round() as u16;
    (scale(relative.x), scale(relative.y))
}

fn primary_button(text: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(text).color(Color32::WHITE)).fill(Color32::from_rgb(29, 98, 184))
}

fn online_color(ui: &Ui) -> Color32 {
    if ui.visuals().dark_mode { Color32::from_rgb(76, 195, 114) } else { Color32::from_rgb(24, 135, 62) }
}

fn banner(ui: &mut Ui, text: &str) {
    egui::Frame::group(ui.style()).stroke(egui::Stroke::new(1.0, ui.visuals().warn_fg_color)).show(
        ui,
        |ui| {
            ui.set_width(ui.available_width());
            ui.label(text);
        },
    );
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
    fn last_seen_text() {
        assert_eq!(last_seen(None, 0), "Never connected");
        assert_eq!(last_seen(Some(100), 90), "Last seen just now");
        assert_eq!(last_seen(Some(0), 60), "Last seen 1 minute ago");
        assert_eq!(last_seen(Some(0), 7200), "Last seen 2 hours ago");
        assert_eq!(last_seen(Some(0), 86400 * 3), "Last seen 3 days ago");
    }

    #[test]
    fn pointer_positions_are_clamped() {
        let rect = Rect::from_min_size(pos2(10.0, 10.0), vec2(100.0, 50.0));
        assert_eq!(normalize(pos2(10.0, 10.0), rect), (0, 0));
        assert_eq!(normalize(pos2(110.0, 60.0), rect), (u16::MAX, u16::MAX));
        assert_eq!(normalize(pos2(-5.0, 500.0), rect), (0, u16::MAX));
    }
}
