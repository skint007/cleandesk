//! Screen capture, input injection and user prompts for each platform.
//!
//! To support a platform, add a module with `open`, `ask`, `confirm`, `announce` and `show_tray`, and select it as `native`.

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
#[cfg_attr(target_os = "linux", path = "linux_corner.rs")]
#[cfg_attr(windows, path = "windows_corner.rs")]
#[cfg_attr(target_os = "macos", path = "macos_corner.rs")]
#[cfg_attr(not(any(target_os = "linux", target_os = "macos", windows)), path = "unsupported_corner.rs")]
mod native_corner;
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
use std::time::Duration;

use anyhow::Result;
use cleandesk_proto::{InputEvent, MarkColor};
pub use clipboard::Clipboard;
pub(crate) use clipboard::ClipboardBackend;
pub use input_lock::InputLock;
pub(crate) use marks::Marks;
#[cfg(test)]
pub(crate) use marks::{Bell, Queue};
pub(crate) use native_corner::Corner;
pub use screens::Screens;
pub(crate) use screens::{ScreenId, ScreensBackend};
use sound::Sound;

pub use test_pattern::{Button, OwnKeyboard, OwnPhone};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tray::{Connected, Tray};

use crate::window::Missing;
use crate::{call, chat};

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

    /// The name of their viewer, if they call themselves something else.
    pub fn viewer(&self) -> Option<&str> {
        (self.who() != self.viewer).then_some(&self.viewer)
    }

    pub fn question(&self) -> String {
        format!("{} wants to view and control this computer, including its files and sound.", self.who())
    }

    /// The small print, if the question does not already say it.
    pub fn origin(&self) -> Option<String> {
        self.name.as_ref().map(|_| format!("Connecting from {}", self.viewer))
    }

    /// For the tray and everything else that says who is connected.
    pub(crate) fn connected(&self, session: u64) -> Connected {
        Connected { session, name: self.who().to_owned(), viewer: self.viewer.clone() }
    }
}

/// Says who is connected. Each name has its own line, because it can have a comma in it.
pub(crate) fn announcement(people: &[Connected]) -> String {
    match people {
        [person] => format!("{} is connected to this computer", person.name),
        _ => {
            let names = people.iter().map(|person| format!("\n{}", person.name));
            format!("{} people are connected to this computer:{}", people.len(), names.collect::<String>())
        }
    }
}

/// What is below the question whether to let `caller` in, where these are connected already.
fn small_print(caller: &Caller, others: &[Connected]) -> Option<String> {
    let others = others.iter().map(|other| format!("{} is connected already", other.name));
    let lines: Vec<_> = caller.origin().into_iter().chain(others).collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// Something that needs a yes from whoever is at the computer.
#[derive(Debug, Clone)]
pub(crate) struct Question {
    pub text: String,
    /// The small print, see [`Caller::origin`].
    pub origin: Option<String>,
    pub no: &'static str,
    pub yes: &'static str,
    /// What happens without an answer, which is the same as after a no.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub silence: &'static str,
    /// The viewer must not be able to say yes. Its input is ignored already, and Windows can tell the difference too.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub only_here: bool,
}

impl Question {
    /// Before the agent ends together with the sessions of those who are connected. One of them could have clicked on
    /// "Quit", by accident.
    pub fn quit(people: &[Connected]) -> Self {
        let text = match people {
            [person] => {
                let name = &person.name;
                format!("{name} is connected to this computer. Quit CleanDesk and end the session?")
            }
            _ => {
                let count = people.len();
                format!(
                    "{count} people are connected to this computer. Quit CleanDesk and end their sessions?"
                )
            }
        };
        Self {
            text,
            origin: None,
            no: "Cancel",
            yes: "Quit",
            silence: "Without an answer, CleanDesk keeps running.",
            only_here: false,
        }
    }

    /// `caller` wants to talk.
    pub fn call_from(caller: &Caller) -> Self {
        let who = caller.who();
        let text = format!(
            "{who} wants to talk to you. If you accept, they can hear the microphone of this computer."
        );
        Self::microphone(caller, text, "Decline", "Accept")
    }

    /// Someone has chosen in the tray to talk to `caller`, who can click there too.
    pub fn call_to(caller: &Caller) -> Self {
        let who = caller.who();
        let text =
            format!("Do you want to talk to {who}? They can then hear the microphone of this computer.");
        Self::microphone(caller, text, "Cancel", "Call")
    }

    /// The microphone was turned off during a call.
    pub fn microphone_again(caller: &Caller) -> Self {
        let who = caller.who();
        let text = format!("Turn the microphone of this computer on again? {who} can then hear you.");
        Self::microphone(caller, text, "Cancel", "Turn on")
    }

    fn microphone(caller: &Caller, text: String, no: &'static str, yes: &'static str) -> Self {
        let silence = "Without an answer, the microphone stays off.";
        Self { text, origin: caller.origin(), no, yes, silence, only_here: true }
    }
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

/// Takes the name and the color of someone.
type ShowMarks = dyn Fn(&str, MarkColor) -> Marks + Send + Sync;

/// The open screen and input devices. Belongs to all sessions together, see [`crate::shared`]. Dropping it ends it.
pub struct Desktop {
    pub frames: Frames,
    pub input: mpsc::Sender<InputEvent>,
    pub clipboard: Clipboard,
    pub screens: Screens,
    /// Lets someone show things on top of the selected screen, with this name and in this color. Once for each session, so
    /// that each has its own pointer and drawings, which are gone when the result is dropped.
    pub marks: Box<ShowMarks>,
    /// Of the computer's own keyboard and mouse.
    pub lock: InputLock,
}

impl Desktop {
    /// Whether it has ended by itself. Whoever still has it notices that soon.
    pub(crate) fn is_over(&self) -> bool {
        self.input.is_closed() || self.frames.has_changed().is_err()
    }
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

/// Asks again if any other answer than `no` comes so quickly that nobody can have read the question. It can appear just
/// where someone is about to click, also because they have answered the one before.
async fn deliberately<T: PartialEq, F: Future<Output = Result<T>>>(no: T, ask: impl Fn() -> F) -> Result<T> {
    const TOO_SOON: Duration = Duration::from_secs(1);
    loop {
        let asked = Instant::now();
        let answer = ask().await?;
        if answer == no || asked.elapsed() >= TOO_SOON {
            return Ok(answer);
        }
    }
}

/// How many people can be connected at once. Each one costs about a quarter of a processor core with a large screen that
/// changes all the time, and has a color of their own, of which there are as many. The windows in the corner of the screen
/// leave room for a note with that many names.
pub const MOST_PEOPLE: usize = 4;

#[derive(Clone)]
pub enum Backend {
    Native,
    /// A generated picture that ignores the real desktop, for trying things out and for tests.
    TestPattern {
        /// How many people can be connected at once.
        people: usize,
        /// To every question.
        answer: Answer,
        input: mpsc::UnboundedSender<InputEvent>,
        /// Gets what a tray icon would.
        tray: mpsc::UnboundedSender<Tray>,
        /// Stands for the one of the computer itself.
        keyboard: OwnKeyboard,
        /// Stands for whoever is there, when it is about calls.
        phone: OwnPhone,
    },
}

impl Backend {
    pub async fn open(&self) -> Result<Desktop> {
        match self {
            Self::Native => native::open().await,
            Self::TestPattern { input, keyboard, phone, .. } => {
                Ok(test_pattern::open(input.clone(), keyboard.clone(), phone.clone()))
            }
        }
    }

    /// Usually [`MOST_PEOPLE`].
    pub(crate) fn most_people(&self) -> usize {
        match self {
            Self::Native => MOST_PEOPLE,
            Self::TestPattern { people, .. } => *people,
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

    /// Asks whoever is at the computer to let `caller` in, where these are connected already.
    pub(crate) async fn ask(&self, caller: &Caller, others: &[Connected]) -> Result<Answer> {
        match self {
            Self::Native => {
                let ask = || native::ask(caller.question(), small_print(caller, others));
                deliberately(Answer::No, ask).await
            }
            Self::TestPattern { answer, .. } => Ok(*answer),
        }
    }

    /// Asks whether to quit although these are connected.
    pub(crate) async fn confirm_quit(&self, people: &[Connected]) -> Result<bool> {
        match self {
            Self::Native => deliberately(false, || native::confirm(Question::quit(people))).await,
            Self::TestPattern { answer, .. } => Ok(*answer != Answer::No),
        }
    }

    /// Asks about the microphone. No answer means no, and dropping the result takes the question away.
    pub(crate) async fn confirm(&self, question: Question) -> Result<bool> {
        match self {
            Self::Native => deliberately(false, || native::confirm(question.clone())).await,
            Self::TestPattern { phone, .. } => Ok(phone.ask(question).await),
        }
    }

    /// Opens the window for the chat.
    pub(crate) async fn chat_window(
        &self,
        start: chat::window::Start,
    ) -> Result<chat::window::Window, Missing> {
        match self {
            Self::Native => chat::window::Window::open("chat", start).await,
            Self::TestPattern { .. } => Ok(test_pattern::chat_window(start)),
        }
    }

    /// Opens the window that a call needs. The microphone is off at first.
    pub(crate) async fn call_window(
        &self,
        start: call::window::Start,
    ) -> Result<call::window::Window, Missing> {
        match self {
            Self::Native => call::window::Window::open("call", start).await,
            Self::TestPattern { phone, .. } => Ok(test_pattern::call_window(start, phone.clone())),
        }
    }

    /// Shows this small note until the returned value is dropped. A new one can be there before the one before is gone.
    pub(crate) async fn announce(&self, text: String) -> Box<dyn Any + Send> {
        match self {
            Self::Native => native::announce(text).await,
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
        assert_eq!((named.viewer(), Caller::new("laptop", "laptop").viewer()), (Some("laptop"), None));
        let unnamed = Caller::new(" \u{202e}<\n>", "laptop");
        let (named, unnamed_one) = (named.connected(7), unnamed.connected(8));
        assert_eq!((named.name.as_str(), named.viewer.as_str()), ("Anna Lee", "laptop"));
        let one = std::slice::from_ref(&unnamed_one);
        assert_eq!(announcement(one), "laptop is connected to this computer");
        assert!(Question::quit(one).text.starts_with("laptop is connected"));
        let both = [named, unnamed_one];
        assert_eq!(announcement(&both), "2 people are connected to this computer:\nAnna Lee\nlaptop");
        assert!(Question::quit(&both).text.starts_with("2 people are connected"));
        let ben = Caller::new("Ben", "phone");
        assert_eq!(small_print(&ben, &[]).unwrap(), "Connecting from phone");
        let all = "Connecting from phone\nAnna Lee is connected already\nlaptop is connected already";
        assert_eq!(small_print(&ben, &both).unwrap(), all);
        assert_eq!((unnamed.origin(), unnamed.viewer()), (None, None));
        assert_eq!(Caller::new(&"x".repeat(100), "").who().len(), 40);
    }

    #[tokio::test]
    async fn a_click_by_accident_does_not_count_as_a_yes() {
        let times = std::cell::Cell::new(0);
        let answers = |yes, after: &'static [u64]| {
            let times = &times;
            move || {
                let wait = after[times.replace(times.get() + 1)];
                async move {
                    tokio::time::sleep(Duration::from_millis(wait)).await;
                    Ok(yes)
                }
            }
        };
        assert!(deliberately(false, answers(true, &[10, 300, 1050])).await.unwrap());
        assert_eq!(times.replace(0), 3);
        // Nobody has to say no twice.
        assert!(!deliberately(false, answers(false, &[10])).await.unwrap());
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
