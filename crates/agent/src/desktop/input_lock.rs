//! Locks the computer's own keyboard and mouse, so that only what the viewer does counts.
//!
//! Whoever sits there can always unlock them by holding Esc, without help from the viewer or the rest of the agent.
//! Each platform has a [`Locker`] that does the work on a thread of its own. Whatever goes wrong there, the result has to
//! be that nothing is locked any more.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;
use cleandesk_proto::{InputLock as State, Lockable};
use tokio::sync::watch;
use tracing::{info, warn};

use crate::lock;

/// How long someone at the computer has to hold Esc.
const HOLD: Duration = Duration::from_secs(3);
/// How long the viewer cannot lock them again after that. Without this, it could do so at once, and nobody would get to
/// the icon in the tray to end the session.
const REST: Duration = Duration::from_secs(15);
/// When someone at the computer last unlocked them. For all sessions, or the viewer could just connect again.
static UNLOCKED: Mutex<Option<Instant>> = Mutex::new(None);
/// Unlocking normally takes a tenth of a second.
const UNLOCK_TIME: Duration = Duration::from_secs(2);

/// How a platform locks the keyboard and mouse.
pub(crate) trait Locker: Send + Sync + 'static {
    /// What could be locked right now. Changes nothing.
    fn can(&self) -> Lockable;

    /// Locks them and tells `report`. Returns when `over` says so, when someone at the computer has unlocked them, or
    /// with an error if it did not work or does not work any more. By then, nothing may be locked.
    ///
    /// They may only be locked while the screen there says who did it and how to unlock them.
    fn hold(&self, report: &Report, over: &Over) -> Result<()>;

    /// When someone at this computer last unlocked them.
    fn unlocked(&self) -> &Mutex<Option<Instant>> {
        &UNLOCKED
    }
}

/// Says when the viewer no longer wants the lock, or is gone.
pub(crate) struct Over(Receiver<()>);

impl Over {
    pub fn is_over(&self) -> bool {
        self.0.try_recv() == Err(TryRecvError::Disconnected)
    }
}

/// Tells the viewer how things are.
pub(crate) struct Report<'a> {
    unlocked: &'a Mutex<Option<Instant>>,
    state: watch::Sender<Option<State>>,
    can: Lockable,
    /// Whether it worked at all.
    was_locked: AtomicBool,
    /// Set before the viewer hears that they are not locked any more, or not at all.
    is_over: Arc<AtomicBool>,
}

impl Report<'_> {
    fn say(&self, locked: bool, reason: Option<String>) {
        if !locked {
            self.is_over.store(true, Ordering::Relaxed);
        }
        self.state.send_replace(Some(State { can: self.can.clone(), locked, reason }));
    }

    pub fn locked(&self) {
        info!("the keyboard and mouse of this computer are locked");
        self.was_locked.store(true, Ordering::Relaxed);
        self.say(true, None);
    }

    /// Someone at the computer did it.
    pub fn unlocked_here(&self) {
        info!("someone at the computer has unlocked the keyboard and mouse");
        *lock(self.unlocked) = Some(Instant::now());
        self.say(false, Some("someone at the computer has unlocked its keyboard and mouse".into()));
    }
}

impl Drop for Report<'_> {
    /// Also if the thread has panicked.
    fn drop(&mut self) {
        if self.state.borrow().as_ref().is_some_and(|state| state.locked) {
            self.say(
                false,
                Some("the lock has stopped working, so the keyboard and mouse there work again".into()),
            );
        }
    }
}

/// The viewer's side. Unlocks when dropped.
pub struct InputLock {
    locker: Arc<dyn Locker>,
    state: watch::Sender<Option<State>>,
    changes: watch::Receiver<Option<State>>,
    /// Dropping it ends the lock.
    wanted: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
    /// The lock of the newest thread has ended, as the viewer knows. The thread can still have something to do, such as
    /// waiting until Esc is up again.
    is_over: Arc<AtomicBool>,
}

impl InputLock {
    pub(crate) fn new(locker: impl Locker) -> Self {
        let locker: Arc<dyn Locker> = Arc::new(locker);
        let (state, changes) = watch::channel(None);
        let thread = std::thread::spawn({
            let (locker, state) = (locker.clone(), state.clone());
            // On a thread, because a session does not wait for this.
            move || _ = state.send_replace(Some(State { can: locker.can(), locked: false, reason: None }))
        });
        Self { locker, state, changes, wanted: None, thread: Some(thread), is_over: Arc::default() }
    }

    /// Does what the viewer wants, if possible. Does not wait for it.
    pub fn set(&mut self, wanted: bool) {
        if !wanted {
            self.wanted = None;
            return;
        }
        let is_running = self.thread.as_ref().is_some_and(|thread| !thread.is_finished());
        if self.wanted.is_some() && is_running && !self.is_over.load(Ordering::Relaxed) {
            return;
        }
        let (sender, over) = channel();
        self.wanted = Some(sender);
        let before = self.thread.take();
        self.is_over = Arc::default();
        let (locker, state, is_over) = (self.locker.clone(), self.state.clone(), self.is_over.clone());
        self.thread = Some(std::thread::spawn(move || {
            // It may not be done yet.
            if let Some(before) = before {
                let _ = before.join();
            }
            run(&*locker, state, is_over, &Over(over));
        }));
    }

    /// Waits for the next change.
    pub async fn changed(&mut self) -> State {
        loop {
            if self.changes.changed().await.is_err() {
                // Cannot happen, because we have the sender.
                std::future::pending::<()>().await;
            }
            if let Some(state) = self.changes.borrow_and_update().clone() {
                return state;
            }
        }
    }

    /// Whether they are locked, or about to be.
    pub fn is_wanted(&self) -> bool {
        self.wanted.is_some() && self.thread.as_ref().is_some_and(|thread| !thread.is_finished())
    }

    /// The same as [`Self::end`], and tells the viewer why they cannot be locked now.
    pub async fn refuse(&mut self, reason: &str) -> bool {
        let is_free = self.end().await;
        self.state.send_modify(|state| {
            if let Some(state) = state {
                (state.locked, state.reason) = (state.locked && !is_free, Some(reason.to_owned()));
            }
        });
        is_free
    }

    /// Unlocks, also if that has begun already, and waits until it is done. Returns `false` if it takes too long. Then
    /// they can still be locked.
    pub async fn end(&mut self) -> bool {
        self.wanted = None;
        let released = async {
            // Each one waits for the one before.
            while self.thread.as_ref().is_some_and(|thread| !thread.is_finished()) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let is_free = tokio::time::timeout(UNLOCK_TIME, released).await.is_ok();
        if !is_free {
            warn!("unlocking the keyboard and mouse takes long");
        }
        is_free
    }
}

fn run(locker: &dyn Locker, state: watch::Sender<Option<State>>, is_over: Arc<AtomicBool>, over: &Over) {
    if over.is_over() {
        return;
    }
    let was_locked = AtomicBool::new(false);
    let report = Report { unlocked: locker.unlocked(), state, can: locker.can(), was_locked, is_over };
    if let Lockable::Nothing(reason) = &report.can {
        return report.say(false, Some(format!("the keyboard and mouse there cannot be locked: {reason}")));
    }
    if lock(report.unlocked).is_some_and(|at| at.elapsed() < REST) {
        let reason = "someone at the computer has just unlocked its keyboard and mouse. Wait a moment before you lock \
                      them again";
        return report.say(false, Some(reason.into()));
    }
    match locker.hold(&report, over) {
        // It is said already if someone at the computer did it.
        Ok(()) if report.state.borrow().as_ref().is_some_and(|state| state.locked) => {
            info!("the keyboard and mouse of this computer are unlocked again");
            report.say(false, None);
        }
        Ok(()) => {}
        Err(e) => {
            warn!("the keyboard and mouse of this computer are not locked: {e:#}");
            let what = if report.was_locked.load(Ordering::Relaxed) {
                "the keyboard and mouse there work again"
            } else {
                "the keyboard and mouse there could not be locked"
            };
            report.say(false, Some(format!("{what}: {e:#}")));
        }
    }
}

/// Whether Esc on the computer's own keyboard has been down for long enough.
#[derive(Default)]
pub(crate) struct EscHold {
    since: Option<Instant>,
    /// It was, also if it is up again before anyone has looked.
    done: bool,
}

impl EscHold {
    pub fn update(&mut self, is_down: bool, now: Instant) {
        self.done = self.is_done(now);
        self.since = if is_down { self.since.or(Some(now)) } else { None };
    }

    pub fn is_done(&self, now: Instant) -> bool {
        self.done || self.since.is_some_and(|since| now.duration_since(since) >= HOLD)
    }
}

/// For systems that ask us about each event before anybody else gets it. Decides which of them count.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub(crate) mod filter {
    use std::collections::HashSet;

    use super::*;

    /// Something that a keyboard or mouse did. The numbers only have to be different for each key and button.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Action {
        Press(u32),
        Release(u32),
        /// Such as a movement.
        Other,
    }

    pub struct Filter {
        /// The number of Esc.
        esc: u32,
        hold: EscHold,
        /// What was down already when it started. Programs know that, and have to hear when it is let go.
        before: HashSet<u32>,
        /// Presses that nobody heard of, so the release would only confuse.
        swallowed: HashSet<u32>,
        /// Everything goes through again, except for the rest of the Esc that did it.
        unlocked: bool,
    }

    impl Filter {
        pub fn new(esc: u32, before: impl IntoIterator<Item = u32>) -> Self {
            let before = before.into_iter().collect();
            Self { esc, hold: EscHold::default(), before, swallowed: HashSet::new(), unlocked: false }
        }

        /// Whether programs get to see this. `ours` is for what does not come from the computer's own keyboard or
        /// mouse, such as everything that the viewer does. That always goes through, and never unlocks anything.
        pub fn lets_through(&mut self, ours: bool, action: Action, now: Instant) -> bool {
            if ours {
                return true;
            }
            match action {
                Action::Press(key) => {
                    if key == self.esc {
                        self.hold.update(true, now);
                    }
                    if self.unlocked {
                        if key == self.esc {
                            return !self.swallowed.contains(&key);
                        }
                        // Held since before that, and repeated. Now that programs hear of it, they need the release too.
                        self.swallowed.remove(&key);
                        return true;
                    }
                    if !self.before.contains(&key) {
                        self.swallowed.insert(key);
                    }
                    false
                }
                Action::Release(key) => {
                    if key == self.esc {
                        self.hold.update(false, now);
                    }
                    self.before.remove(&key);
                    !self.swallowed.remove(&key)
                }
                Action::Other => self.unlocked,
            }
        }

        /// Whether a key is down for which nobody heard of the press. For systems that only say that a key has changed.
        #[cfg_attr(windows, allow(dead_code))]
        pub fn is_down(&self, key: u32) -> bool {
            self.swallowed.contains(&key) || self.before.contains(&key)
        }

        /// Returns true once, when Esc has been held for long enough. From then on, the keyboard and mouse work.
        pub fn unlock(&mut self, now: Instant) -> bool {
            let unlocks = !self.unlocked && self.hold.is_done(now);
            self.unlocked |= unlocks;
            unlocks
        }

        /// Whether nothing is left to do after it was unlocked.
        pub fn is_done(&self) -> bool {
            self.unlocked && !self.swallowed.contains(&self.esc)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::Action::*;
        use super::*;

        const ESC: u32 = 27;
        const A: u32 = 65;
        const B: u32 = 66;

        #[test]
        fn only_the_computers_own_esc_unlocks() {
            let mut filter = Filter::new(ESC, []);
            let start = Instant::now();
            let at = |milliseconds| start + Duration::from_millis(milliseconds);
            // The viewer can hold it for as long as it likes.
            assert!(filter.lets_through(true, Press(ESC), at(0)));
            assert!(!filter.unlock(at(60_000)));
            // Nor does it count together with the one here, or end that.
            assert!(!filter.lets_through(false, Press(ESC), at(60_000)));
            assert!(filter.lets_through(true, Release(ESC), at(61_000)));
            assert!(!filter.unlock(at(62_900)));
            assert!(filter.unlock(at(63_000)));

            // Let go too early.
            let mut filter = Filter::new(ESC, []);
            assert!(!filter.lets_through(false, Press(ESC), at(0)));
            assert!(!filter.lets_through(false, Release(ESC), at(2_900)));
            assert!(!filter.lets_through(false, Press(ESC), at(3_000)));
            assert!(!filter.unlock(at(5_900)));
            // Repeated presses are still the same one.
            assert!(!filter.lets_through(false, Press(ESC), at(5_900)));
            // Let go just before we look.
            assert!(!filter.lets_through(false, Release(ESC), at(6_010)));
            assert!(filter.unlock(at(6_050)));
        }

        #[test]
        fn no_key_stays_down() {
            // A is held while they are locked.
            let mut filter = Filter::new(ESC, [A]);
            let now = Instant::now();
            assert!(!filter.lets_through(false, Press(A), now));
            assert!(filter.lets_through(false, Release(A), now));
            assert!(!filter.lets_through(false, Press(A), now));
            assert!(!filter.lets_through(false, Release(A), now));
            assert!(!filter.lets_through(false, Other, now));

            assert!(!filter.lets_through(false, Press(B), now));
            assert!(!filter.lets_through(false, Press(ESC), now));
            let later = now + HOLD;
            assert!(filter.unlock(later) && !filter.is_done());
            // The rest of that Esc must not close anything.
            assert!(!filter.lets_through(false, Press(ESC), later));
            assert!(filter.lets_through(false, Press(A), later) && filter.lets_through(false, Other, later));
            // This one was held all the time, and programs only hear of it now.
            assert!(
                filter.lets_through(false, Press(B), later) && filter.lets_through(false, Release(B), later)
            );
            assert!(!filter.lets_through(false, Release(ESC), later));
            assert!(filter.is_done());
            assert!(filter.lets_through(false, Press(ESC), later));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Someone unlocks it right away, and then still holds Esc for a while.
    #[derive(Default)]
    struct HeldEsc {
        is_up: Arc<AtomicBool>,
        unlocked: Mutex<Option<Instant>>,
    }

    impl Locker for HeldEsc {
        fn can(&self) -> Lockable {
            Lockable::KeyboardAndMouse
        }

        fn hold(&self, report: &Report, _: &Over) -> Result<()> {
            report.locked();
            report.unlocked_here();
            while !self.is_up.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        }

        fn unlocked(&self) -> &Mutex<Option<Instant>> {
            &self.unlocked
        }
    }

    #[tokio::test]
    async fn the_viewer_gets_an_answer_right_after_it_was_unlocked() {
        let keyboard = HeldEsc::default();
        let is_up = keyboard.is_up.clone();
        let mut lock = InputLock::new(keyboard);
        lock.set(true);
        let says = async |lock: &mut InputLock, what: &str| {
            let said = async { while !lock.changed().await.reason.is_some_and(|why| why.contains(what)) {} };
            tokio::time::timeout(Duration::from_secs(20), said).await.expect(what);
        };
        says(&mut lock, "has unlocked").await;
        lock.set(true);
        is_up.store(true, Ordering::Relaxed);
        says(&mut lock, "just unlocked").await;
    }
}
