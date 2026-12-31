//! What the computer plays, from WASAPI. Reading from an output there gives back what it plays ("loopback"). We
//! never open anything but outputs, so this cannot be a microphone.

use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use cleandesk_audio::{RATE, Resampler, Sample};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, SampleFormat, StreamConfig};
use tracing::info;

use super::sound::Samples;

/// How long the computer can be without an output, for example while a headset connects.
const GIVE_UP_AFTER: Duration = Duration::from_secs(10);

pub fn capture(samples: &Samples) -> Result<()> {
    let mut worked = None::<Instant>;
    while samples.wanted() {
        let (errors_tx, errors) = channel();
        match open(samples, errors_tx) {
            Ok(_stream) => {
                while samples.wanted() {
                    worked = Some(Instant::now());
                    match errors.recv_timeout(Duration::from_millis(50)) {
                        Err(RecvTimeoutError::Timeout) => {}
                        Ok(e) if matches!(e.kind(), ErrorKind::Xrun | ErrorKind::RealtimeDenied) => {}
                        // Usually because there is another output now.
                        Ok(e) => {
                            info!("looking for the sound output again: {e}");
                            break;
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            }
            Err(e) if worked.is_none_or(|worked| worked.elapsed() > GIVE_UP_AFTER) => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    }
    Ok(())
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
