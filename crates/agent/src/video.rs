use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use cleandesk_proto::AgentToViewer;
use openh264::OpenH264API;
use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, RateControlMode, UsageType};
use openh264::formats::{BgraSliceU8, YUVBuffer};
use tokio::sync::{mpsc, oneshot, watch};

use crate::desktop::{Frame, Frames};
use crate::flow::Flow;
#[cfg(windows)]
use crate::manners::Manners;

const BITRATE: u32 = 12_000_000;
const MAX_FPS: f32 = 60.0;
/// When the picture stops changing, send it this many more times. Each one sharpens the image left
/// over from fast motion.
const REFINEMENTS: u32 = 4;
const REFINE_AFTER: Duration = Duration::from_millis(150);

/// Encodes on its own thread. The result arrives when the frames stop, the viewer goes away or
/// encoding fails.
pub(crate) fn spawn(
    frames: Frames,
    flow: Arc<Flow>,
    tx: mpsc::Sender<AgentToViewer>,
) -> oneshot::Receiver<Result<()>> {
    let (done_tx, done) = oneshot::channel();
    let runtime = tokio::runtime::Handle::current();
    #[cfg(windows)]
    let manners = Arc::new(Manners::new());
    #[cfg(windows)]
    let (own, watcher) = (manners.clone(), runtime.clone());
    let made_one = move || {
        #[cfg(windows)]
        own.made_one();
    };
    let _thread = std::thread::spawn(move || {
        let _ = done_tx.send(encode_loop(&runtime, frames, &flow, &tx, made_one));
    });
    #[cfg(windows)]
    watcher.spawn(async move { manners.keep_going(&_thread).await });
    done
}

enum Next {
    Changed,
    Refine,
    Stop,
}

fn encode_loop(
    runtime: &tokio::runtime::Handle,
    mut frames: Frames,
    flow: &Flow,
    tx: &mpsc::Sender<AgentToViewer>,
    made_one: impl Fn(),
) -> Result<()> {
    let config = EncoderConfig::new()
        .bitrate(BitRate::from_bps(BITRATE))
        .max_frame_rate(FrameRate::from_hz(MAX_FPS))
        .usage_type(UsageType::ScreenContentRealTime)
        // The encoder can only hold the bitrate if it may skip a frame now and then.
        .rate_control_mode(RateControlMode::Bitrate)
        .skip_frames(true)
        // Not available for screen content.
        .adaptive_quantization(false)
        .background_detection(false);
    let mut encoder =
        Encoder::with_api_config(OpenH264API::from_source(), config).context("starting the encoder")?;
    let started = Instant::now();
    let mut yuv: Option<YUVBuffer> = None;
    let mut refinements_left = 0;
    let mut screen = 0;

    loop {
        // Wait for the viewer first and take the newest frame after, so what we send is current.
        let Some(permit) = runtime.block_on(flow.ready()) else { return Ok(()) };
        let next = runtime.block_on(async {
            tokio::select! {
                changed = frames.changed() => if changed.is_ok() { Next::Changed } else { Next::Stop },
                () = tokio::time::sleep(REFINE_AFTER), if refinements_left > 0 => Next::Refine,
                // The picture may never change again, and capture runs for as long as we hold `frames`.
                () = flow.closed() => Next::Stop,
            }
        });
        match next {
            Next::Changed => {
                let Some(frame) = frames.borrow_and_update().clone() else { continue };
                convert(&frame, &mut yuv);
                screen = frame.screen as u32;
                refinements_left = REFINEMENTS;
            }
            Next::Stop => return Ok(()),
            Next::Refine => refinements_left -= 1,
        }
        let Some(picture) = &yuv else { continue };

        let elapsed = started.elapsed().as_millis() as u64;
        let data = encoder
            .encode_at(picture, openh264::Timestamp::from_millis(elapsed))
            .context("encoding the screen")?
            .to_vec();
        made_one();
        if data.is_empty() {
            // Skipped. Make sure this picture is tried again even if nothing else changes.
            refinements_left = refinements_left.max(1);
            continue;
        }
        permit.sent();
        if tx.blocking_send(AgentToViewer::Frame { screen, data }).is_err() {
            return Ok(());
        }
    }
}

fn convert(frame: &Frame, yuv: &mut Option<YUVBuffer>) {
    let mut shrunk = None;
    let mut frame = frame;
    // The encoder's limit is 3840x2160, in either orientation.
    while frame.width.max(frame.height) > 3840 || frame.width.min(frame.height) > 2160 {
        let half = frame.half_size();
        frame = shrunk.insert(half);
    }
    let size = (frame.width, frame.height);
    let buffer = match yuv {
        Some(buffer) if openh264::formats::YUVSource::dimensions(buffer) == size => buffer,
        _ => yuv.insert(YUVBuffer::new(size.0, size.1)),
    };
    buffer.read_bgra8(BgraSliceU8::new(&frame.bgra, size));
}

/// Keeps only the newest frame.
pub(crate) fn frame_channel() -> (watch::Sender<Option<Arc<Frame>>>, Frames) {
    watch::channel(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gray(width: usize, height: usize) -> Frame {
        Frame { screen: 0, width, height, bgra: vec![128; width * height * 4] }
    }

    #[tokio::test]
    async fn stops_when_closed_while_the_picture_is_still() {
        let (frame_tx, frames) = frame_channel();
        let flow = Arc::new(Flow::new());
        let (tx, mut rx) = mpsc::channel(2);
        let done = spawn(frames, flow.clone(), tx);
        frame_tx.send_replace(Some(Arc::new(gray(64, 64))));
        // The picture itself and its refinements. After that the encoder waits for a change.
        for _ in 0..=REFINEMENTS {
            assert!(matches!(rx.recv().await, Some(AgentToViewer::Frame { .. })));
            flow.acknowledged();
        }
        flow.close();
        let stopped = tokio::time::timeout(Duration::from_secs(5), done).await;
        stopped.expect("the encoder is still running").unwrap().unwrap();
        assert!(frame_tx.is_closed(), "capture would keep running");
    }

    #[test]
    fn huge_screens_are_shrunk_until_they_fit() {
        let mut yuv = None;
        convert(&gray(8192, 4320), &mut yuv);
        let (width, height) = openh264::formats::YUVSource::dimensions(&yuv.unwrap());
        assert!(width <= 3840 && height <= 2160, "{width}x{height}");
    }
}
