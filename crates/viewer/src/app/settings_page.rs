//! The settings: everyone's own, and what admins can manage on the server.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use cleandesk_proto::net::{VersionMismatch, server_address};
use cleandesk_proto::{
    Device, Kind, Outline, Person, PersonId, Purpose, Secret, ServerInfo, ServerSetting, ServerSettings,
    ViewerToServer,
};
use eframe::egui::{self, Align, Layout, RichText, Sense, Ui, vec2};
use tokio::sync::oneshot;

use super::{App, Dialog, LICENCES, Link, last_seen, now};
use crate::icons::{self, Icon};
use crate::shortcuts::Shortcuts;
use crate::theme::{Palette, medium};
use crate::updates::{self, Updates};
use crate::widgets::{
    self, copyable, danger, labelled_setting, navigation, paint_icon, primary, segments, setting,
    settings_start, switch,
};
use crate::{Settings, directory, versions};

/// Of an invite code as it is shown, such as `7k3m-9p2x`.
const CODE_LENGTH: usize = 9;
/// Lines get hard to follow if they are longer.
const WIDTH: f32 = 620.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Page {
    Connection,
    Sharing,
    People,
    AddComputer,
    Server,
}

impl Page {
    const ALL: [Self; 5] = [Self::Connection, Self::Sharing, Self::People, Self::AddComputer, Self::Server];

    fn title(self) -> &'static str {
        match self {
            Self::Connection => "Connection and profile",
            Self::Sharing => "Sharing your PC",
            Self::People => "People and invites",
            Self::AddComputer => "Add a computer",
            Self::Server => "Server",
        }
    }

    fn icon(self) -> Icon {
        match self {
            Self::Connection => icons::PERSON,
            Self::Sharing => icons::SHARE,
            Self::People => icons::PEOPLE,
            Self::AddComputer => icons::PLUS,
            Self::Server => icons::SERVER,
        }
    }

    fn for_admins(self) -> bool {
        matches!(self, Self::People | Self::AddComputer | Self::Server)
    }
}

#[derive(Default)]
pub(super) struct Form {
    pub server: String,
    /// An access token or an invite code.
    pub key: String,
    pub name: String,
    /// Showing the field for another key, although there is one already.
    another_key: bool,
}

impl Form {
    pub fn new(settings: Option<&Settings>) -> Self {
        let Some(Settings { server, name, .. }) = settings else { return Self::default() };
        Self { server: server.clone(), name: name.clone(), ..Self::default() }
    }

    /// The field for a key. `layouter` has to be [`lay_out_key`].
    fn key_field<'a>(&'a mut self, layouter: &'a mut LayOut) -> egui::TextEdit<'a> {
        // The layouter decides what can be seen. This is for everything else, such as copying and screen readers.
        egui::TextEdit::singleline(&mut self.key).password(true).layouter(layouter)
    }
}

/// Exchanging an invite code for an access token.
pub(super) struct Joining {
    /// What to save once there is a token.
    server: String,
    name: String,
    answer: oneshot::Receiver<anyhow::Result<Secret>>,
}

/// A code that was just created. It is not shown again after the settings are closed.
pub(super) struct Code {
    pub purpose: Purpose,
    pub code: Secret,
    pub minutes: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum System {
    Linux,
    Windows,
    Mac,
}

/// What the pages remember while they are open.
pub(super) struct State {
    /// Whose details are shown.
    person: Option<PersonId>,
    system: System,
    unattended: bool,
    /// Around this computer's screen while someone is connected to it, and what of that is saved.
    outline: Outline,
    saved_outline: Outline,
}

impl Default for State {
    fn default() -> Self {
        let outline = Outline::default();
        Self { person: None, system: System::Linux, unattended: false, outline, saved_outline: outline }
    }
}

impl App {
    /// All there is to see as long as there is no server to connect to.
    pub(super) fn show_welcome(&mut self, ui: &mut Ui) {
        ui.add_space(ui.available_height() * 0.15);
        ui.vertical_centered(|ui| {
            ui.set_max_width(360.0);
            ui.heading("Connect to your server");
            ui.add_space(12.0);
            ui.with_layout(Layout::top_down_justified(Align::Min), |ui| {
                self.show_notice(ui);
                let mut left = false;
                let mut field = |ui: &mut Ui, title: &str, field: egui::TextEdit<'_>, explanation: &str| {
                    let label = ui.label(title);
                    left |= ui.add(field.margin(vec2(10.0, 7.0))).labelled_by(label.id).lost_focus();
                    if !explanation.is_empty() {
                        ui.label(RichText::new(explanation).small().weak());
                    }
                    ui.add_space(4.0);
                };
                let server = egui::TextEdit::singleline(&mut self.form.server).hint_text("Name or address");
                field(ui, "Server", server, "");
                let explanation = if self.settings.is_some() {
                    "Leave this empty to keep the current one"
                } else {
                    "Ask an admin of the server for an invite code"
                };
                let mut layouter = lay_out_key;
                let key = self.form.key_field(&mut layouter);
                field(ui, "Invite code or access token", key, explanation);
                let name = egui::TextEdit::singleline(&mut self.form.name).char_limit(40);
                field(ui, "Your name", name, "Shown to people when you ask to connect");
                ui.add_space(4.0);
                self.show_submit(ui, "Connect", left);
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(version()).small().weak());
                    self.show_licence_links(ui);
                });
            });
        });
    }

    /// Whoever gets the program has to be able to read them, also without a server.
    fn show_licence_links(&mut self, ui: &mut Ui) {
        if ui.link(RichText::new("Licences").small()).clicked() {
            self.dialog = Some(Dialog::Licences(LICENCES.lines().collect()));
        }
        if ui.link(RichText::new("Font licence").small()).clicked() {
            self.dialog = Some(Dialog::FontLicence);
        }
    }

    pub(super) fn open_settings(&mut self, page: Page) {
        self.page = Some(page);
        let outline = Outline::load(&Settings::outline_path(&self.settings_path)).unwrap_or_default();
        self.pages = State { outline, saved_outline: outline, ..State::default() };
        self.notice = None;
        self.form = Form::new(self.settings.as_ref());
    }

    fn close_settings(&mut self) {
        self.page = None;
        self.notice = None;
        self.code = None;
    }

    pub(super) fn show_settings(&mut self, ui: &mut Ui, page: Page) {
        // They may have been an admin until just now.
        let page = if page.for_admins() && !self.is_admin() { Page::Connection } else { page };
        self.page = Some(page);
        self.show_pages(ui, page);
        let frame = egui::Frame::central_panel(ui.style()).inner_margin(0.0);
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            egui::ScrollArea::vertical().id_salt(page.title()).auto_shrink(false).show(ui, |ui| {
                egui::Frame::new().inner_margin(egui::Margin::symmetric(22, 18)).show(ui, |ui| {
                    ui.set_width(ui.available_width().min(WIDTH));
                    self.show_page(ui, page);
                });
            });
        });
    }

    /// The list on the left.
    fn show_pages(&mut self, ui: &mut Ui, current: Page) {
        let frame =
            egui::Frame::new().fill(Palette::of(ui).background).inner_margin(egui::Margin::symmetric(10, 12));
        egui::Panel::left("pages").resizable(false).exact_size(214.0).frame(frame).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            if navigation(ui, icons::BACK, "Computers", false).clicked() {
                self.close_settings();
            }
            ui.add_space(8.0);
            let mut entries = |ui: &mut Ui, for_admins: bool| {
                for page in Page::ALL.into_iter().filter(|page| page.for_admins() == for_admins) {
                    if navigation(ui, page.icon(), page.title(), page == current).clicked() && page != current
                    {
                        self.notice = None;
                        self.page = Some(page);
                    }
                }
            };
            entries(ui, false);
            if self.you.as_ref().is_some_and(|you| you.admin) {
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    ui.add_space(2.0);
                    ui.label(RichText::new("For admins").small().weak());
                });
                entries(ui, true);
            }
            ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                ui.horizontal(|ui| {
                    ui.add_space(2.0);
                    ui.label(RichText::new(version()).small().weak());
                });
                ui.horizontal(|ui| {
                    ui.add_space(2.0);
                    self.show_licence_links(ui);
                });
            });
        });
    }

    fn show_page(&mut self, ui: &mut Ui, page: Page) {
        let link_up = matches!(self.link, Link::Up);
        ui.horizontal(|ui| {
            ui.heading(page.title());
            if page == Page::People && link_up {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(primary("Invite someone")).clicked() {
                        self.create_code(Purpose::Person);
                    }
                });
            }
        });
        self.show_notice(ui);
        if page != Page::Connection && !link_up {
            ui.weak("This needs a connection to the server.");
            return;
        }
        match page {
            Page::Connection => self.show_connection(ui),
            Page::Sharing => self.show_sharing(ui),
            Page::People => self.show_people(ui),
            Page::AddComputer => self.show_add_computer(ui),
            Page::Server => self.show_server(ui),
        }
    }

    /// The button that uses what is in the form. `left` says that the user has just left one of its fields.
    fn show_submit(&mut self, ui: &mut Ui, action: &str, left: bool) {
        let key = match self.form.key.trim() {
            "" => self.settings.as_ref().map(|settings| settings.token.clone()),
            key => Some(Secret::from(key.to_owned())),
        };
        let (server, name) = (self.form.server.trim().to_owned(), self.form.name.trim().to_owned());
        let kind = key.as_ref().and_then(Secret::kind);
        let nameless = name.is_empty() && kind == Some(Kind::Code);
        if nameless {
            ui.label("Enter your name to use an invite code.");
            ui.add_space(8.0);
        } else if key.is_some() && kind.is_none() {
            ui.label("An invite code has 8 characters, and an access token 32.");
            ui.add_space(8.0);
        }
        let ready = !server.is_empty() && kind.is_some() && !nameless && self.joining.is_none();
        let enter = left && ui.input(|i| i.key_pressed(egui::Key::Enter));
        let submit = ui.add_enabled(ready, primary(action)).clicked() || (ready && enter);
        if self.joining.is_some() {
            ui.spinner();
        }
        if submit && let Some(key) = key {
            self.notice = None;
            if kind == Some(Kind::Code) {
                let (tx, answer) = oneshot::channel();
                let (to, wake) = (server.clone(), self.wake.clone());
                self.joining = Some(Joining { server, name: name.clone(), answer });
                tokio::spawn(async move {
                    let _ = tx.send(directory::join(&to, key, name).await);
                    wake();
                });
            } else {
                self.use_server(server, key, name);
            }
        }
    }

    /// Looks whether the server has answered to an invite code.
    pub(super) fn finish_joining(&mut self) {
        let Some(joining) = &mut self.joining else { return };
        let answer = match joining.answer.try_recv() {
            Err(oneshot::error::TryRecvError::Empty) => return,
            Err(oneshot::error::TryRecvError::Closed) => Err(anyhow::anyhow!("interrupted")),
            Ok(answer) => answer,
        };
        let Some(Joining { server, name, .. }) = self.joining.take() else { return };
        match answer {
            Ok(token) => self.use_server(server, token, name),
            Err(e) => {
                self.notice = Some(match e.downcast_ref::<VersionMismatch>() {
                    Some(mismatch) => {
                        // That server has what is missing, not the one that we use so far.
                        self.updates = Some(Updates::follow(&server, self.wake.clone()));
                        versions::about_server(*mismatch)
                    }
                    None => format!("Could not use the invite code: {e:#}"),
                });
            }
        }
    }

    fn use_server(&mut self, server: String, token: Secret, name: String) {
        let saved = self.settings.take();
        let settings = Settings {
            name,
            server: server.clone(),
            token: token.clone(),
            ..saved.unwrap_or_else(|| Settings::new(server, token))
        };
        self.settings = Some(settings);
        self.save_settings();
        self.form.key.clear();
        self.page = None;
        self.connect();
    }

    /// Whether something in the form is different from what is saved.
    pub(super) fn has_unsaved(&self) -> bool {
        let saved = self.settings.as_ref();
        saved.is_none_or(|saved| {
            saved.server != self.form.server.trim() || saved.name != self.form.name.trim()
        }) || !self.form.key.trim().is_empty()
    }

    fn save_settings(&mut self) {
        if let Some(settings) = &self.settings
            && let Err(e) = settings.save(&self.settings_path)
        {
            self.notice = Some(format!("Settings were not saved: {e:#}"));
        }
    }

    fn show_connection(&mut self, ui: &mut Ui) {
        const ROOM: f32 = 220.0;
        settings_start(ui, "");
        let mut left = false;
        let mut field = |ui: &mut Ui, field: egui::TextEdit<'_>| {
            let field = ui.add(field.desired_width(180.0).margin(vec2(10.0, 7.0)));
            left |= field.lost_focus();
            field
        };
        labelled_setting(ui, "Server", "", ROOM, |ui| {
            field(ui, egui::TextEdit::singleline(&mut self.form.server).hint_text("Name or address"))
        });
        labelled_setting(ui, "Your name", "Shown to people when you ask to connect", ROOM, |ui| {
            field(ui, egui::TextEdit::singleline(&mut self.form.name).char_limit(40))
        });
        let known = match &self.you {
            Some(you) if you.admin => format!("As {}, an admin of this server", you.name),
            Some(you) => format!("As {}. You see your own computers and those shared with you", you.name),
            None => "Not right now".into(),
        };
        if self.form.another_key {
            labelled_setting(
                ui,
                "Another code or token",
                "Leave this empty to keep the current one",
                ROOM,
                |ui| {
                    let mut layouter = lay_out_key;
                    let key = self.form.key_field(&mut layouter);
                    field(ui, key)
                },
            );
        } else {
            setting(ui, "Signed in", &known, ROOM, |ui| {
                if ui.button("Use another code or token").clicked() {
                    self.form.another_key = true;
                }
            });
        }
        if self.has_unsaved() {
            ui.add_space(12.0);
            self.show_submit(ui, "Save and reconnect", left);
        }

        settings_start(ui, "In a session");
        let supported = self.shortcuts.as_ref().is_some_and(Shortcuts::supported);
        let Some(settings) = &mut self.settings else { return };
        let mut changed = false;
        let mut option = |ui: &mut Ui, title: &str, explanation: &str, enabled: bool, on: &mut bool| {
            setting(ui, title, explanation, 38.0, |ui| {
                ui.add_enabled_ui(enabled, |ui| changed |= switch(ui, on, title));
            });
        };
        let explanation =
            "Text that you copy on one side can be pasted on the other, while you are in control";
        option(ui, "Share the clipboard", explanation, true, &mut settings.share_clipboard);
        let explanation = if supported {
            "Such as Alt+Tab, while you are in control"
        } else {
            "Such as Alt+Tab, while you are in control. This needs a desktop with Wayland"
        };
        option(ui, "Send shortcuts", explanation, supported, &mut settings.send_shortcuts);
        let explanation = "Otherwise it hides until you move to the top";
        option(ui, "Keep the bar open", explanation, true, &mut settings.pin_bar);
        if changed {
            self.save_settings();
        }
        self.show_outline(ui);
    }

    /// The agent on this computer reads this whenever a session starts.
    fn show_outline(&mut self, ui: &mut Ui) {
        const ROOM: f32 = 220.0;
        settings_start(ui, "When someone connects to this computer");
        let explanation = "Goes around the screen that they see, so that you always notice. They do not see it on most computers";
        let State { outline, saved_outline, .. } = &mut self.pages;
        labelled_setting(ui, "Color of the outline", explanation, ROOM, |ui| {
            ui.color_edit_button_srgb(&mut outline.color)
        });
        let explanation = "Changes count from the next session on";
        labelled_setting(ui, "Thickness of the outline", explanation, ROOM, |ui| {
            ui.add(egui::Slider::new(&mut outline.thickness, Outline::THICKNESS))
        });
        // Not with every step while it is dragged.
        if outline != saved_outline && !ui.input(|i| i.pointer.any_down()) {
            *saved_outline = *outline;
            if let Err(e) = outline.save(&Settings::outline_path(&self.settings_path)) {
                self.notice = Some(format!("The outline was not saved: {e:#}"));
            }
        }
    }

    fn show_sharing(&mut self, ui: &mut Ui) {
        let Some(you) = self.you.clone() else { return };
        let own: Vec<Device> =
            self.devices.iter().filter(|device| device.owner.as_ref() == Some(&you.id)).cloned().collect();
        if own.is_empty() {
            ui.label("No computer on the server belongs to you yet.");
            ui.weak(if you.admin {
                "Choose who owns a computer in its menu in the list of computers."
            } else {
                "An admin can set that. Then you can choose here who may connect to it."
            });
            return;
        }
        if you.may_share {
            ui.weak(
                "Choose who can see your computer and connect to it. Admins always can. If it asks first, you still \
                 decide each time, unless you chose \"Always allow\" for someone there.",
            );
        } else {
            ui.label("Only admins can share computers on this server.");
        }
        for device in own {
            let allowed = self.people.iter().any(|person| person.always_allowed.contains(&device.id));
            if !you.may_share && !allowed {
                continue;
            }
            settings_start(ui, &device.name);
            self.show_shares(ui, &device);
        }
    }

    /// Everyone who may or may not connect to a computer.
    pub(super) fn show_shares(&self, ui: &mut Ui, device: &Device) {
        let may_share = self.you.as_ref().is_some_and(|you| you.may_share);
        // The owner always can, like admins.
        let other = |person: &Person| may_share && !person.admin && Some(&person.id) != device.owner.as_ref();
        if may_share && !self.people.iter().any(other) {
            ui.add_space(8.0);
            ui.weak("There is nobody else to share it with.");
        }
        for person in &self.people {
            let always_allowed = person.always_allowed.contains(&device.id);
            if !always_allowed && !other(person) {
                continue;
            }
            let explanation = if always_allowed { "Does not have to ask" } else { "" };
            let room = if always_allowed { 134.0 } else { 38.0 };
            setting(ui, &person.name, explanation, room, |ui| {
                ui.push_id((&device.id, &person.id), |ui| {
                    if !other(person) {
                        // Below the other buttons, where there would be a switch.
                        ui.add_space(38.0 + ui.spacing().item_spacing.x);
                        self.show_ask_again(ui, device, person);
                        return;
                    }
                    let mut shared = person.shared.contains(&device.id);
                    if switch(ui, &mut shared, &format!("{} can connect to {}", person.name, device.name)) {
                        self.share(device, person, shared);
                    }
                    if always_allowed {
                        self.show_ask_again(ui, device, person);
                    }
                });
            });
        }
    }

    fn show_ask_again(&self, ui: &mut Ui, device: &Device, person: &Person) {
        let explanation = "They were always allowed by someone at this computer. After this, it treats them like everyone else.";
        if ui.button("Ask again").on_hover_text(explanation).clicked() {
            self.send(ViewerToServer::AskAgain { device: device.id.clone(), person: person.id.clone() });
        }
    }

    fn share(&self, device: &Device, person: &Person, shared: bool) {
        // Shows the change once the server has made it.
        self.send(ViewerToServer::Share { device: device.id.clone(), person: person.id.clone(), shared });
    }

    fn show_people(&mut self, ui: &mut Ui) {
        if let Some(Code { purpose: Purpose::Person, code, minutes }) = &self.code {
            let server = self.server_for_others();
            copyable(ui, code.expose(), 26.0);
            let text = format!(
                "Works once, for {}. They enter it in the CleanDesk viewer, with {server} as the server. Then choose \
                 here what they can connect to.",
                duration(i64::from(*minutes) * 60)
            );
            ui.label(RichText::new(text).small().weak());
        }
        settings_start(ui, "");
        for person in self.people.clone() {
            self.show_person(ui, &person);
        }
    }

    fn show_person(&mut self, ui: &mut Ui, person: &Person) {
        ui.spacing_mut().item_spacing.y = 0.0;
        let palette = Palette::of(ui);
        let open = self.pages.person.as_ref() == Some(&person.id);
        let own = |device: &Device| device.owner.as_ref() == Some(&person.id);
        let count = self.devices.iter().filter(|d| own(d) || person.shared.contains(&d.id)).count();
        let summary = match count {
            _ if person.admin => "Admin".to_owned(),
            0 => "No computers".to_owned(),
            1 => "1 computer".to_owned(),
            _ => format!("{count} computers"),
        };
        let you = self.you.as_ref().is_some_and(|you| you.id == person.id);
        let name = if you { format!("{} (you)", person.name) } else { person.name.clone() };

        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 46.0), Sense::hover());
        let row = ui.interact(rect, ui.scope_id().with(("person", &person.id)), Sense::click());
        row.widget_info(|| {
            let label = format!("{name}, {summary}");
            egui::WidgetInfo::selected(egui::Role::Button, true, open, label)
        });
        if row.hovered() || row.has_focus() {
            ui.painter().rect_filled(rect, 6.0, palette.panel);
        }
        let icon = if open { icons::EXPANDED } else { icons::CLOSED };
        paint_icon(ui, rect.left_center() + vec2(13.0, 0.0), icon, palette.dim);
        let at = rect.left_center() + vec2(34.0, 0.0);
        ui.painter().text(at, egui::Align2::LEFT_CENTER, &name, medium(15.0), palette.text);
        let at = rect.right_center() - vec2(4.0, 0.0);
        let font = egui::FontId::proportional(14.0);
        ui.painter().text(at, egui::Align2::RIGHT_CENTER, &summary, font, palette.dim);
        if row.clicked() {
            self.pages.person = (!open).then(|| person.id.clone());
        }
        if open {
            let margin = egui::Margin { left: 34, right: 4, top: 4, bottom: 16 };
            egui::Frame::new().inner_margin(margin).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 10.0;
                ui.push_id(&person.id, |ui| self.show_details(ui, person));
            });
        }
        let bottom = ui.min_rect().bottom();
        widgets::line(ui, rect.left(), rect.right(), bottom);
    }

    fn show_details(&mut self, ui: &mut Ui, person: &Person) {
        let last_admin = person.admin && self.people.iter().filter(|person| person.admin).count() < 2;
        ui.horizontal(|ui| {
            let mut admin = person.admin;
            ui.add_enabled_ui(!last_admin, |ui| {
                segments(ui, &mut admin, &[(false, "Member"), (true, "Admin")]);
            });
            if admin != person.admin {
                self.dialog = Some(Dialog::SetAdmin(person.clone(), admin));
            }
            if last_admin {
                ui.label(RichText::new("The only admin, so this cannot change").small().weak());
            }
        });
        if person.admin {
            ui.weak("Can connect to every computer.");
        } else if self.devices.is_empty() {
            ui.weak("There are no computers on the server yet.");
        } else {
            ui.weak("Can connect to:");
            let columns = (ui.available_width() / 190.0).max(1.0).floor();
            let size = vec2(ui.available_width() / columns, 28.0);
            ui.spacing_mut().item_spacing = vec2(0.0, 4.0);
            for row in self.devices.chunks(columns as usize) {
                ui.horizontal(|ui| {
                    for device in row {
                        // All of the same width, so that a long name does not push the others out of the window.
                        let (place, _) = ui.allocate_exact_size(size, Sense::hover());
                        let place = place.with_max_x(place.right() - 14.0);
                        widgets::part(ui, place, Layout::left_to_right(Align::Center), |ui| {
                            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                            self.show_access(ui, person, device);
                        });
                    }
                });
            }
        }
        if !last_admin {
            ui.horizontal(|ui| {
                // Lines up with the rest.
                ui.spacing_mut().button_padding.x = 0.0;
                if danger(ui, &format!("Remove {}", person.name)).clicked() {
                    self.dialog = Some(Dialog::RemovePerson(person.clone()));
                }
            });
        }
    }

    /// How other computers reach the server. We may be on the same computer as it is, and know it by another name.
    fn server_for_others(&self) -> String {
        let known = self.settings.as_ref().map(|settings| settings.server.clone()).unwrap_or_default();
        // Really an address, because it becomes part of a command and we do not trust the server with that.
        let address = self.server.as_ref().and_then(|server| server.address.parse::<SocketAddr>().ok());
        let address = address.filter(|address| is_local(&known) && !address.ip().is_loopback());
        address.map_or(known, |address| address.to_string())
    }

    /// Whether someone can connect to a computer, to be changed.
    fn show_access(&self, ui: &mut Ui, person: &Person, device: &Device) {
        if device.owner.as_ref() == Some(&person.id) {
            ui.add_enabled(false, egui::Checkbox::new(&mut true, &device.name))
                .on_disabled_hover_text("This is their own computer");
            return;
        }
        let mut shared = person.shared.contains(&device.id);
        if ui.checkbox(&mut shared, &device.name).on_hover_text(&device.name).changed() {
            self.share(device, person, shared);
        }
    }

    fn create_code(&mut self, purpose: Purpose) {
        self.code = None;
        self.send(ViewerToServer::CreateCode(purpose));
    }

    fn show_add_computer(&mut self, ui: &mut Ui) {
        let Some(Code { purpose: Purpose::Computer, code, minutes }) = &self.code else {
            ui.weak(
                "Install CleanDesk on the computer that you want to reach. Then create a code for it here.",
            );
            ui.add_space(4.0);
            if ui.add(primary("Create a code")).clicked() {
                self.create_code(Purpose::Computer);
            }
            return;
        };
        let valid = duration(i64::from(*minutes) * 60);
        ui.weak(format!(
            "Run this on the computer that you want to reach. The code works once, for {valid}."
        ));
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let systems = [(System::Linux, "Linux"), (System::Windows, "Windows"), (System::Mac, "Mac")];
            segments(ui, &mut self.pages.system, &systems);
            let hint = match self.pages.system {
                System::Linux => "With the package installed",
                System::Windows => "In a terminal, as an administrator",
                System::Mac => "In a copy of the source code",
            };
            ui.label(RichText::new(hint).small().weak());
        });
        let server = self.server_for_others();
        let unattended = if self.pages.unattended { " --unattended" } else { "" };
        let options = format!("--server {} --code {}{unattended}", quoted(&server), code.expose());
        let commands: &[String] = &match self.pages.system {
            System::Linux => vec![format!("cleandesk-agent setup {options}")],
            // PowerShell needs the start to find a program in the current folder.
            System::Windows => {
                vec![
                    format!(".\\cleandesk-agent.exe enroll {options}"),
                    ".\\cleandesk-agent.exe install".into(),
                ]
            }
            System::Mac => vec![
                format!("cargo run --release -p cleandesk-agent -- enroll {options}"),
                "packaging/macos/install.sh".into(),
            ],
        };
        for command in commands {
            copyable(ui, command, 14.0);
        }
        settings_start(ui, "");
        let title = "Let people in without asking";
        setting(ui, title, "For computers that nobody sits at", 38.0, |ui| {
            switch(ui, &mut self.pages.unattended, title);
        });
        ui.add_space(12.0);
        if ui.button("Create another code").clicked() {
            self.create_code(Purpose::Computer);
        }
    }

    fn show_server(&mut self, ui: &mut Ui) {
        let Some(ServerInfo { version, address, started, update, settings }) = self.server.clone() else {
            return;
        };
        ui.add_space(4.0);
        egui::Grid::new("status").num_columns(2).min_row_height(20.0).spacing(vec2(22.0, 4.0)).show(
            ui,
            |ui| {
                let running = format!("{version}, running for {}", duration(now() - started));
                let update = update.clone().unwrap_or_else(|| "None published".into());
                for (name, value) in [("Address", address), ("Version", running), ("Latest update", update)] {
                    ui.weak(name);
                    ui.label(value);
                    ui.end_row();
                }
            },
        );

        let mut new = settings.clone();
        settings_start(ui, "");
        let title = "Offer updates to computers";
        let explanation = "Turn this off to stop a bad version from spreading. Computers that need an update to \
                           understand the server stay offline until it is on again.";
        setting(ui, title, explanation, 38.0, |ui| switch(ui, &mut new.offer_updates, title));
        let title = "How long new codes are valid";
        labelled_setting(ui, title, "For inviting people and adding computers", 130.0, |ui| {
            egui::ComboBox::from_id_salt("code_minutes")
                .selected_text(duration(i64::from(new.code_minutes) * 60))
                .show_ui(ui, |ui| {
                    for minutes in [15, 60, 8 * 60, 24 * 60, 7 * 24 * 60] {
                        let text = duration(i64::from(minutes) * 60);
                        ui.selectable_value(&mut new.code_minutes, minutes, text);
                    }
                })
                .response
        });
        let title = "Members can share their own computers";
        let explanation =
            "If this is off, only admins choose who can connect to what. What is shared already stays.";
        setting(ui, title, explanation, 38.0, |ui| switch(ui, &mut new.members_share, title));
        for setting in changes(&settings, &new) {
            self.send(ViewerToServer::ChangeSetting(setting));
        }

        settings_start(ui, "Versions");
        for device in &self.devices {
            let seen = if device.online { "Online".into() } else { last_seen(device.last_seen, now()) };
            setting(ui, &device.name, &seen, 100.0, |ui| match &device.version {
                None => ui.weak("Unknown"),
                Some(version) if is_older(version, update.as_deref()) => ui
                    .label(RichText::new(version).color(Palette::of(ui).warning))
                    .on_hover_text("There is a newer one"),
                Some(version) => ui.label(version),
            });
        }
    }
}

type LayOut = dyn FnMut(&Ui, &dyn egui::TextBuffer, f32) -> Arc<egui::Galley>;

/// How the field for a key looks. A code is typed by hand and works only once, so it can be seen. Anything longer is
/// hidden, however it got there: this is asked about the text that is about to be drawn.
fn lay_out_key(ui: &Ui, key: &dyn egui::TextBuffer, _: f32) -> Arc<egui::Galley> {
    let font = egui::TextStyle::Body.resolve(ui.style());
    // As in other fields.
    let color = ui.visuals().widgets.inactive.text_color();
    ui.painter().layout_no_wrap(shown_key(key.as_str()), font, color)
}

fn shown_key(key: &str) -> String {
    if key.trim().len() > CODE_LENGTH { "•".repeat(key.chars().count()) } else { key.to_owned() }
}

/// Whether only this computer itself can reach a server with this name.
fn is_local(server: &str) -> bool {
    let server = server_address(server);
    let host = server.rsplit_once(':').map_or(&*server, |(host, _)| host);
    let ip = host.trim_matches(['[', ']']).parse::<IpAddr>();
    host.eq_ignore_ascii_case("localhost") || ip.is_ok_and(|ip| ip.is_loopback())
}

fn version() -> String {
    format!("CleanDesk {}", updates::version())
}

/// Only what the user has changed, because another admin can be changing the rest.
fn changes(old: &ServerSettings, new: &ServerSettings) -> Vec<ServerSetting> {
    let ServerSettings { offer_updates, code_minutes, members_share } = *new;
    let mut changes = Vec::new();
    if offer_updates != old.offer_updates {
        changes.push(ServerSetting::OfferUpdates(offer_updates));
    }
    if code_minutes != old.code_minutes {
        changes.push(ServerSetting::CodeMinutes(code_minutes));
    }
    if members_share != old.members_share {
        changes.push(ServerSetting::MembersShare(members_share));
    }
    changes
}

/// For a command. Some shells look for files if there are brackets, as in IPv6 addresses.
fn quoted(server: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || ".:-_".contains(c);
    if server.chars().all(plain) { server.to_owned() } else { format!("\"{server}\"") }
}

fn is_older(version: &str, latest: Option<&str>) -> bool {
    let parse = |version: &str| version.parse::<cleandesk_update::Version>().ok();
    latest.and_then(parse).zip(parse(version)).is_some_and(|(latest, version)| version < latest)
}

/// In the largest unit that fits.
fn duration(seconds: i64) -> String {
    let minutes = seconds.max(0) / 60;
    let (count, unit) = match minutes {
        0..60 => (minutes, "minute"),
        60..1440 => (minutes / 60, "hour"),
        _ => (minutes / 1440, "day"),
    };
    format!("{count} {unit}{}", if count == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(duration(30), "0 minutes");
        assert_eq!(duration(15 * 60), "15 minutes");
        assert_eq!(duration(3600), "1 hour");
        assert_eq!(duration(7 * 86400), "7 days");
    }

    #[test]
    fn only_changed_settings_are_sent() {
        let old = ServerSettings::default();
        assert_eq!(changes(&old, &old), []);
        let new = ServerSettings { code_minutes: 15, ..old.clone() };
        assert_eq!(changes(&old, &new), [ServerSetting::CodeMinutes(15)]);
    }

    #[test]
    fn only_codes_can_be_seen() {
        assert_eq!(shown_key("7k3m-9p2x"), "7k3m-9p2x");
        let token = Secret::generate();
        assert_eq!(shown_key(token.expose()), "•".repeat(32));
    }

    #[test]
    fn local_servers() {
        for server in ["localhost", "LOCALHOST:7420", "127.0.0.1", "127.0.0.2:9000", "[::1]:7420"] {
            assert!(is_local(server), "{server}");
        }
        for server in ["home-server", "100.64.0.1:7420", "[fd7a:115c:a1e0::1]:7420", ""] {
            assert!(!is_local(server), "{server}");
        }
    }

    #[test]
    fn addresses_survive_a_shell() {
        assert_eq!(quoted("home-server:7420"), "home-server:7420");
        assert_eq!(quoted("[fd7a:115c:a1e0::1]:7420"), "\"[fd7a:115c:a1e0::1]:7420\"");
    }

    #[test]
    fn older_versions() {
        assert!(is_older("0.9.0", Some("0.10.0")));
        assert!(
            !is_older("0.10.0", Some("0.10.0")) && !is_older("0.9.0", None) && !is_older("?", Some("1.0.0"))
        );
    }
}
