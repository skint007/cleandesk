use std::time::Instant;

use cleandesk_proto::{ChatProblem, ChatText, Participant};
use egui::{
    Align, Color32, Event, Frame, Id, Key, Label, Layout, Margin, Painter, Rect, RichText, ScrollArea, Sense,
    Stroke, TextEdit, Ui, pos2, vec2,
};

use crate::{History, Message, Pace, State, author, origin};

/// Of what is written here.
const OWN: Color32 = Color32::from_rgb(29, 98, 184);
/// How tall the field gets before it scrolls.
const FIELD_HEIGHT: f32 = 120.0;
const SEND_WIDTH: f32 = 60.0;

/// Shows the messages, with a field to write another one below.
pub struct Panel {
    draft: String,
    pace: Pace,
}

impl Default for Panel {
    fn default() -> Self {
        Self { draft: String::new(), pace: Pace::sending() }
    }
}

impl Panel {
    /// `hint` comes before the messages, and `computer` is what to call the person at the computer. `typing` says whether
    /// the keyboard belongs to the field. Then it stays there, whatever keys someone presses. Returns what the user wants
    /// to send.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        hint: Option<&str>,
        computer: &str,
        history: &History,
        typing: bool,
    ) -> Option<ChatText> {
        let field =
            egui::Panel::bottom("chat field").resizable(false).show_separator_line(false).frame(Frame::new());
        let sent = field.show(ui, |ui| self.show_field(ui, typing)).inner;
        let area = ScrollArea::vertical().id_salt("chat messages").auto_shrink(false).stick_to_bottom(true);
        area.show(ui, |ui| {
            if let Some(hint) = hint {
                ui.weak(hint);
            }
            let mut before = None;
            for message in history.iter() {
                show_message(ui, message, computer, is_first(message, &mut before));
            }
        });
        sent
    }

    fn show_field(&mut self, ui: &mut Ui, typing: bool) -> Option<ChatText> {
        let id = Id::unique("chat text");
        let enter = typing && ui.input_mut(|input| take_enter(&mut input.events));
        let wait = self.pace.wait(Instant::now());
        ui.add_space(6.0);
        if !wait.is_zero() {
            ui.ctx().request_repaint_after(wait);
            ui.weak("Wait a moment before you send more.");
        }
        let left = ChatText::LIMIT - self.draft.chars().count().min(ChatText::LIMIT);
        if left < 100 {
            ui.weak(format!("{left} characters left"));
        }
        // As tall as the text, up to a limit. A scroll area cannot find that out by itself in here.
        let room = ui.available_width() - SEND_WIDTH - ui.spacing().item_spacing.x;
        let font = egui::TextStyle::Body.resolve(ui.style());
        let text = ui.painter().layout(self.draft.clone(), font, Color32::WHITE, room - 16.0);
        let height = (text.size().y + 12.0).clamp(ui.spacing().interact_size.y, FIELD_HEIGHT);
        let row = vec2(ui.available_width(), height);
        let clicked = ui.allocate_ui_with_layout(row, Layout::left_to_right(Align::Min), |ui| {
            let draft = ScrollArea::vertical().id_salt("chat draft").max_height(height).max_width(room);
            draft.show(ui, |ui| {
                let field = TextEdit::multiline(&mut self.draft)
                    .id(id)
                    .hint_text("Write a message")
                    .desired_rows(1)
                    .desired_width(room)
                    .margin(Margin::symmetric(8, 6))
                    .char_limit(ChatText::LIMIT);
                let field = ui.add(field);
                match (typing, field.has_focus()) {
                    // Tab and Escape would take it away.
                    (true, false) => field.request_focus(),
                    (false, true) => field.surrender_focus(),
                    _ => {}
                }
            });
            let ready = wait.is_zero() && !self.draft.trim().is_empty();
            let button = egui::Button::new("Send").min_size(vec2(SEND_WIDTH, 0.0));
            ui.add_enabled(ready, button).clicked()
        });
        ui.add_space(6.0);
        if !clicked.inner && !enter {
            return None;
        }
        let text = ChatText::from(self.draft.clone());
        if text.is_empty() || !self.pace.take(Instant::now()) {
            return None;
        }
        self.draft.clear();
        Some(text)
    }
}

/// Whether Enter was pressed. Together with Shift, it starts a new line instead.
fn take_enter(events: &mut Vec<Event>) -> bool {
    let before = events.len();
    events.retain(|event| {
        !matches!(event, Event::Key { key: Key::Enter, pressed: true, modifiers, .. } if !modifiers.shift)
    });
    events.len() < before
}

/// Whether the one before it is from somebody else, or is missing. Then it has to say who it is from. `before` is who that
/// was.
fn is_first(message: &Message, before: &mut Option<(bool, Option<u64>)>) -> bool {
    let is_there = !matches!(message.state, State::Missed(_));
    let by = is_there.then(|| (message.own, message.by.as_ref().map(|person| person.number)));
    std::mem::replace(before, by) != by
}

/// `first` is what [`is_first`] says.
fn show_message(ui: &mut Ui, message: &Message, computer: &str, first: bool) {
    if let State::Missed(count) = message.state {
        let text = match count {
            1 => "A message did not get here. The connection is too slow.".to_owned(),
            _ => format!("{count} messages did not get here. The connection is too slow."),
        };
        ui.add(Label::new(RichText::new(text).small().color(ui.visuals().warn_fg_color)).wrap());
        return;
    }
    let side = if message.own { Align::Max } else { Align::Min };
    ui.with_layout(Layout::top_down(side), |ui| {
        ui.spacing_mut().item_spacing.y = 3.0;
        if first {
            ui.add_space(6.0);
            let name = if message.own { "You".to_owned() } else { author(message, computer) };
            let row = vec2(ui.available_width(), ui.text_style_height(&egui::TextStyle::Small));
            let layout = if message.own {
                Layout::right_to_left(Align::Center)
            } else {
                Layout::left_to_right(Align::Center)
            };
            ui.allocate_ui_with_layout(row, layout, |ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                if !message.own {
                    let (place, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                    paint_sign(ui.painter(), place, message.by.as_ref(), ui.visuals().weak_text_color());
                }
                ui.add(Label::new(RichText::new(name).small().weak()).truncate().selectable(false));
            });
            if let Some(origin) = message.by.as_ref().filter(|_| !message.own).and_then(origin) {
                // All of it, because the end can be what tells two people apart.
                ui.add(Label::new(RichText::new(origin).small().weak()).wrap().selectable(false));
            }
        }
        let (fill, color) = if message.own {
            (OWN, Color32::WHITE)
        } else {
            (ui.visuals().widgets.inactive.weak_bg_fill, ui.visuals().text_color())
        };
        let bubble = Frame::new().fill(fill).corner_radius(9.0).inner_margin(Margin::symmetric(10, 6));
        // Laid out here, so that the bubble is only as wide as the text.
        let font = egui::TextStyle::Body.resolve(ui.style());
        let width = ui.available_width() * 0.88 - 20.0;
        let text = ui.painter().layout(message.text.as_str().to_owned(), font, color, width);
        // Only text. Links can be selected and copied, but a click does not open them.
        bubble.show(ui, |ui| ui.add(Label::new(text).selectable(true)));
        match message.state {
            State::Shown | State::Missed(_) => {}
            State::Sent => _ = ui.weak(RichText::new("Sending").small()),
            State::Failed(problem) => {
                let text = RichText::new(reason(problem)).small().color(ui.visuals().warn_fg_color);
                ui.add(Label::new(text).wrap());
            }
        }
    });
}

/// Whoever is connected has a dot in their color. The computer has a screen, which no name can change.
fn paint_sign(painter: &Painter, place: Rect, by: Option<&Participant>, weak: Color32) {
    if let Some(person) = by {
        let [fill, edge] =
            [person.color.rgb(), person.color.edge()].map(|[r, g, b]| Color32::from_rgb(r, g, b));
        // The ring is for the colors that are as dark or as light as the window.
        painter.circle(place.center(), 4.5, fill, Stroke::new(1.0, edge));
    } else {
        let screen = Rect::from_min_max(place.min, pos2(place.right(), place.bottom() - 3.0));
        painter.rect_filled(screen, 1.5, weak);
        painter.hline(screen.shrink(2.0).x_range(), place.bottom() - 1.0, Stroke::new(1.5, weak));
    }
}

fn reason(problem: ChatProblem) -> &'static str {
    match problem {
        ChatProblem::NobodySignedIn => "Not shown there, because nobody is signed in.",
        ChatProblem::NoWindow => "Not shown there, because the window for it did not open.",
        ChatProblem::TooFast => "Not shown there, because too many came at once.",
    }
}

#[cfg(test)]
mod tests {
    use cleandesk_proto::MarkColor;

    use super::*;

    #[test]
    fn nobody_can_take_a_message_for_that_of_somebody_else() {
        let person =
            |number| Participant { number, name: "Anna".into(), viewer: None, color: MarkColor::default() };
        let message = |own, by: Option<u64>, state| Message {
            id: 0,
            own,
            by: by.map(person),
            text: ChatText::from("text".to_owned()),
            state,
        };
        let shown = |by| message(false, by, State::Shown);
        let missed = || message(false, None, State::Missed(3));
        let all = [
            (shown(Some(1)), true),
            (shown(Some(1)), false),
            // With the same name.
            (shown(Some(2)), true),
            (shown(None), true),
            (shown(None), false),
            (message(true, None, State::Sent), true),
            (shown(Some(1)), true),
            // The computer is the next one that is there, and nothing says who wrote those that are missing.
            (missed(), true),
            (shown(None), true),
            (missed(), true),
            (shown(None), true),
        ];
        let mut before = None;
        for (index, (message, expected)) in all.iter().enumerate() {
            assert_eq!(is_first(message, &mut before), *expected, "{index}");
        }
    }
}
