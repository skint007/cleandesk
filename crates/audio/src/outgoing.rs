use std::collections::VecDeque;
use std::time::{Duration, Instant};

use anyhow::Result;
use opus::{Application, Bitrate, Channels, Encoder};

use crate::{MAX_PACKET_BYTES, PACKET, RATE, Sample};

/// What it is that the packets carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Everything that a computer plays, in stereo.
    Music,
    /// Someone who talks. Only the left side counts.
    Voice,
}

impl Kind {
    fn bits_per_second(self) -> i32 {
        match self {
            Self::Music => 128_000,
            Self::Voice => 32_000,
        }
    }

    fn channels(self) -> usize {
        match self {
            Self::Music => 2,
            Self::Voice => 1,
        }
    }
}

/// How many packets can be unconfirmed at most.
pub const MAX_IN_FLIGHT: usize = 64;
/// How much longer than on an idle connection a packet may take to be confirmed. Beyond that, packets are queueing
/// somewhere, and sending more would only add to the delay.
const SLACK: Duration = Duration::from_millis(250);
/// What counts as the time on an idle connection until the first packet was confirmed, and at most.
const SLOWEST: Duration = Duration::from_millis(700);
/// How often to measure that again, if packets are late.
const MEASURE_AGAIN: Duration = Duration::from_secs(5);
/// A packet that takes longer than this was lost, or its confirmation. Both can happen where a queue is full.
const LOST: Duration = Duration::from_secs(5);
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
    kind: Kind,
    /// Not enough for a packet yet.
    waiting: Vec<f32>,
    silent: usize,
    /// The other side knows that there is nothing to hear.
    quiet: bool,
    /// When the packets that are not confirmed yet were sent.
    sent: VecDeque<Instant>,
    /// How long a packet takes on the idle connection.
    fastest: Duration,
    measuring: Measuring,
    measured: Instant,
}

/// Finds out again how long a packet takes on the idle connection, because that can have become longer for good. Only
/// a packet that is on its way alone says that. Others may have waited for those before them, and going by these would
/// make the delay longer and longer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Measuring {
    No,
    /// Nothing is sent until everything that is on its way has arrived.
    Emptying,
    /// One packet is on its way alone.
    Alone,
}

impl Outgoing {
    pub fn new(kind: Kind) -> Result<Self> {
        let (channels, application) = match kind {
            Kind::Music => (Channels::Stereo, Application::Audio),
            Kind::Voice => (Channels::Mono, Application::Voip),
        };
        let mut encoder = Encoder::new(RATE, channels, application)?;
        encoder.set_bitrate(Bitrate::Bits(kind.bits_per_second()))?;
        Ok(Self {
            encoder,
            kind,
            waiting: Vec::with_capacity(kind.channels() * PACKET),
            silent: 0,
            quiet: true,
            sent: VecDeque::new(),
            fastest: SLOWEST,
            measuring: Measuring::No,
            measured: Instant::now(),
        })
    }

    /// Calls `send` with everything that is ready to go.
    pub fn add(&mut self, samples: &[Sample], mut send: impl FnMut(Send)) -> Result<()> {
        let channels = self.kind.channels();
        for value in samples.iter().flat_map(|sample| &sample[..channels]) {
            // Whatever a sound card or a driver comes up with.
            self.waiting.push(if value.is_finite() { value.clamp(-1.0, 1.0) } else { 0.0 });
            if self.waiting.len() == channels * PACKET {
                self.finish(&mut send)?;
            }
        }
        Ok(())
    }

    /// Nothing is playing any more. Until then, that could also be a delay.
    pub fn pause(&mut self, mut send: impl FnMut(Send)) -> Result<()> {
        if !self.waiting.is_empty() {
            self.waiting.resize(self.kind.channels() * PACKET, 0.0);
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
        let Some(sent) = self.sent.pop_front() else { return };
        if self.measuring == Measuring::Alone {
            (self.measuring, self.measured) = (Measuring::No, Instant::now());
            self.fastest = sent.elapsed().min(SLOWEST);
        } else {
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
            if self.measuring == Measuring::Emptying {
                self.measuring = Measuring::Alone;
            }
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

    fn has_room(&mut self) -> bool {
        let Some(oldest) = self.sent.front() else { return true };
        if oldest.elapsed() > LOST {
            // Waiting for it would mean silence for good.
            self.sent.clear();
            (self.measuring, self.measured) = (Measuring::No, Instant::now());
            return true;
        }
        if self.measuring != Measuring::No {
            return false;
        }
        let in_time = oldest.elapsed() < self.fastest + SLACK;
        if !in_time && self.measured.elapsed() > MEASURE_AGAIN {
            self.measuring = Measuring::Emptying;
        }
        in_time && self.sent.len() < MAX_IN_FLIGHT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stops_sending_when_nothing_arrives() {
        let mut outgoing = Outgoing::new(Kind::Music).unwrap();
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
        // It never arrives.
        outgoing.sent[0] -= LOST;
        outgoing.add(&second[..PACKET], |_| packets += 1).unwrap();
        assert_eq!(packets, MAX_IN_FLIGHT + 2);
    }
}
