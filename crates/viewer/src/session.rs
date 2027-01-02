//! A connection to one computer: video in, input out.

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use cleandesk_audio::Volume;
use cleandesk_chat::{History, Message, Paces, State};
use cleandesk_proto::net::{self, VersionMismatch, read_live, spawn_writer};
use cleandesk_proto::{
    AgentToViewer, CLIPBOARD_LIMIT, CallRequest, CallState, ChatText, ControlRequest, ControlWish, Cursor,
    Everyone, InputEvent, InputLock, Lockable, Mark, NoControl, Quality, SESSION_VERSION, Screen, Secret,
    VIDEO_LIMIT, ViewerToAgent, shortened,
};
use eframe::egui::{Color32, ColorImage};
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;
use tokio::sync::mpsc;

use crate::Wake;
use crate::files::Files;
use crate::sound::Source;
use crate::voice::Call;

/// Agents send at most 3840. Graphics cards have a limit too, and going over it is fatal.
const MAX_SIDE: usize = 4096;
const MAX_SCREENS: usize = 64;
const MAX_PEOPLE: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Connecting,
    AwaitingApproval,
    Active,
    Ended(String),
    /// It never started, because one of the two is too old for the other.
    OtherVersion(VersionMismatch),
}

pub struct Picture {
    /// Which of the screens it shows.
    pub screen: usize,
    pub image: ColorImage,
}

struct Shared {
    phase: Phase,
    /// The newest picture that has not been taken yet.
    picture: Option<Picture>,
    frames: u64,
    share_clipboard: bool,
    /// The newest text copied on the computer that has not been taken yet.
    copied: Option<String>,
    screens: Screens,
    pointer: Option<(u16, u16)>,
    cursor: Cursor,
    lock: Option<InputLock>,
    /// Who is connected and who controls, and when the computer said so.
    everyone: Everyone,
    heard: Instant,
    /// How often the user has said what they want about control.
    wishes: u64,
    /// The last one that matters for [`Session::standing`]. Nothing from before that is an answer to it.
    awaited: u64,
    /// Why the user does not have control, if that is news.
    no_control: Option<NoControl>,
    /// The key for files and sound, once the session has started.
    files: Option<Secret>,
    call: CallState,
    wish: Wish,
}

/// Whether the user has control, after everything that they have wanted so far.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Standing {
    /// The computer has not said yet what comes of the last wish.
    Unknown,
    Controls,
    /// Whoever controls has been asked.
    Waits(ControlRequest),
    /// Neither.
    Nothing,
}

/// What the user wants with a call. The other computer cannot start one without this.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Wish {
    Nothing,
    /// They have started or accepted one.
    Talk,
    /// They have ended it. What the other computer says until it knows that is about the old one.
    End,
}

impl Shared {
    fn new() -> Self {
        Self {
            phase: Phase::Connecting,
            picture: None,
            frames: 0,
            share_clipboard: false,
            copied: None,
            screens: Screens::default(),
            pointer: None,
            cursor: Cursor::default(),
            lock: None,
            everyone: Everyone::default(),
            heard: Instant::now(),
            wishes: 0,
            awaited: 0,
            no_control: None,
            files: None,
            call: CallState::Off,
            wish: Wish::Nothing,
        }
    }

    fn standing(&self) -> Standing {
        let Everyone { you, controls, requests, wishes, .. } = &self.everyone;
        if *wishes < self.awaited {
            return Standing::Unknown;
        }
        if *controls == Some(*you) {
            return Standing::Controls;
        }
        let own = requests.iter().find(|request| request.by == *you);
        own.cloned().map_or(Standing::Nothing, Standing::Waits)
    }

    /// The other computer says who is there and who controls, and maybe why it is not the user.
    fn hear_everyone(&mut self, everyone: Everyone, why: Option<NoControl>) {
        (self.everyone, self.heard) = (everyone, Instant::now());
        // Otherwise it is about something that the user has wanted before, and they want something else by now.
        if self.standing() == Standing::Nothing {
            self.no_control = why.or(self.no_control.take());
        } else {
            self.no_control = None;
        }
    }

    /// The other computer says how things are with a call.
    fn hear_call(&mut self, state: CallState) {
        let is_over = matches!(state, CallState::Off | CallState::Over(_));
        if let CallState::On { key: ours, .. } = &self.call {
            // Another one would turn on the microphone again after the user has turned it off. It needs a new click.
            let is_same = matches!(&state, CallState::On { key, .. } if key == ours);
            if !is_same && !is_over {
                return;
            }
        }
        self.call = match (state, self.wish) {
            // What the user sees by now stays.
            (_, Wish::End) => self.call.clone(),
            // Nobody here has agreed to that.
            (CallState::On { .. }, Wish::Nothing) => return,
            (CallState::On { key, microphone }, Wish::Talk) => {
                CallState::On { key, microphone: microphone.shortened() }
            }
            (CallState::Over(reason), _) => CallState::Over(shortened(reason)),
            (state, _) => state,
        };
        if is_over {
            self.wish = Wish::Nothing;
        }
    }
}

/// The computer's screens, and which of them is shown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Screens {
    pub all: Vec<Screen>,
    pub selected: usize,
}

/// Disconnects when dropped.
pub struct Session {
    address: String,
    shared: Arc<Mutex<Shared>>,
    input: mpsc::UnboundedSender<InputEvent>,
    messages: mpsc::UnboundedSender<ViewerToAgent>,
    chat: Arc<Mutex<History>>,
    /// Counts what we have written there.
    written: Cell<u32>,
    task: tokio::task::AbortHandle,
}

impl Session {
    /// `name` is what the person at the computer sees. May be empty.
    pub fn open(address: String, ticket: Secret, name: String, wake: Wake) -> Self {
        let shared = Arc::new(Mutex::new(Shared::new()));
        let (input, input_rx) = mpsc::unbounded_channel();
        let (messages, messages_rx) = mpsc::unbounded_channel();
        let chat = Arc::new(Mutex::new(History::default()));
        let task = tokio::spawn({
            let (shared, chat, address) = (shared.clone(), chat.clone(), address.clone());
            async move {
                let channels = Channels { input: input_rx, messages: messages_rx };
                let end = match run(
                    &address,
                    ViewerToAgent::Open { ticket, name },
                    channels,
                    &shared,
                    &chat,
                    &wake,
                )
                .await
                {
                    Ok(reason) => Phase::Ended(shortened(reason)),
                    Err(e) => match e.downcast_ref() {
                        Some(mismatch) => Phase::OtherVersion(*mismatch),
                        None => Phase::Ended(shortened(format!("{e:#}"))),
                    },
                };
                lock(&shared).phase = end;
                wake();
            }
        })
        .abort_handle();
        Self { address, shared, input, messages, chat, written: Cell::new(0), task }
    }

    pub fn phase(&self) -> Phase {
        lock(&self.shared).phase.clone()
    }

    pub fn take_picture(&self) -> Option<Picture> {
        lock(&self.shared).picture.take()
    }

    /// Total frames decoded so far.
    pub fn frames(&self) -> u64 {
        lock(&self.shared).frames
    }

    pub fn input(&self) -> &mpsc::UnboundedSender<InputEvent> {
        &self.input
    }

    /// Whether to receive text that is copied on the computer.
    pub fn share_clipboard(&self, share: bool) {
        let mut shared = lock(&self.shared);
        shared.share_clipboard = share;
        shared.copied = None;
        drop(shared);
        let _ = self.messages.send(ViewerToAgent::ShareClipboard(share));
    }

    /// Puts text on the computer's clipboard.
    pub fn send_clipboard(&self, text: String) {
        let _ = self.messages.send(ViewerToAgent::Clipboard(text));
    }

    pub fn screens(&self) -> Screens {
        lock(&self.shared).screens.clone()
    }

    /// Shows another one of [`Self::screens`].
    pub fn select_screen(&self, screen: usize) {
        let _ = self.messages.send(ViewerToAgent::SelectScreen(screen as u32));
    }

    /// How good the picture should be.
    pub fn choose_quality(&self, quality: Quality) {
        let _ = self.messages.send(ViewerToAgent::Quality(quality));
    }

    /// Shows something on top of the computer's screen.
    pub fn mark(&self, mark: Mark) {
        let _ = self.messages.send(ViewerToAgent::Mark(mark));
    }

    /// Writes to whoever is at the computer.
    pub fn send_chat(&self, text: ChatText) {
        let id = self.written.get();
        self.written.set(id.wrapping_add(1));
        self.chat().add(Message { id, own: true, by: None, text: text.clone(), state: State::Sent });
        let _ = self.messages.send(ViewerToAgent::Chat { id, text });
    }

    /// What was written so far. New messages wait for as long as the result is held.
    pub fn chat(&self) -> MutexGuard<'_, History> {
        lock(&self.chat)
    }

    /// Where the pointer is on the shown screen, as in [`InputEvent::PointerMove`]. `None` if it is not
    /// there.
    pub fn pointer(&self) -> Option<(u16, u16)> {
        lock(&self.shared).pointer
    }

    /// What the pointer looks like there.
    pub fn cursor(&self) -> Cursor {
        lock(&self.shared).cursor
    }

    /// Whether the computer's own keyboard and mouse are locked. `None` until the computer has said it.
    pub fn lock(&self) -> Option<InputLock> {
        lock(&self.shared).lock.clone()
    }

    /// Why they are not locked, if that is news since the last call.
    pub fn take_lock_reason(&self) -> Option<String> {
        lock(&self.shared).lock.as_mut()?.reason.take()
    }

    /// Asks the computer to lock its own keyboard and mouse, or to unlock them. [`Self::lock`] says what comes of it.
    pub fn lock_input(&self, on: bool) {
        let _ = self.messages.send(ViewerToAgent::LockInput(on));
    }

    /// Who is connected to the computer, and who controls it. Nobody at first. The time that is left for requests is the
    /// one from now on.
    pub fn everyone(&self) -> Everyone {
        let shared = lock(&self.shared);
        let mut everyone = shared.everyone.clone();
        let passed = shared.heard.elapsed().as_millis() as u32;
        for request in &mut everyone.requests {
            request.left = request.left.saturating_sub(passed);
        }
        everyone
    }

    pub fn standing(&self) -> Standing {
        lock(&self.shared).standing()
    }

    /// Whether the user has control. Without that, the computer ignores what they do.
    pub fn has_control(&self) -> bool {
        self.standing() == Standing::Controls
    }

    /// Takes control or gives it back, or answers someone else who wants it. [`Self::standing`] says what comes of it, and
    /// [`Self::take_no_control`] why not.
    pub fn control(&self, wish: ControlWish) {
        let mut shared = lock(&self.shared);
        shared.wishes += 1;
        // After "not now" the user still has control, and nothing may interrupt what they do.
        if !matches!(wish, ControlWish::Answer { hand_over: false, .. }) {
            shared.awaited = shared.wishes;
            shared.no_control = None;
        }
        // Still locked, so that the computer hears them in the order in which they were counted.
        let _ = self.messages.send(ViewerToAgent::Control(wish));
    }

    /// Why the user did not get control or has lost it, if that is news since the last call.
    pub fn take_no_control(&self) -> Option<NoControl> {
        lock(&self.shared).no_control.take()
    }

    /// Without a computer. Also returns what it would get.
    #[cfg(test)]
    pub(crate) fn imagined()
    -> (Self, mpsc::UnboundedReceiver<InputEvent>, mpsc::UnboundedReceiver<ViewerToAgent>) {
        let (input, input_rx) = mpsc::unbounded_channel();
        let (messages, messages_rx) = mpsc::unbounded_channel();
        let session = Self {
            address: String::new(),
            shared: Arc::new(Mutex::new(Shared::new())),
            input,
            messages,
            chat: Arc::default(),
            written: Cell::new(0),
            task: tokio::spawn(async {}).abort_handle(),
        };
        (session, input_rx, messages_rx)
    }

    /// As if the computer had said this, and had heard everything that the user wants.
    #[cfg(test)]
    pub(crate) fn pretend(&self, everyone: Everyone, why: Option<NoControl>) {
        let mut shared = lock(&self.shared);
        let wishes = shared.wishes;
        shared.hear_everyone(Everyone { wishes, ..everyone }, why);
    }

    /// How things are with the call. It is only ever [`CallState::On`] after [`Self::start_call`] or
    /// [`Self::accept_call`].
    pub fn call(&self) -> CallState {
        lock(&self.shared).call.clone()
    }

    /// Asks whoever is at the computer to talk. [`Self::call`] says what comes of it.
    pub fn start_call(&self) {
        if net::is_this_computer(&self.address) {
            let reason = "this is the computer that you are using";
            lock(&self.shared).call = CallState::Over(reason.into());
            return;
        }
        self.wish(Wish::Talk, CallRequest::Start);
    }

    pub fn accept_call(&self) {
        if net::is_this_computer(&self.address) {
            return self.fail_call("this is the computer that you are using".into());
        }
        self.wish(Wish::Talk, CallRequest::Accept);
    }

    /// Cancels, declines or hangs up.
    pub fn end_call(&self) {
        self.wish(Wish::End, CallRequest::End);
    }

    /// Whether the user has ended a call and the other computer has not confirmed that yet.
    pub(crate) fn is_hanging_up(&self) -> bool {
        lock(&self.shared).wish == Wish::End
    }

    /// Hangs up, because it does not work on this side.
    pub(crate) fn fail_call(&self, reason: String) {
        self.end_call();
        lock(&self.shared).call = CallState::Over(reason);
    }

    fn wish(&self, wish: Wish, request: CallRequest) {
        let mut shared = lock(&self.shared);
        let is_over = matches!(shared.call, CallState::Off | CallState::Over(_));
        match wish {
            // The one before has to be over first.
            Wish::Talk if shared.wish == Wish::End => return,
            // It can have run out just now. Nobody would answer.
            Wish::Talk if request == CallRequest::Accept && shared.call != CallState::Offered => return,
            Wish::End if is_over && shared.wish == Wish::Nothing => return,
            Wish::End => shared.call = CallState::Off,
            Wish::Talk if is_over => shared.call = CallState::Asking,
            _ => {}
        }
        shared.wish = wish;
        drop(shared);
        let _ = self.messages.send(ViewerToAgent::Call(request));
    }

    /// Talks until the result is dropped, while [`Self::call`] is on.
    pub(crate) fn talk(&self, volume: Volume, wake: Wake) -> Option<Call> {
        Some(Call::start(self.voice()?, volume, self.messages.clone(), wake))
    }

    /// Access to the computer's files, once the session has started.
    pub fn files(&self, wake: Wake, downloads: PathBuf) -> Option<Files> {
        let key = lock(&self.shared).files.clone()?;
        Some(Files::new(self.address.clone(), key, wake, downloads))
    }

    /// Where the voices of the call go, while it is on.
    pub fn voice(&self) -> Option<Source> {
        match self.call() {
            CallState::On { key, .. } => Some(Source::new(self.address.clone(), key)),
            _ => None,
        }
    }

    /// Access to what the computer plays, once the session has started.
    pub fn sound(&self) -> Option<Source> {
        Some(Source::new(self.address.clone(), lock(&self.shared).files.clone()?))
    }

    /// Text that was copied on the computer since the last call.
    pub fn take_copied(&self) -> Option<String> {
        lock(&self.shared).copied.take()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The background task's ends of the channels in [`Session`].
struct Channels {
    input: mpsc::UnboundedReceiver<InputEvent>,
    messages: mpsc::UnboundedReceiver<ViewerToAgent>,
}

/// Returns the reason the agent gave for ending the session.
async fn run(
    address: &str,
    open: ViewerToAgent,
    mut channels: Channels,
    shared: &Arc<Mutex<Shared>>,
    chat: &Mutex<History>,
    wake: &Wake,
) -> Result<String> {
    let (mut reader, writer) = net::open(address, SESSION_VERSION, &open).await?;

    let (tx, rx) = mpsc::channel(256);
    spawn_writer(writer, rx, ViewerToAgent::Ping);
    let (video_tx, video_rx) = mpsc::channel(8);
    std::thread::spawn({
        let (shared, wake, tx) = (shared.clone(), wake.clone(), tx.clone());
        move || {
            if let Err(e) = decode(video_rx, &tx, &shared, &wake) {
                lock(&shared).phase = Phase::Ended(format!("could not decode the video: {e:#}"));
                wake();
            }
        }
    });

    let mut paces = Paces::default();
    let mut no_control = None;
    let read_loop = async {
        loop {
            let phase = match read_live(&mut reader, VIDEO_LIMIT).await? {
                AgentToViewer::Ping => continue,
                AgentToViewer::Frame { screen, data } => {
                    video_tx.send((screen as usize, data)).await.context("the video decoder stopped")?;
                    continue;
                }
                AgentToViewer::Clipboard(text) => {
                    let mut shared = lock(shared);
                    if shared.share_clipboard && text.len() <= CLIPBOARD_LIMIT {
                        shared.copied = Some(text);
                        wake();
                    }
                    continue;
                }
                AgentToViewer::Screens { all, selected } => {
                    if all.len() > MAX_SCREENS {
                        bail!("the computer says that it has {} screens", all.len());
                    }
                    let mut shared = lock(shared);
                    shared.screens = Screens { all, selected: selected as usize };
                    // That was on the screen before. A new position follows.
                    shared.pointer = None;
                    drop(shared);
                    wake();
                    continue;
                }
                AgentToViewer::Pointer(pointer) => {
                    lock(shared).pointer = pointer;
                    wake();
                    continue;
                }
                AgentToViewer::Cursor(cursor) => {
                    lock(shared).cursor = cursor;
                    wake();
                    continue;
                }
                AgentToViewer::Chat { mut by, text } => {
                    if let Some(person) = &mut by {
                        person.name = shortened(std::mem::take(&mut person.name));
                        person.viewer = person.viewer.take().map(shortened);
                    }
                    if text.is_empty() {
                        continue;
                    }
                    if paces.take(by.as_ref().map(|person| person.number), Instant::now()) {
                        lock(chat).add(Message { id: 0, own: false, by, text, state: State::Shown });
                    } else {
                        // Many can come at once after the connection was stuck. Nothing gets lost in silence.
                        lock(chat).miss(1);
                    }
                    wake();
                    continue;
                }
                AgentToViewer::ChatMissed(count) => {
                    lock(chat).miss(count);
                    wake();
                    continue;
                }
                AgentToViewer::ChatAnswer { id, problem } => {
                    lock(chat).answer(id, problem);
                    wake();
                    continue;
                }
                AgentToViewer::Lock(mut state) => {
                    if let Lockable::OnlyMouse(why) | Lockable::Nothing(why) = &mut state.can {
                        *why = shortened(std::mem::take(why));
                    }
                    state.reason = state.reason.map(shortened);
                    lock(shared).lock = Some(state);
                    wake();
                    continue;
                }
                AgentToViewer::Call(state) => {
                    lock(shared).hear_call(state);
                    wake();
                    continue;
                }
                AgentToViewer::Everyone(mut everyone) => {
                    if everyone.people.len().max(everyone.requests.len()) > MAX_PEOPLE {
                        bail!("the computer says that {} people are connected", everyone.people.len());
                    }
                    for person in &mut everyone.people {
                        person.name = shortened(std::mem::take(&mut person.name));
                        person.viewer = person.viewer.take().map(shortened);
                    }
                    lock(shared).hear_everyone(everyone, no_control.take());
                    wake();
                    continue;
                }
                AgentToViewer::NoControl(why) => {
                    // Shown together with what it belongs to, which comes next.
                    no_control = Some(why.shortened());
                    continue;
                }
                AgentToViewer::AwaitingApproval => Phase::AwaitingApproval,
                AgentToViewer::Started { files } => {
                    lock(shared).files = Some(files);
                    Phase::Active
                }
                AgentToViewer::Ended(reason) => return Ok(reason),
            };
            lock(shared).phase = phase;
            wake();
        }
    };
    let forward = async {
        loop {
            let msg = tokio::select! {
                biased;
                // First, so that a paste right after copied text uses it.
                Some(msg) = channels.messages.recv() => msg,
                Some(event) = channels.input.recv() => ViewerToAgent::Input(event),
                else => break,
            };
            if tx.send(msg).await.is_err() {
                break;
            }
        }
        // The read loop reports why the connection ended.
        std::future::pending().await
    };
    tokio::select! {
        result = read_loop => result,
        result = forward => result,
    }
}

/// Runs until the connection closes.
fn decode(
    mut video: mpsc::Receiver<(usize, Vec<u8>)>,
    tx: &mpsc::Sender<ViewerToAgent>,
    shared: &Mutex<Shared>,
    wake: &Wake,
) -> Result<()> {
    let mut decoder = Decoder::new()?;
    while let Some((screen, data)) = video.blocking_recv() {
        if let Some(yuv) = decoder.decode(&data)? {
            let (width, height) = yuv.dimensions();
            // An empty one would be fatal for the graphics library, just as one that is too large.
            if width.max(height) > MAX_SIDE || width.min(height) == 0 {
                bail!("the picture has an impossible size ({width}x{height})");
            }
            // Ready to show, so that the window does not have to convert it.
            let mut image = ColorImage::filled([width, height], Color32::TRANSPARENT);
            yuv.write_rgba8(image.as_raw_mut());
            let mut shared = lock(shared);
            shared.picture = Some(Picture { screen, image });
            shared.frames += 1;
        }
        let _ = tx.blocking_send(ViewerToAgent::Ack);
        wake();
    }
    Ok(())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use cleandesk_proto::Microphone;

    use super::*;

    #[tokio::test]
    async fn the_newest_wish_wins() {
        let session = Session::open("127.0.0.1:1".into(), Secret::generate(), String::new(), Arc::new(|| {}));
        const YOU: u64 = 1;
        const ANNA: u64 = 2;
        let hear = |wishes, controls, asks: bool, why: Option<NoControl>| {
            let request = ControlRequest { number: 7, by: YOU, left: 9000, takes_over: false };
            let requests = asks.then_some(request).into_iter().collect();
            let everyone = Everyone { you: YOU, controls, requests, wishes, ..Everyone::default() };
            lock(&session.shared).hear_everyone(everyone, why);
            session.standing()
        };
        assert_eq!(session.standing(), Standing::Nothing);
        session.control(ControlWish::Take);
        assert_eq!(session.standing(), Standing::Unknown);
        assert!(matches!(hear(1, Some(ANNA), true, None), Standing::Waits(request) if request.number == 7));
        // They cancel it and ask again, just when Anna says no to the first one.
        session.control(ControlWish::GiveUp);
        session.control(ControlWish::Take);
        assert_eq!(hear(1, Some(ANNA), false, Some(NoControl::Declined)), Standing::Unknown);
        assert_eq!(session.take_no_control(), None);
        assert_eq!(hear(2, None, false, None), Standing::Unknown);
        assert_eq!(hear(3, Some(YOU), false, None), Standing::Controls);
        assert_eq!(session.take_no_control(), None);

        // Somebody else may not have it, which interrupts nothing.
        session.control(ControlWish::Answer { request: 8, hand_over: false });
        assert!(session.has_control());
        // And then they may. From then on nothing goes there, also before the computer has heard of it.
        session.control(ControlWish::Answer { request: 9, hand_over: true });
        assert!(!session.has_control());
        // It was too late, because the other one does not want it any more.
        assert_eq!(hear(5, Some(YOU), false, None), Standing::Controls);
        let over = || Some(NoControl::TakenOver { by: "Anna".into() });
        assert_eq!(hear(5, Some(ANNA), false, over()), Standing::Nothing);
        // Something else changes before anybody has looked.
        assert_eq!(hear(5, None, false, None), Standing::Nothing);
        assert_eq!((session.take_no_control(), session.take_no_control()), (over(), None));
    }

    #[tokio::test]
    async fn the_other_computer_cannot_start_a_call_by_itself() {
        // The microphone here goes on with `CallState::On`.
        let session = Session::open("127.0.0.1:1".into(), Secret::generate(), String::new(), Arc::new(|| {}));
        let key = Secret::generate();
        let on = || CallState::On { key: key.clone(), microphone: Microphone::On };
        let after = |state| {
            lock(&session.shared).hear_call(state);
            session.call()
        };
        assert_eq!(after(on()), CallState::Off);
        assert_eq!(after(CallState::Offered), CallState::Offered);
        assert_eq!(after(on()), CallState::Offered);
        session.accept_call();
        assert_eq!(after(on()), on());
        // Neither can it start another one after that. News about this one still count.
        let another = || CallState::On { key: Secret::generate(), microphone: Microphone::On };
        for other in [CallState::Asking, CallState::Offered, another()] {
            assert_eq!(after(other), on());
        }
        let muted = CallState::On { key: key.clone(), microphone: Microphone::Muted };
        assert_eq!(after(muted.clone()), muted);
        assert_eq!(after(CallState::Off), CallState::Off);
        assert_eq!(after(another()), CallState::Off);
        assert_eq!(after(CallState::Offered), CallState::Offered);
        assert_eq!(after(another()), CallState::Offered);
        session.accept_call();
        assert_eq!(after(on()), on());
        // It has not heard yet that the user has hung up, and then ends it.
        session.end_call();
        assert_eq!(after(on()), CallState::Off);
        assert!(session.is_hanging_up());
        assert_eq!(after(CallState::Off), CallState::Off);
        assert!(!session.is_hanging_up());
        assert_eq!(after(on()), CallState::Off);
        // An offer runs out just when the user accepts it. That must not keep them from the next one.
        assert_eq!(after(CallState::Offered), CallState::Offered);
        let late = CallState::Over("late".into());
        assert_eq!(after(late.clone()), late);
        session.accept_call();
        assert_eq!(session.call(), late);
        session.end_call();
        session.start_call();
        assert_eq!(session.call(), CallState::Asking);
        assert_eq!(after(CallState::Over("no".into())), CallState::Over("no".into()));
        assert_eq!(after(on()), CallState::Over("no".into()));
    }
}
