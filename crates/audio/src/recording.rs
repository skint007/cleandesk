use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{BufferSize, Sample, SampleFormat, StreamConfig};

use crate::device::Input;
use crate::playback::{Value, goes_on};
use crate::{RATE, Resampler, milliseconds};

/// How often to look whether the microphone should be on.
const LOOK: Duration = Duration::from_millis(50);
/// How often to look whether the system uses another one.
const LOOK_FOR_ANOTHER: Duration = Duration::from_millis(500);
const RETRY: Duration = Duration::from_millis(500);
/// How long it can take until something comes from the microphone, also later on. A headset that has to connect needs a
/// while. If the only microphone is gone, PipeWire does not say so, and just stops calling us.
const NOTHING: Duration = Duration::from_secs(4);
/// How much has to come until it counts as working, in samples. PipeWire can call us with nothing, although there is no
/// microphone.
const ENOUGH: usize = milliseconds(100);
/// How long a microphone that stopped can take to come back before anybody is told.
const COME_BACK: Duration = Duration::from_secs(2);

/// Says whether the microphone may be on. Every copy is the same switch. It starts as off.
#[derive(Clone, Default)]
pub struct Switch(Arc<Mutex<State>>);

#[derive(Clone, Copy, Default)]
enum State {
    #[default]
    Off,
    On,
    Until(Instant),
}

impl Switch {
    pub fn set(&self, on: bool) {
        *self.lock() = if on { State::On } else { State::Off };
    }

    /// Turns it on for only this long. To be called again and again by something that has to be there while the
    /// microphone is on, so that it goes off without that.
    pub fn keep_on(&self, time: Duration) {
        *self.lock() = State::Until(Instant::now() + time);
    }

    pub fn is_on(&self) -> bool {
        match *self.lock() {
            State::Off => false,
            State::On => true,
            State::Until(end) => Instant::now() < end,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

enum Event {
    Stop,
    Failed(cpal::Error),
    /// There was sound from the microphone. Comes again and again.
    Works,
}

/// Records from the microphone that the system uses, also if this changes, until dropped. While the [`Switch`] is off,
/// the microphone is not even open.
pub(crate) struct Recorder(Sender<Event>);

impl Recorder {
    /// Calls `hear` with mono sound, and `tell` when the microphone works, or why it does not. It tries again all the
    /// time, because someone can plug one in.
    pub fn start(
        switch: Switch,
        hear: impl Fn(Vec<f32>) + Clone + Send + 'static,
        mut tell: impl FnMut(Result<()>) + Send + 'static,
    ) -> Result<Self> {
        let (events, received) = channel();
        let recorder = Self(events.clone());
        std::thread::Builder::new().name("microphone".into()).spawn(move || {
            // What was said last, so that it is not said again. Nothing yet after it was turned on.
            let mut works = None;
            let mut failing_since = None;
            loop {
                if !switch.is_on() {
                    (works, failing_since) = (None, None);
                    match received.recv_timeout(LOOK) {
                        Ok(Event::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                        _ => continue,
                    }
                }
                // What an old stream still had to say does not matter any more.
                if received.try_iter().any(|event| matches!(event, Event::Stop)) {
                    return;
                }
                let result = open(&switch, &hear, &events).and_then(|opened| {
                    let Some((input, _stream)) = opened else { return Ok(End::Off) };
                    run(&switch, &received, &input, || {
                        failing_since = None;
                        if works.replace(true) != Some(true) {
                            tell(Ok(()));
                        }
                    })
                });
                let e = match result {
                    Ok(End::Stop) => return,
                    Ok(End::Off) => continue,
                    Err(e) => e,
                };
                // Right away if it never worked, but not for a moment without it, as when a headset connects.
                let failing_since = failing_since.get_or_insert_with(Instant::now);
                let is_late = works.is_none() || failing_since.elapsed() > COME_BACK;
                if is_late && works.replace(false) != Some(false) {
                    tell(Err(e));
                }
                let retry = Instant::now() + RETRY;
                while let Some(left) = retry.checked_duration_since(Instant::now()) {
                    if let Ok(Event::Stop) = received.recv_timeout(left) {
                        return;
                    }
                }
            }
        })?;
        Ok(recorder)
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = self.0.send(Event::Stop);
    }
}

pub(crate) const NONE: &str = "no microphone was found";

enum End {
    /// For good.
    Stop,
    Off,
}

/// Waits until the open stream has to end, or fails with the reason why it cannot go on.
fn run(switch: &Switch, received: &Receiver<Event>, input: &Input, mut works: impl FnMut()) -> Result<End> {
    let mut looked = Instant::now();
    let mut heard = Instant::now();
    while switch.is_on() {
        match received.recv_timeout(LOOK) {
            Ok(Event::Works) => {
                heard = Instant::now();
                works();
            }
            Ok(Event::Failed(e)) if goes_on(e.kind()) => {}
            // What PipeWire says without any.
            Ok(Event::Failed(e)) if e.to_string().contains("no target node") => bail!(NONE),
            Ok(Event::Failed(e)) => return Err(e.into()),
            Ok(Event::Stop) | Err(RecvTimeoutError::Disconnected) => return Ok(End::Stop),
            Err(RecvTimeoutError::Timeout) => {}
        }
        if heard.elapsed() > NOTHING {
            bail!("nothing comes from the microphone");
        }
        if looked.elapsed() > LOOK_FOR_ANOTHER {
            looked = Instant::now();
            if input.is_replaced() {
                bail!("there is another microphone now");
            }
        }
    }
    Ok(End::Off)
}

/// `None` if the microphone was turned off in the meantime.
fn open(
    switch: &Switch,
    hear: &(impl Fn(Vec<f32>) + Clone + Send + 'static),
    events: &Sender<Event>,
) -> Result<Option<(Input, cpal::Stream)>> {
    #[cfg(target_os = "macos")]
    permission::ask(switch)?;
    let input = Input::find()?;
    // PipeWire converts it to what we want. The others only have their own format.
    let config = if cfg!(target_os = "linux") {
        StreamConfig { channels: 1, sample_rate: RATE, buffer_size: BufferSize::Default }
    } else {
        let format = input.device().default_input_config().context("could not ask for its format")?;
        if cfg!(windows) && format.sample_format() != SampleFormat::F32 {
            bail!("it has an unknown format: {:?}", format.sample_format());
        }
        format.into()
    };
    let step = f64::from(config.sample_rate) / f64::from(RATE);
    let channels = usize::from(config.channels.max(1));
    let (mut resampler, mut count) = (Resampler::default(), 0);
    let (hear, still_on, works) = (hear.clone(), switch.clone(), events.clone());
    let record = move |data: &[Value], _: &cpal::InputCallbackInfo| {
        // Right away, because closing the stream takes a moment.
        if !still_on.is_on() {
            return;
        }
        // A headset can say that it has two channels and leave one empty, so an average would be too quiet.
        resampler.add(data.chunks_exact(channels).map(|all| {
            let sum: f32 = all.iter().map(|value| value.to_sample::<f32>()).sum();
            [(sum / (channels as f32).sqrt()).clamp(-1.0, 1.0); 2]
        }));
        let samples: Vec<_> = std::iter::from_fn(|| resampler.next(step)).map(|[value, _]| value).collect();
        count += samples.len();
        if count >= ENOUGH {
            count = 0;
            let _ = works.send(Event::Works);
        }
        hear(samples);
    };
    let events = events.clone();
    // All of this can take a while, and so can the next step.
    if !switch.is_on() {
        return Ok(None);
    }
    let stream = input
        .device()
        .build_input_stream(config, record, move |e| _ = events.send(Event::Failed(e)), None)
        .map_err(explain)?;
    if !switch.is_on() {
        return Ok(None);
    }
    stream.play().map_err(explain)?;
    Ok(Some((input, stream)))
}

fn explain(error: cpal::Error) -> anyhow::Error {
    // What Windows says if the user has turned it off for programs like ours.
    if cfg!(windows) && error.to_string().contains("0x80070005") {
        return anyhow!(
            "Windows does not let CleanDesk use the microphone. Allow it for desktop apps in Settings, under Privacy \
             & security"
        );
    }
    anyhow!(error).context("the microphone did not open")
}

/// Without permission, a Mac gives us silence and no error.
#[cfg(target_os = "macos")]
mod permission {
    use block2::RcBlock;
    use objc2::runtime::Bool;
    use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaTypeAudio};
    use objc2_foundation::{NSBundle, ns_string};

    use super::*;

    /// Whether macOS lets us ask at all. It ends an app that touches the microphone without saying in its `Info.plist`
    /// what for. That of an app from before there were calls does not, also if it has updated itself since.
    fn may_ask() -> bool {
        let app = NSBundle::mainBundle();
        // A program that is not in an app counts as part of the one that has started it, such as a terminal.
        !app.bundlePath().to_string().ends_with(".app")
            || app.objectForInfoDictionaryKey(ns_string!("NSMicrophoneUsageDescription")).is_some()
    }

    /// Returns once we have it. Shows the question of the system if nobody has answered that yet.
    pub fn ask(switch: &Switch) -> Result<()> {
        if !may_ask() {
            bail!(
                "this Mac's CleanDesk is from before there were calls, and an update alone does not add the \
                 microphone. Run packaging/macos/install.sh there again"
            );
        }
        // SAFETY: the constant is always there, and the block takes what macOS passes.
        unsafe {
            let audio = AVMediaTypeAudio.context("macOS has no microphones")?;
            let status = || AVCaptureDevice::authorizationStatusForMediaType(audio);
            if status() == AVAuthorizationStatus::NotDetermined {
                AVCaptureDevice::requestAccessForMediaType_completionHandler(
                    audio,
                    &RcBlock::new(|_: Bool| {}),
                );
                while status() == AVAuthorizationStatus::NotDetermined {
                    if !switch.is_on() {
                        bail!("nobody has answered whether CleanDesk may use the microphone");
                    }
                    std::thread::sleep(LOOK);
                }
            }
            if status() != AVAuthorizationStatus::Authorized {
                bail!(
                    "macOS does not let CleanDesk use the microphone. Allow it in System Settings, under Privacy & \
                     Security"
                );
            }
        }
        Ok(())
    }
}
