//! The settings: everyone's own, and what admins can manage on the server.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use cleandesk_proto::net::{VersionMismatch, server_address};
use cleandesk_proto::{
    Device, Kind, Person, Purpose, Secret, ServerInfo, ServerSetting, ServerSettings, ViewerToServer, You,
};
use eframe::egui::{self, Align, Layout, RichText, Ui, vec2};
use tokio::sync::oneshot;

use super::{App, Dialog, Link, last_seen, now, primary_button};
use crate::Settings;
use crate::directory;
use crate::shortcuts::Shortcuts;
use crate::updates::{self, Updates};

/// Of an invite code as it is shown, such as `7k3m-9p2x`.
const CODE_LENGTH: usize = 9;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Page {
    Connection,
    Sharing,
    People,
    AddComputer,
    Server,
}

impl Page {
    fn title(self) -> &'static str {
        match self {
            Self::Connection => "Connection",
            Self::Sharing => "Sharing your PC",
            Self::People => "People",
            Self::AddComputer => "Add computer",
            Self::Server => "Server",
        }
    }

    fn all(admin: bool) -> &'static [Self] {
        match admin {
            true => &[Self::Connection, Self::Sharing, Self::People, Self::AddComputer, Self::Server],
            false => &[Self::Connection, Self::Sharing],
        }
    }
}

#[derive(Default)]
pub(super) struct Form {
    pub server: String,
    /// An access token or an invite code.
    pub key: String,
    pub name: String,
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

impl App {
    /// All there is to see as long as there is no server to connect to.
    pub(super) fn show_welcome(&mut self, ui: &mut Ui) {
        ui.add_space(ui.available_height() * 0.15);
        ui.vertical_centered(|ui| {
            ui.set_max_width(360.0);
            ui.heading("Connect to your server");
            ui.add_space(12.0);
            self.show_notice(ui);
            ui.with_layout(Layout::top_down_justified(Align::Min), |ui| {
                self.show_form(ui, "Connect");
                ui.add_space(8.0);
                ui.weak(version());
            });
        });
    }

    pub(super) fn show_settings(&mut self, ui: &mut Ui, page: Page) {
        let admin = self.is_admin();
        // They may have been an admin until just now.
        let mut page = if Page::all(admin).contains(&page) { page } else { Page::Connection };
        let mut done = false;
        ui.horizontal(|ui| {
            ui.heading("Settings");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| done = ui.button("Done").clicked());
        });
        ui.horizontal_wrapped(|ui| {
            for option in Page::all(admin) {
                if ui.selectable_value(&mut page, *option, option.title()).clicked() {
                    self.notice = None;
                }
            }
        });
        ui.separator();
        self.page = Some(page);
        self.show_notice(ui);
        egui::ScrollArea::vertical().id_salt(page.title()).auto_shrink(false).show(ui, |ui| {
            let link_up = matches!(self.link, Link::Up);
            if page != Page::Connection && !link_up {
                ui.label("This needs a connection to the server.");
                return;
            }
            match page {
                Page::Connection => self.show_connection(ui),
                Page::Sharing => self.show_sharing(ui),
                Page::People => self.show_people(ui),
                Page::AddComputer => self.show_add_computer(ui),
                Page::Server => self.show_server(ui),
            }
        });
        if done {
            self.page = None;
            self.notice = None;
            self.code = None;
        }
    }

    fn show_form(&mut self, ui: &mut Ui, action: &str) {
        let mut left = false;
        let mut field = |ui: &mut Ui, title: &str, field: egui::TextEdit<'_>| {
            let label = ui.label(title);
            left |= ui.add(field).labelled_by(label.id).lost_focus();
        };
        let server = egui::TextEdit::singleline(&mut self.form.server).hint_text("Name or address");
        field(ui, "Server", server);
        let mut layouter = lay_out_key;
        let hint = if self.settings.is_some() { "Leave empty to keep the current one" } else { "" };
        let key = egui::TextEdit::singleline(&mut self.form.key)
            // The layouter decides what can be seen. This is for everything else, such as copying and screen readers.
            .password(true)
            .hint_text(hint)
            .layouter(&mut layouter);
        field(ui, "Invite code or access token", key);
        ui.weak("Ask an admin of the server for an invite code");
        field(ui, "Your name", egui::TextEdit::singleline(&mut self.form.name).char_limit(40));
        ui.weak("Shown to people when you ask to connect to their computer");
        ui.add_space(8.0);
        let enter = left && ui.input(|i| i.key_pressed(egui::Key::Enter));

        let key = match self.form.key.trim() {
            "" => self.settings.as_ref().map(|settings| settings.token.clone()),
            key => Some(Secret::from(key.to_owned())),
        };
        let (server, name) = (self.form.server.trim().to_owned(), self.form.name.trim().to_owned());
        let kind = key.as_ref().and_then(Secret::kind);
        let nameless = name.is_empty() && kind == Some(Kind::Code);
        if nameless {
            ui.label("Enter your name to use an invite code.");
        } else if key.is_some() && kind.is_none() {
            ui.label("An invite code has 8 characters, and an access token 32.");
        }
        let ready = !server.is_empty() && kind.is_some() && !nameless && self.joining.is_none();
        let submit = ui.add_enabled(ready, primary_button(action)).clicked() || (ready && enter);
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
                if e.is::<VersionMismatch>() {
                    // That server has what is missing, not the one that we use so far.
                    self.updates = Some(Updates::follow(&server, self.wake.clone()));
                }
                self.notice = Some(format!("Could not use the invite code: {e:#}"));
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

    fn save_settings(&mut self) {
        if let Some(settings) = &self.settings
            && let Err(e) = settings.save(&self.settings_path)
        {
            self.notice = Some(format!("Settings were not saved: {e:#}"));
        }
    }

    fn show_connection(&mut self, ui: &mut Ui) {
        if let Some(You { name, admin, .. }) = &self.you {
            let role = if *admin { "an admin" } else { "a member" };
            ui.label(format!("The server knows you as {name}, {role}."));
        }
        ui.add_space(8.0);
        ui.allocate_ui_with_layout(vec2(360.0, 0.0), Layout::top_down_justified(Align::Min), |ui| {
            self.show_form(ui, "Save and reconnect");
        });

        section(ui, "When you connect to a computer");
        let supported = self.shortcuts.as_ref().is_some_and(Shortcuts::supported);
        if let Some(settings) = &mut self.settings {
            let before = (settings.share_clipboard, settings.send_shortcuts, settings.pin_bar);
            ui.checkbox(&mut settings.share_clipboard, "Share the clipboard while controlling");
            ui.add_enabled_ui(supported, |ui| {
                ui.checkbox(&mut settings.send_shortcuts, "Send shortcuts such as Alt+Tab to the computer")
                    .on_disabled_hover_text("Needs a desktop with Wayland");
            });
            ui.checkbox(&mut settings.pin_bar, "Keep the bar open");
            if before != (settings.share_clipboard, settings.send_shortcuts, settings.pin_bar) {
                self.save_settings();
            }
        }

        section(ui, "About");
        ui.label(version());
    }

    fn show_sharing(&mut self, ui: &mut Ui) {
        let Some(you) = self.you.clone() else { return };
        let own: Vec<Device> =
            self.devices.iter().filter(|device| device.owner.as_ref() == Some(&you.id)).cloned().collect();
        if own.is_empty() {
            ui.label("No computer on the server belongs to you yet.");
            ui.weak(if you.admin {
                "Choose who owns a computer under Edit in the list of computers."
            } else {
                "An admin can set that. Then you can choose here who may connect to it."
            });
            return;
        }
        if !you.may_share {
            ui.label("Only admins can share computers on this server.");
            return;
        }
        ui.label("Choose who can see your computer and connect to it.");
        ui.weak("Admins always can. If your computer asks first, you still decide each time.");
        for device in own {
            section(ui, &device.name);
            let others: Vec<Person> =
                self.people.iter().filter(|person| !person.admin && person.id != you.id).cloned().collect();
            if others.is_empty() {
                ui.weak("There is nobody else to share it with.");
            }
            for person in others {
                self.show_share(ui, &person, &device, &person.name);
            }
        }
    }

    /// Whether a computer is shared with someone, to be changed.
    fn show_share(&self, ui: &mut Ui, person: &Person, device: &Device, label: &str) {
        let mut shared = person.shared.contains(&device.id);
        // Shows the change once the server has made it.
        if ui.checkbox(&mut shared, label).changed() {
            self.send(ViewerToServer::Share { device: device.id.clone(), person: person.id.clone(), shared });
        }
    }

    fn show_people(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            if ui.add(primary_button("Invite someone")).clicked() {
                self.create_code(Purpose::Person);
            }
            ui.weak("They only see the computers that you share with them.");
        });
        if let Some(Code { purpose: Purpose::Person, code, minutes }) = &self.code {
            show_code(ui, code, *minutes);
            let server = self.server_for_others();
            ui.label(format!("They enter it in the CleanDesk viewer, with {server} as the server."));
        }
        let you = self.you.as_ref().map(|you| you.id.clone());
        for person in self.people.clone() {
            egui::Frame::group(ui.style()).inner_margin(12.0).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&person.name).strong().size(15.0));
                    if Some(&person.id) == you.as_ref() {
                        ui.weak("you");
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Remove").clicked() {
                            self.dialog = Some(Dialog::RemovePerson(person.clone()));
                        }
                        let mut admin = person.admin;
                        egui::ComboBox::from_id_salt(("role", &person.id))
                            .selected_text(role(admin))
                            .width(100.0)
                            .show_ui(ui, |ui| {
                                for option in [false, true] {
                                    ui.selectable_value(&mut admin, option, role(option));
                                }
                            });
                        if admin != person.admin {
                            self.dialog = Some(Dialog::SetAdmin(person.clone(), admin));
                        }
                    });
                });
                if person.admin {
                    ui.weak("Can connect to every computer");
                    return;
                }
                let own = |device: &Device| device.owner.as_ref() == Some(&person.id);
                let count = self.devices.iter().filter(|d| own(d) || person.shared.contains(&d.id)).count();
                let title = match count {
                    0 => "No computers".to_owned(),
                    1 => "1 computer".to_owned(),
                    _ => format!("{count} computers"),
                };
                egui::CollapsingHeader::new(title).id_salt(("computers", &person.id)).show(ui, |ui| {
                    if self.devices.is_empty() {
                        ui.weak("There are no computers on the server yet.");
                    }
                    for device in &self.devices {
                        if own(device) {
                            ui.add_enabled(false, egui::Checkbox::new(&mut true, &device.name))
                                .on_disabled_hover_text("This is their own computer");
                        } else {
                            self.show_share(ui, &person, device, &device.name);
                        }
                    }
                });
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

    fn create_code(&mut self, purpose: Purpose) {
        self.code = None;
        self.send(ViewerToServer::CreateCode(purpose));
    }

    fn show_add_computer(&mut self, ui: &mut Ui) {
        ui.label(
            "Install CleanDesk on the computer, then create a code and run the command for its system there.",
        );
        if ui.add(primary_button("Create a code")).clicked() {
            self.create_code(Purpose::Computer);
        }
        let Some(Code { purpose: Purpose::Computer, code, minutes }) = &self.code else { return };
        show_code(ui, code, *minutes);
        let server = self.server_for_others();
        let options = format!("--server {} --code {}", quoted(&server), code.expose());
        let commands = [
            ("Linux, from the package", format!("cleandesk-agent setup {options}")),
            (
                "Windows, as an administrator",
                format!(".\\cleandesk-agent.exe enroll {options}\n.\\cleandesk-agent.exe install"),
            ),
            (
                "Mac, from a copy of the source code",
                format!(
                    "cargo run --release -p cleandesk-agent -- enroll {options}\npackaging/macos/install.sh"
                ),
            ),
        ];
        for (system, command) in commands {
            section(ui, system);
            ui.horizontal(|ui| {
                if ui.button("Copy").clicked() {
                    ui.ctx().copy_text(command.clone());
                }
                ui.add(egui::Label::new(RichText::new(command).monospace()).wrap());
            });
        }
        ui.add_space(8.0);
        // The normal font would draw the two dashes as one.
        ui.horizontal_wrapped(|ui| {
            ui.weak(
                "To allow connections without someone approving them, add this to the command with the code:",
            );
            ui.label(RichText::new("--unattended").monospace());
        });
    }

    fn show_server(&mut self, ui: &mut Ui) {
        let Some(ServerInfo { version, address, started, update, settings }) = self.server.clone() else {
            return;
        };
        egui::Grid::new("status").num_columns(2).spacing(vec2(24.0, 6.0)).show(ui, |ui| {
            let running = duration(now() - started);
            let update = update.clone().unwrap_or_else(|| "None".into());
            for (name, value) in [
                ("Version", version),
                ("Address", address),
                ("Running for", running),
                ("Latest published update", update),
            ] {
                ui.weak(name);
                ui.label(value);
                ui.end_row();
            }
        });

        let mut new = settings.clone();
        section(ui, "Settings");
        ui.checkbox(&mut new.offer_updates, "Offer updates to computers");
        ui.weak(
            "Turn this off to stop a bad version from spreading. Computers that need an update to understand the \
             server stay offline until it is on again.",
        );
        ui.add_space(4.0);
        ui.checkbox(&mut new.members_share, "Members can share their own computers");
        ui.weak("If this is off, only admins choose who can connect to what. What is shared already stays.");
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let label = ui.label("New codes are valid for");
            egui::ComboBox::from_id_salt("code_minutes")
                .selected_text(duration(i64::from(new.code_minutes) * 60))
                .show_ui(ui, |ui| {
                    for minutes in [15, 60, 8 * 60, 24 * 60, 7 * 24 * 60] {
                        let text = duration(i64::from(minutes) * 60);
                        ui.selectable_value(&mut new.code_minutes, minutes, text);
                    }
                })
                .response
                .labelled_by(label.id);
        });
        ui.weak("For inviting people and adding computers. Each code works once.");
        for setting in changes(&settings, &new) {
            self.send(ViewerToServer::ChangeSetting(setting));
        }

        section(ui, "Versions");
        egui::Grid::new("versions").num_columns(3).striped(true).spacing(vec2(24.0, 6.0)).show(ui, |ui| {
            for device in &self.devices {
                ui.label(&device.name);
                match &device.version {
                    None => ui.weak("Unknown"),
                    Some(version) if is_older(version, update.as_deref()) => ui
                        .label(RichText::new(version).color(ui.visuals().warn_fg_color))
                        .on_hover_text("There is a newer one"),
                    Some(version) => ui.label(version),
                };
                ui.weak(if device.online { "Online".into() } else { last_seen(device.last_seen, now()) });
                ui.end_row();
            }
        });
    }
}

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
    format!("CleanDesk viewer {}", updates::version())
}

fn role(admin: bool) -> &'static str {
    if admin { "Admin" } else { "Member" }
}

fn section(ui: &mut Ui, title: &str) {
    ui.add_space(12.0);
    ui.label(RichText::new(title).strong());
}

fn show_code(ui: &mut Ui, code: &Secret, minutes: u32) {
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.label(RichText::new(code.expose()).monospace().size(24.0));
        if ui.button("Copy").clicked() {
            ui.ctx().copy_text(code.expose().to_owned());
        }
    });
    ui.weak(format!("Works once, within {}.", duration(i64::from(minutes) * 60)));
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
