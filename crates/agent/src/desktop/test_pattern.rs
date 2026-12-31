use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use cleandesk_audio::{PACKET, RATE};
use cleandesk_proto::{CONTROL_LIMIT, ChatText, Cursor, InputEvent, Lockable, Screen, read_msg, write_msg};
use tiny_skia::Pixmap;
use tokio::sync::mpsc;

use super::input_lock::{EscHold, Locker, Over, Report};
use super::marks::{Marks, Scene};
use super::sound::Samples;
use super::{Caller, Clipboard, Desktop, Frame, InputLock, Screens};
use crate::chat::window::{FromWindow, START_LIMIT, Start, ToWindow, Window};
use crate::video::frame_channel;

const SIZES: [(usize, usize); 2] = [(1280, 720), (800, 600)];
const CURSORS: [Cursor; 2] = [Cursor::ResizeHorizontal, Cursor::Text];

/// Two screens that show colour bars with a moving white square, and a pointer that follows it and has
/// another shape on each. Input goes to `observer`. Marks become part of the picture. Setting the clipboard makes it look as if someone there
/// then copied the same text with "remote" and a number in front.
pub fn open(observer: mpsc::UnboundedSender<InputEvent>, keyboard: OwnKeyboard, caller: &Caller) -> Desktop {
    let (frame_tx, frames) = frame_channel();
    let (input, mut input_rx) = mpsc::channel(64);
    let (screens_side, screens) = Screens::new(None);
    let screen = |(width, height)| Screen { width: width as u32, height: height as u32 };
    screens.report((0..).zip(SIZES.map(screen)).collect());
    let (marks, marks_rx) = Marks::new();
    let mut scene = Scene::new(caller.who().to_owned());
    tokio::spawn(async move {
        let mut canvas: Option<Pixmap> = None;
        let mut ticks = tokio::time::interval(Duration::from_millis(33));
        // Drawing can take longer than a tick in debug builds. Without this the task would never yield.
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut step = 0;
        loop {
            tokio::select! {
                _ = ticks.tick() => {
                    let screen = screens.shown().unwrap_or(0);
                    let (width, height) = SIZES[screen as usize];
                    let mut frame = draw(width, height, step);
                    let now = Instant::now();
                    marks_rx.apply(&mut scene, now);
                    let size = (width as u32, height as u32);
                    if canvas.as_ref().is_none_or(|canvas| (canvas.width(), canvas.height()) != size) {
                        canvas = Pixmap::new(size.0, size.1);
                        scene.forget_canvas();
                    }
                    if let Some(canvas) = &mut canvas {
                        scene.draw(canvas, 1.0, now);
                        blend(&mut frame, canvas);
                    }
                    screens.publish(&frame_tx, screen, frame);
                    let pointer = (square(width, step) as f64, 300.0);
                    screens.report_pointer(screen, Some(pointer), (width as f64, height as f64));
                    screens.report_cursor(CURSORS[screen as usize]);
                    step += 1;
                }
                event = input_rx.recv() => match event {
                    Some(event) => _ = observer.send(event),
                    None => return,
                }
            }
        }
    });
    let (clipboard, backend) = Clipboard::new();
    tokio::spawn(async move {
        let mut count = 0;
        while let Some(text) = backend.received().await {
            count += 1;
            if let Some(period) = backend.period() {
                backend.copied(period, format!("remote {count} {text}"));
            }
        }
    });
    Desktop { frames, input, clipboard, screens: screens_side, marks, lock: InputLock::new(keyboard) }
}

/// Pretends to be the computer's own keyboard, which can be locked.
#[derive(Clone, Default)]
pub struct OwnKeyboard {
    esc: Arc<AtomicBool>,
    locked: Arc<AtomicBool>,
}

impl OwnKeyboard {
    /// As someone at the computer would.
    pub fn press_esc(&self, is_down: bool) {
        self.esc.store(is_down, Ordering::Relaxed);
    }

    pub fn is_locked(&self) -> bool {
        self.locked.load(Ordering::Relaxed)
    }
}

impl Locker for OwnKeyboard {
    fn can(&self) -> Lockable {
        Lockable::KeyboardAndMouse
    }

    fn hold(&self, report: &Report, over: &Over) -> Result<()> {
        let mut esc = EscHold::default();
        self.locked.store(true, Ordering::Relaxed);
        report.locked();
        while !over.is_over() && !esc.is_done(Instant::now()) {
            esc.update(self.esc.load(Ordering::Relaxed), Instant::now());
            std::thread::sleep(Duration::from_millis(10));
        }
        self.locked.store(false, Ordering::Relaxed);
        if esc.is_done(Instant::now()) {
            report.unlocked_here();
        }
        Ok(())
    }
}

/// A tone of 440 Hz.
pub fn sing(samples: &Samples) -> Result<()> {
    let started = Instant::now();
    for number in 0.. {
        let first = number * PACKET;
        let tone = (first..first + PACKET).map(|index| {
            let time = index as f64 / f64::from(RATE);
            [(time * 440.0 * std::f64::consts::TAU).sin() as f32 * 0.5; 2]
        });
        if !samples.send(tone.collect()) {
            break;
        }
        let next = Duration::from_millis(20) * number as u32;
        std::thread::sleep(next.saturating_sub(started.elapsed()));
    }
    Ok(())
}

/// Nothing to see. It says that it shows every message, and makes it look as if someone there answers each new one with
/// the same text, with "remote" and the name of the viewer in front. After "close", they close it.
pub fn chat_window(start: Start) -> Window {
    let (ours, theirs) = tokio::io::duplex(64 * 1024);
    let (mut input, mut output) = tokio::io::split(theirs);
    tokio::spawn(async move {
        let mut start: Start = read_msg(&mut input, START_LIMIT).await?;
        write_msg(&mut output, &FromWindow::Ready).await?;
        let mut newest = start.history.pop();
        for message in start.history {
            write_msg(&mut output, &FromWindow::Shown(message.id)).await?;
        }
        loop {
            if let Some(message) = newest.take().filter(|message| !message.own) {
                write_msg(&mut output, &FromWindow::Shown(message.id)).await?;
                if message.text.as_str() == "close" {
                    return anyhow::Ok(());
                }
                let answer = format!("remote {} {}", start.viewer, message.text.as_str());
                write_msg(&mut output, &FromWindow::Wrote(ChatText::from(answer))).await?;
            }
            if let ToWindow::Show(message) = read_msg(&mut input, CONTROL_LIMIT).await? {
                newest = Some(message);
            }
        }
    });
    let (output, input) = tokio::io::split(ours);
    Window::new(start, input, output, ())
}

fn blend(frame: &mut Frame, canvas: &Pixmap) {
    for (below, [r, g, b, a]) in
        frame.bgra.as_chunks_mut::<4>().0.iter_mut().zip(canvas.data().as_chunks::<4>().0)
    {
        for (below, above) in below.iter_mut().zip([b, g, r]) {
            *below = above + (u16::from(*below) * u16::from(255 - a) / 255) as u8;
        }
    }
}

fn square(width: usize, step: usize) -> usize {
    (step * 8) % (width - 100)
}

fn draw(width: usize, height: usize, step: usize) -> Frame {
    const BARS: [[u8; 4]; 4] = [[0, 0, 200, 255], [0, 200, 0, 255], [200, 0, 0, 255], [40, 40, 40, 255]];
    let left = square(width, step);
    let mut bgra = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        for x in 0..width {
            let in_square = (left..left + 100).contains(&x) && (310..410).contains(&y);
            bgra.extend(if in_square { [255; 4] } else { BARS[x * BARS.len() / width] });
        }
    }
    Frame { screen: 0, width, height, bgra }
}
