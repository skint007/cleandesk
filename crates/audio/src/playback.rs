use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{BufferSize, ErrorKind, StreamConfig};

use crate::{Incoming, Output, Patience, RATE, Sample};

/// On a Mac, cpal changes the format of the device for all programs to the one that we ask for, and does not change it
/// back. It leaves out the kind of number for this one, which no device has, and the system converts it. The rate is
/// up to us, see [`open`].
#[cfg(target_os = "macos")]
pub(crate) type Value = f64;
#[cfg(not(target_os = "macos"))]
pub(crate) type Value = f32;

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

/// Gets everything that is played, also silence, and how many samples per second that is.
pub(crate) type Listener = Arc<dyn Fn(&[Sample], u32) + Send + Sync>;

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
        Self::start_with(incoming, volume, None, failed)
    }

    pub(crate) fn start_with(
        incoming: Arc<Mutex<Incoming>>,
        volume: Volume,
        listener: Option<Listener>,
        failed: impl FnOnce(anyhow::Error) + Send + 'static,
    ) -> Result<Self> {
        let (events, received) = channel();
        let player = Self(events.clone());
        // Opening a device can take a while, and not every system lets another thread close it.
        std::thread::Builder::new().name("playback".into()).spawn(move || {
            let mut patience = Patience::new(Duration::ZERO);
            loop {
                let e = match open(&incoming, &volume, &listener, &events) {
                    Ok((output, _stream)) => match run(&received, &output, &mut patience) {
                        Some(e) => e,
                        None => return,
                    },
                    Err(e) => e,
                };
                if patience.is_over() {
                    return failed(e);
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

/// Waits until the open stream fails, and returns why. `None` if it has to stop.
fn run(received: &Receiver<Event>, output: &Output, patience: &mut Patience) -> Option<anyhow::Error> {
    loop {
        patience.runs();
        match received.recv_timeout(Duration::from_millis(500)) {
            Ok(Event::Failed(e)) if goes_on(e.kind()) => {}
            Ok(Event::Failed(e)) => return Some(e.into()),
            Err(RecvTimeoutError::Timeout) if output.is_replaced() => {
                return Some(anyhow!("there is another sound output now"));
            }
            Err(RecvTimeoutError::Timeout) => {}
            Ok(Event::Stop) | Err(RecvTimeoutError::Disconnected) => return None,
        }
    }
}

/// Whether the stream still works after this.
pub(crate) fn goes_on(error: ErrorKind) -> bool {
    matches!(error, ErrorKind::Xrun | ErrorKind::RealtimeDenied | ErrorKind::DeviceChanged)
}

fn open(
    incoming: &Arc<Mutex<Incoming>>,
    volume: &Volume,
    listener: &Option<Listener>,
    events: &Sender<Event>,
) -> Result<(Output, cpal::Stream)> {
    let output = Output::find()?;
    // The other systems convert it for each program.
    let rate = if cfg!(target_os = "macos") {
        output.device().default_output_config().context("could not ask for the sound format")?.sample_rate()
    } else {
        RATE
    };
    let config = StreamConfig { channels: 2, sample_rate: rate, buffer_size: BufferSize::Default };
    let (incoming, volume, events) = (incoming.clone(), volume.clone(), events.clone());
    let listener = listener.clone();
    let mut samples = Vec::new();
    let play = move |data: &mut [Value], _: &cpal::OutputCallbackInfo| {
        let block = data.as_chunks_mut::<2>().0;
        samples.resize(block.len(), [0.0; 2]);
        incoming.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).read(&mut samples, rate);
        // Loudness is not heard in proportion. This makes the middle of a slider sound like half.
        let volume = volume.get().powi(2);
        for (values, sample) in block.iter_mut().zip(&mut samples) {
            *sample = sample.map(|value| (value * volume).clamp(-1.0, 1.0));
            *values = sample.map(|value| value as Value);
        }
        if let Some(listener) = &listener {
            listener(&samples, rate);
        }
    };
    let stream = output
        .device()
        .build_output_stream(config, play, move |e| _ = events.send(Event::Failed(e)), None)
        .context("the sound output did not open")?;
    stream.play().context("the sound output did not open")?;
    Ok((output, stream))
}
