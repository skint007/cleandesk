//! Messages and framing shared by the server, agent and viewer.
//!
//! Every connection is plain TCP carrying length-prefixed postcard messages. Encryption comes from
//! Tailscale, which is why the listeners bind to the tailnet address by default (see [`net`]).

mod chat;
mod files;
pub mod keys;
mod messages;
pub mod net;
mod outline;
mod secret;
mod wire;

pub use chat::{ChatProblem, ChatText};
pub use files::write_private;
pub use messages::*;
pub use outline::Outline;
pub use secret::{Kind, Secret};
pub use wire::{CONTROL_LIMIT, SESSION_LIMIT, SOUND_LIMIT, VIDEO_LIMIT, read_msg, write_msg};

/// Version of the messages to and from the server. Bump it when they change; peers with different
/// versions refuse each other.
pub const DIRECTORY_VERSION: u16 = 3;
/// The same for the messages between viewer and agent. Separate, so that a new feature in sessions
/// does not need a new server.
pub const SESSION_VERSION: u16 = 9;

/// Says that a connection to the server is for updates, in place of [`DIRECTORY_VERSION`]. Programs of every
/// version have to be able to get a newer one, so neither this nor [`UpdateRequest`] may ever change.
pub const UPDATES_VERSION: u16 = 0x5550;

/// Longest text that is shared, in bytes.
pub const CLIPBOARD_LIMIT: usize = 1024 * 1024;
/// KDE's mark for passwords, which other password managers on Linux use too.
pub const SECRET_CLIPBOARD_TYPE: &str = "x-kde-passwordManagerHint";

pub const SERVER_PORT: u16 = 7420;
pub const AGENT_PORT: u16 = 7421;

/// How often each side of a connection sends a ping.
pub const PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
/// A peer that has been silent for this long is treated as gone.
pub const PEER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(16);
