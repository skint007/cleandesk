//! Keeps the window of a call where everyone sees it.

use std::time::Instant;

use anyhow::Result;
use objc2::MainThreadMarker;
use objc2_app_kit::{NSScreen, NSStatusWindowLevel, NSWindowOcclusionState};
use objc2_core_foundation::CGPoint;
use tokio::runtime::Handle;
use winit::raw_window_handle::HasWindowHandle;

/// From the right edge, and from the bottom, where the note is that names everybody who is connected. This leaves room for
/// the largest one.
const MARGIN: (f64, f64) = (12.0, 124.0);

pub(crate) struct Corner;

impl Corner {
    pub fn new(_: &Handle) -> Result<Self> {
        Ok(Self)
    }

    /// Puts the window where it has to be, above all others. Returns when someone could last see it, if they still can. To
    /// be called again and again.
    pub fn hold(&self, window: &impl HasWindowHandle) -> Option<Instant> {
        let now = Instant::now();
        Self::is_seen(window).then_some(now)
    }

    fn is_seen(window: &impl HasWindowHandle) -> bool {
        let Some(main) = MainThreadMarker::new() else { return false };
        // Each time, in case something else has changed it.
        let Some(window) = crate::window::show_everywhere(window) else { return false };
        // The one with the menu bar. The main one is where someone is typing.
        let Some(screen) = NSScreen::screens(main).firstObject() else { return false };
        let area = screen.visibleFrame();
        let size = window.frame().size;
        let place =
            CGPoint::new(area.origin.x + area.size.width - size.width - MARGIN.0, area.origin.y + MARGIN.1);
        if window.frame().origin != place {
            window.setFrameOrigin(place);
        }
        if window.level() != NSStatusWindowLevel {
            window.setLevel(NSStatusWindowLevel);
        }
        // Does not give it the keyboard.
        window.orderFrontRegardless();
        // Not so if the screen is locked or off, or if something covers all of it.
        window.isVisible() && window.occlusionState().contains(NSWindowOcclusionState::Visible)
    }
}
