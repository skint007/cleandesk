use std::collections::VecDeque;
use std::time::{Duration, Instant};

use anyhow::Result;
use opus::{Application, Bitrate, Channels, Encoder};

use crate::{MAX_PACKET_BYTES, PACKET, RATE, Sample};

/// Good enough for music.
const BITS_PER_SECOND: i32 = 128_000;
/// How many packets can be unconfirmed at most.
pub const MAX_IN_FLIGHT: usize = 64;
/// How much longer than on an idle connection a packet may take to be confirmed. Beyond that, packets are queueing
/// somewhere, and sending more would only add to the delay.
const SLACK: Duration = Duration::from_millis(250);
/// What counts as the time on an idle connection until the first packet was confirmed, and at most.
const SLOWEST: Duration = Duration::from_millis(700);
/// Quieter than anyone can hear.
const SILENCE: f32 = 1e-5;
/// How many silent packets still go out. Longer silence is not sent.
const SILENT_PACKETS: usize = 25;

/// What to send to the other side.
#[derive(Debug, PartialEq, Eq)]
pub enum Send {
    /// For [`crate::Incoming::packet`]. The other side has to confirm it, see [`Outgoing::confirmed`].
    Packet(Vec<u8>),
    /// There is nothing to hear until the next packet, for [`crate::Incoming::quiet`].
    Quiet,
}

/// Turns sound into packets. Leaves some out if the connection is too slow for them.
pub struct Outgoing {
    encoder: Encoder,
    /// Not enough for a packet yet.
    waiting: Vec<f32>,
    silent: usize,
    /// The other side knows that there is nothing to hear.
    quiet: bool,
    /// When the packets that are not confirmed yet were sent.
    sent: VecDeque<Instant>,
    fastest: Duration,
}

impl Outgoing {
    pub fn new() -> Result<Self> {
        let mut encoder = Encoder::new(RATE, Channels::Stereo, Application::Audio)?;
        encoder.set_bitrate(Bitrate::Bits(BITS_PER_SECOND))?;
        let (waiting, sent) = (Vec::with_capacity(2 * PACKET), VecDeque::new());
        Ok(Self { encoder, waiting, silent: 0, quiet: true, sent, fastest: SLOWEST })
    }

    /// Calls `send` with everything that is ready to go.
    pub fn add(&mut self, samples: &[Sample], mut send: impl FnMut(Send)) -> Result<()> {
        for value in samples.as_flattened() {
            // Whatever a sound card or a driver comes up with.
            self.waiting.push(if value.is_finite() { value.clamp(-1.0, 1.0) } else { 0.0 });
            if self.waiting.len() == 2 * PACKET {
                self.finish(&mut send)?;
            }
        }
        Ok(())
    }

    /// Nothing is playing any more. Until then, that could also be a delay.
    pub fn pause(&mut self, mut send: impl FnMut(Send)) -> Result<()> {
        if !self.waiting.is_empty() {
            self.waiting.resize(2 * PACKET, 0.0);
            self.finish(&mut send)?;
        }
        self.become_quiet(&mut send);
        Ok(())
    }

    /// Whether [`Self::pause`] would do nothing.
    pub fn is_paused(&self) -> bool {
        self.quiet && self.waiting.is_empty()
    }

    /// The other side has got the oldest packet that was not confirmed yet.
    pub fn confirmed(&mut self) {
        if let Some(sent) = self.sent.pop_front() {
            self.fastest = self.fastest.min(sent.elapsed());
        }
    }

    fn finish(&mut self, send: &mut impl FnMut(Send)) -> Result<()> {
        let silent = self.waiting.iter().all(|value| value.abs() < SILENCE);
        self.silent = if silent { self.silent + 1 } else { 0 };
        if self.silent > SILENT_PACKETS || (silent && self.quiet) {
            self.become_quiet(send);
        } else if self.has_room() {
            let mut packet = vec![0; MAX_PACKET_BYTES];
            let length = self.encoder.encode_float(&self.waiting, &mut packet)?;
            packet.truncate(length);
            self.sent.push_back(Instant::now());
            self.quiet = false;
            send(Send::Packet(packet));
        }
        self.waiting.clear();
        Ok(())
    }

    fn become_quiet(&mut self, send: &mut impl FnMut(Send)) {
        if !std::mem::replace(&mut self.quiet, true) {
            send(Send::Quiet);
        }
    }

    fn has_room(&self) -> bool {
        self.sent.len() < MAX_IN_FLIGHT
            && self.sent.front().is_none_or(|oldest| oldest.elapsed() < self.fastest + SLACK)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stops_sending_when_nothing_arrives() {
        let mut outgoing = Outgoing::new().unwrap();
        let second = vec![[0.5, -0.5]; RATE as usize];
        let mut packets = 0;
        for _ in 0..10 {
            outgoing.add(&second, |_| packets += 1).unwrap();
        }
        assert_eq!(packets, MAX_IN_FLIGHT);
        // Confirming all of them makes room again. More than that, and nothing else does.
        (0..MAX_IN_FLIGHT + 100).for_each(|_| outgoing.confirmed());
        outgoing.add(&second[..PACKET], |_| packets += 1).unwrap();
        assert_eq!(packets, MAX_IN_FLIGHT + 1);
        std::thread::sleep(outgoing.fastest + SLACK);
        outgoing.add(&second, |_| packets += 1).unwrap();
        assert_eq!(packets, MAX_IN_FLIGHT + 1, "the last one is late");
    }
}
