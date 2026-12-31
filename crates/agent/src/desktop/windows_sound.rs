//! What the computer plays, from WASAPI. Reading from an output there gives back what it plays ("loopback"). We
//! never open anything but outputs, so this cannot be a microphone.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use cleandesk_audio::{Patience, RATE, Resampler, Sample};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, SampleFormat, StreamConfig};
use tracing::info;

use super::sound::Samples;

pub fn capture(samples: &Samples) -> Result<()> {
    let mut patience = Patience::new(Duration::ZERO);
    while samples.wanted() {
        let (errors_tx, errors) = channel();
        let e = match open(samples, errors_tx) {
            Ok(_stream) => match run(samples, &errors, &mut patience) {
                Some(e) => e,
                None => break,
            },
            Err(e) => e,
        };
        if patience.is_over() {
            return Err(e);
        }
        // Usually because there is another output now.
        info!("looking for the sound output again: {e:#}");
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

/// Waits until the open stream fails, and returns why. `None` if nobody listens any more.
fn run(samples: &Samples, errors: &Receiver<cpal::Error>, patience: &mut Patience) -> Option<anyhow::Error> {
    while samples.wanted() {
        patience.runs();
        match errors.recv_timeout(Duration::from_millis(50)) {
            Err(RecvTimeoutError::Timeout) => {}
            Ok(e) if matches!(e.kind(), ErrorKind::Xrun | ErrorKind::RealtimeDenied) => {}
            Ok(e) => return Some(e.into()),
            Err(RecvTimeoutError::Disconnected) => return Some(anyhow!("the stream ended")),
        }
    }
    None
}

fn open(samples: &Samples, errors: Sender<cpal::Error>) -> Result<cpal::Stream> {
    let output = cpal::default_host().default_output_device().context("the computer has no sound output")?;
    // Windows only gives us the format that it mixes in, which is always this kind of number.
    let format = output.default_output_config().context("could not ask for the sound format")?;
    if format.sample_format() != SampleFormat::F32 {
        bail!("the sound output has an unknown format: {:?}", format.sample_format());
    }
    let config: StreamConfig = format.into();
    info!("capturing {} channels at {} Hz", config.channels, config.sample_rate);
    let step = f64::from(config.sample_rate) / f64::from(RATE);
    let (samples, mut resampler) = (samples.clone(), Resampler::default());
    let hear = move |data: &[f32], _: &cpal::InputCallbackInfo| {
        resampler.add(data.chunks_exact(config.channels.into()).map(stereo));
        samples.send(std::iter::from_fn(|| resampler.next(step)).collect());
    };
    let stream = output
        .build_input_stream(config, hear, move |e| _ = errors.send(e), None)
        .context("could not capture the sound output")?;
    stream.play().context("could not capture the sound output")?;
    Ok(stream)
}

/// Windows orders channels like this: front left and right, center, deep effects, and then more pairs.
fn stereo(channels: &[f32]) -> Sample {
    match *channels {
        [] => [0.0; 2],
        [one] => [one; 2],
        [left, right] => [left, right],
        // Four speakers have no center.
        [left, right, back_left, back_right] => [left + back_left, right + back_right],
        [left, right, center, _, ref pairs @ ..] => pairs
            .as_chunks()
            .0
            .iter()
            .fold([left + center, right + center], |sum, [left, right]| [sum[0] + left, sum[1] + right]),
        [left, right, center] => [left + center, right + center],
    }
}
