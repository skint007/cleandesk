//! The chat of a session, as far as it is the same at both computers: what was written, how fast, and how it looks.

pub mod alt_numbers;
mod panel;

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use cleandesk_proto::{ChatProblem, ChatText, Participant};
use serde::{Deserialize, Serialize};

pub use panel::Panel;

/// How many messages are kept. The oldest go first.
const KEPT: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    /// For the answer to it.
    pub id: u32,
    /// Written on this side.
    pub own: bool,
    /// Who it is from, if it is not our own. `None` for the person at the computer.
    pub by: Option<Participant>,
    pub text: ChatText,
    pub state: State,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum State {
    /// On its way.
    Sent,
    Shown,
    Failed(ChatProblem),
    /// There is no text. This many messages did not get here.
    Missed(u32),
}

/// What someone who is connected calls themselves. That can be any name, also that of somebody else. So [`origin`] and
/// their color have to be next to it.
pub fn name_of(person: &Participant) -> String {
    in_one_line(&person.name)
}

/// The name that can be trusted, if it is another one. Never in the same line, because a name can look like both of them.
pub fn origin(person: &Participant) -> Option<String> {
    person.viewer.as_ref().map(|viewer| format!("Connecting from {}", in_one_line(viewer)))
}

fn in_one_line(name: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Who has written a message of somebody else. `computer` is for the person at the computer.
pub fn author(message: &Message, computer: &str) -> String {
    message.by.as_ref().map_or_else(|| computer.to_owned(), name_of)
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

    /// Notes that this many messages are missing here. Several in a row are one gap.
    pub fn miss(&mut self, count: u32) {
        if let Some(Message { state: State::Missed(before), .. }) = self.messages.back_mut() {
            *before = before.saturating_add(count);
            return;
        }
        let (text, state) = (ChatText::from(String::new()), State::Missed(count));
        self.add(Message { id: 0, own: false, by: None, text, state });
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

    /// Forgets all but those from others that have one of these numbers, and our own with a higher number than `own`.
    pub fn keep(&mut self, others: &[u32], own: u32) {
        self.messages.retain(|message| match message.own {
            true => message.id > own,
            false => others.contains(&message.id),
        });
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

/// A [`Pace::receiving`] for each of those who write, by the number of who it is.
#[derive(Default)]
pub struct Paces(HashMap<Option<u64>, Pace>);

impl Paces {
    /// More than that cannot write at the same time.
    const MOST: usize = 64;

    /// Counts one that comes now. Returns `false` if it may not.
    pub fn take(&mut self, by: Option<u64>, now: Instant) -> bool {
        if self.0.len() >= Self::MOST && !self.0.contains_key(&by) {
            // Forgotten, those who have not written lately are as they were at first.
            self.0.retain(|_, pace| pace.left_at(now) < pace.most);
            if self.0.len() >= Self::MOST {
                return false;
            }
        }
        self.0.entry(by).or_insert_with(Pace::receiving).take(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nobody_uses_up_the_pace_of_others() {
        let (mut paces, now) = (Paces::default(), Instant::now());
        let taken = (0..1000).filter(|_| paces.take(Some(1), now)).count();
        assert_eq!(taken, 30);
        assert!(paces.take(Some(2), now) && paces.take(None, now));
        // Made-up people do not use up the memory.
        let taken = (100..10_000).filter(|number| paces.take(Some(*number), now)).count();
        assert!(taken < Paces::MOST && paces.0.len() == Paces::MOST);
        assert!(paces.take(Some(5), now + Duration::from_secs(60)));
    }

    #[test]
    fn a_gap_is_one_entry() {
        let mut history = History::default();
        let message =
            || Message { id: 0, own: false, by: None, text: "a".to_owned().into(), state: State::Shown };
        for count in [2, 3, u32::MAX] {
            history.miss(count);
        }
        history.add(message());
        history.miss(1);
        let states: Vec<_> = history.iter().map(|message| message.state).collect();
        assert_eq!(states, [State::Missed(u32::MAX), State::Shown, State::Missed(1)]);
    }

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
                history.add(Message { id: number, own: false, by: None, text, state: State::Shown });
            }
        }
        assert!((1000..=1031).contains(&taken), "{taken}");
        assert_eq!((history.iter().count(), history.received()), (KEPT, taken));
        // The newest are the ones that stay.
        assert!(history.iter().next_back().unwrap().id > 990_000);
        assert!(history.iter().next().unwrap().id > 750_000);
    }
}
