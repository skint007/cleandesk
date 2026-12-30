//! What happens to copied text during a session. Every platform only has to read and set its clipboard.

use std::sync::Arc;

use cleandesk_clipboard::Filter;
use tokio::sync::watch;

/// The session's side of the computer's clipboard. Works until dropped, and does nothing if the platform
/// refused access.
pub struct Clipboard(Arc<watch::Sender<State>>);

/// The platform's side of [`Clipboard`].
pub(crate) struct ClipboardBackend(Arc<watch::Sender<State>>);

/// Only the newest text matters in each direction, so nothing queues up.
#[derive(Default)]
struct State {
    sharing: bool,
    filter: Filter,
    /// Text from the viewer that is not on the clipboard yet.
    received: Option<String>,
    /// Text for the viewer.
    copied: Option<String>,
    over: bool,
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
                (state.received, state.copied) = (None, None);
                // Something may not have arrived, here or further on. It is still new if it is copied again.
                state.filter.forget();
            }
        });
    }

    /// Puts text on the clipboard, if it is shared.
    pub fn set(&self, text: String) {
        self.0.send_if_modified(|state| {
            let text = if state.sharing { state.filter.received(text) } else { None };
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
        take(&self.0, |state| state.received.take()).await
    }

    /// Passes on what was copied, unless it is not shared or came from the viewer. Platforms leave out what
    /// is marked as secret.
    pub fn copied(&self, text: String) {
        self.0.send_if_modified(|state| {
            let text = if state.sharing { state.filter.copied(text) } else { None };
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

    /// The clipboard must not be read while this is `false`.
    pub fn is_shared(&self) -> bool {
        self.0.borrow().sharing
    }

    /// Waits until [`Self::is_shared`] returns this. `None` once the session is over.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub async fn shared(&self, sharing: bool) -> Option<()> {
        take(&self.0, |state| (state.sharing == sharing).then_some(())).await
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

    #[test]
    fn only_while_shared() {
        let (session, backend) = Clipboard::new();
        session.set("early".into());
        backend.copied("early".into());
        session.share(true);
        assert_eq!(now(backend.received()), None);
        assert_eq!(now(session.copied()), None);
        session.set("in".into());
        backend.copied("out".into());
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
        backend.copied("private too".into());
        session.share(false);
        session.share(true);
        assert_eq!(now(backend.received()), None);
        assert_eq!(now(session.copied()), None);
        backend.copied("private too".into());
        assert_eq!(now(session.copied()), Some("private too".into()));
    }

    #[test]
    fn text_is_new_again_after_sharing_was_off() {
        let (session, backend) = Clipboard::new();
        session.share(true);
        backend.copied("text".into());
        // As in the helper on Windows: passed on, and dropped only after that.
        assert_eq!(now(session.copied()), Some("text".into()));
        session.share(false);
        session.share(true);
        backend.copied("text".into());
        assert_eq!(now(session.copied()), Some("text".into()));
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
        backend.copied("new".into());
        assert_eq!(now(session.copied()), None);
    }

    #[tokio::test]
    async fn waiting_ends_with_a_change_or_the_session() {
        let (session, backend) = Clipboard::new();
        let platform = tokio::spawn(async move {
            backend.shared(true).await.unwrap();
            assert!(backend.is_shared());
            assert_eq!(backend.received().await.as_deref(), Some("text"));
            assert_eq!(backend.received().await, None);
            assert_eq!(backend.shared(false).await, None);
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
