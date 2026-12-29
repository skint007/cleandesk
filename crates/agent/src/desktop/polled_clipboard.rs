//! Windows and macOS do not tell a program without windows that something was copied, so look at their
//! change counter now and then.

use std::time::Duration;

use cleandesk_clipboard::{Clipboard, change_count};
use tracing::warn;

use super::ClipboardBackend;

const INTERVAL: Duration = Duration::from_millis(200);

/// Runs on its own thread until the other side is dropped.
pub fn start(mut backend: ClipboardBackend) {
    let runtime = tokio::runtime::Handle::current();
    std::thread::spawn(move || {
        let mut clipboard = match Clipboard::open() {
            Ok(clipboard) => clipboard,
            Err(e) => return warn!("the clipboard is not available: {e:#}"),
        };
        let mut seen = change_count();
        let mut latest = seen;
        loop {
            let next = async { tokio::time::timeout(INTERVAL, backend.set.recv()).await };
            match runtime.block_on(next) {
                // It may have waited here while a program was slow to hand over its text.
                Ok(Some(_)) if !*backend.watch.borrow() => {}
                Ok(Some(text)) => {
                    clipboard.write(text);
                    seen = change_count();
                    latest = seen;
                }
                Ok(None) => return,
                Err(_) => {
                    let count = change_count();
                    // Wait until it has settled. Some programs copy in several steps.
                    let settled = std::mem::replace(&mut latest, count) == count;
                    let changed = settled && std::mem::replace(&mut seen, count) != count;
                    if !changed || !*backend.watch.borrow() {
                        continue;
                    }
                    if let Some(text) = clipboard.read_new()
                        && backend.copied.blocking_send(text).is_err()
                    {
                        return;
                    }
                }
            }
        }
    });
}
