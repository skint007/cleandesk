//! The outline around the screen that is being viewed, so that whoever sits there always notices.
//!
//! It has windows of its own, apart from those for [`super::marks`], because the viewer has to see the marks but
//! not the outline. The user of this computer chooses its look in the viewer. Whoever is connected cannot.

use std::sync::mpsc::channel;
use std::time::Duration;

use cleandesk_proto::Outline as Look;
#[cfg(not(target_os = "macos"))]
pub(super) use edges::{Edges, Outline};

/// How long the user's choice may take, which can be on a network drive.
const READ_TIME: Duration = Duration::from_secs(2);

/// What the user has chosen, or the default.
pub(super) fn look() -> Look {
    let (chosen_tx, chosen) = channel();
    std::thread::spawn(move || chosen_tx.send(read()));
    chosen.recv_timeout(READ_TIME).ok().flatten().unwrap_or_default()
}

#[cfg(not(windows))]
fn read() -> Option<Look> {
    Look::load(&crate::data_dir().ok()?.join(Look::FILE))
}

#[cfg(windows)]
fn read() -> Option<Look> {
    super::windows_outline::read()
}

/// For systems where the outline is a thin window for each edge. A Mac has only one window, and shows it together with
/// the capture, which has to know about it.
#[cfg(not(target_os = "macos"))]
mod edges {
    use std::sync::mpsc::{RecvTimeoutError, Sender};

    use tracing::warn;

    use super::*;

    /// How often to look whether another screen is to be shown. Nothing is drawn if not.
    const INTERVAL: Duration = Duration::from_millis(100);

    /// Puts the outline on the screen, and takes it away when dropped. Everything happens on one thread.
    pub trait Edges {
        /// Called regularly. Only does something if the outline is not where it belongs.
        fn update(&mut self);
    }

    /// The outline stays until this is dropped.
    pub struct Outline {
        _over: Sender<()>,
    }

    impl Outline {
        /// `open` runs on a new thread. A session does not depend on whether this works.
        pub fn start<E: Edges>(open: impl FnOnce(Look) -> anyhow::Result<E> + Send + 'static) -> Self {
            let (sender, over) = channel::<()>();
            std::thread::spawn(move || match open(look()) {
                Ok(mut edges) => loop {
                    edges.update();
                    if over.recv_timeout(INTERVAL) != Err(RecvTimeoutError::Timeout) {
                        return;
                    }
                },
                Err(e) => warn!("cannot show an outline around the screen: {e:#}"),
            });
            Self { _over: sender }
        }
    }
}
