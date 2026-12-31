//! Shows the outline on a Mac. The capture leaves out its window.

use std::cell::RefCell;
use std::sync::mpsc::channel;
use std::time::Duration;

use cleandesk_proto::Outline as Look;
use dispatch2::DispatchQueue;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::*;
use objc2_core_foundation::*;
use objc2_core_graphics::*;
use tracing::warn;

use super::macos_overlay::{cover, frame};
use super::outline::look;

/// The main thread normally does it within a few milliseconds.
const SHOW_TIME: Duration = Duration::from_secs(2);

thread_local! {
    /// Only used on the main thread.
    static WINDOW: RefCell<Option<Retained<NSPanel>>> = const { RefCell::new(None) };
}

/// The outline stays until this is dropped.
pub(super) struct Outline {
    look: Look,
    /// Where it is, and the height of the main screen, on which positions depend.
    shown: Option<(CGRect, f64)>,
    /// The number of its window. Stays the same when it moves.
    window: Option<CGWindowID>,
}

impl Outline {
    pub fn new() -> Self {
        Self { look: look(), shown: None, window: None }
    }

    /// Puts it around this display, if it is not there yet. Returns the number of its window.
    pub fn show(&mut self, area: CGRect) -> Option<CGWindowID> {
        let main_height = CGDisplayBounds(CGMainDisplayID()).size.height;
        if self.shown.replace((area, main_height)) == Some((area, main_height)) {
            return self.window;
        }
        let (number_tx, number) = channel();
        let look = self.look;
        DispatchQueue::main().exec_async(move || {
            let main = MainThreadMarker::new().expect("the main queue runs on the main thread");
            let number = WINDOW.with_borrow_mut(|window| {
                let window = window.get_or_insert_with(|| open(main, look));
                window.setFrame_display(frame(area, main_height), true);
                window.orderFrontRegardless();
                window.windowNumber()
            });
            let _ = number_tx.send(number);
        });
        self.window = number.recv_timeout(SHOW_TIME).ok().and_then(|number| number.try_into().ok());
        if self.window.is_none() {
            warn!("cannot show an outline around the screen for now");
        }
        self.window
    }
}

impl Drop for Outline {
    fn drop(&mut self) {
        DispatchQueue::main().exec_async(|| {
            if let Some(window) = WINDOW.take() {
                window.close();
            }
        });
    }
}

fn open(main: MainThreadMarker, look: Look) -> Retained<NSPanel> {
    let panel = cover(main, CGRect::ZERO);
    let [r, g, b] = look.color.map(|part| f64::from(part) / 255.0);
    let line = NSBox::new(main);
    line.setBoxType(NSBoxType::Custom);
    line.setTitlePosition(NSTitlePosition::NoTitle);
    line.setFillColor(&NSColor::clearColor());
    line.setBorderColor(&NSColor::colorWithSRGBRed_green_blue_alpha(r, g, b, 1.0));
    line.setBorderWidth(look.thickness.into());
    panel.setContentView(Some(&line));
    panel
}
