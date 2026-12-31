//! What the computer plays, from ScreenCaptureKit. The permission is the same as for the screen.
//!
//! This has a stream of its own, so that turning the sound on and off does not touch the picture. The stream takes the
//! sound of all programs, whatever plays it, and never a microphone.

use std::ptr::NonNull;
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use block2::RcBlock;
use cleandesk_audio::{RATE, Sample};
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_core_media::{CMAudioFormatDescriptionGetStreamBasicDescription, CMSampleBuffer, CMTime};
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::*;
use tracing::warn;

use super::native::shareable_content;
use super::sound::Samples;

/// How long to keep trying after it has worked, for example while displays change.
const GIVE_UP_AFTER: Duration = Duration::from_secs(10);

pub fn capture(samples: &Samples) -> Result<()> {
    let mut worked = None::<Instant>;
    while samples.wanted() {
        let e = match stream(samples, &mut worked) {
            Ok(()) => continue,
            Err(e) => e,
        };
        if worked.is_none_or(|worked| worked.elapsed() > GIVE_UP_AFTER) {
            return Err(e);
        }
        warn!("capturing sound stopped, trying again: {e:#}");
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(())
}

/// Until nobody listens any more. Keeps `worked` up to date.
fn stream(samples: &Samples, worked: &mut Option<Instant>) -> Result<()> {
    let content = shareable_content(Duration::from_secs(10))?;
    // It has to have one, although the sound is not that of a display.
    let display = unsafe { content.displays() }.firstObject().context("no display is available")?;
    let (stopped_tx, stopped) = channel();
    let output = Output::new(samples.clone(), stopped_tx);
    let stream = unsafe {
        let config = SCStreamConfiguration::new();
        config.setCapturesAudio(true);
        config.setSampleRate(RATE as isize);
        config.setChannelCount(2);
        // There is no stream without pictures. Nobody gets these.
        config.setWidth(2);
        config.setHeight(2);
        config.setMinimumFrameInterval(CMTime::new(1, 1));
        let filter = SCContentFilter::initWithDisplay_excludingWindows(
            SCContentFilter::alloc(),
            &display,
            &NSArray::new(),
        );
        let stream = SCStream::initWithFilter_configuration_delegate(
            SCStream::alloc(),
            &filter,
            &config,
            Some(ProtocolObject::from_ref(&*output)),
        );
        let queue = DispatchQueue::new("cleandesk.sound", None);
        stream
            .addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*output),
                SCStreamOutputType::Audio,
                Some(&queue),
            )
            .map_err(|e| anyhow!("{e}"))?;
        stream
    };

    let (started_tx, started) = channel();
    let on_result = RcBlock::new(move |error: *mut NSError| {
        // SAFETY: macOS passes a valid error or null.
        let _ = started_tx.send(unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string()));
    });
    unsafe { stream.startCaptureWithCompletionHandler(Some(&on_result)) };
    if let Some(error) =
        started.recv_timeout(Duration::from_secs(10)).context("capturing sound did not start")?
    {
        bail!(error);
    }
    while samples.wanted() {
        *worked = Some(Instant::now());
        match stopped.recv_timeout(Duration::from_millis(50)) {
            Err(RecvTimeoutError::Timeout) => {}
            Ok(Stopped { by_user: true, .. }) => {
                // Trying again would ignore what they just decided.
                *worked = None;
                bail!("someone at the computer has stopped it");
            }
            Ok(Stopped { reason, .. }) => bail!(reason),
            Err(RecvTimeoutError::Disconnected) => bail!("the stream ended"),
        }
    }
    unsafe { stream.stopCaptureWithCompletionHandler(None) };
    Ok(())
}

struct Stopped {
    by_user: bool,
    reason: String,
}

struct OutputState {
    samples: Samples,
    stopped: Sender<Stopped>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and there is no Drop implementation.
    #[unsafe(super(NSObject))]
    #[ivars = OutputState]
    struct Output;

    unsafe impl NSObjectProtocol for Output {}

    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind == SCStreamOutputType::Audio
                && let Some(piece) = copy(sample)
            {
                self.ivars().samples.send(piece);
            }
        }
    }

    unsafe impl SCStreamDelegate for Output {
        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop(&self, _stream: &SCStream, error: &NSError) {
            let by_user = error.code() == SCStreamErrorCode::UserStopped.0;
            let reason = error.localizedDescription().to_string();
            let _ = self.ivars().stopped.send(Stopped { by_user, reason });
        }
    }
);

impl Output {
    fn new(samples: Samples, stopped: Sender<Stopped>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(OutputState { samples, stopped });
        unsafe { msg_send![super(this), init] }
    }
}

/// `None` if there is nothing in it, or not in the format that we asked for.
fn copy(sample: &CMSampleBuffer) -> Option<Vec<Sample>> {
    const FLOAT: u32 = 1;
    const ONE_AFTER_THE_OTHER: u32 = 1 << 5;
    let (format, data) = unsafe {
        let format = sample.format_description()?;
        // SAFETY: it belongs to the description, which is still there.
        let format = *CMAudioFormatDescriptionGetStreamBasicDescription(&format).as_ref()?;
        (format, sample.data_buffer()?)
    };
    if format.mFormatFlags & FLOAT == 0
        || format.mBitsPerChannel != 32
        || format.mSampleRate != f64::from(RATE)
    {
        return None;
    }
    let mut values = vec![0f32; unsafe { data.data_length() } / size_of::<f32>()];
    // SAFETY: there is room for as much as we ask for, and every pattern of bits is a number.
    let result = unsafe {
        data.copy_data_bytes(0, size_of_val(values.as_slice()), NonNull::from(values.as_mut_slice()).cast())
    };
    if result != 0 || values.is_empty() {
        return None;
    }
    Some(match (format.mChannelsPerFrame, format.mFormatFlags & ONE_AFTER_THE_OTHER != 0) {
        (1, _) => values.iter().map(|value| [*value; 2]).collect(),
        // First everything on the left, and then everything on the right.
        (2, true) => {
            let (left, right) = values.split_at(values.len() / 2);
            left.iter().zip(right).map(|(left, right)| [*left, *right]).collect()
        }
        (2, false) => values.as_chunks::<2>().0.to_vec(),
        _ => return None,
    })
}
