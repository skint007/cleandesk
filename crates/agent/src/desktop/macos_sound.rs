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
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, kAudioFormatFlagIsBigEndian, kAudioFormatFlagIsFloat,
    kAudioFormatFlagIsNonInterleaved, kAudioFormatLinearPCM,
};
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
    // SAFETY: a list that cannot be changed, and that does not change any more once macOS has handed it over.
    let display = unsafe { content.displays() }.firstObject().context("no display is available")?;
    let (stopped_tx, stopped) = channel();
    let output = Output::new(samples.clone(), stopped_tx);
    // SAFETY: the configuration is only ours until the stream gets it. macOS calls `output` on the queue and on threads of
    // its own, and everything in it can be used from any thread. It can go while macOS is still about to call it, because we
    // do not wait for the end of the stream. Apple does not say what happens then. But the stream has weak references to
    // it, which find nothing in that case, as the class itself says at run time on macOS 27.3. We have not
    // looked at older ones. Any queue will do, and this one takes one call after the other.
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
            // SAFETY: `late` keeps the stream. Apple does not say which threads may stop it, but gives no thread that it
            // would have to be either, and calls us on one of its own choice. To stop it twice only gives an error.
            unsafe { late.stopCaptureWithCompletionHandler(None) };
        }
    });
    let _stop = Stop(&stream);
    // SAFETY: macOS keeps a copy of the block until it has called it, from another thread. What the block has can go there,
    // except that Apple does not say so for the stream, see above. Its argument is the one that macOS passes.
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
        // SAFETY: the stream is there for as long as we borrow it. Without a handler, there is nothing else to look after.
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

    // SAFETY: NSObject has all that this asks for.
    unsafe impl NSObjectProtocol for Output {}

    // SAFETY: the method has the signature that Apple gives it.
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

    // SAFETY: the method has the signature that Apple gives it.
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
        // SAFETY: the signature of NSObject's `init`.
        unsafe { msg_send![super(this), init] }
    }
}

/// Can be empty. Fails with what the viewer is told if it is not in the format that we asked for.
fn copy(sample: &CMSampleBuffer) -> Result<Vec<Sample>, String> {
    /// Like an [`AudioBufferList`], with room for two.
    #[repr(C)]
    struct Buffers {
        count: u32,
        buffers: [AudioBuffer; 2],
    }

    // SAFETY: the sample is there for as long as we borrow it, and nobody changes it meanwhile.
    let length = usize::try_from(unsafe { sample.num_samples() }).unwrap_or(0);
    // SAFETY: the same goes for its data.
    if length == 0 || unsafe { sample.data_buffer() }.is_none() {
        return Ok(Vec::new());
    }
    // SAFETY: and for its format.
    let description = unsafe { sample.format_description() };
    // SAFETY: the format belongs to the description, which is still there.
    let format = description.as_ref().and_then(|description| unsafe {
        CMAudioFormatDescriptionGetStreamBasicDescription(description).as_ref().copied()
    });
    let format = format.ok_or("macOS did not say which format the sound has")?;
    let (channels, bits, flags) = (format.mChannelsPerFrame, format.mBitsPerChannel, format.mFormatFlags);
    if format.mFormatID != kAudioFormatLinearPCM
        || flags & (kAudioFormatFlagIsFloat | kAudioFormatFlagIsBigEndian) != kAudioFormatFlagIsFloat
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
    // Each channel in a buffer of its own, or all in one.
    let separate = channels == 2 && flags & kAudioFormatFlagIsNonInterleaved != 0;
    let together = if separate { 1 } else { channels };
    let mut values = vec![0f32; length * channels as usize];
    let mut parts = values.chunks_exact_mut(length * together as usize);
    let mut buffer = || {
        let part = parts.next().unwrap_or_default();
        AudioBuffer {
            mNumberChannels: together,
            mDataByteSize: size_of_val(part) as u32,
            mData: part.as_mut_ptr().cast(),
        }
    };
    let mut list = Buffers { count: if separate { 2 } else { 1 }, buffers: [buffer(), buffer()] };
    // SAFETY: the list has as many buffers as it says, each with room for that many samples, and every pattern of bits
    // is a number.
    let result = unsafe {
        let list: NonNull<AudioBufferList> = NonNull::from(&mut list).cast();
        sample.copy_pcm_data_into_audio_buffer_list(0, length as i32, list)
    };
    if result != 0 {
        return Err(format!("macOS did not hand it over (error {result})"));
    }
    Ok(match (channels, separate) {
        (1, _) => values.iter().map(|value| [*value; 2]).collect(),
        (_, true) => {
            let (left, right) = values.split_at(length);
            left.iter().zip(right).map(|(left, right)| [*left, *right]).collect()
        }
        (_, false) => values.as_chunks::<2>().0.to_vec(),
    })
}
