//! The chat of a session, as far as it is the same at both computers: what was written, how fast, and how it looks.

pub mod alt_numbers;
mod panel;

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use cleandesk_proto::{ChatProblem, ChatText};
use serde::{Deserialize, Serialize};

pub use panel::Panel;

/// How many messages are kept. The oldest go first.
const KEPT: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    /// Set by whoever is at the viewer, for the answer to it.
    pub id: u32,
    /// Written on this side.
    pub own: bool,
    pub text: ChatText,
    pub state: State,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum State {
    /// On its way.
    Sent,
    Shown,
    Failed(ChatProblem),
}

/// What was written in this session. It is only ever in memory.
#[derive(Default)]
pub struct History {
    messages: VecDeque<Message>,
    received: u64,
}

impl History {
    pub fn add(&mut self, message: Message) {
        if self.messages.len() == KEPT {
            self.messages.pop_front();
        }
        self.received += u64::from(!message.own);
        self.messages.push_back(message);
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Message> {
        self.messages.iter()
    }

    /// How many messages the other side has written so far, also those that are not kept any more.
    pub fn received(&self) -> u64 {
        self.received
    }

    /// Notes what became of one of our own.
    pub fn answer(&mut self, id: u32, problem: Option<ChatProblem>) {
        let waiting =
            |message: &&mut Message| message.own && message.id == id && message.state == State::Sent;
        if let Some(message) = self.messages.iter_mut().rev().find(waiting) {
            message.state = problem.map_or(State::Shown, State::Failed);
        }
    }

    /// Forgets one from the other side that nobody has seen.
    pub fn withdraw(&mut self, id: u32) {
        if let Some(index) = self.messages.iter().rposition(|message| !message.own && message.id == id) {
            self.messages.remove(index);
        }
    }
}

/// Limits how fast messages go: a few at once, and then one per second.
pub struct Pace {
    /// How many can go at `since`.
    left: f32,
    most: f32,
    since: Instant,
}

impl Pace {
    /// For what someone writes here.
    pub fn sending() -> Self {
        Self::new(5.0)
    }

    /// For what comes from the other side. A connection that was stuck delivers many at once, so this one has more
    /// patience. Whoever keeps to [`Self::sending`] never gets here.
    pub fn receiving() -> Self {
        Self::new(30.0)
    }

    fn new(most: f32) -> Self {
        Self { left: most, most, since: Instant::now() }
    }

    /// How long until the next one may go. Zero if it may go now.
    pub fn wait(&self, now: Instant) -> Duration {
        Duration::from_secs_f32((1.0 - self.left_at(now)).max(0.0))
    }

    /// Counts one that goes now. Returns `false` if it may not.
    pub fn take(&mut self, now: Instant) -> bool {
        let left = self.left_at(now);
        if left < 1.0 {
            return false;
        }
        (self.left, self.since) = (left - 1.0, now);
        true
    }

    fn left_at(&self, now: Instant) -> f32 {
        (self.left + now.duration_since(self.since).as_secs_f32()).min(self.most)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flood_is_bounded() {
        let mut history = History::default();
        let mut pace = Pace::receiving();
        let start = Instant::now();
        // A thousand per second, for a thousand seconds.
        let mut taken = 0;
        for number in 0..1_000_000u32 {
            if pace.take(start + Duration::from_millis(number.into())) {
                taken += 1;
                let text = ChatText::from(number.to_string());
                history.add(Message { id: number, own: false, text, state: State::Shown });
            }
        }
        assert!((1000..=1031).contains(&taken), "{taken}");
        assert_eq!((history.iter().count(), history.received()), (KEPT, taken));
        // The newest are the ones that stay.
        assert!(history.iter().next_back().unwrap().id > 990_000);
        assert!(history.iter().next().unwrap().id > 750_000);
    }
}
