//! Sound on its way from one computer to another: [`Outgoing`] compresses it, [`Incoming`] unpacks it and evens
//! out how it arrives, and [`Player`] plays it. The delay stays limited on both sides. What a slow connection
//! cannot carry is left out.
//!
//! Everything here is stereo with [`RATE`] samples per second.

mod incoming;
mod outgoing;
#[cfg(feature = "playback")]
mod output;
mod patience;
#[cfg(feature = "playback")]
mod playback;
mod resampler;

pub use incoming::Incoming;
pub use outgoing::{Kind, MAX_IN_FLIGHT, Outgoing, Send};
#[cfg(feature = "playback")]
pub use output::Output;
pub use patience::Patience;
#[cfg(feature = "playback")]
pub use playback::{Player, Volume};
pub use resampler::Resampler;

/// Left and right, from -1 to 1.
pub type Sample = [f32; 2];

pub const RATE: u32 = 48_000;
/// How many samples a packet has: 20 milliseconds.
pub const PACKET: usize = milliseconds(20);
/// The largest packet that Opus makes, in bytes.
pub const MAX_PACKET_BYTES: usize = 1275;

const fn milliseconds(time: usize) -> usize {
    time * RATE as usize / 1000
}
