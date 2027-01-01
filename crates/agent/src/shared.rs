//! The desktop that all sessions share. The first one opens it, and it ends with the last one.
//!
//! Each session has a [`Seat`]. What it leaves behind is only its own: the keys that it holds, its marks, its lock.

use std::collections::HashSet;
use std::sync::{Arc, Weak};

use anyhow::Result;
use cleandesk_proto::{AgentToViewer, Cursor, InputEvent, Mark, MarkColor, MouseButton, Point, keys};
use tokio::sync::{Mutex, mpsc, watch};

use crate::desktop::{Caller, Clipboard, Desktop, Frames, InputLock, Marks, Screens};

/// Knows the desktop, but does not keep it open. Only the seats do that, so nothing is captured without one.
#[derive(Default)]
pub(crate) struct SharedDesktop(Mutex<Weak<Desktop>>);

impl SharedDesktop {
    /// Gives `caller` a seat at the desktop that is open, or opens one. `open` is not used if there is one already.
    pub async fn join(&self, open: impl Future<Output = Result<Desktop>>, caller: &Caller) -> Result<Seat> {
        // Locked until it is open, so that whoever comes meanwhile waits for it. If that fails, or the one who opens it
        // leaves, it is their turn to try.
        let mut shared = self.0.lock().await;
        // One that has ended by itself is no use, even if somebody has not noticed that yet.
        let desktop = match shared.upgrade().filter(|desktop| !desktop.is_over()) {
            Some(desktop) => desktop,
            None => {
                let desktop = Arc::new(open.await?);
                *shared = Arc::downgrade(&desktop);
                desktop
            }
        };
        Ok(Seat::new(desktop, caller))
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
    /// They want to lock it, but cannot now, and why.
    RefuseLock(&'static str),
}

/// What one session has of the desktop.
pub(crate) struct Seat {
    desktop: Arc<Desktop>,
    held: Held,
    clipboard: Clipboard,
    screens: Screens,
    marks: Marks,
    lock: InputLock,
}

impl Seat {
    fn new(desktop: Arc<Desktop>, caller: &Caller) -> Self {
        Self {
            held: Held::default(),
            clipboard: desktop.clipboard.another(),
            screens: desktop.screens.another(),
            marks: (desktop.marks)(caller.who()),
            lock: desktop.lock.another(caller.who()),
            desktop,
        }
    }

    /// The pictures, starting with the one that is there.
    pub fn frames(&self) -> Frames {
        self.desktop.frames.clone()
    }

    /// Where the pointer is on the screen that is shown.
    pub fn pointer(&self) -> watch::Receiver<Option<Point>> {
        self.screens.pointer.clone()
    }

    /// What it looks like.
    pub fn cursor(&self) -> watch::Receiver<Cursor> {
        self.screens.cursor.clone()
    }

    /// Everything that only one person can do at a time goes through here, and nowhere else. So this is the place to
    /// decide who may. [`Self::make_way`] and [`Self::leave`] only let go of things.
    pub async fn control(&mut self, action: Action) {
        match action {
            Action::Input(event) => self.held.pass_on(event, &self.desktop.input).await,
            Action::ShareClipboard(share) => self.clipboard.share(share),
            Action::Clipboard(text) => self.clipboard.set(text),
            Action::SelectScreen(position) => {
                // What is held belongs to the old screen.
                self.held.pass_on(InputEvent::ReleaseAll, &self.desktop.input).await;
                self.screens.select(position);
            }
            Action::LockInput(lock) => self.lock.set(lock),
            Action::RefuseLock(reason) => _ = self.lock.refuse(reason).await,
        }
    }

    /// Everybody has marks of their own.
    pub fn mark(&self, mark: Mark) {
        self.marks.send(mark);
    }

    /// Lets go of everything, so that whoever is at the computer can see and answer a question. `reason` is why they
    /// cannot be locked out now. Returns `false` if their keyboard and mouse stay locked.
    pub async fn make_way(&mut self, reason: &str) -> bool {
        let_go(&mut self.held, &self.desktop.input).await;
        self.marks.send(Mark::Pointer { at: None, color: MarkColor::default() });
        self.marks.send(Mark::Clear);
        if self.lock.is_wanted() { self.lock.refuse(reason).await } else { self.lock.end().await }
    }

    /// Waits for something to tell the viewer. `None` once the desktop has ended by itself, for example because someone
    /// there does not want to share it any more.
    pub async fn news(&mut self) -> Option<AgentToViewer> {
        tokio::select! {
            text = self.clipboard.copied() => Some(AgentToViewer::Clipboard(text)),
            (all, shown) = self.screens.changed() => {
                Some(AgentToViewer::Screens { all, selected: shown as u32 })
            }
            lock = self.lock.changed() => Some(AgentToViewer::Lock(lock)),
            () = self.desktop.input.closed() => None,
        }
    }

    /// To be called at the end of a session. Once this returns, nothing that it did is still about to happen.
    pub async fn leave(mut self) {
        // First, because whoever sits there needs their keyboard and mouse back.
        self.lock.let_go().await;
        // A click that is still waiting could answer the question about the next one, who can be the same.
        let_go(&mut self.held, &self.desktop.input).await;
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
    use cleandesk_proto::Screen;
    use tokio::sync::oneshot;

    use super::*;
    use crate::desktop::{Frame, OwnKeyboard, ScreensBackend};
    use crate::video::frame_channel;

    /// The other side of a desktop that only does what a test wants. It ends if this is dropped.
    struct Computer {
        frames: watch::Sender<Option<Arc<Frame>>>,
        input: mpsc::Receiver<InputEvent>,
        screens: ScreensBackend,
        keyboard: OwnKeyboard,
        /// Whose marks could be seen.
        marks: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Computer {
        fn new() -> (Desktop, Self) {
            let (frame_tx, frames) = frame_channel();
            let (input, input_rx) = mpsc::channel(16);
            let (screens, backend) = Screens::new(None);
            backend.report(vec![(1, Screen { width: 2, height: 2 }), (2, Screen { width: 4, height: 2 })]);
            let keyboard = OwnKeyboard::default();
            let names = Arc::<std::sync::Mutex<Vec<String>>>::default();
            let marks = Box::new({
                let names = names.clone();
                move |who: &str| {
                    crate::lock(&names).push(who.to_owned());
                    Marks::new().0
                }
            });
            let (clipboard, lock) = (Clipboard::new().0, InputLock::new(keyboard.clone()));
            let desktop = Desktop { frames, input, clipboard, screens, marks, lock };
            (desktop, Self { frames: frame_tx, input: input_rx, screens: backend, keyboard, marks: names })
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

    #[tokio::test]
    async fn one_leaves_and_the_other_goes_on() {
        let shared = SharedDesktop::default();
        let (desktop, mut computer) = Computer::new();
        let mut anna = shared.join(async { Ok(desktop) }, &caller("Anna")).await.unwrap();
        computer.show(1);
        let mut ben = shared.join(open_another(), &caller("Ben")).await.unwrap();
        assert_eq!(*crate::lock(&computer.marks), ["Anna", "Ben"]);
        // Also the one who came later, although nothing has changed since.
        let (mut annas, mut bens) = (anna.frames(), ben.frames());
        assert_eq!((picture(&mut annas).await, picture(&mut bens).await), (1, 1));

        let button = |pressed| InputEvent::PointerButton { button: MouseButton::Left, pressed };
        anna.control(Action::Input(key(keys::A, true))).await;
        anna.control(Action::Input(button(true))).await;
        ben.control(Action::Input(key(keys::B, true))).await;
        // Nobody lets go of what another one holds.
        ben.control(Action::Input(key(keys::A, false))).await;
        ben.control(Action::LockInput(true)).await;
        ben.control(Action::ShareClipboard(true)).await;
        soon(async {
            while !computer.keyboard.is_locked() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert_eq!(computer.done(), [key(keys::A, true), button(true), key(keys::B, true)]);

        // Leaving waits until what it did has happened.
        let mut released = Vec::new();
        drop(annas);
        let leaving = tokio::spawn(anna.leave());
        while !leaving.is_finished() {
            released.extend(computer.done());
            tokio::task::yield_now().await;
        }
        released.extend(computer.done());
        assert_eq!(released, [key(keys::A, false), button(false)]);
        assert!(computer.keyboard.is_locked() && !computer.frames.is_closed());
        computer.show(2);
        assert_eq!(picture(&mut bens).await, 2);
        ben.control(Action::Input(key(keys::B, false))).await;
        assert_eq!(computer.done(), [key(keys::B, false)]);
        ben.control(Action::SelectScreen(0)).await;

        // With the last one, everything ends.
        drop(bens);
        drop(ben);
        assert!(computer.frames.is_closed() && computer.input.recv().await.is_none());
        soon(async {
            while computer.keyboard.is_locked() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
    }

    #[tokio::test]
    async fn all_hear_of_another_screen() {
        let shared = SharedDesktop::default();
        let (desktop, computer) = Computer::new();
        let mut anna = shared.join(async { Ok(desktop) }, &caller("Anna")).await.unwrap();
        let mut ben = shared.join(open_another(), &caller("Ben")).await.unwrap();
        let shows = async |seat: &mut Seat, screen| {
            let said = async {
                while !matches!(
                    seat.news().await,
                    Some(AgentToViewer::Screens { selected, all }) if selected == screen && all.len() == 2
                ) {}
            };
            soon(said).await;
        };
        shows(&mut anna, 0).await;
        shows(&mut ben, 0).await;
        ben.control(Action::SelectScreen(1)).await;
        shows(&mut anna, 1).await;
        shows(&mut ben, 1).await;
        assert_eq!(computer.screens.shown(), Some(2));
    }

    #[tokio::test]
    async fn a_desktop_that_ends_by_itself_ends_for_all() {
        let shared = SharedDesktop::default();
        let (desktop, computer) = Computer::new();
        let mut anna = shared.join(async { Ok(desktop) }, &caller("Anna")).await.unwrap();
        let mut ben = shared.join(open_another(), &caller("Ben")).await.unwrap();
        anna.control(Action::Input(key(keys::A, true))).await;
        // Someone there does not want to share it any more.
        drop(computer);
        for seat in [&mut anna, &mut ben] {
            soon(async { while seat.news().await.is_some() {} }).await;
        }
        // Whoever comes now gets a new one, also while the others are still leaving.
        let (desktop, mut next) = Computer::new();
        let mut cleo = shared.join(async { Ok(desktop) }, &caller("Cleo")).await.unwrap();
        soon(anna.leave()).await;
        soon(ben.leave()).await;
        cleo.control(Action::Input(key(keys::B, true))).await;
        assert_eq!(next.done(), [key(keys::B, true)]);
        let dora = shared.join(open_another(), &caller("Dora")).await.unwrap();
        drop((cleo, dora));
        assert!(next.frames.is_closed());
    }

    #[tokio::test]
    async fn those_who_come_while_it_opens_wait_for_it() {
        let shared = SharedDesktop::default();
        let (opened, opening) = oneshot::channel();
        let slow = async { Ok(opening.await?) };
        let (desktop, computer) = Computer::new();
        let (anna, ben, ()) = soon(async {
            tokio::join!(
                async { shared.join(slow, &caller("Anna")).await },
                async { shared.join(open_another(), &caller("Ben")).await },
                async {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    assert!(crate::lock(&computer.marks).is_empty());
                    opened.send(desktop).ok().unwrap();
                }
            )
        })
        .await;
        assert!(Arc::ptr_eq(&anna.unwrap().desktop, &ben.unwrap().desktop));
    }

    #[tokio::test]
    async fn if_it_does_not_open_the_next_one_tries() {
        let shared = SharedDesktop::default();
        assert!(shared.join(async { bail!("no") }, &caller("Anna")).await.is_err());

        // Whoever opens it leaves, while somebody waits for that already.
        let (desktop, computer) = Computer::new();
        let (anna, ben) = (caller("Anna"), caller("Ben"));
        let leaving =
            tokio::time::timeout(Duration::from_millis(20), shared.join(std::future::pending(), &anna));
        let next = shared.join(async { Ok(desktop) }, &ben);
        let (anna, ben) = soon(async { tokio::join!(leaving, next) }).await;
        assert!(anna.is_err() && ben.is_ok());
        assert_eq!(*crate::lock(&computer.marks), ["Ben"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_next_one_comes_while_the_last_one_leaves() {
        /// How many keys went down and up, and whether anybody still gets pictures.
        type Seen = (tokio::task::JoinHandle<(usize, usize)>, watch::Sender<Option<Arc<Frame>>>);
        let shared = SharedDesktop::default();
        let computers = std::sync::Mutex::new(Vec::<Seen>::new());
        let join = async |name: &str| {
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
                crate::lock(&computers).push((keys, frames));
                Ok(desktop)
            };
            shared.join(open, &caller(name)).await.unwrap()
        };
        let mut last = join("Anna").await;
        for round in 0..200 {
            last.control(Action::Input(key(keys::A, true))).await;
            let leaving = tokio::spawn(last.leave());
            if round % 2 == 0 {
                tokio::task::yield_now().await;
            }
            last = soon(join("Ben")).await;
            soon(leaving).await.unwrap();
            // Either the same one, which has stayed open, or a new one. Any other has ended.
            let computers = crate::lock(&computers);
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
