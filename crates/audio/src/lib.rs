//! Sound on its way from one computer to another: [`Outgoing`] compresses it, [`Incoming`] unpacks it and evens
//! out how it arrives, and [`Player`] plays it. The delay stays limited on both sides. What a slow connection
//! cannot carry is left out.
//!
//! [`Voice`] is one side of a call. It puts these together with a microphone, and takes out what the microphone hears
//! from the speakers.
//!
//! Everything here is stereo with [`RATE`] samples per second.

mod device;
mod echo;
mod incoming;
mod outgoing;
mod patience;
mod playback;
mod recording;
mod resampler;
mod voice;

pub use device::Output;
pub use incoming::Incoming;
pub use outgoing::{Kind, MAX_IN_FLIGHT, Outgoing, Send};
pub use patience::Patience;
pub use playback::{Player, Volume};
pub use recording::Switch;
pub use resampler::Resampler;
pub use voice::{News, Voice};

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
