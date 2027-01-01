//! Which screens the computer has, and which of them is shown. Platforms only say what is there.

use std::sync::Arc;

use cleandesk_proto::{Cursor, Point, Screen};
use tokio::sync::watch;

use super::Frame;

/// What a platform calls a screen. Stays the same when other screens come and go.
pub(crate) type ScreenId = u64;

/// The computer's screens, one of which is captured and gets the pointer.
pub struct Screens {
    state: Arc<watch::Sender<State>>,
    changes: watch::Receiver<State>,
    /// The last result of [`Self::changed`].
    seen: Vec<ScreenId>,
    /// Where the pointer is on the shown screen.
    pub pointer: watch::Receiver<Option<Point>>,
    /// What it looks like.
    pub cursor: watch::Receiver<Cursor>,
}

/// The platform's side of [`Screens`].
#[derive(Clone)]
pub(crate) struct ScreensBackend {
    state: Arc<watch::Sender<State>>,
    pointer: Arc<watch::Sender<Option<Point>>>,
    cursor: Arc<watch::Sender<Cursor>>,
}

#[derive(Default)]
struct State {
    all: Vec<(ScreenId, Screen)>,
    /// Remembered while it is not there, because screens also disappear for a moment when they wake up.
    chosen: Option<ScreenId>,
    /// Those whose capture has ended by itself.
    lost: Vec<ScreenId>,
}

impl State {
    /// The position in `all` of the one to show. The first screen stands in for a chosen one that is not there.
    fn pick<T>(&self, all: &[(ScreenId, T)]) -> usize {
        all.iter().position(|(id, _)| Some(*id) == self.chosen).unwrap_or(0)
    }

    fn position(&self) -> usize {
        self.pick(&self.all)
    }

    fn shown(&self) -> Option<ScreenId> {
        self.all.get(self.position()).map(|(id, _)| *id)
    }
}

impl Screens {
    /// Starts with `main`.
    pub(crate) fn new(main: Option<ScreenId>) -> (Self, ScreensBackend) {
        let state = Arc::new(watch::Sender::new(State { chosen: main, ..State::default() }));
        let mut changes = state.subscribe();
        changes.mark_changed();
        let (pointer_tx, pointer) = watch::channel(None);
        let (cursor_tx, cursor) = watch::channel(Cursor::default());
        (
            Self { state: state.clone(), changes, seen: Vec::new(), pointer, cursor },
            ScreensBackend { state, pointer: pointer_tx.into(), cursor: cursor_tx.into() },
        )
    }

    /// For another session, which has not seen anything yet.
    pub(crate) fn another(&self) -> Self {
        let mut changes = self.state.subscribe();
        changes.mark_changed();
        let (pointer, cursor) = (self.pointer.clone(), self.cursor.clone());
        Self { state: self.state.clone(), changes, seen: Vec::new(), pointer, cursor }
    }

    /// Shows another screen: a position in the last result of [`Self::changed`], even if the screens are others
    /// by now. The first one counts if there is no such position.
    pub fn select(&self, position: usize) {
        if let Some(screen) = self.seen.get(position).or(self.seen.first()) {
            self.state.send_modify(|state| state.chosen = Some(*screen));
        }
    }

    /// Waits for a change, including one by [`Self::select`]. Returns all screens and the position of the one
    /// that is shown. The first time, it returns immediately.
    pub async fn changed(&mut self) -> (Vec<Screen>, usize) {
        // Cannot fail, because we have the sender.
        let _ = self.changes.changed().await;
        let state = self.changes.borrow_and_update();
        self.seen = state.all.iter().map(|(id, _)| *id).collect();
        (state.all.iter().map(|(_, screen)| screen.clone()).collect(), state.position())
    }
}

impl ScreensBackend {
    /// Says which screens there are now, from left to right.
    pub fn report(&self, all: Vec<(ScreenId, Screen)>) {
        self.state.send_if_modified(|state| {
            let changed = state.all != all;
            state.all = all;
            changed
        });
    }

    /// Finds the screen to capture and to point at among those that are there right now, which can be others than
    /// in the last report.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub fn pick<T: Copy>(&self, all: &[(ScreenId, T)]) -> Option<(ScreenId, T)> {
        all.get(self.state.borrow().pick(all)).copied()
    }

    /// The same among those in the last report.
    pub fn shown(&self) -> Option<ScreenId> {
        self.state.borrow().shown()
    }

    /// Its position in the list. After a change, the viewer needs a picture that says the new one.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub fn position(&self) -> usize {
        self.state.borrow().position()
    }

    /// Waits until another screen has to be shown than this one.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub async fn other_than(&self, shown: ScreenId) -> ScreenId {
        let mut changes = self.state.subscribe();
        loop {
            if let Some(other) = self.shown().filter(|other| *other != shown) {
                return other;
            }
            let _ = changes.changed().await;
        }
    }

    /// To be called when the capture of a screen has ended by itself, most likely because it was unplugged.
    /// Returns the one to show now, or `None` if none is left.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn lost(&self, screen: ScreenId) -> Option<ScreenId> {
        let mut next = None;
        self.state.send_modify(|state| {
            state.lost.push(screen);
            // The user may have chosen another one in the meantime.
            let mut candidates = state.shown().into_iter().chain(state.all.iter().map(|(id, _)| *id));
            next = candidates.find(|id| !state.lost.contains(id));
            state.chosen = next.or(state.chosen);
        });
        next
    }

    /// Passes on a picture, unless another screen is to be shown since it was taken.
    pub fn publish(&self, frames: &watch::Sender<Option<Arc<Frame>>>, screen: ScreenId, mut frame: Frame) {
        frames.send_if_modified(|current| {
            let state = self.state.borrow();
            let wanted = state.shown() == Some(screen);
            if wanted {
                frame.screen = state.position();
                *current = Some(Arc::new(frame));
            }
            wanted
        });
    }

    /// Takes a position relative to a screen of this size. `None` if the pointer is hidden.
    pub fn report_pointer(
        &self,
        screen: ScreenId,
        position: Option<(f64, f64)>,
        (width, height): (f64, f64),
    ) {
        if self.shown() != Some(screen) {
            return;
        }
        let inside = position.filter(|(x, y)| (0.0..width).contains(x) && (0.0..height).contains(y));
        let scale = |v: f64, size: f64| (v / (size - 1.0).max(1.0) * f64::from(u16::MAX)) as u16;
        let pointer = inside.map(|(x, y)| (scale(x, width), scale(y, height)));
        self.pointer.send_if_modified(|current| std::mem::replace(current, pointer) != pointer);
    }

    pub fn report_cursor(&self, cursor: Cursor) {
        self.cursor.send_if_modified(|current| std::mem::replace(current, cursor) != cursor);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Screens that differ in their size.
    fn screens(ids: &[ScreenId]) -> Vec<(ScreenId, Screen)> {
        ids.iter().map(|id| (*id, Screen { width: *id as u32, height: 1 })).collect()
    }

    async fn seen(screens: &mut Screens) -> (Vec<u32>, usize) {
        let (all, shown) = screens.changed().await;
        (all.iter().map(|screen| screen.width).collect(), shown)
    }

    #[tokio::test]
    async fn the_shown_screen_stays_when_others_come_and_go() {
        let (mut session, backend) = Screens::new(Some(20));
        backend.report(screens(&[10, 20, 30]));
        assert_eq!(seen(&mut session).await, (vec![10, 20, 30], 1));
        // One to the left of it.
        backend.report(screens(&[20, 30]));
        assert_eq!((backend.shown(), seen(&mut session).await), (Some(20), (vec![20, 30], 0)));
        assert_eq!(backend.position(), 0);
        backend.report(screens(&[5, 10, 20, 30]));
        assert_eq!((backend.shown(), seen(&mut session).await), (Some(20), (vec![5, 10, 20, 30], 2)));
    }

    #[tokio::test]
    async fn another_screen_stands_in_until_the_chosen_one_is_back() {
        let (mut session, backend) = Screens::new(Some(10));
        backend.report(screens(&[10, 20, 30]));
        seen(&mut session).await;
        session.select(2);
        assert_eq!((backend.shown(), seen(&mut session).await.1), (Some(30), 2));
        backend.report(screens(&[10, 20]));
        assert_eq!((backend.shown(), seen(&mut session).await.1), (Some(10), 0));
        // All of them are gone while the computer sleeps.
        backend.report(Vec::new());
        assert_eq!((backend.shown(), seen(&mut session).await), (None, (vec![], 0)));
        backend.report(screens(&[10, 20, 30]));
        assert_eq!((backend.shown(), seen(&mut session).await.1), (Some(30), 2));
        // There is no such screen.
        session.select(7);
        assert_eq!((backend.shown(), seen(&mut session).await.1), (Some(10), 0));
    }

    #[tokio::test]
    async fn a_choice_is_about_the_screens_that_were_seen() {
        let (mut session, backend) = Screens::new(Some(30));
        backend.report(screens(&[10, 20, 30]));
        seen(&mut session).await;
        backend.report(screens(&[20, 30]));
        session.select(1);
        assert_eq!((backend.shown(), seen(&mut session).await), (Some(20), (vec![20, 30], 0)));
    }

    #[tokio::test]
    async fn all_sessions_see_the_same_screen() {
        let (mut first, backend) = Screens::new(None);
        backend.report(screens(&[10, 20]));
        seen(&mut first).await;
        first.select(1);
        let mut second = first.another();
        assert_eq!(seen(&mut second).await, (vec![10, 20], 1));
        // Each means the screens that it has seen.
        backend.report(screens(&[5, 10, 20]));
        seen(&mut first).await;
        second.select(0);
        assert_eq!((backend.shown(), seen(&mut first).await.1, seen(&mut second).await.1), (Some(10), 1, 1));
    }

    #[tokio::test]
    async fn shows_another_screen_when_capture_ends() {
        let (mut session, backend) = Screens::new(Some(20));
        backend.report(screens(&[10, 20, 30]));
        seen(&mut session).await;
        assert_eq!(backend.lost(20), Some(10));
        assert_eq!(backend.shown(), Some(10));
        // Chosen before the capture of the old one ended.
        session.select(2);
        assert_eq!(backend.other_than(10).await, 30);
        assert_eq!(backend.lost(10), Some(30));
        // Trying one that is gone leads back.
        session.select(1);
        assert_eq!(backend.shown(), Some(20));
        assert_eq!(backend.lost(20), Some(30));
        assert_eq!(backend.lost(30), None);
    }

    #[tokio::test]
    async fn late_pictures_of_another_screen_are_dropped() {
        let (mut session, backend) = Screens::new(None);
        backend.report(screens(&[10, 20]));
        seen(&mut session).await;
        let frames = watch::Sender::new(None);
        let publish = |id| {
            backend.publish(&frames, id, Frame { screen: 0, width: 2, height: 2, bgra: vec![0; 16] });
            frames.borrow().as_ref().map(|frame| frame.screen)
        };
        assert_eq!(publish(10), Some(0));
        session.select(1);
        assert_eq!(publish(20), Some(1));
        assert_eq!(publish(10), Some(1));
        backend.report(screens(&[20]));
        assert_eq!(publish(20), Some(0));
    }

    #[test]
    fn picks_among_the_screens_that_are_there() {
        let (_session, backend) = Screens::new(Some(20));
        backend.report(screens(&[10, 20]));
        assert_eq!(backend.pick(&[(10, 'a'), (20, 'b')]), Some((20, 'b')));
        // It has just gone, and that was not reported yet.
        assert_eq!(backend.pick(&[(10, 'a')]), Some((10, 'a')));
        assert_eq!(backend.pick::<char>(&[]), None);
    }

    #[test]
    fn pointer_positions() {
        let (session, backend) = Screens::new(None);
        backend.report(screens(&[10, 20]));
        backend.report_pointer(10, Some((0.0, 99.0)), (200.0, 100.0));
        assert_eq!(*session.pointer.borrow(), Some((0, u16::MAX)));
        // Late news about another screen.
        backend.report_pointer(20, None, (200.0, 100.0));
        assert_eq!(*session.pointer.borrow(), Some((0, u16::MAX)));
        // On the next screen.
        backend.report_pointer(10, Some((200.0, 5.0)), (200.0, 100.0));
        assert_eq!(*session.pointer.borrow(), None);
    }
}
