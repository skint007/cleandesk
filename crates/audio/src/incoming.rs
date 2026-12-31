use anyhow::{Result, ensure};
use opus::{Channels, Decoder};

use crate::{MAX_PACKET_BYTES, PACKET, RATE, Resampler, Sample, milliseconds};

/// How much sound waits here so that a packet that is late does not leave a gap. It grows with every gap.
const RESERVE: usize = milliseconds(40);
const MAX_RESERVE: usize = milliseconds(200);
const MORE_RESERVE: usize = milliseconds(20);
/// The reserve becomes smaller again after this long without a gap.
const STEADY: usize = milliseconds(60_000);
/// How much more than the reserve can wait. The rest is left out.
const SURPLUS: usize = milliseconds(100);
/// The clocks of two computers are never quite the same. Beyond this difference, we play a little faster or slower.
const TOLERANCE: f64 = milliseconds(10) as f64;
/// Too little to hear.
const CATCH_UP: f64 = 0.003;
/// How long a change between sound and silence takes. Sudden ones click.
const FADE: usize = milliseconds(5);
/// The largest amount that a device can ask for at once without changing how much waits here.
const MAX_BLOCK: usize = milliseconds(200);

/// Sound that has arrived and was not played yet.
pub struct Incoming {
    decoder: Decoder,
    samples: Resampler,
    reserve: usize,
    /// How much the device takes at once.
    block: usize,
    /// How much was left lately after the device took something.
    left: f64,
    playing: bool,
    /// The other side has said that nothing follows for now, so running out is not a gap.
    quiet: bool,
    speed: f64,
    /// How many samples were played since the last gap.
    steady: usize,
    loudness: f32,
    last: Sample,
}

impl Incoming {
    pub fn new() -> Result<Self> {
        Ok(Self {
            decoder: Decoder::new(RATE, Channels::Stereo)?,
            samples: Resampler::default(),
            reserve: RESERVE,
            block: 0,
            left: 0.0,
            playing: false,
            quiet: false,
            speed: 1.0,
            steady: 0,
            loudness: 0.0,
            last: [0.0; 2],
        })
    }

    /// Something from [`crate::Outgoing`].
    pub fn packet(&mut self, packet: &[u8]) -> Result<()> {
        ensure!(!packet.is_empty() && packet.len() <= MAX_PACKET_BYTES, "a packet has an impossible size");
        // There is no room for more than a packet should have.
        let mut samples = [[0.0; 2]; PACKET];
        let length = self.decoder.decode_float(packet, samples.as_flattened_mut(), false)?;
        self.quiet = false;
        self.samples.add(samples[..length].iter().copied());
        let wanted = self.reserve + self.block;
        if self.samples.len() > wanted + SURPLUS {
            self.samples.skip(self.samples.len() - wanted, FADE);
            self.left = self.reserve as f64;
        }
        Ok(())
    }

    /// Nothing follows for now.
    pub fn quiet(&mut self) {
        self.quiet = true;
    }

    /// How much sound is waiting, in samples.
    pub fn waiting(&self) -> usize {
        self.samples.len()
    }

    /// Fills `block` with what comes next, and with silence where there is nothing. The device plays `rate` samples per
    /// second.
    pub fn read(&mut self, block: &mut [Sample], rate: u32) {
        let step = f64::from(RATE) / f64::from(rate.max(1));
        let length = (block.len() as f64 * step) as usize;
        self.block = length.min(MAX_BLOCK);
        if !self.playing {
            // What is left at the end can be less than the reserve.
            let ready = self.samples.len() >= self.reserve + self.block;
            self.playing = ready || (self.quiet && !self.samples.is_empty());
            (self.left, self.speed) = (self.reserve as f64, 1.0);
        }
        for sample in block.iter_mut() {
            let next = if self.playing { self.samples.next(self.speed * step) } else { None };
            self.last = match next {
                Some(next) => {
                    self.loudness = (self.loudness + 1.0 / FADE as f32).min(1.0);
                    next.map(|value| value * self.loudness)
                }
                None => {
                    if std::mem::take(&mut self.playing) && !self.quiet {
                        self.reserve = (self.reserve + MORE_RESERVE).min(MAX_RESERVE);
                        self.steady = 0;
                    }
                    self.loudness = 0.0;
                    self.last.map(|value| value * 0.98)
                }
            };
            *sample = self.last;
        }
        if self.playing {
            self.adjust(length);
        }
    }

    /// Keeps as much waiting as it should be.
    fn adjust(&mut self, played: usize) {
        // Over about a second, because it goes up with every packet and down with every block.
        let part = (played as f64 / f64::from(RATE)).min(1.0);
        self.left += (self.samples.len() as f64 - self.left) * part;
        let difference = self.left - self.reserve as f64;
        if difference.abs() > TOLERANCE {
            self.speed = 1.0 + CATCH_UP.copysign(difference);
        } else if (self.speed - 1.0) * difference <= 0.0 {
            // Not before it is all made up, or it would start and stop all the time.
            self.speed = 1.0;
        }
        self.steady += played;
        if self.steady > STEADY {
            self.steady = 0;
            self.reserve = self.reserve.saturating_sub(MORE_RESERVE).max(RESERVE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Kind, Outgoing, Send};

    #[test]
    fn the_delay_stays_limited() {
        let mut packets = Vec::new();
        let mut outgoing = Outgoing::new(Kind::Music).unwrap();
        for _ in 0..1000 {
            outgoing
                .add(&[[0.5; 2]; PACKET], |send| match send {
                    Send::Packet(packet) => packets.push(packet),
                    Send::Quiet => {}
                })
                .unwrap();
            outgoing.confirmed();
        }
        assert_eq!(packets.len(), 1000);
        let limit = MAX_RESERVE + MAX_BLOCK + SURPLUS;

        // Everything at once, as after a connection was stuck, and with a device that takes an absurd amount.
        let mut incoming = Incoming::new().unwrap();
        incoming.read(&mut vec![[0.0; 2]; RATE as usize], 8000);
        for packet in &packets {
            incoming.packet(packet).unwrap();
            assert!(incoming.waiting() <= limit, "{}", incoming.waiting());
        }

        // Many gaps, which make the reserve larger.
        let mut block = [[0.0; 2]; 480];
        for packets in packets.chunks(50) {
            for packet in packets {
                incoming.packet(packet).unwrap();
                assert!(incoming.waiting() <= limit, "{}", incoming.waiting());
            }
            for _ in 0..200 {
                incoming.read(&mut block, 44_100);
            }
        }
        assert_eq!((incoming.reserve, incoming.waiting() < 50), (MAX_RESERVE, true));

        // A packet that is longer than ours. Opus has some with 60 milliseconds.
        assert!(incoming.packet(&[0b1111_1011, 3, 0, 0, 0]).is_err());
        assert!(incoming.packet(&[]).is_err());
    }
}
