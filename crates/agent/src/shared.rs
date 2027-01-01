//! The desktop that all sessions share. The first one opens it, and it ends with the last one.
//!
//! Each session has a [`Seat`]. Who of them may do what is decided in [`crate::control`], and this does what follows from
//! that. What someone leaves behind when they lose control or leave is only their own.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex, Weak};

use anyhow::Result;
use cleandesk_proto::{
    AgentToViewer, ControlWish, Cursor, Everyone, InputEvent, Mark, MouseButton, Participant, PersonId,
    Point, keys,
};
use tokio::sync::{MutexGuard, mpsc, watch};
use tokio::time::Instant;

use crate::call::SETTLE;
use crate::control::{ASKED, Control, Right};
use crate::desktop::{Caller, Clipboard, Desktop, Frames, InputLock, Marks, Screens};
use crate::lock;

/// Knows the desktop, but does not keep it open. Only the seats do that, so nothing is captured without one.
#[derive(Default)]
pub(crate) struct SharedDesktop {
    /// Locked while it opens.
    opening: tokio::sync::Mutex<()>,
    open: Mutex<Weak<Open>>,
    /// Who is here and who controls. Changes at once, and [`Open::hands`] makes sure that nobody can do anything before
    /// the rest has followed.
    control: watch::Sender<Control>,
    /// By the number of the session.
    marks: Mutex<Vec<(u64, Marks)>>,
    pub turns: Arc<Turns>,
}

struct Open {
    desktop: Desktop,
    hands: tokio::sync::Mutex<Hands>,
}

/// What the one who controls does to the desktop. Nobody can do anything without locking this.
#[derive(Default)]
struct Hands {
    /// The turn that they belong to, see [`Control::turn`]. They have to be cleaned up once it is over.
    turn: Option<u64>,
    held: Held,
}

impl SharedDesktop {
    /// Gives `caller` a seat at the desktop that is open, or opens one. `open` is not used if there is one already.
    /// `number` is the one of the session.
    pub async fn join(
        self: &Arc<Self>,
        open: impl Future<Output = Result<Desktop>>,
        number: u64,
        caller: &Caller,
    ) -> Result<Seat> {
        // Whoever comes while it opens waits for it. If that fails, or the one who opens it leaves, it is their turn to
        // try.
        let _opening = self.opening.lock().await;
        // One that has ended by itself is no use, even if somebody has not noticed that yet.
        let is_usable = |open: &Arc<Open>| !open.desktop.is_over();
        let there = lock(&self.open).upgrade().filter(is_usable);
        let open = match there {
            Some(open) => open,
            None => {
                let open = Arc::new(Open { desktop: open.await?, hands: Default::default() });
                *lock(&self.open) = Arc::downgrade(&open);
                open
            }
        };
        Ok(Seat::new(self.clone(), open, number, caller))
    }

    /// Whether the session with this number may do that now. Fails with the reason.
    pub fn may(&self, number: u64, what: Right) -> Result<(), &'static str> {
        self.control.borrow().may(number, what)
    }

    /// For those who have to know when something changes.
    pub fn follow(&self) -> watch::Receiver<Control> {
        self.control.subscribe()
    }

    /// Tells everybody if something is different after that.
    fn change<T>(&self, change: impl FnOnce(&mut Control) -> T) -> T {
        let mut result = None;
        self.control.send_if_modified(|control| {
            let before = control.clone();
            result = Some(change(control));
            *control != before
        });
        result.expect("it was called")
    }

    /// Asks something at the computer. Nobody who is connected can answer it, or cover it. One at a time, see
    /// [`Turns`].
    pub async fn ask<T>(self: &Arc<Self>, question: impl Future<Output = T>) -> T {
        let _turn = self.turns.lock().await;
        let pause = self.pause(ASKED).await;
        if pause.was_open {
            tokio::time::sleep(SETTLE).await;
        }
        question.await
    }

    /// Lets go of everything and ignores all input and marks, until the result is dropped. Something is asked at the
    /// computer, so its own keyboard and mouse have to work too. `reason` is why they cannot be locked.
    ///
    /// Everything that was done before has happened when this returns. But it can take up to [`SETTLE`] until the last
    /// click has reached a window.
    pub async fn pause(self: &Arc<Self>, reason: &str) -> Pause {
        self.change(Control::ask);
        let mut pause = Pause { desktop: self.clone(), is_free: true, was_open: false };
        for (_, marks) in lock(&self.marks).iter() {
            marks.send(Mark::Pointer(None));
            marks.send(Mark::Clear);
        }
        let open = lock(&self.open).upgrade();
        if let Some(open) = open {
            pause.was_open = true;
            let Desktop { input, lock, .. } = &open.desktop;
            let mut hands = open.hands(&self.control).await;
            let_go(&mut hands.held, input).await;
            pause.is_free = if lock.is_wanted() { lock.refuse(reason).await } else { lock.end().await };
        }
        pause
    }
}

/// Held while whoever is at the computer is asked something, whatever it is. Two questions at the same time could be right
/// over each other, and a click would be for the wrong one.
pub(crate) type Turns = tokio::sync::Mutex<()>;

/// See [`SharedDesktop::pause`].
pub(crate) struct Pause {
    desktop: Arc<SharedDesktop>,
    /// The computer's own keyboard and mouse are not locked any more.
    pub is_free: bool,
    /// Somebody was there who could have done something.
    was_open: bool,
}

impl Drop for Pause {
    fn drop(&mut self) {
        self.desktop.change(Control::answered);
    }
}

impl Open {
    /// Waits until nobody else is doing anything, and lets go of what someone holds who has lost control. If this is
    /// dropped in the middle of that, the next one goes on with it.
    async fn hands(&self, control: &watch::Sender<Control>) -> MutexGuard<'_, Hands> {
        let mut hands = self.hands.lock().await;
        let turn = control.borrow().turn();
        if hands.turn != turn {
            if hands.turn.is_some() {
                self.desktop.clipboard.end();
                // First, because whoever sits there needs their keyboard and mouse back.
                self.desktop.lock.end().await;
                let_go(&mut hands.held, &self.desktop.input).await;
            }
            hands.turn = turn;
        }
        hands
    }
}

/// What one person can do at a time.
pub(crate) enum Action {
    Input(InputEvent),
    ShareClipboard(bool),
    Clipboard(String),
    /// A position in the last list of screens that this session got.
    SelectScreen(usize),
    LockInput(bool),
}

/// What one session has of the desktop.
pub(crate) struct Seat {
    shared: Arc<SharedDesktop>,
    open: Arc<Open>,
    number: u64,
    caller: Caller,
    clipboard: Clipboard,
    screens: Screens,
    lock: InputLock,
    changes: watch::Receiver<Control>,
    /// What the viewer knows, without the times.
    told: Option<Everyone>,
    /// What it has to hear next.
    waiting: VecDeque<AgentToViewer>,
}

impl Seat {
    fn new(shared: Arc<SharedDesktop>, open: Arc<Open>, number: u64, caller: &Caller) -> Self {
        let desktop = &open.desktop;
        Self {
            clipboard: desktop.clipboard.another(),
            screens: desktop.screens.another(),
            lock: desktop.lock.another(caller.who()),
            changes: shared.control.subscribe(),
            told: None,
            waiting: VecDeque::new(),
            shared,
            open,
            number,
            caller: caller.clone(),
        }
    }

    /// The session starts. From now on, the others see who it is. `takes_over` is what the server says about them.
    pub fn enter(&mut self, person: PersonId, takes_over: bool) {
        let color = self.shared.change(|control| control.join(self.number, person, &self.caller, takes_over));
        let marks = (self.open.desktop.marks)(self.caller.who(), color);
        lock(&self.shared.marks).push((self.number, marks));
        self.changes.mark_changed();
    }

    /// The pictures, starting with the one that is there.
    pub fn frames(&self) -> Frames {
        self.open.desktop.frames.clone()
    }

    /// Where the pointer is on the screen that is shown.
    pub fn pointer(&self) -> watch::Receiver<Option<Point>> {
        self.screens.pointer.clone()
    }

    /// What it looks like.
    pub fn cursor(&self) -> watch::Receiver<Cursor> {
        self.screens.cursor.clone()
    }

    pub fn may(&self, what: Right) -> Result<(), &'static str> {
        self.shared.may(self.number, what)
    }

    /// Everything that only one person can do at a time goes through here, and nowhere else. Ignored if they may not.
    pub async fn control(&mut self, action: Action) {
        let input = &self.open.desktop.input;
        let mut hands = self.open.hands(&self.shared.control).await;
        // Only asked now, because that can have changed while we waited.
        match action {
            Action::Input(event) => {
                if self.may(Right::Input).is_ok() {
                    hands.held.pass_on(event, input).await;
                }
            }
            Action::ShareClipboard(share) => {
                self.clipboard.share(share && self.may(Right::Clipboard).is_ok());
            }
            Action::Clipboard(text) => {
                if self.may(Right::Clipboard).is_ok() {
                    self.clipboard.set(text);
                }
            }
            Action::SelectScreen(position) => {
                if self.may(Right::Screen).is_ok() {
                    // What is held belongs to the old screen.
                    hands.held.pass_on(InputEvent::ReleaseAll, input).await;
                    self.screens.select(position);
                }
            }
            Action::LockInput(true) => match self.may(Right::Lock) {
                Ok(()) => self.lock.set(true),
                Err(reason) => self.lock.deny(reason),
            },
            Action::LockInput(false) => self.lock.set(false),
        }
    }

    /// Does what they want about who controls.
    pub async fn wish(&mut self, wish: ControlWish) {
        let (number, now) = (self.number, Instant::now());
        self.shared.change(|control| {
            control.hear(number);
            match wish {
                ControlWish::Take => control.take(number, now),
                ControlWish::GiveUp => control.give_up(number, now),
                ControlWish::Answer { request, hand_over } => control.answer(number, request, hand_over, now),
            }
        });
        self.clean_up().await;
    }

    /// Lets go of what someone holds who has lost control. This also happens before anybody else does something, but
    /// maybe nobody does.
    pub async fn clean_up(&self) {
        drop(self.open.hands(&self.shared.control).await);
    }

    /// Whether they have a call, or are about to. Returns `false` if they want one and somebody else has it.
    pub fn calls(&self, is_on: bool) -> bool {
        self.shared.change(|control| control.set_call(self.number, is_on))
    }

    /// Whether somebody else has a call, or is about to have one.
    pub fn others_call(&self) -> bool {
        self.shared.control.borrow().others_call(self.number)
    }

    /// What the others see of them.
    pub fn participant(&self) -> Option<Participant> {
        self.shared.control.borrow().participant(self.number)
    }

    /// Everybody has marks of their own.
    pub fn mark(&self, mark: Mark) {
        // Locked first, so that none can come after a pause has removed them.
        let marks = lock(&self.shared.marks);
        if self.may(Right::Mark).is_ok()
            && let Some((_, own)) = marks.iter().find(|(number, _)| *number == self.number)
        {
            own.send(mark);
        }
    }

    /// Waits for something to tell the viewer. `None` once the desktop has ended by itself, for example because someone
    /// there does not want to share it any more.
    pub async fn news(&mut self) -> Option<AgentToViewer> {
        loop {
            if let Some(news) = self.waiting.pop_front() {
                return Some(news);
            }
            let deadline = self.shared.control.borrow().deadline();
            let late = async {
                match deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            // Whatever follows from one of these must not wait, because this can be dropped then.
            tokio::select! {
                text = self.clipboard.copied() => {
                    // Copied just before they have lost control.
                    if self.may(Right::Clipboard).is_ok() {
                        return Some(AgentToViewer::Clipboard(text));
                    }
                }
                (all, shown) = self.screens.changed() => {
                    return Some(AgentToViewer::Screens { all, selected: shown as u32 });
                }
                lock = self.lock.changed() => return Some(AgentToViewer::Lock(lock)),
                Ok(()) = self.changes.changed() => self.look(),
                // All of them do that, because anyone's viewer can be stuck.
                () = late => self.shared.change(|control| control.expire(Instant::now())),
                () = self.open.desktop.input.closed() => return None,
            }
        }
    }

    /// Finds out what is new about who is here and who controls.
    fn look(&mut self) {
        let (number, now) = (self.number, Instant::now());
        let (why, everyone) =
            self.shared.change(|control| (control.take_news(number), control.everyone(number, now)));
        self.waiting.extend(why.map(AgentToViewer::NoControl));
        let mut known = everyone.clone();
        for request in &mut known.requests {
            request.left = 0;
        }
        if self.told.as_ref() != Some(&known) {
            self.told = Some(known);
            self.waiting.push_back(AgentToViewer::Everyone(everyone));
        }
    }

    /// To be called at the end of a session. Once this returns, nothing that it did is still about to happen.
    pub async fn leave(self) {
        self.shared.change(|control| control.leave(self.number, Instant::now()));
        // A click that is still waiting could answer the question about the next one, who can be the same.
        self.clean_up().await;
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        self.shared.change(|control| control.leave(self.number, Instant::now()));
        lock(&self.shared.marks).retain(|(number, _)| *number != self.number);
    }
}

/// Lets go of what the viewer holds, and waits until everything has happened that it did.
async fn let_go(held: &mut Held, input: &mpsc::Sender<InputEvent>) {
    held.pass_on(InputEvent::ReleaseAll, input).await;
    // Does nothing itself, but once it was taken, the one before is done. This ends, because a desktop that does not
    // respond to input ends too.
    let _ = input.send(InputEvent::ReleaseAll).await;
    let _ = input.reserve_many(input.max_capacity()).await;
}

/// Remembers what the viewer is holding down so nothing stays stuck when it disconnects.
#[derive(Default)]
struct Held {
    keys: HashSet<u16>,
    buttons: HashSet<MouseButton>,
}

impl Held {
    /// Gives an event from the viewer to the desktop. If this is dropped while the desktop is busy, what was not
    /// delivered counts as not done, so a key whose release was waiting is still held.
    async fn pass_on(&mut self, event: InputEvent, input: &mpsc::Sender<InputEvent>) {
        for event in self.allowed(event) {
            if input.send(event).await.is_err() {
                return;
            }
            self.delivered(event);
        }
    }

    /// Turns an event from the viewer into the events to inject.
    fn allowed(&self, event: InputEvent) -> Vec<InputEvent> {
        match event {
            InputEvent::Key { code, .. } if code == 0 || code > keys::MAX_KEY => vec![],
            // Something pressed before the viewer connected is not ours to release.
            InputEvent::Key { code, pressed: false } if !self.keys.contains(&code) => vec![],
            InputEvent::PointerButton { button, pressed: false } if !self.buttons.contains(&button) => {
                vec![]
            }
            InputEvent::Scroll { dx, dy } if !dx.is_finite() || !dy.is_finite() => vec![],
            InputEvent::Scroll { dx, dy } => {
                // Far more than one movement of a wheel, and safe to convert to any platform's units.
                vec![InputEvent::Scroll { dx: dx.clamp(-100.0, 100.0), dy: dy.clamp(-100.0, 100.0) }]
            }
            InputEvent::ReleaseAll => {
                let keys = self.keys.iter().map(|&code| InputEvent::Key { code, pressed: false });
                let buttons = self.buttons.iter();
                let buttons = buttons.map(|&button| InputEvent::PointerButton { button, pressed: false });
                keys.chain(buttons).collect()
            }
            _ => vec![event],
        }
    }

    fn delivered(&mut self, event: InputEvent) {
        match event {
            InputEvent::Key { code, pressed: true } => _ = self.keys.insert(code),
            InputEvent::Key { code, pressed: false } => _ = self.keys.remove(&code),
            InputEvent::PointerButton { button, pressed: true } => _ = self.buttons.insert(button),
            InputEvent::PointerButton { button, pressed: false } => _ = self.buttons.remove(&button),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use anyhow::bail;
    use cleandesk_proto::{MarkColor, NoControl, Screen};
    use tokio::sync::oneshot;

    use super::*;
    use crate::desktop::{Bell, ClipboardBackend, Frame, OwnKeyboard, Queue, ScreensBackend};
    use crate::video::frame_channel;

    /// The other side of a desktop that only does what a test wants. It ends if this is dropped.
    struct Computer {
        frames: watch::Sender<Option<Arc<Frame>>>,
        input: mpsc::Receiver<InputEvent>,
        screens: ScreensBackend,
        keyboard: OwnKeyboard,
        clipboard: ClipboardBackend,
        /// Whose marks could be seen.
        marks: Arc<Mutex<Vec<String>>>,
        queues: Arc<Mutex<Vec<Queue>>>,
    }

    impl Computer {
        fn new() -> (Desktop, Self) {
            let (frame_tx, frames) = frame_channel();
            let (input, input_rx) = mpsc::channel(16);
            let (screens, backend) = Screens::new(None);
            backend.report(vec![(1, Screen { width: 2, height: 2 }), (2, Screen { width: 4, height: 2 })]);
            let keyboard = OwnKeyboard::default();
            let (names, queues) = (Arc::<Mutex<Vec<String>>>::default(), Arc::<Mutex<Vec<Queue>>>::default());
            let marks = Box::new({
                let (names, queues) = (names.clone(), queues.clone());
                move |who: &str, _: MarkColor| {
                    let (marks, queue) = Marks::new(Bell::new().0);
                    lock(&names).push(who.to_owned());
                    lock(&queues).push(queue);
                    marks
                }
            });
            let (clipboard, clipboard_backend) = Clipboard::new();
            let own_lock = InputLock::new(keyboard.clone());
            let desktop = Desktop { frames, input, clipboard, screens, marks, lock: own_lock };
            let (input, screens, clipboard) = (input_rx, backend, clipboard_backend);
            let computer =
                Self { frames: frame_tx, input, screens, keyboard, clipboard, marks: names, queues };
            (desktop, computer)
        }

        /// What someone has shown since the last time.
        fn seen(&self, who: &str) -> Vec<Mark> {
            let index = lock(&self.marks).iter().rposition(|name| name == who).unwrap();
            lock(&self.queues)[index].marks.try_iter().collect()
        }

        fn show(&self, value: u8) {
            let frame = Frame { screen: 0, width: 2, height: 2, bgra: vec![value; 16] };
            self.frames.send_replace(Some(Arc::new(frame)));
        }

        /// Everything that the sessions did, other than [`InputEvent::ReleaseAll`], which does nothing.
        fn done(&mut self) -> Vec<InputEvent> {
            std::iter::from_fn(|| self.input.try_recv().ok())
                .filter(|event| *event != InputEvent::ReleaseAll)
                .collect()
        }
    }

    fn caller(name: &str) -> Caller {
        Caller::new(name, "viewer")
    }

    fn key(code: u16, pressed: bool) -> InputEvent {
        InputEvent::Key { code, pressed }
    }

    /// Fails instead of waiting forever.
    async fn soon<T>(work: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(20), work).await.expect("this takes too long")
    }

    /// The next picture that this reader gets.
    async fn picture(frames: &mut Frames) -> u8 {
        soon(frames.changed()).await.unwrap();
        frames.borrow_and_update().as_ref().unwrap().bgra[0]
    }

    /// What nobody may have to do.
    async fn open_another() -> Result<Desktop> {
        panic!("there is one already")
    }

    const ANNA: u64 = 1;
    const BEN: u64 = 2;
    const CLEO: u64 = 3;

    async fn join(
        shared: &Arc<SharedDesktop>,
        open: impl Future<Output = Result<Desktop>>,
        number: u64,
    ) -> Result<Seat> {
        let name = ["Anna", "Ben", "Cleo"][number as usize - 1];
        let mut seat = shared.join(open, number, &caller(name)).await?;
        // Cleo is an admin.
        seat.enter(name.into(), number == CLEO);
        Ok(seat)
    }

    /// Two people at a computer. Anna controls it.
    async fn two() -> (Arc<SharedDesktop>, Computer, Seat, Seat) {
        let shared = Arc::<SharedDesktop>::default();
        let (desktop, computer) = Computer::new();
        let mut anna = join(&shared, async { Ok(desktop) }, ANNA).await.unwrap();
        let ben = join(&shared, open_another(), BEN).await.unwrap();
        anna.wish(ControlWish::Take).await;
        (shared, computer, anna, ben)
    }

    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        let started = Instant::now();
        while !done() {
            assert!(started.elapsed() < Duration::from_secs(20), "timed out: {what}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// What the session hears until `pick` accepts something.
    async fn hears<T>(seat: &mut Seat, mut pick: impl FnMut(AgentToViewer) -> Option<T>) -> T {
        soon(async {
            loop {
                if let Some(found) = pick(seat.news().await.expect("it has ended")) {
                    return found;
                }
            }
        })
        .await
    }

    /// Until this one has control there, or nobody.
    async fn sees(seat: &mut Seat, controls: Option<u64>) {
        hears(seat, |news| match news {
            AgentToViewer::Everyone(everyone) => (everyone.controls == controls).then_some(()),
            _ => None,
        })
        .await;
    }

    fn button(pressed: bool) -> InputEvent {
        InputEvent::PointerButton { button: MouseButton::Left, pressed }
    }

    /// Runs this while the computer does what it is told, and returns what that was. Letting go waits for that.
    async fn meanwhile(computer: &mut Computer, work: impl Future<Output = ()>) -> Vec<InputEvent> {
        let mut work = std::pin::pin!(work);
        let mut done = Vec::new();
        soon(async {
            loop {
                tokio::select! {
                    biased;
                    event = computer.input.recv() => done.extend(event),
                    () = &mut work => break,
                }
            }
        })
        .await;
        done.extend(computer.done());
        done.retain(|event| *event != InputEvent::ReleaseAll);
        done
    }

    #[tokio::test]
    async fn one_leaves_and_the_other_goes_on() {
        let (shared, mut computer, mut anna, mut ben) = two().await;
        assert_eq!(*lock(&computer.marks), ["Anna", "Ben"]);
        computer.show(1);
        let mut cleo = join(&shared, open_another(), CLEO).await.unwrap();
        // Also the one who came later, although nothing has changed since.
        let (mut annas, mut bens, mut cleos) = (anna.frames(), ben.frames(), cleo.frames());
        assert_eq!([picture(&mut annas).await, picture(&mut bens).await, picture(&mut cleos).await], [1; 3]);

        // Only Anna can do something, and Ben lets go of nothing.
        ben.control(Action::Input(key(keys::B, true))).await;
        anna.control(Action::Input(key(keys::A, true))).await;
        anna.control(Action::Input(button(true))).await;
        ben.control(Action::Input(key(keys::A, false))).await;
        ben.control(Action::LockInput(true)).await;
        anna.control(Action::LockInput(true)).await;
        until("the lock", || computer.keyboard.is_locked()).await;
        ben.control(Action::LockInput(false)).await;
        // Those who only watch take nothing along.
        drop(bens);
        assert_eq!(meanwhile(&mut computer, ben.leave()).await, [key(keys::A, true), button(true)]);
        assert!(computer.keyboard.is_locked() && !computer.frames.is_closed());

        // Leaving waits until what she did has happened.
        drop(annas);
        assert_eq!(meanwhile(&mut computer, anna.leave()).await, [key(keys::A, false), button(false)]);
        assert!(!computer.keyboard.is_locked() && !computer.frames.is_closed());
        computer.show(2);
        assert_eq!(picture(&mut cleos).await, 2);
        cleo.wish(ControlWish::Take).await;
        cleo.control(Action::Input(key(keys::B, true))).await;
        assert_eq!(computer.done(), [key(keys::B, true)]);

        // With the last one, everything ends.
        cleo.control(Action::LockInput(true)).await;
        until("the lock", || computer.keyboard.is_locked()).await;
        drop(cleos);
        drop(cleo);
        assert!(computer.frames.is_closed() && lock(&shared.marks).is_empty());
        until("the end of the lock", || !computer.keyboard.is_locked()).await;
        while computer.input.recv().await.is_some() {}
    }

    #[tokio::test]
    async fn nothing_is_left_over_for_the_next_one() {
        // Handed over, given back, and taken by an admin who got no answer.
        for way in 0..3 {
            let (shared, mut computer, mut anna, mut ben) = two().await;
            if way == 2 {
                drop(std::mem::replace(&mut ben, join(&shared, open_another(), CLEO).await.unwrap()));
            }
            anna.control(Action::Input(key(keys::A, true))).await;
            anna.control(Action::ShareClipboard(true)).await;
            anna.control(Action::LockInput(true)).await;
            until("the lock", || computer.keyboard.is_locked()).await;
            computer.keyboard.get_stuck(true);
            assert_eq!(computer.done(), [key(keys::A, true)]);
            ben.wish(ControlWish::Take).await;
            let request = hears(&mut anna, |news| match news {
                AgentToViewer::Everyone(everyone) => everyone.requests.first().map(|open| open.number),
                _ => None,
            })
            .await;

            // The lock takes a moment to end, and until then Ben cannot do anything.
            let keyboard = computer.keyboard.clone();
            let changing = async {
                match way {
                    0 => anna.wish(ControlWish::Answer { request, hand_over: true }).await,
                    1 => anna.wish(ControlWish::GiveUp).await,
                    // Anna's viewer is stuck, so her session does nothing at all.
                    _ => sees(&mut ben, Some(CLEO)).await,
                }
                ben.control(Action::Input(key(keys::B, true))).await;
                assert!(!keyboard.is_locked());
            };
            let unlocking = async {
                until("the change", || shared.control.borrow().turn() == Some(2)).await;
                tokio::time::sleep(Duration::from_millis(100)).await;
                keyboard.get_stuck(false);
            };
            let both = async { _ = tokio::join!(changing, unlocking) };
            let done = meanwhile(&mut computer, both).await;
            assert_eq!(done, [key(keys::A, false), key(keys::B, true)], "{way}");
            // What was copied there is not for her any more.
            assert!(computer.clipboard.period().is_none());
            anna.control(Action::ShareClipboard(true)).await;
            anna.control(Action::Input(button(true))).await;
            assert!(computer.clipboard.period().is_none() && computer.done().is_empty());
            ben.control(Action::ShareClipboard(true)).await;
            assert!(computer.clipboard.period().is_some());
        }
    }

    #[tokio::test]
    async fn losing_control_does_not_depend_on_the_one_who_loses_it() {
        // The one who takes over goes away in the middle of it. The next one goes on with it.
        let (shared, mut computer, mut anna, mut ben) = two().await;
        anna.control(Action::Input(key(keys::A, true))).await;
        anna.control(Action::LockInput(true)).await;
        until("the lock", || computer.keyboard.is_locked()).await;
        computer.keyboard.get_stuck(true);
        let leaving = tokio::time::timeout(Duration::from_millis(50), anna.wish(ControlWish::GiveUp));
        assert!(leaving.await.is_err());
        assert_eq!(computer.done(), [key(keys::A, true)]);
        computer.keyboard.get_stuck(false);
        let next = async {
            ben.wish(ControlWish::Take).await;
            ben.control(Action::Input(key(keys::B, true))).await;
        };
        assert_eq!(meanwhile(&mut computer, next).await, [key(keys::A, false), key(keys::B, true)]);

        // A session that has crashed.
        drop(ben);
        assert_eq!(shared.control.borrow().turn(), None);
        let cleaning = async { anna.clean_up().await };
        assert_eq!(meanwhile(&mut computer, cleaning).await, [key(keys::B, false)]);
    }

    #[tokio::test]
    async fn a_question_stops_everybody() {
        let (shared, mut computer, mut anna, mut ben) = two().await;
        for seat in [&mut anna, &mut ben] {
            seat.control(Action::Input(key(keys::A, true))).await;
        }
        anna.control(Action::LockInput(true)).await;
        until("the lock", || computer.keyboard.is_locked()).await;
        ben.mark(Mark::Undo);
        assert_eq!((computer.done(), computer.seen("Ben")), (vec![key(keys::A, true)], vec![Mark::Undo]));

        let (answer, answered) = oneshot::channel::<()>();
        let (is_asked, asked) = oneshot::channel();
        let asking = tokio::spawn({
            let shared = shared.clone();
            async move {
                let question = async {
                    let _ = is_asked.send(());
                    answered.await.is_ok()
                };
                shared.ask(question).await
            }
        });
        // It opens only once nothing that they did can reach it, and whoever is there can answer.
        let released = meanwhile(&mut computer, async { asked.await.unwrap() }).await;
        assert_eq!(released, [key(keys::A, false)]);
        assert!(!computer.keyboard.is_locked());
        for name in ["Anna", "Ben"] {
            assert_eq!(computer.seen(name).last(), Some(&Mark::Clear), "{name}");
        }
        // It also counts for someone who takes control now, or who has just come.
        meanwhile(&mut computer, anna.wish(ControlWish::GiveUp)).await;
        let mut cleo = join(&shared, open_another(), CLEO).await.unwrap();
        cleo.wish(ControlWish::Take).await;
        for seat in [&mut anna, &mut ben, &mut cleo] {
            seat.control(Action::Input(key(keys::A, true))).await;
            seat.control(Action::LockInput(true)).await;
            seat.mark(Mark::Undo);
        }
        assert!(computer.done().is_empty() && !computer.keyboard.is_locked());
        assert!(["Anna", "Ben", "Cleo"].iter().all(|name| computer.seen(name).is_empty()));

        // Another question is still open after the first one.
        let mut pause = None;
        meanwhile(&mut computer, async { pause = Some(shared.pause("because").await) }).await;
        answer.send(()).unwrap();
        assert!(soon(asking).await.unwrap());
        cleo.control(Action::Input(key(keys::A, true))).await;
        assert!(computer.done().is_empty());
        drop(pause);
        cleo.control(Action::Input(key(keys::A, true))).await;
        cleo.mark(Mark::Undo);
        assert_eq!(computer.done(), [key(keys::A, true)]);
        assert_eq!(computer.seen("Cleo").last(), Some(&Mark::Undo));
        // Whoever is asked about leaves before there is an answer.
        let asking =
            tokio::time::timeout(Duration::from_millis(700), shared.ask(std::future::pending::<()>()));
        meanwhile(&mut computer, async { assert!(asking.await.is_err()) }).await;
        cleo.control(Action::Input(key(keys::B, true))).await;
        assert_eq!(computer.done(), [key(keys::B, true)]);
    }

    #[tokio::test]
    async fn one_question_after_the_other() {
        let (shared, mut computer, _anna, _ben) = two().await;
        let log = Mutex::new(Vec::new());
        let ask = |name: &'static str| {
            let log = &log;
            shared.ask(async move {
                lock(log).push(format!("{name}?"));
                tokio::time::sleep(Duration::from_millis(30)).await;
                lock(log).push(format!("{name}!"));
            })
        };
        // The one who leaves while they wait is not asked about, and does not keep the next one waiting.
        let gone = tokio::time::timeout(Duration::from_millis(10), ask("Cleo"));
        meanwhile(&mut computer, async { _ = tokio::join!(ask("Dora"), gone, ask("Eve")) }).await;
        assert_eq!(*lock(&log), ["Dora?", "Dora!", "Eve?", "Eve!"]);
    }

    #[tokio::test]
    async fn all_hear_of_changes() {
        let (_shared, mut computer, mut anna, mut ben) = two().await;
        let shows = async |seat: &mut Seat, screen| {
            hears(seat, |news| match news {
                AgentToViewer::Screens { selected, all } if selected == screen => Some(all.len()),
                _ => None,
            })
            .await
        };
        assert_eq!((shows(&mut anna, 0).await, shows(&mut ben, 0).await), (2, 2));
        // Anna controls, so Ben cannot choose.
        ben.control(Action::SelectScreen(1)).await;
        assert_eq!(computer.screens.shown(), Some(1));
        meanwhile(&mut computer, anna.wish(ControlWish::GiveUp)).await;
        ben.control(Action::SelectScreen(1)).await;
        shows(&mut anna, 1).await;
        shows(&mut ben, 1).await;
        assert_eq!(computer.screens.shown(), Some(2));

        // Only the one who wanted it hears why not.
        ben.control(Action::LockInput(true)).await;
        let why = |news| match news {
            AgentToViewer::Lock(lock) => lock.reason,
            _ => None,
        };
        assert!(hears(&mut ben, why).await.contains("only whoever controls"));
        anna.wish(ControlWish::Take).await;
        ben.wish(ControlWish::Take).await;
        let request = hears(&mut anna, |news| match news {
            AgentToViewer::Everyone(everyone) => everyone.requests.first().cloned(),
            AgentToViewer::Lock(lock) => {
                assert_eq!(lock.reason, None);
                None
            }
            _ => None,
        })
        .await;
        assert!(request.by == BEN && request.left > 5000 && !request.takes_over);
        anna.wish(ControlWish::Answer { request: request.number, hand_over: false }).await;
        let declined = |news| matches!(news, AgentToViewer::NoControl(NoControl::Declined)).then_some(());
        hears(&mut ben, declined).await;
        // Nothing more happens without a reason.
        for seat in [&mut anna, &mut ben] {
            let quiet = async { while seat.news().await.is_some() {} };
            assert!(tokio::time::timeout(Duration::from_millis(50), quiet).await.is_err());
        }
    }

    #[tokio::test]
    async fn a_desktop_that_ends_by_itself_ends_for_all() {
        let (shared, computer, mut anna, mut ben) = two().await;
        anna.control(Action::Input(key(keys::A, true))).await;
        // Someone there does not want to share it any more.
        drop(computer);
        for seat in [&mut anna, &mut ben] {
            soon(async { while seat.news().await.is_some() {} }).await;
        }
        // Whoever comes now gets a new one, also while the others are still leaving.
        let (desktop, mut next) = Computer::new();
        let mut cleo = join(&shared, async { Ok(desktop) }, CLEO).await.unwrap();
        soon(anna.leave()).await;
        soon(ben.leave()).await;
        cleo.wish(ControlWish::Take).await;
        cleo.control(Action::Input(key(keys::B, true))).await;
        assert_eq!(next.done(), [key(keys::B, true)]);
        let anna = join(&shared, open_another(), ANNA).await.unwrap();
        drop((anna, cleo));
        assert!(next.frames.is_closed());
    }

    #[tokio::test]
    async fn those_who_come_while_it_opens_wait_for_it() {
        let shared = Arc::<SharedDesktop>::default();
        let (opened, opening) = oneshot::channel();
        let slow = async { Ok(opening.await?) };
        let (desktop, computer) = Computer::new();
        let (anna, ben, ()) = soon(async {
            tokio::join!(join(&shared, slow, ANNA), join(&shared, open_another(), BEN), async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                assert!(lock(&computer.marks).is_empty());
                // A question does not have to wait for that.
                drop(soon(shared.pause("because")).await);
                opened.send(desktop).ok().unwrap();
            })
        })
        .await;
        assert!(Arc::ptr_eq(&anna.unwrap().open, &ben.unwrap().open));
    }

    #[tokio::test]
    async fn if_it_does_not_open_the_next_one_tries() {
        let shared = Arc::<SharedDesktop>::default();
        assert!(join(&shared, async { bail!("no") }, ANNA).await.is_err());

        // Whoever opens it leaves, while somebody waits for that already.
        let (desktop, computer) = Computer::new();
        let leaving =
            tokio::time::timeout(Duration::from_millis(20), join(&shared, std::future::pending(), ANNA));
        let next = join(&shared, async { Ok(desktop) }, BEN);
        let (anna, ben) = soon(async { tokio::join!(leaving, next) }).await;
        assert!(anna.is_err() && ben.is_ok());
        assert_eq!(*lock(&computer.marks), ["Ben"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_next_one_comes_while_the_last_one_leaves() {
        /// How many keys went down and up, and whether anybody still gets pictures.
        type Seen = (tokio::task::JoinHandle<(usize, usize)>, watch::Sender<Option<Arc<Frame>>>);
        let shared = Arc::<SharedDesktop>::default();
        let computers = Mutex::new(Vec::<Seen>::new());
        let come = async |number| {
            let open = async {
                let (desktop, Computer { frames, mut input, .. }) = Computer::new();
                let keys = tokio::spawn(async move {
                    let (mut down, mut up) = (0, 0);
                    while let Some(event) = input.recv().await {
                        match event {
                            InputEvent::Key { pressed: true, .. } => down += 1,
                            InputEvent::Key { .. } => up += 1,
                            _ => {}
                        }
                    }
                    (down, up)
                });
                lock(&computers).push((keys, frames));
                Ok(desktop)
            };
            let mut seat = shared.join(open, number, &caller("Anna")).await.unwrap();
            // Somebody else each time, because nobody may ask again so soon.
            seat.enter(number.to_string(), false);
            seat
        };
        let mut last = come(0).await;
        last.wish(ControlWish::Take).await;
        for round in 1..=200 {
            last.control(Action::Input(key(keys::A, true))).await;
            let leaving = tokio::spawn(last.leave());
            if round % 2 == 0 {
                tokio::task::yield_now().await;
            }
            last = soon(come(round)).await;
            last.wish(ControlWish::Take).await;
            soon(leaving).await.unwrap();
            // They got it, or have asked for it just before the other one left.
            assert!(last.may(Right::Input).is_ok());
            // Either the same desktop, which has stayed open, or a new one. Any other has ended.
            let computers = lock(&computers);
            let open: Vec<_> = computers.iter().map(|(_, frames)| !frames.is_closed()).collect();
            assert!(open.iter().filter(|open| **open).count() == 1 && open.ends_with(&[true]));
        }
        soon(last.leave()).await;
        let computers = computers.into_inner().unwrap();
        assert!(computers.iter().all(|(_, frames)| frames.is_closed()));
        let mut pressed = 0;
        for (seen, _) in computers {
            let (down, up) = soon(seen).await.unwrap();
            // Each one lets go where it has pressed.
            assert_eq!(down, up);
            pressed += down;
        }
        assert_eq!(pressed, 200);
    }

    /// What the desktop gets for an event while it is not busy.
    fn pass_on(held: &mut Held, event: InputEvent) -> Vec<InputEvent> {
        let events = held.allowed(event);
        for event in &events {
            held.delivered(*event);
        }
        events
    }

    #[test]
    fn releases_only_what_is_held() {
        let key = |code, pressed| InputEvent::Key { code, pressed };
        let mut held = Held::default();
        assert_eq!(pass_on(&mut held, key(keys::A, true)), [key(keys::A, true)]);
        assert_eq!(pass_on(&mut held, key(keys::B, true)), [key(keys::B, true)]);
        assert_eq!(pass_on(&mut held, key(keys::B, false)), [key(keys::B, false)]);
        assert_eq!(pass_on(&mut held, key(keys::B, false)), []);
        assert_eq!(pass_on(&mut held, InputEvent::ReleaseAll), [key(keys::A, false)]);
        assert_eq!(pass_on(&mut held, InputEvent::ReleaseAll), []);
    }

    #[test]
    fn drops_invalid_input() {
        let held = Held::default();
        assert_eq!(held.allowed(InputEvent::Key { code: 0x110, pressed: true }), []);
        assert_eq!(held.allowed(InputEvent::Scroll { dx: f32::NAN, dy: 0.0 }), []);
        let limited = InputEvent::Scroll { dx: 0.0, dy: 100.0 };
        assert_eq!(held.allowed(InputEvent::Scroll { dx: 0.0, dy: f32::MAX }), [limited]);
    }

    #[tokio::test]
    async fn nothing_stays_pressed_if_the_session_ends_while_the_desktop_is_busy() {
        let key = |pressed| InputEvent::Key { code: keys::A, pressed };
        let button = |pressed| InputEvent::PointerButton { button: MouseButton::Left, pressed };
        for [press, release] in [[key(true), key(false)], [button(true), button(false)]] {
            for waiting in [release, InputEvent::ReleaseAll] {
                let (input, mut desktop) = mpsc::channel(1);
                let mut held = Held::default();
                held.pass_on(press, &input).await;
                // The press still takes the only place.
                let wait = held.pass_on(waiting, &input);
                assert!(tokio::time::timeout(Duration::from_millis(10), wait).await.is_err());
                let taken = tokio::spawn(async move {
                    let mut taken = Vec::new();
                    while let Some(event) = desktop.recv().await {
                        taken.push(event);
                    }
                    taken
                });
                let_go(&mut held, &input).await;
                drop(input);
                assert_eq!(taken.await.unwrap(), [press, release, InputEvent::ReleaseAll]);
            }
        }
        // What never arrived is not ours to release.
        let (input, mut desktop) = mpsc::channel(1);
        input.try_send(InputEvent::ReleaseAll).unwrap();
        let mut held = Held::default();
        let wait = held.pass_on(key(true), &input);
        assert!(tokio::time::timeout(Duration::from_millis(10), wait).await.is_err());
        desktop.recv().await.unwrap();
        held.pass_on(InputEvent::ReleaseAll, &input).await;
        assert!(desktop.try_recv().is_err());
    }
}
