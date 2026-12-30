//! Windows and macOS do not tell a program without windows that something was copied, so look at their
//! change counter now and then.

use std::time::Duration;

use cleandesk_clipboard::{Clipboard, change_count};
use tracing::warn;

use super::ClipboardBackend;

const INTERVAL: Duration = Duration::from_millis(200);

/// Runs on its own thread until the other side is dropped.
pub fn start(backend: ClipboardBackend) {
    let runtime = tokio::runtime::Handle::current();
    std::thread::spawn(move || {
        let mut clipboard = match Clipboard::open() {
            Ok(clipboard) => clipboard,
            Err(e) => return warn!("the clipboard is not available: {e:#}"),
        };
        while let Some(Some(period)) = runtime.block_on(backend.period_after(None)) {
            // What was copied before this period does not count.
            let mut seen = change_count();
            let mut latest = seen;
            while backend.period() == Some(period) {
                let next = async { tokio::time::timeout(INTERVAL, backend.received()).await };
                match runtime.block_on(next) {
                    Ok(Some(text)) => {
                        if !clipboard.write(text) {
                            backend.not_set();
                        }
                        seen = change_count();
                        latest = seen;
                    }
                    Ok(None) => return,
                    Err(_) => {
                        let count = change_count();
                        // Wait until it has settled. Some programs copy in several steps.
                        let settled = std::mem::replace(&mut latest, count) == count;
                        let changed = settled && std::mem::replace(&mut seen, count) != count;
                        if changed
                            && backend.period() == Some(period)
                            && let Some(text) = clipboard.read()
                        {
                            backend.copied(period, text);
                        }
                    }
                }
            }
        }
    });
}
