use std::sync::Arc;
use std::time::Duration;

use cleandesk_proto::InputEvent;
use tokio::sync::mpsc;

use super::{Desktop, Frame};
use crate::video::frame_channel;

const WIDTH: usize = 1280;
const HEIGHT: usize = 720;

/// Colour bars with a moving white square. Input goes to `observer`.
pub fn open(observer: mpsc::UnboundedSender<InputEvent>) -> Desktop {
    let (frame_tx, frames) = frame_channel();
    let (input, mut input_rx) = mpsc::channel(64);
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(Duration::from_millis(33));
        // Drawing can take longer than a tick in debug builds. Without this the task would never yield.
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut step = 0;
        loop {
            tokio::select! {
                _ = ticks.tick() => {
                    let _ = frame_tx.send(Some(Arc::new(draw(step))));
                    step += 1;
                }
                event = input_rx.recv() => match event {
                    Some(event) => _ = observer.send(event),
                    None => return,
                }
            }
        }
    });
    Desktop { frames, input }
}

fn draw(step: usize) -> Frame {
    const BARS: [[u8; 4]; 4] = [[0, 0, 200, 255], [0, 200, 0, 255], [200, 0, 0, 255], [40, 40, 40, 255]];
    let left = (step * 8) % (WIDTH - 100);
    let mut bgra = Vec::with_capacity(WIDTH * HEIGHT * 4);
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let in_square = (left..left + 100).contains(&x) && (310..410).contains(&y);
            bgra.extend(if in_square { [255; 4] } else { BARS[x * BARS.len() / WIDTH] });
        }
    }
    Frame { width: WIDTH, height: HEIGHT, bgra }
}
