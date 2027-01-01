//! The panel next to the picture for writing to whoever is at the other computer.

use std::time::{Duration, Instant};

use cleandesk_chat::{Panel, State, author, origin};
use eframe::egui::{
    self, Align, Color32, Event, FontId, Layout, Pos2, Rect, RichText, Ui, UserAttentionType,
    ViewportCommand, vec2,
};

use crate::session::Session;
use crate::theme::medium;

/// How long a new message is shown over the picture while the panel is closed.
const PREVIEW_TIME: Duration = Duration::from_secs(8);
/// How much of it, in characters.
const PREVIEW: usize = 120;

#[derive(Default)]
pub(crate) struct ChatPanel {
    open: bool,
    /// Whether the keyboard belongs to the panel, and not to the other computer. Goes by where the user has clicked
    /// last. What egui says about the text field is not enough: it loses that with Tab or Escape, and the next keys
    /// would do something on the other computer.
    typing: bool,
    /// Where it was the last time.
    area: Option<Rect>,
    panel: Panel,
    /// How many of the messages the user has seen, and how many were announced.
    seen: u64,
    announced: u64,
    /// Since when it is there, who has written it, and the beginning of it.
    preview: Option<(Instant, Option<String>, String)>,
}

impl ChatPanel {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn toggle(&mut self) {
        if self.open {
            self.close();
        } else {
            (self.open, self.typing) = (true, true);
        }
    }

    pub fn close(&mut self) {
        (self.open, self.typing, self.area) = (false, false, None);
    }

    /// Whether keys have to go to the panel.
    pub fn has_keyboard(&self) -> bool {
        self.typing
    }

    pub fn unread(&self, session: &Session) -> bool {
        session.chat().received() > self.seen
    }

    /// Makes new messages noticeable. To be called also while the window is hidden.
    pub fn announce(&mut self, ctx: &egui::Context, session: &Session) {
        let chat = session.chat();
        if std::mem::replace(&mut self.announced, chat.received()) == chat.received() {
            return;
        }
        if ctx.input(|input| input.viewport().focused) != Some(true) {
            ctx.send_viewport_cmd(ViewportCommand::RequestUserAttention(UserAttentionType::Informational));
        }
        if !self.open
            && let Some(message) = chat.iter().rev().find(|message| !message.own)
            && !matches!(message.state, State::Missed(_))
        {
            let words: Vec<_> = message.text.as_str().split_whitespace().collect();
            let mut text: String = words.join(" ");
            if let Some((end, _)) = text.char_indices().nth(PREVIEW) {
                text.replace_range(end.., "…");
            }
            let by = message.by.as_ref().map(|_| author(message, ""));
            // In a line of its own, which the text cannot have here.
            if let Some(origin) = message.by.as_ref().and_then(origin) {
                text = format!("{origin}\n{text}");
            }
            self.preview = Some((Instant::now(), by, text));
        }
    }

    /// Has to be called in each frame, before anything is shown. `name` is that of the other computer.
    pub fn show(&mut self, ui: &mut Ui, session: &Session, name: &str) {
        self.follow_clicks(ui.ctx());
        if !self.open {
            return;
        }
        let panel = egui::Panel::right("chat").default_size(320.0).min_size(240.0);
        let shown = panel.show(ui, |ui| {
            ui.add_space(6.0);
            let close = ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let close = ui.button("Close").clicked();
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        let title = RichText::new(format!("Chat with {name}")).font(medium(14.0));
                        ui.add(egui::Label::new(title).truncate().selectable(false));
                    });
                    close
                })
                .inner
            });
            ui.add_space(4.0);
            // Not held while sending, which needs it too.
            let others = session.everyone().people.len() > 1;
            let sent = {
                let chat = session.chat();
                let hint = match (chat.iter().next().is_none(), others) {
                    (false, _) => None,
                    (true, false) => {
                        Some(format!("Write to {name}. The chat is gone when the session ends."))
                    }
                    (true, true) => Some(format!(
                        "Everybody who is connected can read this, and whoever is at {name}. You do not see what was \
                         written before you came."
                    )),
                };
                self.panel.show(ui, hint.as_deref(), &format!("At the computer ({name})"), &chat, self.typing)
            };
            if let Some(text) = sent {
                session.send_chat(text);
                ui.ctx().request_repaint();
            }
            close.inner
        });
        self.area = Some(shown.response.rect);
        self.seen = session.chat().received();
        self.preview = None;
        if shown.inner {
            self.close();
        }
    }

    /// Goes by what was visible when the user clicked.
    fn follow_clicks(&mut self, ctx: &egui::Context) {
        let Some(area) = self.area else { return };
        let events = ctx.input(|input| input.events.clone());
        for event in events {
            if let Event::PointerButton { pos, pressed: true, .. } = event {
                self.typing = area.contains(pos) && is_uncovered(ctx, pos);
            }
        }
    }

    /// Shows the beginning of a new message over the picture for a moment. Clicks go through it to the other
    /// computer, because it can appear just when the user is about to click there.
    ///
    /// Returns the part of the picture that is free for the notes on the left. If there is no room for both next to each
    /// other, that is what is above the message.
    pub fn paint_preview(&mut self, ui: &Ui, picture: Rect, name: &str) -> Rect {
        let Some((since, by, text)) = &self.preview else { return picture };
        let Some(left) = PREVIEW_TIME.checked_sub(since.elapsed()) else {
            self.preview = None;
            return picture;
        };
        ui.ctx().request_repaint_after(left);
        let width = (picture.width() - 48.0).min(320.0);
        let painter = ui.painter();
        let title = match by {
            // Their name can be anything, also that of the computer.
            Some(by) => format!("{by} writes to everybody"),
            None => format!("Message from {name}"),
        };
        let title = painter.layout(title, medium(14.0), Color32::WHITE, width);
        let text = painter.layout(text.clone(), FontId::proportional(14.0), Color32::from_gray(215), width);
        let size = vec2(title.size().x.max(text.size().x), title.size().y + 4.0 + text.size().y);
        let area = Rect::from_min_size(picture.max - size - vec2(24.0, 24.0), size);
        painter.rect_filled(area.expand2(vec2(12.0, 10.0)), 8.0, Color32::from_black_alpha(225));
        let below = area.min + vec2(0.0, title.size().y + 4.0);
        painter.galley(area.min, title, Color32::WHITE);
        painter.galley(below, text, Color32::WHITE);
        const BOTH: f32 = 760.0;
        if picture.width() < BOTH { picture.with_max_y(area.top()) } else { picture }
    }
}

/// Whether nothing lies over the panel there, such as the session's bar.
fn is_uncovered(ctx: &egui::Context, pos: Pos2) -> bool {
    ctx.layer_id_at(pos).is_none_or(|layer| layer.order == egui::Order::Background)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use cleandesk_proto::Secret;
    use eframe::egui::{Context, Key, Modifiers, PointerButton, RawInput, pos2};

    use super::*;

    const WINDOW: Rect = Rect { min: Pos2::ZERO, max: pos2(1000.0, 600.0) };
    const PICTURE: Pos2 = pos2(200.0, 300.0);
    const PANEL: Pos2 = pos2(900.0, 300.0);
    /// Where the bar covers the panel.
    const BAR: Pos2 = pos2(900.0, 20.0);

    struct Test {
        ctx: Context,
        panel: ChatPanel,
        session: Session,
    }

    impl Test {
        fn run(&mut self, events: Vec<Event>) {
            // The second one is for what the first has asked for, such as the focus.
            for events in [events, vec![]] {
                let input = RawInput { screen_rect: Some(WINDOW), events, ..RawInput::default() };
                let mut output = self.ctx.clone().run_ui(input, |ui| {
                    self.panel.show(ui, &self.session, "den");
                    let bar = egui::Area::new(egui::Id::unique("bar")).order(egui::Order::Foreground);
                    bar.fixed_pos(pos2(600.0, 0.0)).show(ui.ctx(), |ui| ui.allocate_space(vec2(400.0, 40.0)));
                });
                // Nobody draws it.
                output.textures_delta.clear();
            }
        }

        fn click(&mut self, pos: Pos2) {
            for pressed in [true, false] {
                let (button, modifiers) = (PointerButton::Primary, Modifiers::NONE);
                self.run(vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton { pos, button, pressed, modifiers },
                ]);
            }
        }

        fn press(&mut self, key: Key) {
            for pressed in [true, false] {
                let modifiers = Modifiers::NONE;
                self.run(vec![Event::Key { key, physical_key: None, pressed, repeat: false, modifiers }]);
            }
        }

        /// Types something and presses Enter. Returns whether it was sent.
        fn write(&mut self, text: &str) -> bool {
            self.run(vec![Event::Text(text.into())]);
            self.press(Key::Enter);
            let chat = self.session.chat();
            chat.iter().next_back().is_some_and(|message| message.text.as_str() == text)
        }
    }

    #[test]
    fn a_message_leaves_room_for_the_notes() {
        let ctx = Context::default();
        crate::theme::apply(&ctx);
        let mut panel = ChatPanel::default();
        let mut free = |picture: Rect| {
            let mut free = picture;
            let input = RawInput { screen_rect: Some(WINDOW), ..RawInput::default() };
            ctx.run_ui(input, |ui| free = panel.paint_preview(ui, picture, "den")).textures_delta.clear();
            panel.preview = Some((Instant::now(), None, "hello".into()));
            free
        };
        let narrow = Rect::from_min_size(Pos2::ZERO, vec2(400.0, 600.0));
        // There is no message at first.
        assert_eq!(free(narrow), narrow);
        assert_eq!(free(WINDOW), WINDOW);
        let above = free(narrow);
        assert!(above.bottom() < 570.0 && above == narrow.with_max_y(above.bottom()));
    }

    #[tokio::test]
    async fn the_keyboard_belongs_to_the_side_that_was_clicked() {
        let ctx = Context::default();
        crate::theme::apply(&ctx);
        let session = Session::open("127.0.0.1:1".into(), Secret::generate(), String::new(), Arc::new(|| {}));
        let mut test = Test { ctx, panel: ChatPanel::default(), session };
        test.run(vec![]);
        assert!(!test.panel.has_keyboard());
        test.panel.toggle();
        test.run(vec![]);
        assert!(test.panel.has_keyboard() && test.write("one"));
        // These take the focus away from the field.
        test.press(Key::Escape);
        test.press(Key::Tab);
        assert!(test.panel.has_keyboard() && test.write("two"));

        test.click(PICTURE);
        assert!(!test.panel.has_keyboard() && !test.write("three"));
        test.click(PANEL);
        assert!(test.panel.has_keyboard() && test.write("four"));
        test.click(BAR);
        assert!(!test.panel.has_keyboard());
        test.click(PANEL);
        test.panel.toggle();
        assert!(!test.panel.has_keyboard());
    }
}
