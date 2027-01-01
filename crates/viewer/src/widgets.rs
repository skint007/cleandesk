//! What the pages are made of.

use eframe::egui::{
    self, Align, Color32, CornerRadius, Id, Label, Layout, Rect, Response, RichText, Role, Sense, Stroke,
    StrokeKind, Ui, UiBuilder, WidgetInfo, pos2, vec2,
};

use crate::icons::{self, Icon};
use crate::theme::{Palette, medium};

const ICON: f32 = 18.0;

pub(crate) fn rgb([r, g, b]: [u8; 3]) -> Color32 {
    Color32::from_rgb(r, g, b)
}

pub(crate) fn primary(text: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(text).color(Color32::WHITE)).fill(Color32::from_rgb(29, 98, 184))
}

pub(crate) fn danger(ui: &mut Ui, text: &str) -> Response {
    let text = RichText::new(text).color(Palette::of(ui).danger);
    ui.add(egui::Button::new(text).frame_when_inactive(false))
}

pub(crate) fn paint_icon(ui: &Ui, center: egui::Pos2, icon: Icon, color: Color32) {
    icons::paint(ui.painter(), Rect::from_center_size(center, vec2(ICON, ICON)), icon, color);
}

/// An icon next to text.
pub(crate) fn icon(ui: &mut Ui, icon: Icon, color: Color32) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(ICON, ICON), Sense::hover());
    paint_icon(ui, rect.center(), icon, color);
    response
}

fn focus_ring(ui: &Ui, response: &Response, radius: f32) {
    if response.has_focus() {
        let stroke = Stroke::new(1.5, Palette::of(ui).link);
        ui.painter().rect_stroke(response.rect.expand(1.0), radius + 1.0, stroke, StrokeKind::Outside);
    }
}

/// A button that is only an icon. `label` explains it.
pub(crate) fn icon_button(ui: &mut Ui, icon: Icon, label: &str) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, ui.is_enabled(), label));
    let palette = Palette::of(ui);
    let active =
        response.hovered() || response.has_focus() || egui::Popup::is_id_open(ui.ctx(), popup(&response));
    if active {
        ui.painter().rect_filled(rect, 6.0, palette.hover);
    }
    paint_icon(ui, rect.center(), icon, if active { palette.text } else { palette.dim });
    focus_ring(ui, &response, 6.0);
    response.on_hover_text(label)
}

fn popup(response: &Response) -> egui::Id {
    egui::Popup::default_response_id(response)
}

/// Returns whether the user has just changed it.
pub(crate) fn switch(ui: &mut Ui, on: &mut bool, label: &str) -> bool {
    let (rect, mut response) = ui.allocate_exact_size(vec2(38.0, 22.0), Sense::click());
    let changed = response.clicked();
    if changed {
        *on = !*on;
        response.mark_changed();
    }
    response.widget_info(|| WidgetInfo::selected(Role::Switch, ui.is_enabled(), *on, label));
    let palette = Palette::of(ui);
    let place = ui.ctx().animate_bool(response.id, *on);
    ui.painter().rect_filled(rect, 11.0, if *on { palette.primary } else { palette.off });
    let center = pos2(egui::lerp(rect.left() + 11.0..=rect.right() - 11.0, place), rect.center().y);
    ui.painter().circle_filled(center, 8.0, Color32::WHITE);
    focus_ring(ui, &response, 11.0);
    changed
}

/// A few options next to each other, of which one is selected.
pub(crate) fn segments<T: Copy + PartialEq>(ui: &mut Ui, value: &mut T, options: &[(T, &str)]) {
    let palette = Palette::of(ui);
    egui::Frame::new().fill(palette.well).corner_radius(7.0).inner_margin(2.0).show(ui, |ui| {
        // Not the direction around it, which can be from right to left.
        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            for (option, label) in options {
                let selected = *value == *option;
                let color = if selected { palette.on_text } else { palette.dim };
                let button = egui::Button::new(RichText::new(*label).color(color))
                    .selected(selected)
                    .frame_when_inactive(selected)
                    .corner_radius(CornerRadius::same(5));
                if ui.add(button).clicked() {
                    *value = *option;
                }
            }
        });
    });
}

pub(crate) fn dot(ui: &Ui, center: egui::Pos2, online: bool) {
    let palette = Palette::of(ui);
    if online {
        ui.painter().circle_filled(center, 5.0, palette.online);
    } else {
        ui.painter().circle_stroke(center, 4.25, Stroke::new(1.5, palette.dim));
    }
}

pub(crate) fn line(ui: &Ui, left: f32, right: f32, y: f32) {
    ui.painter().hline(left..=right, y, Stroke::new(1.0, Palette::of(ui).line));
}

/// A part of `ui` that has its own place already.
pub(crate) fn part<R>(ui: &mut Ui, rect: Rect, layout: Layout, add: impl FnOnce(&mut Ui) -> R) -> R {
    add(&mut ui.new_child(UiBuilder::new().max_rect(rect).layout(layout)))
}

/// One setting: what it is on the left, and what changes it on the right, which can be `room` wide.
pub(crate) fn setting<R>(
    ui: &mut Ui,
    title: &str,
    explanation: &str,
    room: f32,
    control: impl FnOnce(&mut Ui) -> R,
) -> R {
    place_setting(ui, title, explanation, room, control).0
}

/// Like [`setting`], for something that does not say itself what it is for, such as a text field.
pub(crate) fn labelled_setting(
    ui: &mut Ui,
    title: &str,
    explanation: &str,
    room: f32,
    control: impl FnOnce(&mut Ui) -> Response,
) {
    let (control, title) = place_setting(ui, title, explanation, room, control);
    control.labelled_by(title);
}

/// Also returns the ID of the title.
fn place_setting<R>(
    ui: &mut Ui,
    title: &str,
    explanation: &str,
    room: f32,
    control: impl FnOnce(&mut Ui) -> R,
) -> (R, Id) {
    let width = ui.available_width();
    let text_width = (width - room - 16.0).max(80.0);
    let height_of = |text: &str, size: f32| {
        let font = egui::FontId::proportional(size);
        ui.painter().layout(text.to_owned(), font, Color32::WHITE, text_width).size().y
    };
    let mut text_height = height_of(title, 14.0);
    if !explanation.is_empty() {
        text_height += 2.0 + height_of(explanation, 13.0);
    }
    ui.spacing_mut().item_spacing.y = 0.0;
    let (rect, _) = ui.allocate_exact_size(vec2(width, (text_height + 22.0).max(54.0)), Sense::hover());
    line(ui, rect.left(), rect.right(), rect.bottom());
    let text = Rect::from_min_size(
        pos2(rect.left(), rect.center().y - text_height / 2.0),
        vec2(text_width, text_height),
    );
    let title = part(ui, text, Layout::top_down(Align::Min), |ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        let title = ui.add(Label::new(title).wrap()).id;
        if !explanation.is_empty() {
            ui.add(Label::new(RichText::new(explanation).small().weak()).wrap());
        }
        title
    });
    let place = Rect::from_min_max(pos2(rect.right() - room, rect.top()), rect.max);
    (part(ui, place, Layout::right_to_left(Align::Center), control), title)
}

/// Before the first [`setting`] of a group. `title` can be empty.
pub(crate) fn settings_start(ui: &mut Ui, title: &str) {
    if !title.is_empty() {
        ui.add_space(26.0);
        ui.label(RichText::new(title).font(medium(14.0)));
    }
    ui.add_space(8.0);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    line(ui, rect.left(), rect.right(), rect.bottom());
    ui.spacing_mut().item_spacing.y = 0.0;
}

/// Something to copy, such as a command.
pub(crate) fn copyable(ui: &mut Ui, text: &str, size: f32) {
    egui::Frame::new().fill(Palette::of(ui).well).corner_radius(7.0).inner_margin(10.0).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            let room = ui.available_width() - 72.0;
            ui.allocate_ui_with_layout(vec2(room, 30.0), Layout::left_to_right(Align::Center), |ui| {
                ui.set_width(room);
                ui.add(Label::new(RichText::new(text).monospace().size(size)).wrap());
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Copy").clicked() {
                    ui.ctx().copy_text(text.to_owned());
                }
            });
        });
    });
}

/// An entry of the list on the left of the settings.
pub(crate) fn navigation(ui: &mut Ui, icon: Icon, label: &str, selected: bool) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::click());
    response.widget_info(|| WidgetInfo::selected(Role::Tab, ui.is_enabled(), selected, label));
    let palette = Palette::of(ui);
    let (fill, color) = match (selected, response.hovered()) {
        (true, _) => (palette.on, palette.on_text),
        (false, true) => (palette.hover, palette.text),
        (false, false) => (Color32::TRANSPARENT, palette.dim),
    };
    ui.painter().rect_filled(rect, 6.0, fill);
    paint_icon(ui, rect.left_center() + vec2(19.0, 0.0), icon, color);
    let font = egui::FontId::proportional(14.0);
    ui.painter().text(rect.left_center() + vec2(38.0, 0.0), egui::Align2::LEFT_CENTER, label, font, color);
    focus_ring(ui, &response, 6.0);
    response
}

/// Something to know, above everything else.
pub(crate) fn note(ui: &mut Ui, warning: bool, add: impl FnOnce(&mut Ui)) {
    let palette = Palette::of(ui);
    let frame = egui::Frame::new().corner_radius(7.0).inner_margin(egui::Margin::symmetric(12, 7));
    let frame =
        if warning { frame.stroke(Stroke::new(1.0, palette.warning)) } else { frame.fill(palette.on) };
    frame.show(ui, |ui| {
        ui.set_width(ui.available_width());
        if !warning {
            ui.visuals_mut().widgets.noninteractive.fg_stroke.color = palette.on_text;
        }
        ui.horizontal(add);
    });
}
