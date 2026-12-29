//! Screen capture, input injection and user prompts for each platform.
//!
//! To support a platform, add a module with `open`, `ask` and `announce`, and select it as `native`.

#[cfg(windows)]
pub mod clipboard_helper;
#[cfg(target_os = "linux")]
mod linux_overlay;
#[cfg(target_os = "linux")]
mod linux_tray;
#[cfg(target_os = "macos")]
mod macos_overlay;
#[cfg(target_os = "macos")]
mod macos_tray;
mod marks;
#[cfg_attr(target_os = "linux", path = "linux.rs")]
#[cfg_attr(windows, path = "windows.rs")]
#[cfg_attr(target_os = "macos", path = "macos.rs")]
#[cfg_attr(not(any(target_os = "linux", target_os = "macos", windows)), path = "unsupported.rs")]
pub mod native;
#[cfg(any(windows, target_os = "macos"))]
mod polled_clipboard;
mod test_pattern;
pub mod tray;
#[cfg(windows)]
mod windows_notice;
#[cfg(windows)]
mod windows_overlay;
#[cfg(windows)]
mod windows_tray;

use std::any::Any;
use std::sync::Arc;

use anyhow::Result;
use cleandesk_proto::{InputEvent, Screen};
use marks::Marks;
use tokio::sync::{mpsc, watch};
use tray::Tray;

/// Holds the newest frame. Closes when capture ends.
pub type Frames = watch::Receiver<Option<Arc<Frame>>>;

/// Who wants to connect.
#[derive(Debug, Clone)]
pub struct Caller {
    /// What they call themselves. Anyone can say anything here.
    name: Option<String>,
    /// The name of their viewer, which the server vouches for.
    viewer: String,
}

impl Caller {
    pub fn new(name: &str, viewer: &str) -> Self {
        // Nothing that could make the question look like something else.
        let name: String = name.chars().filter(|c| c.is_alphanumeric() || " .,'-_()".contains(*c)).collect();
        let name: String = name.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(40).collect();
        Self { name: (!name.is_empty()).then_some(name), viewer: viewer.to_owned() }
    }

    pub fn who(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.viewer)
    }

    pub fn question(&self) -> String {
        format!("{} wants to view and control this computer, including its files.", self.who())
    }

    /// The small print, if the question does not already say it.
    pub fn origin(&self) -> Option<String> {
        self.name.as_ref().map(|_| format!("Connecting from {}", self.viewer))
    }

    pub fn announcement(&self) -> String {
        format!("{} is connected to this computer", self.who())
    }
}

/// An open session with the screen and input devices. Dropping `input` ends it.
pub struct Desktop {
    pub frames: Frames,
    pub input: mpsc::Sender<InputEvent>,
    pub clipboard: Clipboard,
    pub screens: Screens,
    /// Shows something on top of the selected screen.
    pub marks: Marks,
}

/// The computer's screens, one of which is captured and gets the pointer.
pub struct Screens {
    pub all: watch::Receiver<Vec<Screen>>,
    /// A position in `all`. The first screen counts if there is no such one.
    pub selected: watch::Sender<usize>,
    /// Where the pointer is on the selected screen.
    pub pointer: watch::Receiver<Option<(u16, u16)>>,
}

/// The platform's side of [`Screens`].
#[derive(Clone)]
pub(crate) struct ScreensBackend {
    pub all: watch::Sender<Vec<Screen>>,
    pub selected: watch::Sender<usize>,
    pub pointer: watch::Sender<Option<(u16, u16)>>,
}

impl Screens {
    pub(crate) fn new(selected: usize) -> (Self, ScreensBackend) {
        let (all_tx, all) = watch::channel(Vec::new());
        let selected = watch::Sender::new(selected);
        let (pointer_tx, pointer) = watch::channel(None);
        (
            Self { all, selected: selected.clone(), pointer },
            ScreensBackend { all: all_tx, selected, pointer: pointer_tx },
        )
    }
}

impl ScreensBackend {
    /// Picks the selected one of the platform's own descriptions of the screens.
    pub fn pick<'a, T>(&self, screens: &'a [T]) -> Option<&'a T> {
        screens.get(self.index(screens.len()))
    }

    /// The position of the selected one among this many screens.
    pub fn index(&self, count: usize) -> usize {
        let selected = *self.selected.borrow();
        if selected < count { selected } else { 0 }
    }

    /// Shows another screen because the selected one is gone.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn fall_back_to(&self, screen: usize) {
        self.selected.send_replace(screen);
        self.all.send_modify(|_| ());
    }

    /// Passes on a picture, unless another screen has been selected since it was taken.
    pub fn publish(&self, frames: &watch::Sender<Option<Arc<Frame>>>, frame: Frame) {
        let count = self.all.borrow().len();
        frames.send_if_modified(|current| {
            let wanted = frame.screen == self.index(count);
            if wanted {
                *current = Some(Arc::new(frame));
            }
            wanted
        });
    }

    pub fn report(&self, all: Vec<Screen>) {
        self.all.send_if_modified(|current| {
            let changed = *current != all;
            *current = all;
            changed
        });
    }

    /// Takes a position relative to a screen of this size.
    pub fn report_pointer(&self, position: Option<(f64, f64)>, (width, height): (f64, f64)) {
        let inside = position.filter(|(x, y)| (0.0..width).contains(x) && (0.0..height).contains(y));
        let scale = |v: f64, size: f64| (v / (size - 1.0).max(1.0) * f64::from(u16::MAX)) as u16;
        let pointer = inside.map(|(x, y)| (scale(x, width), scale(y, height)));
        self.pointer.send_if_modified(|current| std::mem::replace(current, pointer) != pointer);
    }
}

/// The computer's clipboard. Works until dropped, and does nothing if the platform refused access.
pub struct Clipboard {
    /// Whether to report what is copied. The clipboard is not read while this is off.
    pub watch: watch::Sender<bool>,
    pub copied: mpsc::Receiver<String>,
    pub set: mpsc::Sender<String>,
}

/// The platform's side of [`Clipboard`].
pub(crate) struct ClipboardBackend {
    pub watch: watch::Receiver<bool>,
    pub copied: mpsc::Sender<String>,
    pub set: mpsc::Receiver<String>,
}

impl Clipboard {
    pub(crate) fn new() -> (Self, ClipboardBackend) {
        let (watch, watched) = watch::channel(false);
        let (copied_tx, copied) = mpsc::channel(1);
        let (set, set_rx) = mpsc::channel(4);
        (Self { watch, copied, set }, ClipboardBackend { watch: watched, copied: copied_tx, set: set_rx })
    }
}

/// A picture with even dimensions and 4 bytes per pixel, rows packed without padding.
pub struct Frame {
    /// The position of the screen that it shows.
    pub screen: usize,
    pub width: usize,
    pub height: usize,
    pub bgra: Vec<u8>,
}

impl Frame {
    /// Copies from a buffer whose rows are `stride` bytes apart. An odd last row or column is cut
    /// off, because video needs even dimensions. `None` if the buffer is too small.
    pub fn from_rows(screen: usize, data: &[u8], width: usize, height: usize, stride: usize) -> Option<Self> {
        let (width, height) = (width & !1, height & !1);
        let row = width * 4;
        if width == 0 || height == 0 || stride < row || data.len() < stride * (height - 1) + row {
            return None;
        }
        let mut bgra = Vec::with_capacity(row * height);
        for line in data.chunks(stride).take(height) {
            bgra.extend_from_slice(&line[..row]);
        }
        Some(Self { screen, width, height, bgra })
    }

    /// Averages each 2x2 block.
    pub(crate) fn half_size(&self) -> Self {
        let (width, height) = ((self.width / 2) & !1, (self.height / 2) & !1);
        let stride = self.width * 4;
        let mut bgra = Vec::with_capacity(width * height * 4);
        for y in 0..height {
            let top = &self.bgra[2 * y * stride..][..stride];
            let bottom = &self.bgra[(2 * y + 1) * stride..][..stride];
            let (top, bottom) = (top.as_chunks::<8>().0, bottom.as_chunks::<8>().0);
            for (a, b) in top.iter().zip(bottom).take(width) {
                for c in 0..4 {
                    let sum = u16::from(a[c]) + u16::from(a[c + 4]) + u16::from(b[c]) + u16::from(b[c + 4]);
                    bgra.push((sum / 4) as u8);
                }
            }
        }
        Self { screen: self.screen, width, height, bgra }
    }
}

#[derive(Clone)]
pub enum Backend {
    Native,
    /// A generated picture that ignores the real desktop, for trying things out and for tests.
    TestPattern {
        approve: bool,
        input: mpsc::UnboundedSender<InputEvent>,
        /// Gets what a tray icon would.
        tray: mpsc::UnboundedSender<Tray>,
    },
}

impl Backend {
    pub async fn open(&self, caller: &Caller) -> Result<Desktop> {
        match self {
            Self::Native => native::open(caller).await,
            Self::TestPattern { input, .. } => Ok(test_pattern::open(input.clone(), caller)),
        }
    }

    /// Shows an icon in the tray, if there is one, until the status is gone.
    pub fn show_tray(&self, tray: Tray) {
        match self {
            Self::Native => native::show_tray(tray),
            Self::TestPattern { tray: shown, .. } => _ = shown.send(tray),
        }
    }

    /// Asks whoever is at the computer to let `caller` in. No answer means no.
    pub async fn ask(&self, caller: &Caller) -> Result<bool> {
        match self {
            Self::Native => native::ask(caller).await,
            Self::TestPattern { approve, .. } => Ok(*approve),
        }
    }

    /// Shows that `caller` is connected until the returned value is dropped.
    pub async fn announce(&self, caller: &Caller) -> Box<dyn Any + Send> {
        match self {
            Self::Native => native::announce(caller).await,
            Self::TestPattern { .. } => Box::new(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callers() {
        let named = Caller::new("  Anna\n Lee ", "laptop");
        assert!(named.question().starts_with("Anna Lee wants to view and control"));
        assert_eq!(named.origin().unwrap(), "Connecting from laptop");
        let unnamed = Caller::new(" \u{202e}<\n>", "laptop");
        assert_eq!(unnamed.announcement(), "laptop is connected to this computer");
        assert_eq!(unnamed.origin(), None);
        assert_eq!(Caller::new(&"x".repeat(100), "").who().len(), 40);
    }

    #[test]
    fn from_rows_removes_padding_and_odd_edges() {
        // 3x3 pixels with 4 bytes of padding per row. Each byte holds its row number.
        let data: Vec<u8> = (0..3u8).flat_map(|y| [y; 16]).collect();
        let frame = Frame::from_rows(0, &data, 3, 3, 16).unwrap();
        assert_eq!((frame.width, frame.height), (2, 2));
        assert_eq!(frame.bgra, [[0u8; 8], [1u8; 8]].concat());
        assert!(Frame::from_rows(0, &data[..20], 3, 3, 16).is_none());
    }

    #[test]
    fn late_pictures_of_another_screen_are_dropped() {
        let (screens, backend) = Screens::new(0);
        backend.report(vec![Screen { width: 2, height: 2 }; 2]);
        let frames = watch::Sender::new(None);
        let publish = |screen| {
            backend.publish(&frames, Frame { screen, width: 2, height: 2, bgra: vec![0; 16] });
            frames.borrow().as_ref().map(|frame| frame.screen)
        };
        assert_eq!(publish(0), Some(0));
        screens.selected.send_replace(1);
        assert_eq!(publish(1), Some(1));
        assert_eq!(publish(0), Some(1));
        // The first screen stands in for one that does not exist.
        screens.selected.send_replace(5);
        assert_eq!(publish(0), Some(0));
    }

    #[test]
    fn pointer_positions() {
        let (screens, backend) = Screens::new(0);
        backend.report_pointer(Some((0.0, 99.0)), (200.0, 100.0));
        assert_eq!(*screens.pointer.borrow(), Some((0, u16::MAX)));
        // On the next screen.
        backend.report_pointer(Some((200.0, 5.0)), (200.0, 100.0));
        assert_eq!(*screens.pointer.borrow(), None);
    }

    #[test]
    fn half_size_averages() {
        let row = |v: u8| [[v; 4], [v + 4; 4]].concat().repeat(2);
        let bgra = [row(0), row(8), row(0), row(8)].concat();
        let half = Frame { screen: 0, width: 4, height: 4, bgra }.half_size();
        assert_eq!((half.width, half.height), (2, 2));
        assert_eq!(half.bgra, [6u8; 16]);
    }
}
