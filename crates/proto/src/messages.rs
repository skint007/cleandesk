use serde::{Deserialize, Deserializer, Serialize};

use crate::{ChatProblem, ChatText, Secret};

pub type DeviceId = String;
/// Stays the same for as long as someone has access, and is never used again. Names can be.
pub type PersonId = String;

/// First message on every connection. Kept separate from the rest so that a version mismatch can
/// always be decoded and reported.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    pub version: u16,
}

/// Shortens text from another computer that is only there to be read, such as an error. Showing millions of
/// characters would take all of the memory. Keeps the end too, because that is often the reason.
pub fn shortened(text: String) -> String {
    const EACH_END: usize = 250;
    let start = text.char_indices().nth(EACH_END).map(|(index, _)| index);
    let end = text.char_indices().nth_back(EACH_END - 1).map(|(index, _)| index);
    match (start, end) {
        (Some(start), Some(end)) if start < end => format!("{}…{}", &text[..start], &text[end..]),
        _ => text,
    }
}

/// A part of a message that was added later. It has to be the last one. Programs from before that ignore it, because
/// they do not look at what is left of a message, and if they send the message, this is the default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Added<T>(pub T);

impl<'de, T: Deserialize<'de> + Default> Deserialize<'de> for Added<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // The only reason to fail is that there is nothing left.
        Ok(Self(T::deserialize(deserializer).unwrap_or_default()))
    }
}

/// Whether someone at the computer has to approve each session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Access {
    Ask,
    Unattended,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    pub id: DeviceId,
    pub name: String,
    pub os: String,
    pub access: Access,
    /// Someone at the computer chose [`Access::Ask`]. Only they can change that.
    pub locked: bool,
    pub online: bool,
    /// Unix seconds. `None` if the computer has never connected.
    pub last_seen: Option<i64>,
    /// Of the agent, when it was last connected.
    pub version: Option<String>,
    /// Who can share this computer, besides admins. Viewers who are not admins only see it if it is them.
    pub owner: Option<PersonId>,
    /// Where it accepts sessions, as `ip:port`. `None` while it is offline.
    pub address: Option<String>,
    /// Someone at the computer chose to always allow the receiver of this, even with [`Access::Ask`].
    pub always_allowed: bool,
}

/// Someone who uses the viewer, as the server describes them to themselves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct You {
    pub id: PersonId,
    pub name: String,
    pub admin: bool,
    /// Whether they can share the computers that they own.
    pub may_share: bool,
}

/// Someone who uses the viewer, as the server describes them to others.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Person {
    pub id: PersonId,
    pub name: String,
    /// Admins can connect to every computer.
    pub admin: bool,
    /// Which computers were shared with them, among those that the receiver of this can share.
    pub shared: Vec<DeviceId>,
    /// Which of the same computers let them in without asking, because someone there chose that.
    pub always_allowed: Vec<DeviceId>,
}

/// What admins can change about the server while it is running.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerSettings {
    /// Whether programs that ask for updates get any.
    pub offer_updates: bool,
    /// How long new codes work.
    pub code_minutes: u32,
    /// Whether people who are not admins can share the computers that they own.
    pub members_share: bool,
}

/// One of the [`ServerSettings`], so that two admins do not undo each other's changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerSetting {
    OfferUpdates(bool),
    CodeMinutes(u32),
    MembersShare(bool),
}

impl ServerSettings {
    pub const CODE_MINUTES: std::ops::RangeInclusive<u32> = 5..=7 * 24 * 60;
}

impl Default for ServerSettings {
    fn default() -> Self {
        Self { offer_updates: true, code_minutes: 60, members_share: true }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    pub version: String,
    pub address: String,
    /// Unix seconds.
    pub started: i64,
    /// The latest version that was published on the server, also if it is not offered.
    pub update: Option<String>,
    pub settings: ServerSettings,
}

/// What a code is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Purpose {
    /// Lets someone use the viewer.
    Person,
    /// Adds a computer to the directory.
    Computer,
}

// ---- Any client -> server ----

#[derive(Debug, Serialize, Deserialize)]
pub enum Login {
    /// Exchange a one-time code for a permanent device identity.
    Enroll {
        code: Secret,
        name: String,
        os: String,
        access: Access,
    },
    /// `address` is where this agent accepts sessions, as `ip:port`.
    Agent {
        id: DeviceId,
        key: Secret,
        os: String,
        address: String,
        /// Someone at the computer chose [`Access::Ask`], as in [`Device::locked`].
        locked: bool,
        version: String,
    },
    /// Exchange a one-time code for a permanent access token.
    Join {
        code: Secret,
        name: String,
    },
    Viewer {
        token: Secret,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum LoginReply {
    Enrolled { id: DeviceId, key: Secret },
    Agent,
    Joined { token: Secret },
    Viewer(You),
    Refused(String),
}

// ---- Any program -> server, on a connection for updates ----

/// The only message on such a connection. See [`crate::UPDATES_VERSION`] for why this may never change.
#[derive(Debug, Serialize, Deserialize)]
pub enum UpdateRequest {
    /// Answered with a `Vec<u8>`: what the publisher has signed, or nothing if there are no updates.
    Latest,
    /// One of the files of the latest version. Answered with an `Option<u64>`: `None` if there is no such file,
    /// or its size, followed by just its contents.
    File(String),
}

// ---- Agent <-> server ----

#[derive(Debug, Serialize, Deserialize)]
pub enum ServerToAgent {
    Ping,
    /// A viewer is about to connect with this ticket.
    Offer {
        offer: u64,
        ticket: Secret,
        person: PersonId,
        /// Their name.
        viewer: String,
        access: Access,
        /// They are an admin or the owner of the computer. So they get control if whoever has it does not answer. Servers
        /// until 0.7.1 do not say it.
        takes_over: Added<bool>,
    },
    /// What is set now. Sent at login and after every change.
    Access(Access),
    /// These are no longer always allowed. Always answered with [`AgentToServer::AlwaysAllowed`], and sent again for as
    /// long as that still has them. There is no message for the opposite: only someone at the computer can choose that.
    AskAgain(Vec<PersonId>),
}

#[derive(Debug, Serialize, Deserialize)]
pub enum AgentToServer {
    Ping,
    /// The ticket is registered, so the viewer can be told to connect.
    OfferReady {
        offer: u64,
    },
    /// Someone at the computer chose this.
    SetAccess(Access),
    /// Everyone who gets in without asking, by the choice of someone at the computer, now or after a restart. Sent at
    /// login and after every change.
    AlwaysAllowed(Vec<PersonId>),
}

// ---- Viewer <-> server ----

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ViewerToServer {
    Ping,
    Connect {
        device: DeviceId,
    },
    /// For admins, and for the owner of the computer if the server allows it.
    Share {
        device: DeviceId,
        person: PersonId,
        shared: bool,
    },
    /// No longer lets someone in just because a person at the computer once chose to always allow them. For admins,
    /// and for the owner of the computer.
    AskAgain {
        device: DeviceId,
        person: PersonId,
    },
    // The rest need an admin viewer.
    SetAccess {
        device: DeviceId,
        access: Access,
    },
    Rename {
        device: DeviceId,
        name: String,
    },
    Remove {
        device: DeviceId,
    },
    SetOwner {
        device: DeviceId,
        owner: Option<PersonId>,
    },
    /// Answered with [`ServerToViewer::Code`].
    CreateCode(Purpose),
    SetAdmin {
        person: PersonId,
        admin: bool,
    },
    RemovePerson {
        person: PersonId,
    },
    ChangeSetting(ServerSetting),
}

#[derive(Debug, Serialize, Deserialize)]
pub enum ServerToViewer {
    Ping,
    /// The complete directory. Sent at login and after every change.
    Directory(Vec<Device>),
    // The next three are also sent at login and after every change.
    You(You),
    /// Everyone, for those who can share something. Owners who cannot only get those who are always allowed at their
    /// computers, and others nobody.
    People(Vec<Person>),
    /// Only for admins.
    Server(ServerInfo),
    Code {
        purpose: Purpose,
        code: Secret,
        minutes: u32,
    },
    ConnectReady {
        device: DeviceId,
        address: String,
        ticket: Secret,
    },
    ConnectFailed {
        device: DeviceId,
        reason: String,
    },
    /// A request was not carried out.
    Rejected(String),
}

// ---- Viewer <-> agent (a session) ----

#[derive(Debug, Serialize, Deserialize)]
pub enum ViewerToAgent {
    Ping,
    /// Must be the first message after [`Hello`].
    Open {
        ticket: Secret,
        /// Who is asking. The person's own choice, so nothing may depend on it being true. Empty if they
        /// did not say.
        name: String,
    },
    Input(InputEvent),
    /// One frame was decoded. The agent limits how many frames are unacknowledged, which keeps
    /// latency bounded on slow links.
    Ack,
    /// Whether to send [`AgentToViewer::Clipboard`]. Off until the viewer asks for it.
    ShareClipboard(bool),
    /// Text that was copied at the viewer.
    Clipboard(String),
    /// Show another screen: a position in the last [`AgentToViewer::Screens`]. Pointer positions refer
    /// to this screen from then on.
    SelectScreen(u32),
    /// Show something on top of the chosen screen.
    Mark(Mark),
    /// Whether the computer's own keyboard and mouse should do nothing. Off until the viewer asks for it, which it only
    /// does while controlling. Answered with [`AgentToViewer::Lock`], which says what really happened.
    LockInput(bool),
    /// Answered with [`AgentToViewer::ChatAnswer`], which has the same number.
    Chat {
        id: u32,
        text: ChatText,
    },
    /// About talking to whoever is at the computer. See [`CallState`] for what comes of it. Starting one needs control.
    Call(CallRequest),
    /// About who controls the computer. [`AgentToViewer::Everyone`] says what comes of it, and [`AgentToViewer::NoControl`]
    /// why not. Without control, the computer ignores input, the clipboard and the lock, and files that are sent there. It
    /// also ignores the choice of a screen while somebody else has control.
    Control(ControlWish),
    /// How good the picture should be. Everybody gets one of their own. It is [`Quality::Auto`] until the viewer sends this.
    Quality(Quality),
    /// Instead of [`Self::Open`]: use this connection for one request about files. From then on both sides
    /// send only [`FileMsg`]. Each request has its own connection, so that it does not hold up the picture.
    Files {
        /// From [`AgentToViewer::Started`].
        key: Secret,
        request: FileRequest,
    },
    /// Instead of [`Self::Open`]: use this connection for what the computer plays. From then on both sides send only
    /// [`SoundMsg`]. The agent captures sound only while there is such a connection. Each session has one at a time: a new
    /// one takes the place of the one before.
    Sound {
        /// The same as for [`Self::Files`].
        key: Secret,
    },
    /// Instead of [`Self::Open`]: use this connection for the voices of a call. From then on both sides send only
    /// [`SoundMsg`]. The microphone at the computer is only on while there is such a connection, and the call ends with
    /// it.
    Voice {
        /// From [`CallState::On`]. Works once.
        key: Secret,
    },
}

/// What matters to whoever watches, if the connection cannot have everything.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Quality {
    /// As good as the connection allows right now.
    #[default]
    Auto,
    /// The best picture, even if it comes late.
    Best,
    /// Less data, and still good to read.
    Balanced,
    /// As little data as possible.
    Low,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum AgentToViewer {
    Ping,
    /// Someone at the computer is being asked to approve.
    AwaitingApproval,
    /// `files` is the key for [`ViewerToAgent::Files`] and [`ViewerToAgent::Sound`], valid until the session ends.
    Started {
        files: Secret,
    },
    /// One H.264 access unit, and which of the screens it shows. Its resolution is in the bitstream and
    /// can change at any time.
    Frame {
        screen: u32,
        data: Vec<u8>,
    },
    /// Text that was copied on the computer.
    Clipboard(String),
    /// Sent at the start and after every change.
    Screens {
        all: Vec<Screen>,
        selected: u32,
    },
    /// Where the pointer is on the shown screen, on the same scale as [`InputEvent::PointerMove`]. `None`
    /// if it is on another screen or hidden.
    Pointer(Option<(u16, u16)>),
    /// What the pointer looks like, after every change. It starts as [`Cursor::Arrow`].
    Cursor(Cursor),
    /// Sent once it is known what can be locked, and after every change.
    Lock(InputLock),
    /// Someone else has written this.
    Chat {
        /// `None` for the person at the computer. Whoever controls the computer can write there too, so nothing may depend
        /// on it. Not only the number, because they can be gone by now.
        by: Option<Participant>,
        text: ChatText,
    },
    /// This many messages of others did not get here, because the connection is too slow for them. They would have come
    /// between the one before and the next one.
    ChatMissed(u32),
    /// Whether a [`ViewerToAgent::Chat`] is visible at the computer now.
    ChatAnswer {
        id: u32,
        problem: Option<ChatProblem>,
    },
    /// Sent after every change.
    Call(CallState),
    /// Who is connected, and who controls. Sent at the start and after every change.
    Everyone(Everyone),
    /// Why the receiver does not have control, or not any more. Not sent if they have given it back or handed it over
    /// themselves. It belongs to the next [`Self::Everyone`], which always follows.
    NoControl(NoControl),
    /// The session is over; the connection closes after this.
    Ended(String),
}

/// Who is connected to the computer, and who of them controls it. Always all of it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Everyone {
    /// In the order in which they came.
    pub people: Vec<Participant>,
    /// The number of the receiver.
    pub you: u64,
    /// The number of who controls. `None` if it is free, as at first.
    pub controls: Option<u64>,
    /// Who waits for control, in the order in which they have asked. Only while somebody has it.
    pub requests: Vec<ControlRequest>,
    /// The number of who has a call with the person at the computer, or is about to have one.
    pub call: Option<u64>,
    /// How many [`ViewerToAgent::Control`] of the receiver this knows about. Whatever it says is older than the others.
    pub wishes: u64,
}

impl Everyone {
    /// The color of the receiver.
    pub fn color(&self) -> MarkColor {
        self.people
            .iter()
            .find(|person| person.number == self.you)
            .map(|person| person.color)
            .unwrap_or_default()
    }
}

/// Someone who is connected to the computer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Participant {
    /// Another one for each session. Never used again.
    pub number: u64,
    /// What they call themselves, or the name of their viewer. Nothing may depend on it being true.
    pub name: String,
    /// The name of their viewer, which the server vouches for, if it is another one.
    pub viewer: Option<String>,
    /// Nobody else who is connected has the same, unless there are more people than colors.
    pub color: MarkColor,
}

/// Someone wants control, and whoever has it can say something about that.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlRequest {
    /// For [`ControlWish::Answer`]. Another one for each request.
    pub number: u64,
    /// The number of the [`Participant`].
    pub by: u64,
    /// How long it still waits for an answer, in milliseconds, when this was sent.
    pub left: u32,
    /// Without an answer, they get control after that time. Otherwise the request is over then.
    pub takes_over: bool,
}

/// What a viewer wants with the control of the computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlWish {
    /// To have it. If somebody else does, they are asked.
    Take,
    /// Not to have it any more, or not to wait for it any more.
    GiveUp,
    /// The answer to a [`ControlRequest`], from who controls. Ignored if that is over.
    Answer { request: u64, hand_over: bool },
}

/// Why someone does not have control. The names are those of the others.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NoControl {
    /// Whoever has it has said "not now".
    Declined,
    /// Whoever has it did not answer in time.
    NoAnswer,
    /// They did not answer in time, and this person may take it over then.
    TakenOver { by: String },
    /// This person has got it instead.
    Given { to: String },
    /// They have asked a short time ago, and can ask again after this many seconds.
    TooSoon { seconds: u32 },
}

impl NoControl {
    /// For one of the other side, which can say anything.
    pub fn shortened(self) -> Self {
        match self {
            Self::TakenOver { by } => Self::TakenOver { by: shortened(by) },
            Self::Given { to } => Self::Given { to: shortened(to) },
            other => other,
        }
    }
}

/// What the viewer wants with a call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallRequest {
    /// Start one. Someone at the computer is asked, always.
    Start,
    /// The user of the viewer has accepted a [`CallState::Offered`].
    Accept,
    /// Cancel, decline or hang up.
    End,
    /// How things are with the viewer's own microphone.
    Microphone(Microphone),
}

/// How things are with the call between the viewer and whoever is at the computer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallState {
    /// There is none.
    #[default]
    Off,
    /// The same, and why it is over or did not start.
    Over(String),
    /// Someone at the computer is asked whether to turn on the microphone there.
    Asking,
    /// Someone at the computer wants to talk, and has agreed to turn on the microphone there.
    Offered,
    /// Both sides want to talk. The viewer now has to open a [`ViewerToAgent::Voice`].
    On {
        /// Only for this call.
        key: Secret,
        /// The one at the computer.
        microphone: Microphone,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Microphone {
    /// It is about to be turned on.
    #[default]
    Starting,
    On,
    /// Whoever it belongs to has turned it off.
    Muted,
    /// Nobody can hear them, and why.
    Broken(String),
}

impl Microphone {
    /// For one of the other side, which can say anything.
    pub fn shortened(self) -> Self {
        match self {
            Self::Broken(why) => Self::Broken(shortened(why)),
            other => other,
        }
    }
}

/// Whether the keyboard and mouse of the computer itself do nothing, so that only the viewer's count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputLock {
    pub can: Lockable,
    /// What is the case, not what the viewer has asked for.
    pub locked: bool,
    /// Why they are not locked, if that is not what the viewer wanted.
    pub reason: Option<String>,
}

/// What can be locked on a computer. The texts say why not everything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Lockable {
    KeyboardAndMouse,
    OnlyMouse(String),
    Nothing(String),
}

/// Shapes of the pointer that every system has. Any other one counts as the arrow.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Cursor {
    #[default]
    Arrow,
    Text,
    Hand,
    Wait,
    /// Busy, but usable.
    Progress,
    Cross,
    Help,
    NotAllowed,
    Move,
    ResizeHorizontal,
    ResizeVertical,
    /// Between the top left and the bottom right.
    ResizeNwSe,
    ResizeNeSw,
}

/// One of the computer's screens. The list goes from left to right.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Screen {
    pub width: u32,
    pub height: u32,
}

/// A position on the shown screen, on the same scale as [`InputEvent::PointerMove`].
pub type Point = (u16, u16);

/// What a viewer shows on top of the other computer's screen, without touching anything there. The agent draws it in the
/// color that it gave this person, see [`Participant::color`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mark {
    /// The viewer's own pointer, with their name. `None` takes it away.
    Pointer(Option<Point>),
    /// A ripple that says "here".
    Ping(Point),
    /// Starts a drawing.
    Start {
        shape: Shape,
        /// Whether it goes away by itself some time after [`Self::Finish`].
        fades: bool,
        at: Point,
    },
    /// Continues the drawing: more points of a [`Shape::Pen`], while of other shapes the last point is the
    /// one opposite the start.
    Extend(Vec<Point>),
    Finish,
    /// Removes the newest drawing.
    Undo,
    /// Removes all drawings.
    Clear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Shape {
    Pen,
    Line,
    /// Points at its end.
    Arrow,
    Box,
    Circle,
}

/// Says whose pointer and drawings these are. Two light and two dark ones, each yellowish or bluish, because that is what
/// people with a color vision deficiency can tell apart too. The tests say how different they have to be.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MarkColor {
    #[default]
    Yellow,
    DarkBlue,
    Brown,
    LightBlue,
}

impl MarkColor {
    /// In the order in which people get them.
    pub const ALL: [Self; 4] = [Self::Yellow, Self::DarkBlue, Self::Brown, Self::LightBlue];

    pub fn rgb(self) -> [u8; 3] {
        match self {
            Self::Yellow => [255, 214, 0],
            Self::DarkBlue => [20, 50, 130],
            Self::Brown => [118, 40, 0],
            Self::LightBlue => [85, 205, 255],
        }
    }

    /// For what is written on it, and for a thin line around it. Whatever is behind that, one of the two is visible.
    pub fn edge(self) -> [u8; 3] {
        match self {
            Self::Yellow | Self::LightBlue => [20, 23, 27],
            Self::DarkBlue | Self::Brown => [255; 3],
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Yellow => "yellow",
            Self::DarkBlue => "dark blue",
            Self::Brown => "brown",
            Self::LightBlue => "light blue",
        }
    }
}

/// In [`SoundMsg::Failed`], for what the computer plays.
pub const NO_SOUND_IN_CALL: &str = "it is off during a call, because you would hear yourself";

/// What a computer plays, or the voices of a call. Has a connection of its own, so that large pictures do not hold it
/// up. In a call, both sides send all of these.
#[derive(Debug, Serialize, Deserialize)]
pub enum SoundMsg {
    Ping,
    /// 20 milliseconds, compressed with Opus.
    Packet(Vec<u8>),
    /// A packet has arrived. The sender leaves out sound while these take too long, which limits the delay.
    Ack,
    /// There is nothing to hear until the next packet.
    Quiet,
    /// Why there is no sound. The connection closes after this.
    Failed(String),
}

#[derive(Debug, Serialize, Deserialize)]
pub enum FileRequest {
    /// Answered with [`FileMsg::Listing`]. `None` means the user's own folder, and an empty path the list
    /// of drives on Windows.
    List { folder: Option<String> },
    /// The agent sends this file or folder.
    Download { path: String },
    /// The viewer sends files and folders, to be saved in this folder. The agent confirms with
    /// [`FileMsg::Done`] once it has them.
    Upload { folder: String },
}

/// Files and folders are sent as a sequence: `Folder` starts one and everything up to its `End` is inside,
/// `File` is followed by its contents and an `End`.
#[derive(Debug, Serialize, Deserialize)]
pub enum FileMsg {
    Listing(Listing),
    /// Comes first: how many bytes of contents to expect. Only an estimate, because files can change.
    Total(u64),
    Folder {
        name: String,
    },
    File {
        name: String,
        /// Unix seconds.
        modified: Option<i64>,
    },
    Data(Vec<u8>),
    End,
    /// Everything was sent, except what the note says.
    Done {
        note: Option<String>,
    },
    Failed(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listing {
    pub path: String,
    /// `None` at the top.
    pub parent: Option<String>,
    /// What this system puts between the parts of a path.
    pub separator: String,
    pub entries: Vec<Entry>,
    /// There were too many entries to send them all.
    pub incomplete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// If it is not valid Unicode, parts of it are written as in `names.rs` of `cleandesk-files`. The same goes for
    /// paths.
    pub name: String,
    pub folder: bool,
    pub size: u64,
}

impl Listing {
    /// The path of one of the entries.
    pub fn path_of(&self, name: &str) -> String {
        if self.path.is_empty() || self.path.ends_with(&self.separator) {
            format!("{}{name}", self.path)
        } else {
            format!("{}{}{name}", self.path, self.separator)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum InputEvent {
    /// Position in the shared screen, where 0 and `u16::MAX` are opposite edges.
    PointerMove {
        x: u16,
        y: u16,
    },
    PointerButton {
        button: MouseButton,
        pressed: bool,
    },
    /// Wheel notches. Positive is down and right.
    Scroll {
        dx: f32,
        dy: f32,
    },
    /// A physical key as a Linux evdev code (see [`crate::keys`]). The remote computer applies its
    /// own keyboard layout. While a key is held, the viewer sends the press again at its own repeat
    /// rate.
    Key {
        code: u16,
        pressed: bool,
    },
    /// Let go of everything, for example because the viewer lost focus.
    ReleaseAll,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[cfg(test)]
mod tests {
    use super::*;

    type Matrix = [[f32; 3]; 3];

    fn multiply(matrix: &Matrix, by: [f32; 3]) -> [f32; 3] {
        matrix.map(|row| row.iter().zip(by).map(|(a, b)| a * b).sum())
    }

    /// Without the curve that is in the usual values.
    fn linear(color: [u8; 3]) -> [f32; 3] {
        color
            .map(|part| f32::from(part) / 255.0)
            .map(|part| if part <= 0.04045 { part / 12.92 } else { ((part + 0.055) / 1.055).powf(2.4) })
    }

    /// As the guidelines for accessibility (WCAG) define it, from 1 to 21.
    fn contrast(a: [u8; 3], b: [u8; 3]) -> f32 {
        let light = |color| multiply(&[[0.2126, 0.7152, 0.0722]; 3], linear(color))[0] + 0.05;
        light(a).max(light(b)) / light(a).min(light(b))
    }

    /// How different two colors look, as the distance in the color space Oklab. Black and white are 1 apart.
    fn distance(a: [u8; 3], b: [u8; 3], vision: &Matrix) -> f32 {
        const CONES: Matrix = [
            [0.412_221_46, 0.536_332_55, 0.051_445_995],
            [0.211_903_5, 0.680_699_5, 0.107_396_96],
            [0.088_302_46, 0.281_718_85, 0.629_978_7],
        ];
        const LAB: Matrix = [
            [0.210_454_26, 0.793_617_8, -0.004_072_047],
            [1.977_998_5, -2.428_592_2, 0.450_593_7],
            [0.025_904_037, 0.782_771_77, -0.808_675_77],
        ];
        let seen = |color| {
            let light = multiply(vision, linear(color)).map(|part| part.clamp(0.0, 1.0));
            multiply(&LAB, multiply(&CONES, light).map(f32::cbrt))
        };
        seen(a).iter().zip(seen(b)).map(|(a, b)| (a - b).powi(2)).sum::<f32>().sqrt()
    }

    #[test]
    fn everybody_can_tell_the_colors_apart() {
        /// What someone sees without one kind of cone, from "A Physiologically-based Model for Simulation of Color
        /// Vision Deficiency" by Machado, Oliveira and Fernandes.
        const VISIONS: [(&str, Matrix); 4] = [
            ("normal", [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]),
            (
                "protanopia",
                [
                    [0.152_286, 1.052_583, -0.204_868],
                    [0.114_503, 0.786_281, 0.099_216],
                    [-0.003_882, -0.048_116, 1.051_998],
                ],
            ),
            (
                "deuteranopia",
                [
                    [0.367_322, 0.860_646, -0.227_968],
                    [0.280_085, 0.672_501, 0.047_413],
                    [-0.011_82, 0.042_94, 0.968_881],
                ],
            ),
            (
                "tritanopia",
                [
                    [1.255_528, -0.076_749, -0.178_779],
                    [-0.078_411, 0.930_809, 0.147_602],
                    [0.004_733, 0.691_367, 0.303_9],
                ],
            ),
        ];
        /// The outline at first, and the modes in the viewer: viewing, pointing, controlling.
        const TAKEN: [[u8; 3]; 4] = [[255, 0, 0], [29, 98, 184], [122, 79, 192], [184, 95, 23]];

        assert!((contrast([255; 3], [0; 3]) - 21.0).abs() < 0.01);
        assert!((distance([255; 3], [0; 3], &VISIONS[0].1) - 1.0).abs() < 0.01);
        for (index, color) in MarkColor::ALL.into_iter().enumerate() {
            // With 9 between the two, one of them has at least 3 on any background.
            let edge = contrast(color.rgb(), color.edge());
            assert!(edge >= 9.0, "{color:?}: {edge}");
            for (vision, matrix) in &VISIONS {
                for other in &MarkColor::ALL[index + 1..] {
                    let distance = distance(color.rgb(), other.rgb(), matrix);
                    assert!(distance >= 0.15, "{vision}, {color:?} and {other:?}: {distance}");
                }
                for taken in TAKEN {
                    let distance = distance(color.rgb(), taken, matrix);
                    assert!(distance >= 0.12, "{vision}, {color:?} and {taken:?}: {distance}");
                }
            }
        }
    }

    #[test]
    fn programs_from_before_understand_an_offer() {
        /// As it was until 0.7.
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        enum Before {
            Ping,
            Offer { offer: u64, ticket: Secret, person: PersonId, viewer: String, access: Access },
        }
        let ticket = Secret::generate();
        let (person, viewer) = ("p".to_owned(), "Anna".to_owned());
        let before = Before::Offer {
            offer: 7,
            ticket: ticket.clone(),
            person: person.clone(),
            viewer: viewer.clone(),
            access: Access::Ask,
        };
        let now = |takes_over| ServerToAgent::Offer {
            offer: 7,
            ticket: ticket.clone(),
            person: person.clone(),
            viewer: viewer.clone(),
            access: Access::Ask,
            takes_over: Added(takes_over),
        };
        let understood = |bytes: &[u8]| match postcard::from_bytes(bytes).unwrap() {
            ServerToAgent::Offer { offer: 7, access: Access::Ask, takes_over, .. } => takes_over.0,
            other => panic!("{other:?}"),
        };
        for takes_over in [true, false] {
            let bytes = postcard::to_allocvec(&now(takes_over)).unwrap();
            assert_eq!(postcard::from_bytes::<Before>(&bytes).unwrap(), before);
            assert_eq!(understood(&bytes), takes_over);
        }
        assert!(!understood(&postcard::to_allocvec(&before).unwrap()));
    }

    #[test]
    fn long_texts_keep_both_ends() {
        for length in [0, 1, 250, 251, 499, 500] {
            assert_eq!(shortened("ä".repeat(length)), "ä".repeat(length));
        }
        let long = format!("/{}: access denied", "folder/".repeat(100_000));
        let short = shortened(long);
        assert!(short.starts_with("/folder/") && short.ends_with("access denied"));
        assert_eq!(short.chars().count(), 501);
    }
}
