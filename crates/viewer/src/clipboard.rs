//! Connects this computer's clipboard to a session.

use std::sync::mpsc::{Receiver, Sender, channel};

use cleandesk_clipboard::{Clipboard, Filter};
use tracing::warn;

use crate::Wake;

enum Request {
    Read { session: u64 },
    Write(String),
}

/// Talks to the system clipboard on its own thread, because the program that owns the text can take a
/// while to hand it over. Keeps running for as long as the app does: on some desktops, text that was
/// copied disappears with the program that copied it.
pub struct LocalClipboard {
    requests: Sender<Request>,
    /// With the session that it was read for.
    new_text: Receiver<(u64, String)>,
    session: u64,
}

impl LocalClipboard {
    pub fn start(wake: Wake) -> Self {
        let (requests, requests_rx) = channel();
        let (new_text_tx, new_text) = channel();
        std::thread::spawn(move || {
            let mut clipboard = match Clipboard::open() {
                Ok(clipboard) => clipboard,
                Err(e) => return warn!("the clipboard is not available: {e:#}"),
            };
            let mut filter = Filter::default();
            let mut last_session = 0;
            for request in requests_rx {
                match request {
                    Request::Write(text) => {
                        if let Some(text) = filter.received(text)
                            && !clipboard.write(text)
                        {
                            // It is not there, so it is new if it is copied here.
                            filter.forget();
                        }
                    }
                    Request::Read { session } => {
                        // Any text is new to a new session.
                        if std::mem::replace(&mut last_session, session) != session {
                            filter.forget();
                        }
                        if let Some(text) = clipboard.read().and_then(|text| filter.copied(text)) {
                            let _ = new_text_tx.send((session, text));
                            wake();
                        }
                    }
                }
            }
        });
        Self { requests, new_text, session: 0 }
    }

    /// Call when a session starts to share. What was read for an earlier one is dropped.
    pub fn new_session(&mut self) {
        self.session += 1;
    }

    /// Looks for new text, which [`Self::take_new`] returns soon after.
    pub fn check(&self) {
        let _ = self.requests.send(Request::Read { session: self.session });
    }

    pub fn take_new(&self) -> Option<String> {
        self.new_text.try_iter().filter(|(session, _)| *session == self.session).last().map(|(_, text)| text)
    }

    pub fn write(&self, text: String) {
        let _ = self.requests.send(Request::Write(text));
    }
}
