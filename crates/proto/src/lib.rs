//! Messages and framing shared by the server, agent and viewer.
//!
//! Every connection is plain TCP carrying length-prefixed postcard messages. Encryption comes from
//! Tailscale, which is why the listeners bind to the tailnet address by default (see [`net`]).

mod files;
pub mod keys;
mod messages;
pub mod net;
mod secret;
mod wire;

pub use files::write_private;
pub use messages::*;
pub use secret::Secret;
pub use wire::{CONTROL_LIMIT, VIDEO_LIMIT, read_msg, write_msg};

/// Bump on any change to the message types. Peers with different versions refuse each other.
pub const PROTOCOL_VERSION: u16 = 1;

pub const SERVER_PORT: u16 = 7420;
pub const AGENT_PORT: u16 = 7421;

/// How often each side of a connection sends a ping.
pub const PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
/// A peer that has been silent for this long is treated as gone.
pub const PEER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(16);
