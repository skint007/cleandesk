//! What the computer plays, from ScreenCaptureKit. The permission is the same as for the screen.
//!
//! This has a stream of its own, so that turning the sound on and off does not touch the picture. The stream takes the
//! sound of all programs, whatever plays it, and never a microphone.

use std::ptr::NonNull;
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use block2::RcBlock;
use cleandesk_audio::{Patience, RATE, Sample};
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

pub fn capture(samples: &Samples) -> Result<()> {
    let mut patience = Patience::new(Duration::ZERO);
    while samples.wanted() {
        let e = match stream(samples, &mut patience) {
            Ok(End::Unwanted) => break,
            Ok(End::ForGood(reason)) => bail!(reason),
            Err(e) => e,
        };
        // For example while displays change.
        if patience.is_over() {
            return Err(e);
        }
        warn!("capturing sound stopped, trying again: {e:#}");
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(())
}

enum End {
    /// Nobody listens any more.
    Unwanted,
    /// Trying again would not help, or ignore what someone wants.
    ForGood(String),
}

/// Fails if it makes sense to try again.
fn stream(samples: &Samples, patience: &mut Patience) -> Result<End> {
    let content = shareable_content(Duration::from_secs(10))?;
    // That can take a while.
    if !samples.wanted() {
        return Ok(End::Unwanted);
    }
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
    let late = stream.clone();
    let on_result = RcBlock::new(move |error: *mut NSError| {
        // SAFETY: macOS passes a valid error or null.
        let error = unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string());
        if started_tx.send(error).is_err() {
            // We have given up already, and it may not have listened to `stop` before it had started.
            unsafe { late.stopCaptureWithCompletionHandler(None) };
        }
    });
    let _stop = Stop(&stream);
    unsafe { stream.startCaptureWithCompletionHandler(Some(&on_result)) };
    if let Some(error) =
        started.recv_timeout(Duration::from_secs(10)).context("capturing sound did not start")?
    {
        bail!(error);
    }
    while samples.wanted() {
        patience.runs();
        match stopped.recv_timeout(Duration::from_millis(50)) {
            Err(RecvTimeoutError::Timeout) => {}
            Ok(Stopped { for_good: true, reason }) => return Ok(End::ForGood(reason)),
            Ok(Stopped { reason, .. }) => bail!(reason),
            Err(RecvTimeoutError::Disconnected) => bail!("the stream ended"),
        }
    }
    Ok(End::Unwanted)
}

/// Stops the stream when dropped. That does nothing if it has stopped already.
struct Stop<'a>(&'a SCStream);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        unsafe { self.0.stopCaptureWithCompletionHandler(None) };
    }
}

struct Stopped {
    /// Do not try again.
    for_good: bool,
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
            if kind != SCStreamOutputType::Audio {
                return;
            }
            match copy(sample) {
                Ok(piece) if piece.is_empty() => {}
                Ok(piece) => _ = self.ivars().samples.send(piece),
                Err(reason) => _ = self.ivars().stopped.send(Stopped { for_good: true, reason }),
            }
        }
    }

    unsafe impl SCStreamDelegate for Output {
        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop(&self, _stream: &SCStream, error: &NSError) {
            let by_user = error.code() == SCStreamErrorCode::UserStopped.0;
            let reason = if by_user {
                "someone at the computer has stopped it".into()
            } else {
                error.localizedDescription().to_string()
            };
            let _ = self.ivars().stopped.send(Stopped { for_good: by_user, reason });
        }
    }
);

impl Output {
    fn new(samples: Samples, stopped: Sender<Stopped>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(OutputState { samples, stopped });
        unsafe { msg_send![super(this), init] }
    }
}

/// Can be empty. Fails with what the viewer is told if it is not in the format that we asked for.
fn copy(sample: &CMSampleBuffer) -> Result<Vec<Sample>, String> {
    const FLOAT: u32 = 1;
    const ONE_AFTER_THE_OTHER: u32 = 1 << 5;
    let Some(data) = (unsafe { sample.data_buffer() }) else { return Ok(Vec::new()) };
    let length = unsafe { data.data_length() };
    if length == 0 {
        return Ok(Vec::new());
    }
    let description = unsafe { sample.format_description() };
    // SAFETY: the format belongs to the description, which is still there.
    let format = description.as_ref().and_then(|description| unsafe {
        CMAudioFormatDescriptionGetStreamBasicDescription(description).as_ref().copied()
    });
    let format = format.ok_or("macOS did not say which format the sound has")?;
    let (channels, bits, flags) = (format.mChannelsPerFrame, format.mBitsPerChannel, format.mFormatFlags);
    if flags & FLOAT == 0
        || bits != 32
        || format.mSampleRate != f64::from(RATE)
        || !(1..=2).contains(&channels)
    {
        let (id, rate) = (format.mFormatID, format.mSampleRate);
        return Err(format!(
            "macOS sends it in an unknown format ({channels} channels, {bits} bits, {rate} Hz, kind {id:#x}, \
             flags {flags:#x})"
        ));
    }
    let mut values = vec![0f32; length / size_of::<f32>()];
    // SAFETY: there is room for as much as we ask for, and every pattern of bits is a number.
    let result = unsafe {
        data.copy_data_bytes(0, size_of_val(values.as_slice()), NonNull::from(values.as_mut_slice()).cast())
    };
    if result != 0 {
        return Err(format!("macOS did not hand it over (error {result})"));
    }
    Ok(if channels == 1 {
        values.iter().map(|value| [*value; 2]).collect()
    } else if flags & ONE_AFTER_THE_OTHER != 0 {
        // First everything on the left, and then everything on the right.
        let (left, right) = values.split_at(values.len() / 2);
        left.iter().zip(right).map(|(left, right)| [*left, *right]).collect()
    } else {
        values.as_chunks::<2>().0.to_vec()
    })
}
