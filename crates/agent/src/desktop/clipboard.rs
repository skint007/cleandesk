//! What happens to copied text during a session. Every platform only has to read and set its clipboard.

use std::sync::Arc;

use cleandesk_clipboard::{Filter, usable};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

/// The session's side of the computer's clipboard. Works until dropped, and does nothing if the platform
/// refused access.
pub struct Clipboard(Arc<watch::Sender<State>>);

/// The platform's side of [`Clipboard`].
pub(crate) struct ClipboardBackend(Arc<watch::Sender<State>>);

/// A time during which the clipboard is shared without a break.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Period(u64);

/// Only the newest text matters in each direction, so nothing queues up.
#[derive(Default)]
struct State {
    sharing: bool,
    /// Counts how often it was turned off.
    period: u64,
    filter: Filter,
    /// Text from the viewer that is not on the clipboard yet.
    received: Option<String>,
    /// Text for the viewer.
    copied: Option<String>,
    over: bool,
}

impl State {
    fn period(&self) -> Option<Period> {
        self.sharing.then_some(Period(self.period))
    }
}

impl Clipboard {
    pub(crate) fn new() -> (Self, ClipboardBackend) {
        let state = Arc::new(watch::Sender::new(State::default()));
        (Self(state.clone()), ClipboardBackend(state))
    }

    /// Off at first. Turning it off also drops the text that is still waiting on either side.
    pub fn share(&self, sharing: bool) {
        self.0.send_modify(|state| {
            state.sharing = sharing;
            if !sharing {
                state.period += 1;
                (state.received, state.copied) = (None, None);
                // Something may not have arrived, here or further on. It is still new if it is copied again.
                state.filter.forget();
            }
        });
    }

    /// Puts text on the clipboard, if it is shared.
    pub fn set(&self, text: String) {
        self.0.send_if_modified(|state| {
            let text = if state.sharing { usable(text) } else { None };
            let new = text.is_some();
            state.received = text.or(state.received.take());
            new
        });
    }

    /// Waits for text that somebody copies on the computer while it is shared.
    pub async fn copied(&self) -> String {
        match take(&self.0, |state| state.copied.take()).await {
            Some(text) => text,
            None => unreachable!("over only once we are dropped"),
        }
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        self.0.send_modify(|state| state.over = true);
    }
}

impl ClipboardBackend {
    /// Waits for text to put on the clipboard. `None` once the session is over.
    pub async fn received(&self) -> Option<String> {
        // Counts from now on. Until then, the clipboard still has what was there before.
        take(&self.0, |state| state.received.take().and_then(|text| state.filter.received(text))).await
    }

    /// Has to be known before reading the clipboard, which must not happen when this is `None`.
    pub fn period(&self) -> Option<Period> {
        self.0.borrow().period()
    }

    /// Passes on what was copied, unless it came from the viewer, or sharing was turned off since `period`.
    /// Platforms leave out what is marked as secret.
    pub fn copied(&self, period: Period, text: String) {
        self.0.send_if_modified(|state| {
            let current = state.period() == Some(period);
            let text = if current { state.filter.copied(text) } else { None };
            let new = text.is_some();
            state.copied = text.or(state.copied.take());
            new
        });
    }

    /// To be called if text from [`Self::received`] did not get to the clipboard, so that it counts as new when it
    /// is copied here.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub fn forget(&self) {
        self.0.send_if_modified(|state| {
            state.filter.forget();
            false
        });
    }

    /// Waits until [`Self::period`] is another one than `known`, and returns it. The outer `None` means that the
    /// session is over.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub async fn period_after(&self, known: Option<Period>) -> Option<Option<Period>> {
        take(&self.0, |state| Some(state.period()).filter(|period| *period != known)).await
    }

    /// Waits until the session is over.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub async fn over(&self) {
        take(&self.0, |_| None::<()>).await;
    }
}

/// Waits until `pick` finds something. `None` once the session is over.
async fn take<T>(state: &watch::Sender<State>, mut pick: impl FnMut(&mut State) -> Option<T>) -> Option<T> {
    let mut changes = state.subscribe();
    loop {
        let mut found = None;
        let mut over = false;
        state.send_if_modified(|state| {
            over = state.over;
            if !over {
                found = pick(state);
            }
            // Nobody waits for something to be taken.
            false
        });
        if over || found.is_some() {
            return found;
        }
        // Cannot fail, because the sender is right here.
        let _ = changes.changed().await;
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use super::*;

    /// The result if there is no need to wait for it.
    fn now<T>(future: impl Future<Output = T>) -> Option<T> {
        match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(result) => Some(result),
            Poll::Pending => None,
        }
    }

    /// Somebody copies this on the computer.
    fn copy(backend: &ClipboardBackend, text: &str) {
        if let Some(period) = backend.period() {
            backend.copied(period, text.into());
        }
    }

    #[test]
    fn only_while_shared() {
        let (session, backend) = Clipboard::new();
        session.set("early".into());
        copy(&backend, "early");
        session.share(true);
        assert_eq!(now(backend.received()), None);
        assert_eq!(now(session.copied()), None);
        session.set("in".into());
        copy(&backend, "out");
        assert_eq!(now(backend.received()), Some(Some("in".into())));
        assert_eq!(now(backend.received()), None);
        assert_eq!(now(session.copied()), Some("out".into()));
        assert_eq!(now(session.copied()), None);
    }

    #[test]
    fn waiting_text_is_dropped_when_sharing_ends() {
        let (session, backend) = Clipboard::new();
        session.share(true);
        session.set("private".into());
        copy(&backend, "private too");
        session.share(false);
        session.share(true);
        assert_eq!(now(backend.received()), None);
        assert_eq!(now(session.copied()), None);
        copy(&backend, "private too");
        assert_eq!(now(session.copied()), Some("private too".into()));
    }

    #[test]
    fn text_is_new_again_after_sharing_was_off() {
        let (session, backend) = Clipboard::new();
        session.share(true);
        copy(&backend, "text");
        // As in the helper on Windows: passed on, and dropped only after that.
        assert_eq!(now(session.copied()), Some("text".into()));
        session.share(false);
        session.share(true);
        copy(&backend, "text");
        assert_eq!(now(session.copied()), Some("text".into()));
    }

    #[test]
    fn reading_can_take_a_while() {
        let (session, backend) = Clipboard::new();
        session.share(true);
        copy(&backend, "old");
        assert_eq!(now(session.copied()), Some("old".into()));
        // The same text is copied again, and while it is being read, the viewer sends something else.
        let reading = backend.period().unwrap();
        session.set("new".into());
        backend.copied(reading, "old".into());
        assert_eq!(now(session.copied()), None);
        assert_eq!(now(backend.received()), Some(Some("new".into())));
        // Sharing is off for a moment.
        session.share(false);
        session.share(true);
        backend.copied(reading, "old".into());
        assert_eq!(now(session.copied()), None);
    }

    #[test]
    fn a_break_that_nobody_noticed_starts_another_period() {
        let (session, backend) = Clipboard::new();
        session.share(true);
        let first = backend.period();
        assert_eq!(now(backend.period_after(first)), None);
        session.share(false);
        session.share(true);
        let second = now(backend.period_after(first)).unwrap().unwrap();
        assert!(second.is_some() && second != first);
        session.share(false);
        assert_eq!(now(backend.period_after(second)), Some(Some(None)));
    }

    #[test]
    fn only_the_newest_text_counts() {
        let (session, backend) = Clipboard::new();
        session.share(true);
        session.set("old".into());
        session.set("new".into());
        // Not usable, so it does not replace anything.
        session.set(String::new());
        assert_eq!(now(backend.received()), Some(Some("new".into())));
        // An echo of what we just set.
        copy(&backend, "new");
        assert_eq!(now(session.copied()), None);
    }

    #[tokio::test]
    async fn waiting_ends_with_a_change_or_the_session() {
        let (session, backend) = Clipboard::new();
        let platform = tokio::spawn(async move {
            let first = backend.period_after(None).await.unwrap();
            assert!(first.is_some() && first == backend.period());
            assert_eq!(backend.received().await.as_deref(), Some("text"));
            assert_eq!(backend.received().await, None);
            assert_eq!(backend.period_after(first).await, None);
            backend.over().await;
        });
        tokio::task::yield_now().await;
        session.share(true);
        session.set("text".into());
        tokio::task::yield_now().await;
        drop(session);
        platform.await.unwrap();
    }
}
