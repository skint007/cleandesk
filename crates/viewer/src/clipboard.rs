//! Connects this computer's clipboard to a session.

use std::sync::mpsc::{Receiver, Sender, channel};

use cleandesk_clipboard::Clipboard;
use tracing::warn;

use crate::Wake;

enum Request {
    Read { for_new_session: bool },
    Write(String),
}

/// Talks to the system clipboard on its own thread, because the program that owns the text can take a
/// while to hand it over. Keeps running for as long as the app does: on some desktops, text that was
/// copied disappears with the program that copied it.
pub struct LocalClipboard {
    requests: Sender<Request>,
    new_text: Receiver<String>,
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
            for request in requests_rx {
                match request {
                    Request::Write(text) => clipboard.write(text),
                    Request::Read { for_new_session } => {
                        if for_new_session {
                            clipboard.forget();
                        }
                        if let Some(text) = clipboard.read_new() {
                            let _ = new_text_tx.send(text);
                            wake();
                        }
                    }
                }
            }
        });
        Self { requests, new_text }
    }

    /// Looks for new text, which [`Self::take_new`] returns soon after. For a new session, any text is
    /// new.
    pub fn check(&self, for_new_session: bool) {
        let _ = self.requests.send(Request::Read { for_new_session });
    }

    pub fn take_new(&self) -> Option<String> {
        self.new_text.try_recv().ok()
    }

    pub fn write(&self, text: String) {
        let _ = self.requests.send(Request::Write(text));
    }
}
