//! Who else is connected to the same computer. None of this shows while nobody else is.

use std::time::{Duration, Instant};

use cleandesk_proto::{Everyone, Participant};
use eframe::egui::{
    Align2, Color32, FontId, Label, Painter, Pos2, Rect, RichText, Sense, Stroke, Ui, pos2, vec2,
};

use crate::bar::CONTROLLING;
use crate::icons::{self, Icon};
use crate::theme::{Palette, medium};
use crate::widgets::rgb;

/// How long it says that somebody has come or left.
const NOTE_TIME: Duration = Duration::from_secs(5);
/// How many of these are there at once.
const NOTES: usize = 3;
/// How many people the list shows. It has to fit into a small window.
const ROWS: usize = 5;
/// The longest name that is shown, in characters. Agents do not send longer ones of people.
const NAME: usize = 40;
/// The same for those of viewers, which the server knows. Long, because they tell people apart.
const VIEWER: usize = 100;

/// Somebody other than the user who controls the computer.
pub(crate) fn other_in_control(everyone: &Everyone) -> Option<&Participant> {
    find(everyone, everyone.controls?).filter(|person| person.number != everyone.you)
}

pub(crate) fn find(everyone: &Everyone, number: u64) -> Option<&Participant> {
    everyone.people.iter().find(|person| person.number == number)
}

/// What they call themselves.
pub(crate) fn name(person: &Participant) -> String {
    short(&person.name)
}

/// The name that can be trusted, if it is another one. Always has to be next to [`name`] where the user decides something,
/// and never in the same line: a name can look like both of them.
pub(crate) fn origin(person: &Participant) -> Option<String> {
    person.viewer.as_ref().map(|viewer| format!("Connecting from {}", cut(viewer, VIEWER)))
}

pub(crate) fn short(name: &str) -> String {
    cut(name, NAME)
}

fn cut(name: &str, most: usize) -> String {
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    match name.char_indices().nth(most) {
        Some((end, _)) => format!("{}…", &name[..end]),
        None if name.is_empty() => "Someone".into(),
        None => name,
    }
}

/// Everybody in one line, with who controls.
pub(crate) fn summary(everyone: &Everyone) -> String {
    let names = everyone.people.iter().map(|person| {
        let name = if person.number == everyone.you { "you".into() } else { name(person) };
        if everyone.controls == Some(person.number) { format!("{name} (in control)") } else { name }
    });
    format!("Connected: {}", names.collect::<Vec<_>>().join(", "))
}

/// A circle in someone's color, with their first letter. Whoever controls has the arrow next to it, in front of
/// `background`.
pub(crate) fn avatar(
    painter: &Painter,
    center: Pos2,
    radius: f32,
    person: &Participant,
    controls: bool,
    background: Color32,
) {
    let edge = rgb(person.color.edge());
    painter.circle(center, radius, rgb(person.color.rgb()), Stroke::new(2.0, background));
    // Two of the colors are as dark as the bar.
    painter.circle_stroke(center, radius - 1.0, Stroke::new(1.0, edge));
    let letter = person.name.chars().find(|c| c.is_alphanumeric()).unwrap_or('?');
    let letter: String = letter.to_uppercase().collect();
    painter.text(center, Align2::CENTER_CENTER, letter, medium(radius * 1.15), edge);
    if controls {
        let (at, size) = (center + vec2(radius, radius) * 0.72, radius * 0.62);
        painter.circle(at, size, CONTROLLING, Stroke::new(1.5, background));
        let area = Rect::from_center_size(at, vec2(size, size) * 1.45);
        icons::paint(painter, area, icons::POINTER, Color32::WHITE);
    }
}

/// Everybody with their names, for the list in the bar.
pub(crate) fn list(ui: &mut Ui, everyone: &Everyone) {
    // Long enough for most names. Longer ones get a second line.
    ui.set_width(270.0);
    let palette = Palette::of(ui);
    for person in everyone.people.iter().take(ROWS) {
        let controls = everyone.controls == Some(person.number);
        let status = if controls {
            Some((icons::POINTER, "Controls"))
        } else if everyone.requests.iter().any(|request| request.by == person.number) {
            Some((icons::ASK, "Asks for control"))
        } else {
            None
        };
        ui.horizontal(|ui| {
            let (place, _) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::hover());
            avatar(ui.painter(), place.center(), 12.0, person, false, palette.panel);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                let mut line = |text: String, color| {
                    ui.add(Label::new(RichText::new(text).color(color)).wrap().selectable(false));
                };
                let is_you = person.number == everyone.you;
                line(if is_you { "You".into() } else { name(person) }, palette.text);
                if !is_you && let Some(origin) = origin(person) {
                    line(origin, palette.dim);
                }
                if let Some((icon, text)) = status {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        mark(ui, icon, palette.dim);
                        ui.label(RichText::new(text).color(palette.text));
                    });
                }
            });
        });
    }
    if let Some(more) = everyone.people.len().checked_sub(ROWS + 1) {
        ui.label(RichText::new(format!("and {} more", more + 1)).color(palette.dim));
    }
}

fn mark(ui: &mut Ui, icon: Icon, color: Color32) {
    let (area, _) = ui.allocate_exact_size(vec2(15.0, 15.0), Sense::hover());
    icons::paint(ui.painter(), area, icon, color);
}

/// Says for a moment who has come or left.
#[derive(Default)]
pub(crate) struct Notes {
    /// Who was there the last time. `None` before the computer has said it.
    known: Option<Vec<Participant>>,
    shown: Vec<(Instant, Participant, &'static str)>,
}

impl Notes {
    /// Has to be called after every change, also while the window is hidden.
    pub fn follow(&mut self, everyone: &Everyone, now: Instant) {
        // The user is always one of them.
        if everyone.people.is_empty() {
            return;
        }
        if let Some(known) = &self.known
            && *known == everyone.people
        {
            return;
        }
        // Whoever was there already did not come.
        if let Some(known) = self.known.replace(everyone.people.clone()) {
            let is_in = |people: &[Participant], person: &Participant| {
                people.iter().any(|other| other.number == person.number)
            };
            let left = known.iter().filter(|person| !is_in(&everyone.people, person));
            let joined = everyone.people.iter().filter(|person| !is_in(&known, person));
            let news = left.map(|person| (now, person.clone(), "left"));
            self.shown.extend(news.chain(joined.map(|person| (now, person.clone(), "joined"))));
            let old = self.shown.len().saturating_sub(NOTES);
            self.shown.drain(..old);
        }
    }

    /// Clicks go through them, because they can appear just when the user is about to click there.
    pub fn paint(&mut self, ui: &Ui, picture: Rect, now: Instant) {
        self.shown.retain(|(since, ..)| now - *since < NOTE_TIME);
        let painter = ui.painter();
        let width = (picture.width() - 90.0).clamp(60.0, 320.0);
        let mut bottom = picture.bottom() - 24.0;
        // The newest one at the bottom.
        for (since, person, what) in self.shown.iter().rev() {
            ui.ctx().request_repaint_after(NOTE_TIME.saturating_sub(now - *since));
            let title = format!("{} {what}", name(person));
            let title = painter.layout(title, medium(14.0), Color32::WHITE, width);
            let origin = origin(person).unwrap_or_default();
            let origin = painter.layout(origin, FontId::proportional(13.0), Color32::from_gray(200), width);
            let origin_height = if person.viewer.is_some() { origin.size().y + 2.0 } else { 0.0 };
            let size =
                vec2(title.size().x.max(origin.size().x) + 32.0, (title.size().y + origin_height).max(22.0));
            let area = Rect::from_min_size(pos2(picture.left() + 24.0, bottom - size.y), size);
            painter.rect_filled(area.expand2(vec2(10.0, 8.0)), 8.0, Color32::from_black_alpha(225));
            let center = pos2(area.left() + 11.0, area.center().y);
            avatar(painter, center, 10.0, person, false, Color32::BLACK);
            let text = area.min + vec2(32.0, (size.y - title.size().y - origin_height) / 2.0);
            let below = text + vec2(0.0, title.size().y + 2.0);
            painter.galley(text, title, Color32::WHITE);
            painter.galley(below, origin, Color32::WHITE);
            bottom = area.top() - 24.0;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use cleandesk_proto::MarkColor;

    use super::*;

    pub(crate) fn person(number: u64, name: &str, viewer: Option<&str>) -> Participant {
        let color = MarkColor::ALL[number as usize % MarkColor::ALL.len()];
        Participant { number, name: name.into(), viewer: viewer.map(Into::into), color }
    }

    #[test]
    fn names_are_short_and_in_one_line() {
        assert_eq!(short("Anna\n Lee"), "Anna Lee");
        assert_eq!(short(" "), "Someone");
        assert_eq!(short(&"ä".repeat(40)), "ä".repeat(40));
        assert_eq!(short(&"ä".repeat(41)), "ä".repeat(40) + "…");
        let ben = person(2, "Anna (connecting from anna)", Some("ben"));
        assert_eq!(origin(&ben).unwrap(), "Connecting from ben");
    }

    #[test]
    fn says_who_is_there() {
        let people = vec![person(1, "Me", None), person(2, "Anna", None)];
        let mut everyone = Everyone { people, you: 1, ..Everyone::default() };
        assert!(other_in_control(&everyone).is_none());
        everyone.controls = Some(1);
        assert!(other_in_control(&everyone).is_none());
        everyone.controls = Some(2);
        assert_eq!(other_in_control(&everyone).unwrap().name, "Anna");
        assert_eq!(summary(&everyone), "Connected: you, Anna (in control)");
    }

    #[test]
    fn notes_about_those_who_come_and_leave() {
        let now = Instant::now();
        let mut notes = Notes::default();
        let mut see = |numbers: &[u64]| {
            let people = numbers.iter().map(|number| person(*number, &format!("p{number}"), None)).collect();
            notes.follow(&Everyone { people, ..Everyone::default() }, now);
            let shown = notes.shown.drain(..);
            shown.map(|(_, person, what)| format!("{} {what}", person.name)).collect::<Vec<_>>()
        };
        let nobody: [&str; 0] = [];
        assert_eq!(see(&[]), nobody);
        // Those were there before the user came.
        assert_eq!(see(&[1, 2]), nobody);
        assert_eq!(see(&[1, 2]), nobody);
        assert_eq!(see(&[1, 2, 3]), ["p3 joined"]);
        assert_eq!(see(&[1, 3, 4]), ["p2 left", "p4 joined"]);
        // Not more than there is room for.
        assert_eq!(see(&[1, 5, 6]), ["p4 left", "p5 joined", "p6 joined"]);
    }
}
