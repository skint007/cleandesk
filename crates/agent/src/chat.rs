//! The chat between everybody who is connected and whoever is at the computer. This side keeps what was written, because the
//! window for it only runs while someone wants to see it. Closing it ends its process, and the next message starts another.
//!
//! Nobody gets what was written before they came. They would also see it in the window there, so that forgets it then.
//!
//! Nothing of what is written may ever get to the log.

pub mod window;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cleandesk_chat::{History, Message, Pace, State};
use cleandesk_proto::{AgentToViewer, ChatProblem, ChatText, Participant};
use tokio::sync::{Notify, mpsc, watch};
use tokio::time::Instant;
use tracing::warn;

use crate::control::Control;
use crate::desktop::Backend;
use crate::lock;
use crate::window::Missing;
use window::{FromWindow, Keep, Start, ToWindow, Window};

/// How long the window can take to show a message. The first one has to wait for the program to start.
const SHOW_TIME: Duration = Duration::from_secs(30);
/// How many messages of others can wait for a viewer with a slow connection.
const WAITING: usize = 64;

/// The one chat of all sessions.
#[derive(Default)]
pub(crate) struct Chat(Mutex<Option<mpsc::UnboundedSender<Request>>>);

/// The part of one session. Dropping it leaves the chat. The window goes away with the last one.
pub(crate) struct Member {
    number: u64,
    room: mpsc::UnboundedSender<Request>,
    outbox: Arc<Outbox>,
    pace: Pace,
}

/// Everyone can only make a few of these, see [`Pace`].
enum Request {
    Join(Participant, Arc<Outbox>),
    Leave(u64),
    /// The one with this number has written this, and wants an answer with the other number.
    Show(u64, u32, ChatText),
    /// Someone at the computer wants to write, and has chosen the one with this number for it, or everybody.
    Open(Option<u64>),
}

impl Chat {
    /// `control` says when something is asked at the computer.
    pub fn join(&self, backend: &Backend, control: watch::Receiver<Control>, who: Participant) -> Member {
        let mut shared = lock(&self.0);
        let room = match shared.take().filter(|room| !room.is_closed()) {
            Some(room) => room,
            None => {
                let (requests, requests_rx) = mpsc::unbounded_channel();
                tokio::spawn(Room::new(backend.clone(), control).run(requests_rx));
                requests
            }
        };
        *shared = Some(room.clone());
        let (number, outbox) = (who.number, Arc::<Outbox>::default());
        let _ = room.send(Request::Join(who, outbox.clone()));
        Member { number, room, outbox, pace: Pace::receiving() }
    }

    /// Shows the window in front, so that someone can write first. Does nothing if the one with this number is gone, or
    /// everybody.
    pub fn open(&self, number: Option<u64>) {
        if let Some(room) = &*lock(&self.0) {
            let _ = room.send(Request::Open(number));
        }
    }
}

impl Member {
    /// Shows everybody what the viewer has written. Returns the answer if that is not possible. Otherwise it follows as
    /// news.
    pub fn show(&mut self, id: u32, text: ChatText) -> Option<AgentToViewer> {
        let taken = self.pace.take(std::time::Instant::now())
            && self.room.send(Request::Show(self.number, id, text)).is_ok();
        (!taken).then_some(AgentToViewer::ChatAnswer { id, problem: Some(ChatProblem::TooFast) })
    }

    /// Waits for something to tell the viewer. Safe to cancel.
    pub async fn news(&self) -> AgentToViewer {
        loop {
            if let Some(news) = lock(&self.outbox.queue).pop_front() {
                return news;
            }
            self.outbox.new.notified().await;
        }
    }
}

impl Drop for Member {
    fn drop(&mut self) {
        let _ = self.room.send(Request::Leave(self.number));
    }
}

/// What one viewer still has to hear. Nobody else waits for that.
#[derive(Default)]
struct Outbox {
    queue: Mutex<VecDeque<AgentToViewer>>,
    new: Notify,
}

impl Outbox {
    /// There is one for each message that the session has passed on, and it does not do that while it waits for the
    /// viewer. So there are not many.
    fn answer(&self, id: u32, problem: Option<ChatProblem>) {
        lock(&self.queue).push_back(AgentToViewer::ChatAnswer { id, problem });
        self.new.notify_one();
    }

    /// The same for what others have written, which can be any number. Too many are left out, but not in silence.
    fn pass_on(&self, by: Option<Participant>, text: ChatText) {
        let mut queue = lock(&self.queue);
        let waiting = queue.iter().filter(|news| !matches!(news, AgentToViewer::ChatAnswer { .. })).count();
        let last = queue.iter_mut().rev().find(|news| !matches!(news, AgentToViewer::ChatAnswer { .. }));
        match last {
            _ if waiting < WAITING => queue.push_back(AgentToViewer::Chat { by, text }),
            Some(AgentToViewer::ChatMissed(count)) => *count += 1,
            _ => queue.push_back(AgentToViewer::ChatMissed(1)),
        }
        drop(queue);
        self.new.notify_one();
    }
}

/// Does all of it, one thing after the other.
struct Room {
    backend: Backend,
    control: watch::Receiver<Control>,
    people: Vec<(Participant, Arc<Outbox>)>,
    /// What was written since the last one came. `own` is what was written at the computer.
    history: History,
    /// Counts the messages of viewers, for the window.
    messages: u32,
    /// Those that the window has not shown yet.
    waiting: Vec<Waiting>,
    /// Those that the window has not got, because something is asked there.
    held: Vec<Message>,
    is_asking: bool,
    /// When the window has to have shown the next one.
    deadline: Instant,
    window: Option<Window>,
    /// How many messages this window has sent.
    written: u32,
    /// Whether the window ever got as far as [`FromWindow::Ready`].
    worked: bool,
    /// Whether the window was started again since it last showed something.
    restarted: bool,
    /// The window belongs to the user, so it can be another program that pretends to be ours.
    pace: Pace,
}

struct Waiting {
    /// What it is called in the window.
    id: u32,
    /// Who wants to know, and what they call it.
    by: u64,
    theirs: u32,
}

impl Room {
    fn new(backend: Backend, mut control: watch::Receiver<Control>) -> Self {
        let is_asking = control.borrow_and_update().is_asking();
        Self {
            backend,
            control,
            people: Vec::new(),
            history: History::default(),
            messages: 0,
            waiting: Vec::new(),
            held: Vec::new(),
            is_asking,
            deadline: Instant::now(),
            window: None,
            written: 0,
            worked: false,
            restarted: false,
            pace: Pace::receiving(),
        }
    }

    /// Until the agent ends.
    async fn run(mut self, mut requests: mpsc::UnboundedReceiver<Request>) {
        loop {
            let said = async {
                match &mut self.window {
                    Some(window) => window.said.recv().await,
                    None => std::future::pending().await,
                }
            };
            let is_late = !self.waiting.is_empty() && !self.is_asking;
            tokio::select! {
                biased;
                // First, so that a message does not get in the way of a question that is about to come.
                Ok(()) = self.control.changed() => {
                    let is_asking = self.control.borrow_and_update().is_asking();
                    self.follow_question(is_asking).await;
                }
                request = requests.recv() => match request {
                    Some(Request::Join(who, outbox)) => self.join(who, outbox),
                    Some(Request::Leave(number)) => self.leave(number),
                    Some(Request::Show(by, id, text)) => self.show(by, id, text).await,
                    Some(Request::Open(number)) => self.open(number).await,
                    None => return,
                },
                said = said => match said {
                    Some(said) => self.hear(said),
                    None => self.replace().await,
                },
                () = tokio::time::sleep_until(self.deadline), if is_late => {
                    warn!("the chat window does not respond");
                    self.give_up(ChatProblem::NoWindow);
                }
            }
        }
    }

    fn join(&mut self, who: Participant, outbox: Arc<Outbox>) {
        let others: Vec<_> = self.waiting.iter().map(|waiting| waiting.id).collect();
        // What the window has sent by now, but is not here yet, goes to them too.
        self.history.keep(&others, u32::MAX);
        self.people.push((who, outbox));
        self.tell_people(Some(Keep { others, own: self.written }));
    }

    fn leave(&mut self, number: u64) {
        self.people.retain(|(person, _)| person.number != number);
        if self.people.is_empty() {
            // Takes the window away too.
            *self = Self::new(self.backend.clone(), self.control.clone());
        } else {
            self.tell_people(None);
        }
    }

    fn tell_people(&self, keep: Option<Keep>) {
        if let Some(window) = &self.window {
            let people = self.people.iter().map(|(person, _)| person.clone()).collect();
            window.tell_surely(ToWindow::People { people, keep });
        }
    }

    async fn show(&mut self, by: u64, id: u32, text: ChatText) {
        let Some((person, outbox)) = self.people.iter().find(|(person, _)| person.number == by) else {
            return;
        };
        if text.is_empty() {
            return outbox.answer(id, None);
        }
        for (_, other) in self.people.iter().filter(|(other, _)| other.number != by) {
            other.pass_on(Some(person.clone()), text.clone());
        }
        if self.waiting.is_empty() {
            self.deadline = Instant::now() + SHOW_TIME;
        }
        self.messages = self.messages.wrapping_add(1);
        self.waiting.push(Waiting { id: self.messages, by, theirs: id });
        let message =
            Message { id: self.messages, own: false, by: Some(person.clone()), text, state: State::Shown };
        self.history.add(message.clone());
        match &mut self.window {
            _ if self.is_asking => self.held.push(message),
            Some(window) => window.tell(ToWindow::Show(message)),
            None => self.start(false).await,
        }
    }

    /// A window that comes to the front could cover the question, so nothing new is shown while there is one.
    async fn follow_question(&mut self, is_asking: bool) {
        if std::mem::replace(&mut self.is_asking, is_asking) == is_asking {
            return;
        }
        if is_asking {
            // It could be there just after the question.
            if !self.worked {
                self.window = None;
            }
            return;
        }
        self.deadline = Instant::now() + SHOW_TIME;
        match &self.window {
            Some(window) => {
                for message in std::mem::take(&mut self.held) {
                    window.tell(ToWindow::Show(message));
                }
            }
            None if !self.waiting.is_empty() => self.start(false).await,
            None => {}
        }
    }

    async fn open(&mut self, number: Option<u64>) {
        // From a menu that was opened before.
        if !self.people.iter().any(|(person, _)| number.is_none_or(|number| person.number == number)) {
            return;
        }
        match &mut self.window {
            Some(window) => {
                window.allow_front();
                window.tell(ToWindow::Front);
            }
            None => self.start(true).await,
        }
    }

    fn hear(&mut self, said: FromWindow) {
        match said {
            FromWindow::Ready => self.worked = true,
            FromWindow::Shown(id) => {
                if let Some(index) = self.waiting.iter().position(|waiting| waiting.id == id) {
                    let waiting = self.waiting.remove(index);
                    self.restarted = false;
                    self.deadline = Instant::now() + SHOW_TIME;
                    self.answer(&waiting, None);
                }
            }
            FromWindow::Wrote(text) => {
                // Each one, because the window does so too.
                self.written = self.written.wrapping_add(1);
                if text.is_empty() || !self.pace.take(std::time::Instant::now()) {
                    return;
                }
                for (_, outbox) in &self.people {
                    outbox.pass_on(None, text.clone());
                }
                // Without a number, so that another window forgets it if somebody comes, see `Keep::own`.
                self.history.add(Message { id: 0, own: true, by: None, text, state: State::Shown });
            }
            FromWindow::Failed(reason) => {
                // It can come from another program too. Quoted, it cannot look like more than one entry.
                warn!("the chat window did not open: {:?}", cleandesk_proto::shortened(reason));
                self.give_up(ChatProblem::NoWindow);
            }
        }
    }

    /// The window has ended, most likely because someone has closed it.
    async fn replace(&mut self) {
        self.window = None;
        let worked = std::mem::take(&mut self.worked);
        // After a question, another one comes anyway if there is something to show.
        if self.waiting.is_empty() || self.is_asking {
            return;
        }
        // A message came just when they did that. Only once, because it could also be the message that ends it.
        if worked && !std::mem::replace(&mut self.restarted, true) {
            self.start(false).await;
        } else {
            self.give_up(ChatProblem::NoWindow);
        }
    }

    /// `front` says whether someone has asked for the window. Otherwise it must not get in the way.
    async fn start(&mut self, front: bool) {
        let people = self.people.iter().map(|(person, _)| person.clone()).collect();
        // Has all that it did not get yet.
        let history = self.history.iter().cloned().collect();
        self.held.clear();
        match self.backend.chat_window(Start { people, front, history }).await {
            Ok(window) => {
                if front {
                    window.allow_front();
                }
                (self.window, self.written, self.worked) = (Some(window), 0, false);
            }
            Err(Missing::NobodySignedIn) => self.give_up(ChatProblem::NobodySignedIn),
            Err(Missing::Failed) => self.give_up(ChatProblem::NoWindow),
        }
    }

    /// Tells the viewers that nobody at the computer has seen what they wrote, and forgets it.
    fn give_up(&mut self, problem: ChatProblem) {
        (self.window, self.restarted) = (None, false);
        self.held.clear();
        for waiting in std::mem::take(&mut self.waiting) {
            self.history.withdraw(waiting.id);
            self.answer(&waiting, Some(problem));
        }
    }

    fn answer(&self, waiting: &Waiting, problem: Option<ChatProblem>) {
        if let Some((_, outbox)) = self.people.iter().find(|(person, _)| person.number == waiting.by) {
            outbox.answer(waiting.theirs, problem);
        }
    }
}

#[cfg(test)]
mod tests {
    use cleandesk_proto::{CONTROL_LIMIT, MarkColor, read_msg};
    use tokio::io::DuplexStream;

    use super::*;
    use crate::desktop::{Answer, OwnKeyboard, OwnPhone};

    fn backend() -> Backend {
        let (input, tray) = (mpsc::unbounded_channel().0, mpsc::unbounded_channel().0);
        let (keyboard, phone) = <(OwnKeyboard, OwnPhone)>::default();
        Backend::TestPattern { people: 3, answer: Answer::No, input, tray, keyboard, phone }
    }

    fn person(number: u64, name: &str) -> Participant {
        Participant { number, name: name.into(), viewer: None, color: MarkColor::ALL[number as usize] }
    }

    /// A room with a window that only does what a test wants.
    struct Test {
        room: Room,
        control: watch::Sender<Control>,
        window: DuplexStream,
    }

    impl Test {
        async fn new() -> Self {
            let control = watch::Sender::new(Control::default());
            let mut room = Room::new(backend(), control.subscribe());
            let (ours, mut window) = tokio::io::duplex(1024 * 1024);
            let (output, input) = tokio::io::split(ours);
            let start = Start { people: vec![], front: false, history: vec![] };
            (room.window, room.worked) = (Some(Window::new(start, input, output, ())), true);
            let _: Start = read_msg(&mut window, window::START_LIMIT).await.unwrap();
            Self { room, control, window }
        }

        fn join(&mut self, number: u64, name: &str) -> Arc<Outbox> {
            let outbox = Arc::<Outbox>::default();
            self.room.join(person(number, name), outbox.clone());
            outbox
        }

        async fn show(&mut self, by: u64, id: u32, text: &str) {
            self.room.show(by, id, ChatText::from(text.to_owned())).await;
        }

        /// What the window gets next: the text of a message, or how many people there are and what may stay.
        async fn next(&mut self) -> String {
            let next = read_msg(&mut self.window, CONTROL_LIMIT);
            match tokio::time::timeout(Duration::from_millis(200), next).await {
                Err(_) => "nothing".into(),
                Ok(Ok(ToWindow::Show(message))) => message.text.as_str().into(),
                Ok(Ok(ToWindow::People { people, keep })) => {
                    let keep = keep.map(|keep| (keep.others, keep.own));
                    format!("{} {keep:?}", people.len())
                }
                Ok(Ok(ToWindow::Front)) => "front".into(),
                Ok(Err(_)) => "closed".into(),
            }
        }

        fn kept(&self) -> Vec<&str> {
            self.room.history.iter().map(|message| message.text.as_str()).collect()
        }

        async fn question(&mut self, is_open: bool) {
            self.control.send_modify(|control| if is_open { control.ask() } else { control.answered() });
            let is_asking = self.room.control.borrow_and_update().is_asking();
            self.room.follow_question(is_asking).await;
        }
    }

    /// Everything that waits for a viewer.
    fn heard(outbox: &Outbox) -> Vec<String> {
        let name = |news| match news {
            AgentToViewer::Chat { by, text } => {
                format!(
                    "{}: {}",
                    by.map_or("computer".into(), |person: Participant| person.name),
                    text.as_str()
                )
            }
            AgentToViewer::ChatAnswer { id, problem } => format!("{id} {problem:?}"),
            AgentToViewer::ChatMissed(count) => format!("missed {count}"),
            other => panic!("{other:?}"),
        };
        lock(&outbox.queue).drain(..).map(name).collect()
    }

    #[tokio::test]
    async fn nobody_hears_what_was_written_before_they_came() {
        let mut test = Test::new().await;
        let anna = test.join(1, "Anna");
        assert_eq!(test.next().await, "1 Some(([], 0))");
        test.show(1, 7, "one").await;
        assert_eq!(test.next().await, "one");
        test.room.hear(FromWindow::Shown(1));
        test.room.hear(FromWindow::Wrote(ChatText::from("two".to_owned())));
        test.show(1, 8, "three").await;
        assert_eq!(heard(&anna), ["7 None", "computer: two"]);
        assert_eq!(test.kept(), ["one", "two", "three"]);

        // The window has not said yet whether it has shown the last one, and it is not lost.
        let ben = test.join(2, "Ben");
        let mut next = [test.next().await, test.next().await];
        next.sort();
        assert_eq!(next, ["2 Some(([2], 1))", "three"]);
        assert_eq!((heard(&ben), test.kept()), (vec![], vec!["three"]));
        test.room.hear(FromWindow::Shown(2));
        assert_eq!((heard(&anna), heard(&ben)), (vec!["8 None".into()], vec![]));

        // This was written before the window knew of Ben. He gets it too, and the window has just heard that it may stay.
        test.room.hear(FromWindow::Wrote(ChatText::from("hello".to_owned())));
        assert_eq!(
            (heard(&anna), heard(&ben)),
            (vec!["computer: hello".into()], vec!["computer: hello".into()])
        );
        assert_eq!(test.kept(), ["three", "hello"]);

        // Both use the same numbers. Only the one who has written it gets the answer.
        test.show(2, 8, "four").await;
        test.show(1, 8, "five").await;
        assert_eq!((heard(&anna), heard(&ben)), (vec!["Ben: four".into()], vec!["Anna: five".into()]));
        test.room.hear(FromWindow::Shown(3));
        assert_eq!((heard(&anna), heard(&ben)), (vec![], vec!["8 None".into()]));
        // Somebody who leaves does not take along what they have written. Coming back is the same as coming later.
        test.room.leave(1);
        assert_eq!(test.kept(), ["three", "hello", "four", "five"]);
        test.room.hear(FromWindow::Shown(4));
        let anna = test.join(3, "Anna");
        assert_eq!((heard(&anna), test.kept()), (vec![], vec![]));

        // With the last one, everything is gone, also the window.
        test.room.hear(FromWindow::Wrote(ChatText::from("six".to_owned())));
        test.room.leave(2);
        test.room.leave(3);
        assert!(test.kept().is_empty() && test.room.window.is_none());
        while test.next().await != "closed" {}
    }

    #[tokio::test]
    async fn the_count_of_what_the_window_has_sent_is_right() {
        let mut test = Test::new().await;
        test.join(1, "Anna");
        // Nobody gets most of these, but the window has numbers for them.
        for text in std::iter::once("").chain(std::iter::repeat_n("quiet", 50)) {
            test.room.hear(FromWindow::Wrote(ChatText::from(text.to_owned())));
        }
        test.join(2, "Ben");
        assert_eq!([test.next().await, test.next().await], ["1 Some(([], 0))", "2 Some(([], 51))"]);
        // Another window starts from the beginning.
        test.room.start(false).await;
        assert!(test.room.window.is_some() && test.room.written == 0);
    }

    #[tokio::test]
    async fn no_message_covers_a_question() {
        let mut test = Test::new().await;
        let (anna, ben) = (test.join(1, "Anna"), test.join(2, "Ben"));
        while test.next().await != "nothing" {}
        test.question(true).await;
        test.show(1, 1, "one").await;
        // The others get it right away, and she hears that nobody at the computer has seen it yet.
        assert_eq!((heard(&ben), heard(&anna)), (vec!["Anna: one".into()], vec![]));
        assert_eq!(test.next().await, "nothing");
        test.question(false).await;
        assert_eq!(test.next().await, "one");
        test.room.hear(FromWindow::Shown(1));
        assert_eq!(heard(&anna), ["1 None"]);

        // A window that is only about to open would come up after the question.
        test.room.worked = false;
        test.show(1, 2, "two").await;
        test.question(true).await;
        assert!(test.room.window.is_none());
        test.show(2, 1, "three").await;
        assert!(test.room.window.is_none() && heard(&ben).len() == 1);
        // The next one gets all of it.
        test.question(false).await;
        assert!(test.room.window.is_some() && test.room.held.is_empty());
        assert_eq!((test.kept(), test.room.waiting.len()), (vec!["one", "two", "three"], 2));
        // A room that is new during a question knows that too.
        test.control.send_modify(Control::ask);
        assert!(Room::new(backend(), test.control.subscribe()).is_asking);
    }

    #[tokio::test]
    async fn a_slow_viewer_misses_something_but_knows_it() {
        let outbox = Outbox::default();
        let write = |number: usize| outbox.pass_on(None, ChatText::from(number.to_string()));
        (0..100).for_each(write);
        outbox.answer(5, None);
        write(100);
        assert_eq!(lock(&outbox.queue).len(), WAITING + 2);
        let first: Vec<_> = (0..3).map(|_| lock(&outbox.queue).pop_front()).collect();
        assert!(first.iter().all(Option::is_some));
        write(101);
        let mut rest = heard(&outbox);
        let end = rest.split_off(WAITING - 3);
        assert_eq!(rest.last().unwrap(), "computer: 63");
        assert_eq!(end, ["missed 37", "5 None", "computer: 101"]);
    }

    #[tokio::test]
    async fn one_room_for_everybody_as_long_as_somebody_is_there() {
        let (chat, control) = (Chat::default(), watch::Sender::new(Control::default()));
        let join = |number, name| chat.join(&backend(), control.subscribe(), person(number, name));
        let soon = async |member: &Member| {
            let news = tokio::time::timeout(Duration::from_secs(20), member.news()).await.unwrap();
            match news {
                AgentToViewer::Chat { by, text } => {
                    (by.map(|person| person.number), text.as_str().to_owned())
                }
                AgentToViewer::ChatAnswer { id, problem: None } => (None, id.to_string()),
                other => panic!("{other:?}"),
            }
        };
        let (mut anna, mut ben) = (join(1, "Anna"), join(2, "Ben"));
        assert!(anna.show(1, ChatText::from("hello".to_owned())).is_none());
        assert_eq!(soon(&ben).await, (Some(1), "hello".into()));
        // The simulated person answers, for everybody.
        assert_eq!(soon(&ben).await, (None, "remote Anna hello".into()));
        assert_eq!(soon(&anna).await, (None, "1".into()));
        assert_eq!(soon(&anna).await, (None, "remote Anna hello".into()));
        // One who writes too much does not use up what the others may write.
        let text = || ChatText::from("quiet".to_owned());
        assert!((0..100).filter(|id| anna.show(*id, text()).is_none()).count() < 40);
        assert!(ben.show(1, text()).is_none());
        drop((anna, ben));
        let mut cleo = join(3, "Cleo");
        assert!(cleo.show(1, text()).is_none());
        assert_eq!(soon(&cleo).await, (None, "1".into()));
    }
}
