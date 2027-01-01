//! What the icon in the tray shows and offers. Each platform only has to display it.

use cleandesk_proto::{Access, PersonId};
use tiny_skia::{Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Rect, Stroke, Transform};
use tokio::sync::{mpsc, watch};

/// For the tooltip, so that everyone can tell which version they have.
pub(crate) const PROGRAM: &str = concat!("CleanDesk ", env!("CARGO_PKG_VERSION"));

/// What there is to know about this computer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    /// Whether the directory shows this computer as online.
    pub online: bool,
    /// Who is connected to this computer, in the order in which they came.
    pub connected: Vec<Connected>,
    /// Somebody talks to whoever is at the computer, or is about to.
    pub calling: bool,
    /// `None` until the server has said it.
    pub access: Option<Access>,
    /// Someone here chose to be asked, so nobody else can change it.
    pub locked: bool,
    /// Someone here chose to let people in, but the server has not confirmed it yet.
    pub releasing: bool,
    /// Who gets in without asking, by the choice of someone here.
    pub always_allowed: Vec<Allowed>,
    /// What was chosen here could not be saved so far.
    pub unsaved: bool,
    /// The viewer is installed here too.
    pub viewer: bool,
    /// The agent is about to end, so the icon has to go.
    pub closing: bool,
}

/// Someone who is connected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Connected {
    /// The number of the session. Never used again.
    pub session: u64,
    /// What they call themselves. Somebody else can call themselves the same.
    pub name: String,
    /// The name of their viewer, which the server vouches for.
    pub viewer: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Allowed {
    /// For [`Choice::AskAgain`]. Never used again, in case a menu is still open when someone else gets their place.
    pub number: u64,
    pub id: PersonId,
    pub name: String,
}

/// What the person at the computer has chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Access(Access),
    /// No longer let the person with this number in without asking.
    AskAgain(u64),
    /// End the session with this number.
    Disconnect(u64),
    /// End all sessions.
    DisconnectAll,
    /// Write to whoever is connected in the session with this number.
    Chat(u64),
    /// Write to everybody, whoever that is by now.
    ChatWithAll,
    /// Talk to whoever is connected in the session with this number.
    Call(u64),
    /// Show the window of the viewer.
    OpenViewer,
    /// End the agent until the next login, or until someone starts it again.
    Quit,
}

/// The two ends that a tray icon needs.
pub struct Tray {
    pub status: watch::Receiver<Status>,
    pub choices: mpsc::UnboundedSender<Choice>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Entry {
    Text(String),
    Separator,
    Action {
        label: String,
        /// Marks the one that is chosen, among those that exclude each other.
        chosen: Option<bool>,
        /// `None` if it is not possible right now.
        choice: Option<Choice>,
    },
}

impl Entry {
    /// Changes what is written there, for example because some letters mean something to a system.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn map_label(self, change: impl Fn(String) -> String) -> Self {
        match self {
            Self::Separator => Self::Separator,
            Self::Text(label) => Self::Text(change(label)),
            Self::Action { label, chosen, choice } => Self::Action { label: change(label), chosen, choice },
        }
    }
}

impl Status {
    pub(crate) fn title(&self) -> String {
        match &self.connected[..] {
            [person] => format!("{} is connected", person.name),
            [] if self.online => "Nobody is connected".into(),
            [] => "Not connected to the server".into(),
            people => format!("{} people are connected", people.len()),
        }
    }

    pub(crate) fn menu(&self) -> Vec<Entry> {
        let mut menu = vec![Entry::Text(self.title())];
        let action = |label: String, choice| Entry::Action { label, chosen: None, choice };
        let disconnect = |Connected { session, name, .. }: &Connected| {
            action(format!("Disconnect {name}"), Some(Choice::Disconnect(*session)))
        };
        // One at a time.
        let call = |Connected { session, name, .. }: &Connected| {
            action(format!("Call {name}"), (!self.calling).then_some(Choice::Call(*session)))
        };
        match &self.connected[..] {
            [] => {}
            [person] => {
                let write = Some(Choice::Chat(person.session));
                menu.extend([
                    disconnect(person),
                    action(format!("Write to {}", person.name), write),
                    call(person),
                ]);
            }
            people => {
                menu.push(Entry::Separator);
                for person in people {
                    // Two can have the same name. In a line of its own, because a name can look like both of them.
                    menu.push(Entry::Text(format!("Connecting from {}", person.viewer)));
                    menu.extend([disconnect(person), call(person)]);
                }
                menu.push(Entry::Separator);
                menu.push(action("Disconnect everybody".into(), Some(Choice::DisconnectAll)));
                menu.push(action("Write to everybody".into(), Some(Choice::ChatWithAll)));
            }
        }
        if self.viewer {
            let (label, choice) = ("Open CleanDesk".into(), Some(Choice::OpenViewer));
            menu.push(Entry::Action { label, chosen: None, choice });
        }
        menu.push(Entry::Separator);
        menu.push(Entry::Text("When someone wants to connect:".into()));
        let ask = if self.locked { "Ask me first (only you can change this)" } else { "Ask me first" };
        menu.push(Entry::Action {
            label: ask.into(),
            chosen: Some(self.access == Some(Access::Ask) && !self.releasing),
            choice: Some(Choice::Access(Access::Ask)),
        });
        // For this, the server has to know. And not while someone is connected, who could be the one that is
        // clicking here, to be let in without asking from then on.
        let possible = self.online && self.connected.is_empty() && !self.releasing;
        let let_in = "Let them in without asking";
        menu.push(Entry::Action {
            label: if self.releasing { format!("{let_in} (waiting for the server)") } else { let_in.into() },
            chosen: Some(self.access == Some(Access::Unattended) || self.releasing),
            choice: possible.then_some(Choice::Access(Access::Unattended)),
        });
        if self.unsaved {
            menu.push(Entry::Text("Could not be saved, so a restart can undo it. Trying again.".into()));
        }
        if !self.always_allowed.is_empty() {
            menu.push(Entry::Separator);
        }
        for person in &self.always_allowed {
            let (label, choice) =
                (format!("Stop always allowing {}", person.name), Some(Choice::AskAgain(person.number)));
            menu.push(Entry::Action { label, chosen: None, choice });
        }
        menu.push(Entry::Separator);
        menu.push(Entry::Action { label: "Quit".into(), chosen: None, choice: Some(Choice::Quit) });
        menu
    }

    /// A screen with a pointer on it, in another color while someone is connected.
    pub(crate) fn icon(&self, size: u32) -> Option<Pixmap> {
        let mut icon = Pixmap::new(size, size)?;
        let scale = Transform::from_scale(size as f32 / 24.0, size as f32 / 24.0);
        let paint = |[r, g, b]: [u8; 3]| {
            let mut paint = Paint::default();
            paint.set_color(Color::from_rgba8(r, g, b, 255));
            paint.anti_alias = true;
            paint
        };
        let color = match (self.connected.is_empty(), self.online) {
            (false, _) => [226, 120, 35],
            (true, true) => [45, 125, 220],
            (true, false) => [125, 130, 138],
        };
        // An outline of the same color rounds the corners.
        let screen = PathBuilder::from_rect(Rect::from_xywh(3.0, 4.0, 18.0, 12.0)?);
        let round = Stroke { width: 3.0, line_join: LineJoin::Round, ..Stroke::default() };
        icon.fill_path(&screen, &paint(color), FillRule::Winding, scale, None);
        icon.stroke_path(&screen, &paint(color), &round, scale, None);
        let mut foot = PathBuilder::new();
        foot.move_to(8.0, 21.5);
        foot.line_to(16.0, 21.5);
        let line = Stroke { width: 2.2, line_cap: LineCap::Round, ..Stroke::default() };
        icon.stroke_path(&foot.finish()?, &paint(color), &line, scale, None);
        let mut pointer = PathBuilder::new();
        pointer.move_to(9.0, 4.6);
        for (x, y) in [(9.0, 15.0), (11.7, 12.4), (16.2, 12.0)] {
            pointer.line_to(x, y);
        }
        pointer.close();
        icon.fill_path(&pointer.finish()?, &paint([255; 3]), FillRule::Winding, scale, None);
        Some(icon)
    }
}

#[cfg(test)]
pub(super) fn person(session: u64, name: &str) -> Connected {
    Connected { session, name: name.into(), viewer: format!("{name}'s computer") }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choices(status: &Status) -> Vec<(String, Option<bool>, Option<Choice>)> {
        let menu = status.menu().into_iter();
        menu.filter_map(|entry| match entry {
            Entry::Action { label, chosen, choice } => Some((label, chosen, choice)),
            _ => None,
        })
        .collect()
    }

    #[test]
    fn menu_shows_what_is_possible() {
        let (ask, let_in) = (Choice::Access(Access::Ask), Choice::Access(Access::Unattended));
        let parts = |status: &Status| {
            let menu = choices(status).into_iter().filter(|(_, chosen, _)| chosen.is_some());
            menu.map(|(_, chosen, choice)| (chosen.unwrap(), choice)).collect::<Vec<_>>()
        };
        let mut status = Status::default();
        assert_eq!(parts(&status), [(false, Some(ask)), (false, None)]);
        (status.online, status.access) = (true, Some(Access::Ask));
        assert_eq!(parts(&status), [(true, Some(ask)), (false, Some(let_in))]);
        assert_eq!(choices(&status)[0].0, "Ask me first");
        status.locked = true;
        assert!(choices(&status)[0].0.contains("only you"));
        let warns = |status: &Status| {
            let mut menu = status.menu().into_iter();
            menu.any(|entry| matches!(entry, Entry::Text(text) if text.contains("Could not be saved")))
        };
        assert!(!warns(&status));
        assert!(warns(&Status { unsaved: true, ..status.clone() }));
        status.releasing = true;
        assert_eq!(parts(&status), [(false, Some(ask)), (true, None)]);

        status = Status { online: true, access: Some(Access::Unattended), ..Status::default() };
        assert_eq!(parts(&status), [(false, Some(ask)), (true, Some(let_in))]);
        // Whoever is connected could be the one that is using the menu.
        status.connected = vec![person(7, "Anna")];
        assert_eq!(parts(&status), [(false, Some(ask)), (true, None)]);
        assert_eq!(choices(&status)[0], ("Disconnect Anna".into(), None, Some(Choice::Disconnect(7))));
        assert_eq!(choices(&status)[1], ("Write to Anna".into(), None, Some(Choice::Chat(7))));
        // Only where there is something to open.
        assert!(choices(&status).iter().all(|(_, _, choice)| *choice != Some(Choice::OpenViewer)));
        status.viewer = true;
        assert_eq!(choices(&status)[2], ("Call Anna".into(), None, Some(Choice::Call(7))));
        assert_eq!(choices(&status)[3], ("Open CleanDesk".into(), None, Some(Choice::OpenViewer)));
        status.always_allowed.push(Allowed { number: 4, id: "b".into(), name: "Ben".into() });
        let stop = ("Stop always allowing Ben".into(), None, Some(Choice::AskAgain(4)));
        let all = choices(&status);
        assert_eq!(all[all.len() - 2], stop);
        assert_eq!(all.last(), Some(&("Quit".into(), None, Some(Choice::Quit))));
        // There is one call at a time.
        status.calling = true;
        assert_eq!(choices(&status)[2], ("Call Anna".into(), None, None));
    }

    #[test]
    fn menu_names_everybody() {
        let connected =
            vec![person(7, "Anna"), person(8, "Ben"), Connected { session: 9, ..person(0, "Anna") }];
        let status = Status { online: true, connected, ..Status::default() };
        let action = |label: &str, choice| Entry::Action { label: label.into(), chosen: None, choice };
        let menu = status.menu();
        let expected = [
            Entry::Text("3 people are connected".into()),
            Entry::Separator,
            Entry::Text("Connecting from Anna's computer".into()),
            action("Disconnect Anna", Some(Choice::Disconnect(7))),
            action("Call Anna", Some(Choice::Call(7))),
            Entry::Text("Connecting from Ben's computer".into()),
            action("Disconnect Ben", Some(Choice::Disconnect(8))),
            action("Call Ben", Some(Choice::Call(8))),
            Entry::Text("Connecting from Anna's computer".into()),
            action("Disconnect Anna", Some(Choice::Disconnect(9))),
            action("Call Anna", Some(Choice::Call(9))),
            Entry::Separator,
            action("Disconnect everybody", Some(Choice::DisconnectAll)),
            action("Write to everybody", Some(Choice::ChatWithAll)),
            Entry::Separator,
        ];
        assert_eq!(menu[..expected.len()], expected);
        let calls = |menu: &[Entry]| {
            let is_call =
                |entry: &&Entry| matches!(entry, Entry::Action { choice: Some(Choice::Call(_)), .. });
            menu.iter().filter(is_call).count()
        };
        assert_eq!((calls(&menu), calls(&Status { calling: true, ..status }.menu())), (3, 0));
    }

    #[test]
    fn icons_differ() {
        let status = |online, connected: Option<&str>| Status {
            online,
            connected: connected.into_iter().map(|name| person(1, name)).collect(),
            ..Status::default()
        };
        let icons = [status(true, None), status(false, None), status(true, Some("Anna"))]
            .map(|status| status.icon(22).unwrap().data().to_vec());
        assert!(icons[0] != icons[1] && icons[1] != icons[2] && icons[0] != icons[2]);
    }
}
