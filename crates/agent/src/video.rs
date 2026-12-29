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
    std::thread::spawn(move || {
        let _ = done_tx.send(encode_loop(&runtime, frames, &flow, &tx));
    });
    done
}

fn encode_loop(
    runtime: &tokio::runtime::Handle,
    mut frames: Frames,
    flow: &Flow,
    tx: &mpsc::Sender<AgentToViewer>,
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

    loop {
        // Wait for the viewer first and take the newest frame after, so what we send is current.
        let Some(permit) = runtime.block_on(flow.ready()) else { return Ok(()) };
        let changed = runtime.block_on(async {
            if refinements_left == 0 {
                return Some(frames.changed().await);
            }
            tokio::time::timeout(REFINE_AFTER, frames.changed()).await.ok()
        });
        match changed {
            Some(Ok(())) => {
                let Some(frame) = frames.borrow_and_update().clone() else { continue };
                convert(&frame, &mut yuv);
                refinements_left = REFINEMENTS;
            }
            Some(Err(_)) => return Ok(()),
            None => refinements_left -= 1,
        }
        let Some(picture) = &yuv else { continue };

        let elapsed = started.elapsed().as_millis() as u64;
        let data = encoder
            .encode_at(picture, openh264::Timestamp::from_millis(elapsed))
            .context("encoding the screen")?
            .to_vec();
        if data.is_empty() {
            // Skipped. Make sure this picture is tried again even if nothing else changes.
            refinements_left = refinements_left.max(1);
            continue;
        }
        permit.sent();
        if tx.blocking_send(AgentToViewer::Frame(data)).is_err() {
            return Ok(());
        }
    }
}

fn convert(frame: &Frame, yuv: &mut Option<YUVBuffer>) {
    let shrunk;
    // The encoder's limit is 3840x2160, in either orientation.
    let (long, short) = (frame.width.max(frame.height), frame.width.min(frame.height));
    let frame = if long > 3840 || short > 2160 {
        shrunk = frame.half_size();
        &shrunk
    } else {
        frame
    };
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
