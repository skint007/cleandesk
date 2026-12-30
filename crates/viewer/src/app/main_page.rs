//! The computers.

use cleandesk_proto::{Access, Device, DeviceId, ViewerToServer, You};
use eframe::egui::{self, Align, Layout, Popup, Rect, RichText, Sense, Ui, pos2, vec2};

use super::settings_page::Page;
use super::{App, Dialog, Link, access_label, last_seen, now, sentence};
use crate::icons::{self, Icon};
use crate::theme::{Palette, medium};
use crate::widgets::{self, dot, icon_button, part, primary};

const SIDE: f32 = 20.0;
const GAP: f32 = 12.0;
const MENU: f32 = 32.0;
const CONNECT: f32 = 92.0;

/// Where the parts of a line are, so that they are below each other.
struct Columns {
    name: Rect,
    /// `None` if there is no room.
    os: Option<Rect>,
    access: Option<Rect>,
    menu: Rect,
    connect: Rect,
}

impl Columns {
    fn of(row: Rect) -> Self {
        let from = |left: f32, width: f32| {
            Rect::from_min_size(pos2(left, row.top()), vec2(width.max(0.0), row.height()))
        };
        let connect = from(row.right() - 8.0 - CONNECT, CONNECT);
        let menu = from(connect.left() - GAP - MENU, MENU);
        let left = row.left() + 8.0 + 10.0 + GAP;
        let room = menu.left() - GAP - left;
        if room < 310.0 {
            return Self { name: from(left, room), os: None, access: None, menu, connect };
        }
        let part = (room - 2.0 * GAP) / 3.1;
        let name = from(left, part * 1.3);
        let os = from(name.right() + GAP, part * 0.8);
        let access = from(os.right() + GAP, part);
        Self { name, os: Some(os), access: Some(access), menu, connect }
    }
}

impl App {
    pub(super) fn show_computers(&mut self, ui: &mut Ui) {
        self.show_footer(ui);
        egui::CentralPanel::default().frame(egui::Frame::central_panel(ui.style()).inner_margin(0.0)).show(
            ui,
            |ui| {
                let margin = egui::Margin { left: SIDE as i8, right: SIDE as i8, top: 18, bottom: 4 };
                let mut enter = false;
                egui::Frame::new().inner_margin(margin).show(ui, |ui| {
                    enter = self.show_head(ui);
                    self.show_notice(ui);
                    if let Link::Down(reason) = &self.link {
                        let text = "Lost the connection to the server. Trying again.";
                        let text = format!("{text} {}", sentence(reason));
                        widgets::note(ui, true, |ui| {
                            ui.add(egui::Spinner::new().size(14.0));
                            ui.add(egui::Label::new(text).wrap());
                        });
                    }
                });
                self.show_list(ui, enter);
            },
        );
    }

    fn show_footer(&self, ui: &mut Ui) {
        let frame = egui::Frame::new()
            .fill(Palette::of(ui).background)
            .inner_margin(egui::Margin::symmetric(SIDE as i8, 6));
        egui::Panel::bottom("footer").resizable(false).frame(frame).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().interact_size.y = 20.0;
                let (place, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                let up = matches!(self.link, Link::Up);
                dot(ui, place.center(), up);
                let server =
                    self.settings.as_ref().map(|settings| settings.server.as_str()).unwrap_or_default();
                let state = match self.link {
                    Link::Up => "",
                    Link::Connecting => ", connecting",
                    Link::Down(_) => ", not connected",
                };
                ui.label(RichText::new(format!("{server}{state}")).small().weak());
                if !self.devices.is_empty() {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new("Type to find, Enter to connect").small().weak());
                    });
                }
            });
        });
    }

    /// Returns whether the user wants to connect to the first computer that was found.
    fn show_head(&mut self, ui: &mut Ui) -> bool {
        let mut enter = false;
        ui.horizontal(|ui| {
            ui.heading("Computers");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icon_button(ui, icons::GEAR, "Settings").clicked() {
                    self.open_settings(Page::Connection);
                }
                if self.is_admin() && icon_button(ui, icons::PLUS, "Add a computer").clicked() {
                    self.open_settings(Page::AddComputer);
                }
                enter = self.show_find(ui);
            });
        });
        enter
    }

    fn show_find(&mut self, ui: &mut Ui) -> bool {
        let id = egui::Id::unique("find");
        let typed = |i: &egui::InputState| {
            i.events.iter().any(|event| matches!(event, egui::Event::Text(text) if !text.trim().is_empty()))
        };
        // Whatever is typed elsewhere is meant for this field. It gets it right away, because it comes after this.
        let undisturbed = self.dialog.is_none() && !Popup::is_any_open(ui.ctx());
        if undisturbed && !ui.ctx().text_edit_focused() && ui.input(typed) {
            ui.memory_mut(|memory| memory.request_focus(id));
        }
        // Taken before anything else sees it, so that it does only one thing.
        let mut enter = false;
        if undisturbed && ui.memory(|memory| memory.has_focus(id)) {
            enter = ui.input(|i| wants_to_connect(&i.events));
            if enter {
                ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
            }
        }
        let field = egui::TextEdit::singleline(&mut self.filter)
            .id(id)
            .hint_text("Find a computer")
            .margin(egui::Margin { left: 34, right: 10, top: 7, bottom: 7 })
            .desired_width(196.0);
        let field = ui.add(field);
        widgets::paint_icon(ui, field.rect.left_center() + vec2(18.0, 0.0), icons::FIND, Palette::of(ui).dim);
        if undisturbed && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.filter.clear();
        }
        // Not without having searched, or a stray key would disturb someone. And not while the search is changing,
        // because its result has not been seen yet.
        enter && !field.changed() && !self.filter.trim().is_empty()
    }

    fn show_list(&mut self, ui: &mut Ui, enter: bool) {
        if self.devices.is_empty() {
            let frame = egui::Frame::new().inner_margin(egui::Margin::symmetric(SIDE as i8, 24));
            frame.show(ui, |ui| self.show_no_computers(ui));
            return;
        }
        let shown = found(&self.devices, &self.filter);
        let first = first_choice(&shown, self.here.as_ref());
        // Only if the user has already seen that it is the first one. It can have changed just now, or be out of view.
        let seen = self.first.take();
        if enter
            && seen.is_some()
            && seen == first
            && let Some(device) = shown.iter().find(|device| Some(&device.id) == first.as_ref())
        {
            self.connect_to(device);
        }
        let mut area = egui::ScrollArea::vertical().auto_shrink(false);
        if self.searched != self.filter {
            self.searched.clone_from(&self.filter);
            // The best matches are at the top.
            area = area.vertical_scroll_offset(0.0);
        }
        area.show(ui, |ui| {
            if shown.is_empty() {
                title(ui, "No computer matches.");
            }
            // Not known right now.
            if !matches!(self.link, Link::Up) {
                ui.multiply_opacity(0.55);
            }
            for (name, online) in [("Online", true), ("Offline", false)] {
                let group: Vec<_> = shown.iter().filter(|device| device.online == online).collect();
                if group.is_empty() {
                    continue;
                }
                title(ui, &format!("{name} ({})", group.len()));
                ui.spacing_mut().item_spacing.y = 0.0;
                for (index, device) in group.into_iter().enumerate() {
                    self.show_device(ui, device, index > 0, Some(&device.id) == first.as_ref());
                }
                ui.add_space(8.0);
            }
        });
    }

    fn show_no_computers(&mut self, ui: &mut Ui) {
        match (&self.link, self.is_admin()) {
            (Link::Connecting, _) => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Connecting to the server");
                });
            }
            (Link::Down(_), _) => {}
            (Link::Up, true) => {
                ui.heading("No computers yet");
                ui.weak("Create a code here, then enter it on the computer that you want to reach.");
                ui.add_space(8.0);
                if ui.add(primary("Add a computer")).clicked() {
                    self.open_settings(Page::AddComputer);
                }
            }
            (Link::Up, false) => {
                ui.heading("Nothing shared with you yet");
                ui.weak("Ask an admin of the server to share a computer with you. It then shows up here by itself.");
            }
        }
    }

    fn show_device(&mut self, ui: &mut Ui, device: &Device, separate: bool, first: bool) {
        let palette = Palette::of(ui);
        let height = if device.online { 50.0 } else { 42.0 };
        let (area, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
        let row = area.shrink2(vec2(SIDE - 8.0, 0.0));
        if first && ui.clip_rect().y_range().contains(row.center().y) {
            self.first = Some(device.id.clone());
        }
        if first || ui.rect_contains_pointer(row) {
            ui.painter().rect_filled(row, 7.0, palette.panel);
        }
        if separate {
            widgets::line(ui, row.left() + 8.0, row.right() - 8.0, row.top());
        }
        dot(ui, row.left_center() + vec2(13.0, 0.0), device.online);
        let columns = Columns::of(row);
        let cell = Layout::left_to_right(Align::Center);
        ui.push_id(&device.id, |ui| {
            let name = if device.online {
                RichText::new(&device.name).font(medium(15.0))
            } else {
                RichText::new(&device.name).size(15.0).weak()
            };
            part(ui, columns.name, cell, |ui| ui.add(egui::Label::new(name).truncate()));
            if let Some(place) = columns.os {
                part(ui, place, cell, |ui| {
                    ui.add(egui::Label::new(RichText::new(&device.os).weak()).truncate())
                });
            }
            if let Some(place) = columns.access {
                part(ui, place, cell, |ui| show_access(ui, device));
            }
            let own = |you: &You| you.may_share && device.owner.as_ref() == Some(&you.id);
            if self.is_admin() || self.you.as_ref().is_some_and(own) {
                part(ui, columns.menu, cell, |ui| self.show_device_menu(ui, device));
            }
            let middle = Layout::centered_and_justified(egui::Direction::LeftToRight);
            let button = Rect::from_center_size(columns.connect.center(), vec2(CONNECT, 32.0));
            part(ui, button, middle, |ui| self.show_connect(ui, device, first));
        });
    }

    fn show_connect(&mut self, ui: &mut Ui, device: &Device, first: bool) {
        if self.here.as_ref() == Some(&device.id) {
            ui.label(RichText::new("This PC").small().weak())
                .on_hover_text("The computer that you are using");
            return;
        }
        if !device.online {
            return;
        }
        if self.requested.as_ref().is_some_and(|requested| requested.id == device.id) {
            ui.spinner();
            return;
        }
        let palette = Palette::of(ui);
        let visuals = &mut ui.visuals_mut().widgets;
        if first {
            visuals.inactive.weak_bg_fill = palette.primary;
            visuals.inactive.fg_stroke.color = egui::Color32::WHITE;
        }
        for state in [&mut visuals.hovered, &mut visuals.active] {
            state.weak_bg_fill = if first { palette.primary_hover } else { palette.primary };
            state.fg_stroke.color = egui::Color32::WHITE;
        }
        let possible = matches!(self.link, Link::Up) && self.requested.is_none();
        if ui.add_enabled(possible, egui::Button::new("Connect")).clicked() {
            self.connect_to(device);
        }
    }

    fn connect_to(&mut self, device: &Device) {
        if matches!(self.link, Link::Up) && self.requested.is_none() {
            self.notice = None;
            self.requested = Some(device.clone());
            self.send(ViewerToServer::Connect { device: device.id.clone() });
        }
    }

    fn show_device_menu(&mut self, ui: &mut Ui, device: &Device) {
        let enabled = matches!(self.link, Link::Up);
        let button = ui
            .add_enabled_ui(enabled, |ui| icon_button(ui, icons::MORE, &format!("More for {}", device.name)))
            .inner;
        Popup::menu(&button).align(egui::RectAlign::BOTTOM_END).show(|ui| {
            ui.set_width(220.0);
            if !self.is_admin() {
                // Their own computer. This is all that they can change about it.
                if entry(ui, icons::PEOPLE, "Share with people") {
                    self.dialog = Some(Dialog::Share(device.id.clone()));
                }
                return;
            }
            let title = if device.locked { "Chosen at that computer" } else { "When someone connects" };
            ui.label(RichText::new(title).small().weak());
            ui.add_enabled_ui(!device.locked, |ui| {
                for access in [Access::Ask, Access::Unattended] {
                    let tick: Icon = if device.access == access { icons::CHECK } else { &[] };
                    if entry(ui, tick, access_label(access)) && device.access != access {
                        self.send(ViewerToServer::SetAccess { device: device.id.clone(), access });
                    }
                }
            });
            ui.separator();
            if entry(ui, icons::PEOPLE, "Share with people") {
                self.dialog = Some(Dialog::Share(device.id.clone()));
            }
            if entry(ui, icons::PERSON, "Owner") {
                self.dialog = Some(Dialog::SetOwner(device.clone(), device.owner.clone()));
            }
            if entry(ui, icons::PEN, "Rename") {
                self.dialog = Some(Dialog::Rename(device.clone(), device.name.clone()));
            }
            if entry(ui, icons::CLEAR, "Remove") {
                self.dialog = Some(Dialog::Remove(device.clone()));
            }
        });
    }
}

fn title(ui: &mut Ui, text: &str) {
    ui.horizontal(|ui| {
        ui.add_space(SIDE);
        ui.label(RichText::new(text).small().weak());
    });
}

/// An entry of a menu. Returns whether it was clicked.
fn entry(ui: &mut Ui, icon: Icon, label: &str) -> bool {
    let button =
        egui::Button::new(label).frame_when_inactive(false).min_size(vec2(ui.available_width(), 32.0));
    let padding = ui.spacing().button_padding;
    ui.spacing_mut().button_padding.x = 36.0;
    let response = ui.with_layout(Layout::top_down(Align::Min), |ui| ui.add(button)).inner;
    ui.spacing_mut().button_padding = padding;
    let color = if ui.is_enabled() { Palette::of(ui).text } else { Palette::of(ui).dim };
    widgets::paint_icon(ui, response.rect.left_center() + vec2(18.0, 0.0), icon, color);
    let clicked = response.clicked();
    if clicked {
        ui.close();
    }
    clicked
}

fn show_access(ui: &mut Ui, device: &Device) {
    if !device.online {
        ui.add(egui::Label::new(RichText::new(last_seen(device.last_seen, now())).small().weak()).truncate());
        return;
    }
    let dim = Palette::of(ui).dim;
    if device.access == Access::Ask && device.always_allowed {
        widgets::icon(ui, icons::OPEN, dim);
        ui.label(RichText::new("Always allowed").small().weak())
            .on_hover_text("Someone at that computer chose to always let you in. It asks about others.");
        return;
    }
    let icon = match device.access {
        Access::Ask => icons::ASK,
        Access::Unattended => icons::OPEN,
    };
    widgets::icon(ui, icon, dim);
    ui.label(RichText::new(access_label(device.access)).small().weak());
    if device.locked {
        widgets::icon(ui, icons::LOCK, dim)
            .on_hover_text("Chosen at that computer. Only someone there can change it.");
    }
}

/// Not if there was another key at the same time, such as Tab, which moves on to something else that Enter is meant for.
fn wants_to_connect(events: &[egui::Event]) -> bool {
    let mut pressed = events.iter().filter(|event| matches!(event, egui::Event::Key { pressed: true, .. }));
    pressed.next().is_some_and(is_enter) && pressed.next().is_none()
}

/// Whether this means to connect. Not together with other keys, which mean something else. And not from holding it
/// down, because what is first can have changed since it was pressed.
fn is_enter(event: &egui::Event) -> bool {
    matches!(
        event,
        egui::Event::Key { key: egui::Key::Enter, pressed: true, repeat: false, modifiers, .. }
            if modifiers.is_none()
    )
}

fn found(devices: &[Device], filter: &str) -> Vec<Device> {
    let filter = filter.trim().to_lowercase();
    let matches = |device: &&Device| {
        device.name.to_lowercase().contains(&filter) || device.os.to_lowercase().contains(&filter)
    };
    devices.iter().filter(matches).cloned().collect()
}

/// Which computer Enter connects to.
fn first_choice(shown: &[Device], here: Option<&DeviceId>) -> Option<DeviceId> {
    shown.iter().find(|device| device.online && Some(&device.id) != here).map(|device| device.id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(id: &str, os: &str, online: bool) -> Device {
        Device {
            id: id.into(),
            name: id.to_uppercase(),
            os: os.into(),
            access: Access::Ask,
            locked: false,
            online,
            last_seen: None,
            version: None,
            owner: None,
            address: None,
            always_allowed: false,
        }
    }

    #[test]
    fn enter_connects_to_the_first_that_is_possible() {
        let devices =
            [device("away", "Debian", false), device("here", "Arch", true), device("den", "Arch", true)];
        let ids =
            |filter: &str| found(&devices, filter).into_iter().map(|device| device.id).collect::<Vec<_>>();
        assert_eq!(ids(" arch "), ["here", "den"]);
        assert_eq!(ids("AWAY"), ["away"]);
        let choice = |filter: &str| first_choice(&found(&devices, filter), Some(&"here".to_owned()));
        assert_eq!(choice(""), Some("den".into()));
        assert_eq!(choice("here"), None);
        assert_eq!(choice("away"), None);
    }

    #[test]
    fn only_enter_itself_connects() {
        let key = |key, modifiers, repeat| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat,
            modifiers,
        };
        let press = |modifiers, repeat| key(egui::Key::Enter, modifiers, repeat);
        let (enter, tab) =
            (press(egui::Modifiers::NONE, false), key(egui::Key::Tab, egui::Modifiers::NONE, false));
        assert!(wants_to_connect(std::slice::from_ref(&enter)) && !wants_to_connect(&[]));
        assert!(!wants_to_connect(&[tab.clone(), enter.clone()]) && !wants_to_connect(&[enter.clone(), tab]));
        assert!(is_enter(&enter));
        assert!(!is_enter(&press(egui::Modifiers::NONE, true)));
        for modifiers in [egui::Modifiers::ALT, egui::Modifiers::SHIFT, egui::Modifiers::CTRL] {
            assert!(!is_enter(&press(modifiers, false)), "{modifiers:?}");
        }
    }

    #[test]
    fn columns_do_not_overlap() {
        // The second is the smallest window at 120 %.
        for width in [300.0, 542.0, 656.0, 936.0, 1900.0] {
            let row = Rect::from_min_size(pos2(12.0, 0.0), vec2(width, 50.0));
            let columns = Columns::of(row);
            let all =
                [Some(columns.name), columns.os, columns.access, Some(columns.menu), Some(columns.connect)];
            let all: Vec<_> = all.into_iter().flatten().collect();
            assert!(all.windows(2).all(|pair| pair[0].right() <= pair[1].left()), "{width}");
            assert!(all.iter().all(|column| row.contains_rect(*column)), "{width}");
            assert_eq!(all.len(), if width < 490.0 { 3 } else { 5 });
        }
    }
}
