use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use cleandesk_proto::AgentToViewer;
use openh264::OpenH264API;
use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, QpRange, RateControlMode, UsageType};
use openh264::formats::{BgraSliceU8, YUVBuffer, YUVSource};
use openh264_sys2::{
    ENCODER_OPTION_BITRATE, ENCODER_OPTION_MAX_BITRATE, SBitrateInfo, SPATIAL_LAYER_0, SPATIAL_LAYER_ALL,
};
use tokio::sync::{mpsc, oneshot, watch};

use crate::desktop::{Frame, Frames};
use crate::flow::Flow;
#[cfg(windows)]
use crate::manners::Manners;

const MAX_FPS: f32 = 60.0;
/// The encoder's limit is 3840x2160, in either orientation.
const LONG_SIDE: usize = 3840;
const SHORT_SIDE: usize = 2160;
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
    /// The same picture in another quality.
    Again,
    Stop,
}

fn encode_loop(
    runtime: &tokio::runtime::Handle,
    mut frames: Frames,
    flow: &Flow,
    tx: &mpsc::Sender<AgentToViewer>,
    made_one: impl Fn(),
) -> Result<()> {
    let mut video: Option<Video> = None;
    let mut quality = flow.quality();
    let started = Instant::now();
    let mut yuv: Option<YUVBuffer> = None;
    let mut refinements_left = 0;
    let mut screen = 0;
    let mut earliest = tokio::time::Instant::now();

    loop {
        // Wait for the viewer first and take the newest frame after, so what we send is current.
        if !runtime.block_on(flow.ready()) {
            return Ok(());
        }
        let next = runtime.block_on(async {
            tokio::select! {
                // The picture may never change again, and capture runs for as long as we hold `frames`.
                () = flow.closed() => return Next::Stop,
                () = tokio::time::sleep_until(earliest) => {}
            }
            tokio::select! {
                changed = frames.changed() => if changed.is_ok() { Next::Changed } else { Next::Stop },
                Ok(()) = quality.changed() => Next::Again,
                () = tokio::time::sleep(REFINE_AFTER), if refinements_left > 0 => Next::Refine,
                () = flow.closed() => Next::Stop,
            }
        });
        let target = flow.target();
        match next {
            Next::Changed | Next::Again => {
                let Some(frame) = frames.borrow_and_update().clone() else { continue };
                convert(&frame, target.side, &mut yuv);
                screen = frame.screen as u32;
                refinements_left = REFINEMENTS;
            }
            Next::Stop => return Ok(()),
            Next::Refine => refinements_left -= 1,
        }
        let Some(picture) = &yuv else { continue };

        earliest = tokio::time::Instant::now() + target.pause;
        let video = match &mut video {
            Some(video) => video,
            None => video.insert(Video::new(target.rate)?),
        };
        let data = video.encode(picture, target.rate, started.elapsed())?;
        made_one();
        if data.is_empty() {
            // Skipped. Make sure this picture is tried again even if nothing else changes.
            refinements_left = refinements_left.max(1);
            continue;
        }
        flow.sent(data.len());
        if tx.blocking_send(AgentToViewer::Frame { screen, data }).is_err() {
            return Ok(());
        }
    }
}

/// An encoder whose bitrate can change.
struct Video {
    encoder: Encoder,
    size: (usize, usize),
    rate: u32,
}

impl Video {
    fn new(rate: u32) -> Result<Self> {
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(rate))
            .max_frame_rate(FrameRate::from_hz(MAX_FPS))
            .usage_type(UsageType::ScreenContentRealTime)
            // Goes by the real time between pictures. The mode for a fixed bitrate takes it that there are always as many
            // as there can be, and leaves out every second one after each large change.
            .rate_control_mode(RateControlMode::Timestamp)
            .skip_frames(true)
            // For screens it would stop at 35, and leave out most pictures of a video if the connection is slow. Rather show
            // it less sharp while it moves.
            .qp(QpRange::new(20, 48))
            // Not available for screen content.
            .adaptive_quantization(false)
            .background_detection(false);
        let encoder =
            Encoder::with_api_config(OpenH264API::from_source(), config).context("starting the encoder")?;
        Ok(Self { encoder, size: (0, 0), rate })
    }

    /// The result is empty if the encoder has left this one out.
    fn encode(&mut self, picture: &YUVBuffer, rate: u32, time: Duration) -> Result<Vec<u8>> {
        let size = picture.dimensions();
        if self.size != size {
            // It would go back to the rate from the start if it only got another size.
            *self = Self { size, ..Self::new(rate)? };
        } else if self.rate != rate {
            self.set_rate(rate)?;
        }
        let time = openh264::Timestamp::from_millis(time.as_millis() as u64);
        Ok(self.encoder.encode_at(picture, time).context("encoding the screen")?.to_vec())
    }

    /// Without a whole new picture. Only works once there was one.
    fn set_rate(&mut self, rate: u32) -> Result<()> {
        // The layer is the only one, and has a limit of its own.
        let mut options = [
            (ENCODER_OPTION_MAX_BITRATE, SPATIAL_LAYER_ALL),
            (ENCODER_OPTION_MAX_BITRATE, SPATIAL_LAYER_0),
            (ENCODER_OPTION_BITRATE, SPATIAL_LAYER_ALL),
        ];
        // It refuses a rate above the highest one.
        if rate < self.rate {
            options.reverse();
        }
        for (option, layer) in options {
            let mut value = SBitrateInfo { iLayer: layer, iBitrate: rate as i32 };
            // SAFETY: both options take this structure, which the encoder only reads during the call.
            let result = unsafe { self.encoder.raw_api().set_option(option, (&raw mut value).cast()) };
            ensure!(result == 0, "the encoder refused {rate} bits per second: error {result}");
        }
        self.rate = rate;
        Ok(())
    }
}

/// Makes it fit into what the encoder can do, and no side longer than `side`.
fn convert(frame: &Frame, side: usize, yuv: &mut Option<YUVBuffer>) {
    let (long, short) = (frame.width.max(frame.height), frame.width.min(frame.height));
    let part = (side.min(LONG_SIDE) as f64 / long as f64).min(SHORT_SIDE as f64 / short as f64);
    let shrunk = (part < 1.0).then(|| frame.shrunk(part));
    let frame = shrunk.as_ref().unwrap_or(frame);
    let size = (frame.width, frame.height);
    let buffer = match yuv {
        Some(buffer) if buffer.dimensions() == size => buffer,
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
    fn large_screens_are_shrunk_until_they_fit() {
        for ((width, height), side, expected) in [
            ((8192, 4320), 3840, (3840, 2024)),
            ((3840, 2400), 3840, (3456, 2160)),
            ((2560, 1664), 3840, (2560, 1664)),
            ((2560, 1664), 1920, (1920, 1248)),
            ((1080, 1920), 1280, (720, 1280)),
            ((800, 600), 1280, (800, 600)),
        ] {
            let mut yuv = None;
            convert(&gray(width, height), side, &mut yuv);
            assert_eq!(yuv.unwrap().dimensions(), expected);
        }
    }

    #[test]
    fn the_rate_changes_without_a_new_start() {
        // New noise in a part of each picture, which needs more than there is. If all of it was new, the encoder would
        // start over by itself.
        let noise = |step: usize| {
            let (width, height) = (640, 480);
            let random = |i: usize| {
                let mixed = (i as u64 ^ (step as u64) << 32).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                ((mixed ^ mixed >> 27).wrapping_mul(0x94D0_49BB_1331_11EB) >> 56) as u8
            };
            let pixel = |i: usize| if i < width * height / 3 { random(i) } else { 128 };
            let bgra = (0..width * height).flat_map(|i| [pixel(i); 4]).collect();
            let mut yuv = None;
            convert(&Frame { screen: 0, width, height, bgra }, LONG_SIDE, &mut yuv);
            yuv.unwrap()
        };
        let mut video = Video::new(1_500_000).unwrap();
        let mut step = 0;
        let mut second = |rate| {
            let mut bytes = 0;
            for _ in 0..30 {
                step += 1;
                let time = Duration::from_millis(step as u64 * 33);
                let data = video.encode(&noise(step), rate, time).unwrap();
                // The kind of the first part. 7 comes with a whole new picture.
                let is_whole = data.get(4).is_some_and(|kind| kind & 31 == 7);
                assert!(step == 1 || !is_whole, "starts over at {step}");
                bytes += data.len();
            }
            bytes
        };
        // The first second of each rate still makes up for the one before.
        let mut settled = |rate| [(); 3].map(|()| second(rate))[2] * 8;
        for rate in [1_500_000, 500_000, 2_000_000] {
            let bits = settled(rate);
            assert!(
                (rate as usize * 7 / 10..rate as usize * 13 / 10).contains(&bits),
                "{bits} instead of {rate}"
            );
        }
    }
}
