use std::time::Duration;

use cleandesk_proto::{InputEvent, Screen};
use tokio::sync::mpsc;

use super::{Clipboard, Desktop, Frame, Screens};
use crate::video::frame_channel;

const SIZES: [(usize, usize); 2] = [(1280, 720), (800, 600)];

/// Two screens that show colour bars with a moving white square, and a pointer that follows it. Input goes to `observer`. Setting the clipboard makes it look
/// as if someone there then copied the same text with "remote"
/// and a number in front.
pub fn open(observer: mpsc::UnboundedSender<InputEvent>) -> Desktop {
    let (frame_tx, frames) = frame_channel();
    let (input, mut input_rx) = mpsc::channel(64);
    let (screens_side, screens) = Screens::new(0);
    screens.report(SIZES.map(|(width, height)| Screen { width: width as u32, height: height as u32 }).into());
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(Duration::from_millis(33));
        // Drawing can take longer than a tick in debug builds. Without this the task would never yield.
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut step = 0;
        loop {
            tokio::select! {
                _ = ticks.tick() => {
                    let screen = screens.index(SIZES.len());
                    let (width, height) = SIZES[screen];
                    screens.publish(&frame_tx, draw(screen, width, height, step));
                    let pointer = (square(width, step) as f64, 300.0);
                    screens.report_pointer(Some(pointer), (width as f64, height as f64));
                    step += 1;
                }
                event = input_rx.recv() => match event {
                    Some(event) => _ = observer.send(event),
                    None => return,
                }
            }
        }
    });
    let (clipboard, mut backend) = Clipboard::new();
    tokio::spawn(async move {
        let mut count = 0;
        while let Some(text) = backend.set.recv().await {
            count += 1;
            if backend.copied.send(format!("remote {count} {text}")).await.is_err() {
                return;
            }
        }
    });
    Desktop { frames, input, clipboard, screens: screens_side }
}

fn square(width: usize, step: usize) -> usize {
    (step * 8) % (width - 100)
}

fn draw(screen: usize, width: usize, height: usize, step: usize) -> Frame {
    const BARS: [[u8; 4]; 4] = [[0, 0, 200, 255], [0, 200, 0, 255], [200, 0, 0, 255], [40, 40, 40, 255]];
    let left = square(width, step);
    let mut bgra = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        for x in 0..width {
            let in_square = (left..left + 100).contains(&x) && (310..410).contains(&y);
            bgra.extend(if in_square { [255; 4] } else { BARS[x * BARS.len() / width] });
        }
    }
    Frame { screen, width, height, bgra }
}
