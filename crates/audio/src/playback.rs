use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, ErrorKind, StreamConfig};

use crate::{Incoming, RATE, Sample};

/// How long to look for an output after the last one is gone. The first one has to work right away.
const GIVE_UP_AFTER: Duration = Duration::from_secs(10);
const RETRY: Duration = Duration::from_millis(500);

/// From 0 to 1. Every copy changes the same one, also while something plays.
#[derive(Clone)]
pub struct Volume(Arc<AtomicU32>);

impl Volume {
    pub fn new(volume: f32) -> Self {
        Self(Arc::new(AtomicU32::new(volume.to_bits())))
    }

    pub fn set(&self, volume: f32) {
        self.0.store(volume.to_bits(), Ordering::Relaxed);
    }

    pub fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
}

/// Plays sound until dropped, on what the system uses for that, also if this changes.
pub struct Player(Sender<Event>);

enum Event {
    Stop,
    Failed(cpal::Error),
}

impl Player {
    /// Calls `failed` if it cannot go on.
    pub fn start(
        incoming: Arc<Mutex<Incoming>>,
        volume: Volume,
        failed: impl FnOnce(anyhow::Error) + Send + 'static,
    ) -> Result<Self> {
        let (events, received) = channel();
        let player = Self(events.clone());
        // Opening a device can take a while, and not every system lets another thread close it.
        std::thread::Builder::new().name("playback".into()).spawn(move || {
            let mut worked = None::<Instant>;
            loop {
                match open(&incoming, &volume, &events) {
                    Ok(_stream) => loop {
                        worked = Some(Instant::now());
                        match received.recv_timeout(Duration::from_secs(1)) {
                            Ok(Event::Failed(e)) if goes_on(e.kind()) => {}
                            Ok(Event::Failed(_)) => break,
                            Ok(Event::Stop) => return,
                            Err(RecvTimeoutError::Timeout) => {}
                            // Not while we have a sender ourselves.
                            Err(RecvTimeoutError::Disconnected) => return,
                        }
                    },
                    Err(e) if worked.is_none_or(|worked| worked.elapsed() > GIVE_UP_AFTER) => {
                        return failed(e);
                    }
                    Err(_) => {}
                }
                let retry = Instant::now() + RETRY;
                // What the old stream still has to say does not matter any more.
                while let Some(left) = retry.checked_duration_since(Instant::now()) {
                    if let Ok(Event::Stop) = received.recv_timeout(left) {
                        return;
                    }
                }
            }
        })?;
        Ok(player)
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.0.send(Event::Stop);
    }
}

/// Whether the stream still works after this.
fn goes_on(error: ErrorKind) -> bool {
    matches!(error, ErrorKind::Xrun | ErrorKind::RealtimeDenied | ErrorKind::DeviceChanged)
}

fn open(incoming: &Arc<Mutex<Incoming>>, volume: &Volume, events: &Sender<Event>) -> Result<cpal::Stream> {
    let device = cpal::default_host().default_output_device().context("no sound output was found")?;
    let config = StreamConfig { channels: 2, sample_rate: RATE, buffer_size: BufferSize::Default };
    let (incoming, volume, events) = (incoming.clone(), volume.clone(), events.clone());
    let play = move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
        let samples: &mut [Sample] = data.as_chunks_mut().0;
        incoming.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).read(samples);
        // Loudness is not heard in proportion. This makes the middle of a slider sound like half.
        let volume = volume.get().powi(2);
        data.iter_mut().for_each(|value| *value = (*value * volume).clamp(-1.0, 1.0));
    };
    let stream = device
        .build_output_stream(config, play, move |e| _ = events.send(Event::Failed(e)), None)
        .context("the sound output did not open")?;
    stream.play().context("the sound output did not open")?;
    Ok(stream)
}
