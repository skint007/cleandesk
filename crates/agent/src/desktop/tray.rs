//! What the icon in the tray shows and offers. Each platform only has to display it.

use cleandesk_proto::Access;
use tiny_skia::{Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Rect, Stroke, Transform};
use tokio::sync::{mpsc, watch};

/// What there is to know about this computer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    /// Whether the directory shows this computer as online.
    pub online: bool,
    /// Who is connected to this computer.
    pub connected: Option<String>,
    /// `None` until the server has said it.
    pub access: Option<Access>,
}

/// What the person at the computer has chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Access(Access),
    /// End the session.
    Disconnect,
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

impl Status {
    pub(crate) fn title(&self) -> String {
        match &self.connected {
            Some(name) => format!("{name} is connected"),
            None if self.online => "Nobody is connected".into(),
            None => "Not connected to the server".into(),
        }
    }

    pub(crate) fn menu(&self) -> Vec<Entry> {
        let mut menu = vec![Entry::Text(self.title())];
        if let Some(name) = &self.connected {
            let (label, choice) = (format!("Disconnect {name}"), Some(Choice::Disconnect));
            menu.push(Entry::Action { label, chosen: None, choice });
        }
        menu.push(Entry::Separator);
        menu.push(Entry::Text("When someone wants to connect:".into()));
        for (access, label) in
            [(Access::Ask, "Ask me first"), (Access::Unattended, "Let them in without asking")]
        {
            // Being asked works on its own. For the other, the server has to know.
            let possible = access == Access::Ask || self.online;
            menu.push(Entry::Action {
                label: label.into(),
                chosen: Some(self.access == Some(access)),
                choice: possible.then_some(Choice::Access(access)),
            });
        }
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
        let color = match (&self.connected, self.online) {
            (Some(_), _) => [226, 120, 35],
            (None, true) => [45, 125, 220],
            (None, false) => [125, 130, 138],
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
        let mut status = Status::default();
        let menu = choices(&status);
        assert_eq!(menu[0], ("Ask me first".into(), Some(false), Some(ask)));
        assert_eq!((menu[1].1, menu[1].2), (Some(false), None));

        status = Status { online: true, connected: Some("Anna".into()), access: Some(Access::Unattended) };
        let menu = choices(&status);
        assert_eq!(menu[0], ("Disconnect Anna".into(), None, Some(Choice::Disconnect)));
        assert_eq!((menu[1].1, menu[2].1, menu[2].2), (Some(false), Some(true), Some(let_in)));
    }

    #[test]
    fn icons_differ() {
        let status = |online, connected: Option<&str>| Status {
            online,
            connected: connected.map(str::to_owned),
            access: None,
        };
        let icons = [status(true, None), status(false, None), status(true, Some("Anna"))]
            .map(|status| status.icon(22).unwrap().data().to_vec());
        assert!(icons[0] != icons[1] && icons[1] != icons[2] && icons[0] != icons[2]);
    }
}
