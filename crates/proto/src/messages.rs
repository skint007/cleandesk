use serde::{Deserialize, Serialize};

use crate::Secret;

pub type DeviceId = String;

/// First message on every connection. Kept separate from the rest so that a version mismatch can
/// always be decoded and reported.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    pub version: u16,
}

impl Hello {
    /// The reason to give the peer if it speaks another version than ours.
    pub fn mismatch(&self, ours: u16) -> Option<String> {
        (self.version != ours).then(|| {
            format!(
                "version mismatch: this side speaks protocol {ours}, the other side speaks {}",
                self.version
            )
        })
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
    pub online: bool,
    /// Unix seconds. `None` if the computer has never connected.
    pub last_seen: Option<i64>,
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
    },
    Viewer {
        token: Secret,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum LoginReply {
    Enrolled { id: DeviceId, key: Secret },
    Agent,
    Viewer { name: String, admin: bool },
    Refused(String),
}

// ---- Agent <-> server ----

#[derive(Debug, Serialize, Deserialize)]
pub enum ServerToAgent {
    Ping,
    /// A viewer is about to connect with this ticket.
    Offer {
        offer: u64,
        ticket: Secret,
        viewer: String,
        access: Access,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum AgentToServer {
    Ping,
    /// The ticket is registered, so the viewer can be told to connect.
    OfferReady {
        offer: u64,
    },
}

// ---- Viewer <-> server ----

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ViewerToServer {
    Ping,
    Connect { device: DeviceId },
    // The rest need an admin viewer.
    SetAccess { device: DeviceId, access: Access },
    Rename { device: DeviceId, name: String },
    Remove { device: DeviceId },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum ServerToViewer {
    Ping,
    /// The complete directory. Sent at login and after every change.
    Directory(Vec<Device>),
    ConnectReady {
        device: DeviceId,
        address: String,
        ticket: Secret,
    },
    ConnectFailed {
        device: DeviceId,
        reason: String,
    },
    /// An admin request was not carried out.
    Rejected(String),
}

// ---- Viewer <-> agent (a session) ----

#[derive(Debug, Serialize, Deserialize)]
pub enum ViewerToAgent {
    Ping,
    /// Must be the first message after [`Hello`].
    Open {
        ticket: Secret,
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
}

#[derive(Debug, Serialize, Deserialize)]
pub enum AgentToViewer {
    Ping,
    /// Someone at the computer is being asked to approve.
    AwaitingApproval,
    Started,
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
    /// The session is over; the connection closes after this.
    Ended(String),
}

/// One of the computer's screens. The list goes from left to right.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Screen {
    pub width: u32,
    pub height: u32,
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
