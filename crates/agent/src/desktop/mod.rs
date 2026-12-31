//! Screen capture, input injection and user prompts for each platform.
//!
//! To support a platform, add a module with `open`, `ask`, `confirm_quit`, `announce` and `show_tray`, and select it as `native`.

mod clipboard;
#[cfg(windows)]
pub mod clipboard_helper;
mod input_lock;
#[cfg(target_os = "linux")]
mod linux_awake;
#[cfg(target_os = "linux")]
mod linux_lock;
#[cfg(target_os = "linux")]
mod linux_outline;
#[cfg(target_os = "linux")]
mod linux_overlay;
#[cfg(target_os = "linux")]
mod linux_tray;
#[cfg_attr(not(any(target_os = "linux", target_os = "macos", windows)), allow(dead_code))]
mod lock_note;
#[cfg(target_os = "macos")]
mod macos_lock;
#[cfg(target_os = "macos")]
mod macos_outline;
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
#[cfg_attr(target_os = "linux", path = "linux_sound.rs")]
#[cfg_attr(windows, path = "windows_sound.rs")]
#[cfg_attr(target_os = "macos", path = "macos_sound.rs")]
#[cfg_attr(not(any(target_os = "linux", target_os = "macos", windows)), path = "unsupported_sound.rs")]
mod native_sound;
#[cfg_attr(not(any(target_os = "linux", target_os = "macos", windows)), allow(dead_code))]
mod outline;
#[cfg(any(windows, target_os = "macos"))]
mod polled_clipboard;
mod screens;
pub(crate) mod sound;
mod test_pattern;
pub mod tray;
pub(crate) mod viewer;
#[cfg(windows)]
mod windows_awake;
#[cfg(windows)]
mod windows_lock;
#[cfg(windows)]
mod windows_notice;
#[cfg(windows)]
mod windows_outline;
#[cfg(windows)]
mod windows_overlay;
#[cfg(windows)]
mod windows_tray;

use std::any::Any;
use std::sync::Arc;

use anyhow::Result;
use cleandesk_proto::InputEvent;
pub use clipboard::Clipboard;
pub(crate) use clipboard::ClipboardBackend;
pub use input_lock::InputLock;
use marks::Marks;
pub use screens::Screens;
pub(crate) use screens::{ScreenId, ScreensBackend};
use sound::Sound;
pub use test_pattern::OwnKeyboard;
use tokio::sync::{mpsc, watch};
use tray::Tray;

use crate::chat::window::{Start, Window};
use crate::window::Missing;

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
        format!("{} wants to view and control this computer, including its files and sound.", self.who())
    }

    /// The small print, if the question does not already say it.
    pub fn origin(&self) -> Option<String> {
        self.name.as_ref().map(|_| format!("Connecting from {}", self.viewer))
    }

    pub fn announcement(&self) -> String {
        format!("{} is connected to this computer", self.who())
    }
}

/// Before the agent ends together with the session of whoever is connected. They could be the one who has clicked on
/// "Quit", by accident.
fn quit_question(name: &str) -> String {
    format!("{name} is connected to this computer. Quit CleanDesk and end the session?")
}

/// What someone at the computer says to [`Caller::question`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// Also if nobody answers.
    No,
    Once,
    /// Now, and without asking from then on.
    Always,
}

/// An open session with the screen and input devices. Dropping `input` ends it.
pub struct Desktop {
    pub frames: Frames,
    pub input: mpsc::Sender<InputEvent>,
    pub clipboard: Clipboard,
    pub screens: Screens,
    /// Shows something on top of the selected screen.
    pub marks: Marks,
    /// Of the computer's own keyboard and mouse.
    pub lock: InputLock,
}

/// A picture with even dimensions and 4 bytes per pixel, rows packed without padding.
pub struct Frame {
    /// The position of the screen that it shows. Set when it is published.
    pub screen: usize,
    pub width: usize,
    pub height: usize,
    pub bgra: Vec<u8>,
}

impl Frame {
    /// Copies from a buffer whose rows are `stride` bytes apart. An odd last row or column is cut
    /// off, because video needs even dimensions. `None` if the buffer is too small.
    pub fn from_rows(data: &[u8], width: usize, height: usize, stride: usize) -> Option<Self> {
        let (width, height) = (width & !1, height & !1);
        let row = width * 4;
        if width == 0 || height == 0 || stride < row || data.len() < stride * (height - 1) + row {
            return None;
        }
        let mut bgra = Vec::with_capacity(row * height);
        for line in data.chunks(stride).take(height) {
            bgra.extend_from_slice(&line[..row]);
        }
        Some(Self { screen: 0, width, height, bgra })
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
        /// To every question.
        answer: Answer,
        input: mpsc::UnboundedSender<InputEvent>,
        /// Gets what a tray icon would.
        tray: mpsc::UnboundedSender<Tray>,
        /// Stands for the one of the computer itself.
        keyboard: OwnKeyboard,
    },
}

impl Backend {
    pub async fn open(&self, caller: &Caller) -> Result<Desktop> {
        match self {
            Self::Native => native::open(caller).await,
            Self::TestPattern { input, keyboard, .. } => {
                Ok(test_pattern::open(input.clone(), keyboard.clone(), caller))
            }
        }
    }

    /// Starts to capture what the computer plays, until the result is dropped.
    pub(crate) fn listen(&self) -> Result<Sound> {
        match self {
            Self::Native => Sound::start(native_sound::capture),
            Self::TestPattern { .. } => Sound::start(test_pattern::sing),
        }
    }

    /// Shows an icon in the tray, if there is one, until the status is gone.
    pub fn show_tray(&self, tray: Tray) {
        match self {
            Self::Native => native::show_tray(tray),
            Self::TestPattern { tray: shown, .. } => _ = shown.send(tray),
        }
    }

    /// Whether the menu of the tray can open the viewer.
    pub(crate) fn has_viewer(&self) -> bool {
        matches!(self, Self::Native) && viewer::find().is_some()
    }

    /// Asks whoever is at the computer to let `caller` in.
    pub async fn ask(&self, caller: &Caller) -> Result<Answer> {
        match self {
            Self::Native => native::ask(caller).await,
            Self::TestPattern { answer, .. } => Ok(*answer),
        }
    }

    /// Asks whether to quit although someone with this name is connected.
    pub(crate) async fn confirm_quit(&self, name: &str) -> Result<bool> {
        match self {
            Self::Native => native::confirm_quit(&quit_question(name)).await,
            Self::TestPattern { answer, .. } => Ok(*answer != Answer::No),
        }
    }

    /// Opens the window for the chat.
    pub(crate) fn chat_window(&self, start: Start) -> Result<Window, Missing> {
        match self {
            Self::Native => Window::open("chat", start),
            Self::TestPattern { .. } => Ok(test_pattern::chat_window(start)),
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
        let frame = Frame::from_rows(&data, 3, 3, 16).unwrap();
        assert_eq!((frame.width, frame.height), (2, 2));
        assert_eq!(frame.bgra, [[0u8; 8], [1u8; 8]].concat());
        assert!(Frame::from_rows(&data[..20], 3, 3, 16).is_none());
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
