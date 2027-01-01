use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use cleandesk_audio::{Kind, Outgoing, PACKET, RATE, Sample, Send};
use cleandesk_proto::{
    CONTROL_LIMIT, ChatText, Cursor, InputEvent, Lockable, Microphone, Screen, SoundMsg, read_msg, write_msg,
};
use tiny_skia::Pixmap;
use tokio::sync::{mpsc, oneshot};

use super::input_lock::{EscHold, Locker, Over, Report};
use super::marks::{self, Area, Place, Surface};
use super::sound::Samples;
use super::{Clipboard, Desktop, Frame, InputLock, Question, Screens, ScreensBackend};
use crate::chat::window::{FromWindow, START_LIMIT, Start, ToWindow, Window};
use crate::video::frame_channel;
use crate::{call, lock};

const SIZES: [(usize, usize); 2] = [(1280, 720), (800, 600)];
const CURSORS: [Cursor; 2] = [Cursor::ResizeHorizontal, Cursor::Text];

/// Two screens that show colour bars with a moving white square, and a pointer that follows it and has
/// another shape on each. Input goes to `observer`. Marks become part of the picture. Setting the clipboard makes it look as if someone there
/// then copied the same text with "remote" and a number in front.
pub fn open(observer: mpsc::UnboundedSender<InputEvent>, keyboard: OwnKeyboard, phone: OwnPhone) -> Desktop {
    let (frame_tx, frames) = frame_channel();
    let (input, mut input_rx) = mpsc::channel(64);
    let (screens_side, screens) = Screens::new(None);
    let screen = |(width, height)| Screen { width: width as u32, height: height as u32 };
    screens.report((0..).zip(SIZES.map(screen)).collect());
    let layers = Layers::default();
    let marks = Box::new({
        let (screens, layers, number) = (screens.clone(), layers.clone(), AtomicU64::new(0));
        move |who: &str| {
            let (screens, layers) = (screens.clone(), layers.clone());
            let number = number.fetch_add(1, Ordering::Relaxed);
            marks::start(who.to_owned(), move || Ok(Layer { number, screens, layers }))
        }
    });
    // On its own thread, like on a real desktop. Drawing can take longer than the time between two pictures, and
    // sessions would have to wait for that.
    std::thread::spawn(move || {
        let mut step = 0;
        while !frame_tx.is_closed() {
            let screen = screens.shown().unwrap_or(0);
            let (width, height) = SIZES[screen as usize];
            let mut frame = draw(width, height, step);
            // Those of another screen are about to go.
            let fits = |layer: &&Pixmap| (layer.width(), layer.height()) == (width as u32, height as u32);
            for layer in lock(&layers).values().filter(fits) {
                blend(&mut frame, layer);
            }
            screens.publish(&frame_tx, screen, frame);
            let pointer = (square(width, step) as f64, 300.0);
            screens.report_pointer(screen, Some(pointer), (width as f64, height as f64));
            screens.report_cursor(CURSORS[screen as usize]);
            step += 1;
            std::thread::sleep(Duration::from_millis(33));
        }
    });
    tokio::spawn(async move {
        while let Some(event) = input_rx.recv().await {
            phone.touch(event);
            let _ = observer.send(event);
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

/// What is on top of the screen, by the number of the layer.
type Layers = Arc<Mutex<BTreeMap<u64, Pixmap>>>;

/// Stands for a window with marks.
struct Layer {
    number: u64,
    screens: ScreensBackend,
    layers: Layers,
}

impl Surface for Layer {
    fn prepare(&mut self) -> Option<Place> {
        let screen = self.screens.shown()?;
        let (width, height) = SIZES[screen as usize];
        Some(Place {
            screen: (screen as i32, 0),
            window: 0,
            width: width as u32,
            height: height as u32,
            scale: 1.0,
        })
    }

    fn present(&mut self, canvas: &Pixmap, _: Area) {
        lock(&self.layers).insert(self.number, canvas.clone());
    }

    fn poll(&mut self, _: &Pixmap) {}

    fn hide(&mut self) {
        lock(&self.layers).remove(&self.number);
    }
}

/// Pretends to be the computer's own keyboard, which can be locked.
#[derive(Clone, Default)]
pub struct OwnKeyboard {
    esc: Arc<AtomicBool>,
    locked: Arc<AtomicBool>,
    stuck: Arc<AtomicBool>,
    /// Of its own, because tests have several computers at once.
    unlocked: Arc<Mutex<Option<Instant>>>,
}

impl OwnKeyboard {
    /// As someone at the computer would.
    pub fn press_esc(&self, is_down: bool) {
        self.esc.store(is_down, Ordering::Relaxed);
    }

    /// Nothing unlocks it until this is over.
    pub fn get_stuck(&self, is_stuck: bool) {
        self.stuck.store(is_stuck, Ordering::Relaxed);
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
        while self.stuck.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(5));
        }
        self.locked.store(false, Ordering::Relaxed);
        if esc.is_done(Instant::now()) {
            report.unlocked_here();
        }
        Ok(())
    }

    fn unlocked(&self) -> &Mutex<Option<Instant>> {
        &self.unlocked
    }
}

/// Pretends to be whoever is at the computer when it is about calls, and the window for them.
#[derive(Clone, Default)]
pub struct OwnPhone(Arc<Mutex<Phone>>);

#[derive(Default)]
struct Phone {
    question: Option<oneshot::Sender<bool>>,
    /// Counts them.
    questions: usize,
    /// The viewer has answered one.
    is_fooled: bool,
    is_recording: bool,
    pressed: VecDeque<Button>,
}

/// In the window for a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    TurnOff,
    TurnOn,
    HangUp,
}

impl OwnPhone {
    /// Whether a question about the microphone is open now, and how many there were so far.
    pub fn questions(&self) -> (bool, usize) {
        let phone = lock(&self.0);
        (phone.question.as_ref().is_some_and(|question| !question.is_closed()), phone.questions)
    }

    pub fn answer(&self, yes: bool) {
        if let Some(question) = lock(&self.0).question.take() {
            let _ = question.send(yes);
        }
    }

    /// Whether the viewer has ever got to answer a question.
    pub fn is_fooled(&self) -> bool {
        lock(&self.0).is_fooled
    }

    pub fn is_recording(&self) -> bool {
        lock(&self.0).is_recording
    }

    /// Anybody can do that, also the viewer.
    pub fn press(&self, button: Button) {
        lock(&self.0).pressed.push_back(button);
    }

    pub(super) async fn ask(&self, _: Question) -> bool {
        let (sender, answer) = oneshot::channel();
        {
            let mut phone = lock(&self.0);
            (phone.question, phone.questions) = (Some(sender), phone.questions + 1);
        }
        answer.await.unwrap_or(false)
    }

    /// The viewer always hits the button for yes.
    fn touch(&self, event: InputEvent) {
        let is_press = matches!(
            event,
            InputEvent::Key { pressed: true, .. } | InputEvent::PointerButton { pressed: true, .. }
        );
        if is_press && self.questions().0 {
            lock(&self.0).is_fooled = true;
            self.answer(true);
        }
    }

    fn record(&self, on: bool) {
        lock(&self.0).is_recording = on;
    }
}

/// Its microphone hears a tone. It never opens a real one, or a window.
pub fn call_window(_: call::window::Start, phone: OwnPhone) -> call::window::Window {
    use call::window::{FromWindow, START_LIMIT, Start, ToWindow};

    let (ours, theirs) = tokio::io::duplex(64 * 1024);
    let (mut input, mut output) = tokio::io::split(theirs);
    let (heard_tx, mut heard) = mpsc::channel(64);
    tokio::spawn(async move {
        let _: Start = read_msg(&mut input, START_LIMIT).await?;
        while let Ok(msg) = read_msg::<ToWindow>(&mut input, CONTROL_LIMIT).await {
            heard_tx.send(msg).await?;
        }
        anyhow::Ok(())
    });
    tokio::spawn(async move {
        let work = async {
            lock(&phone.0).pressed.clear();
            write_msg(&mut output, &FromWindow::Shown).await?;
            let mut outgoing = Outgoing::new(Kind::Voice)?;
            let mut ticks = tokio::time::interval(Duration::from_millis(20));
            loop {
                tokio::select! {
                    msg = heard.recv() => match msg {
                        Some(ToWindow::Connected | ToWindow::TurnOn) => {
                            phone.record(true);
                            write_msg(&mut output, &FromWindow::Microphone(Microphone::On)).await?;
                        }
                        Some(ToWindow::Sound(SoundMsg::Packet(_))) => {
                            write_msg(&mut output, &FromWindow::Sound(SoundMsg::Ack)).await?;
                        }
                        Some(ToWindow::Sound(SoundMsg::Ack)) => outgoing.confirmed(),
                        Some(_) => {}
                        None => return anyhow::Ok(()),
                    },
                    _ = ticks.tick() => {
                        let button = lock(&phone.0).pressed.pop_front();
                        match button {
                            Some(Button::TurnOff) => {
                                phone.record(false);
                                write_msg(&mut output, &FromWindow::Microphone(Microphone::Muted)).await?;
                            }
                            Some(Button::TurnOn) => write_msg(&mut output, &FromWindow::TurnOn).await?,
                            Some(Button::HangUp) => {
                                return write_msg(&mut output, &FromWindow::HangUp).await;
                            }
                            None => {}
                        }
                        if phone.is_recording() {
                            let mut packets = Vec::new();
                            outgoing.add(&tone(0), |send| packets.push(send))?;
                            for packet in packets {
                                let msg = match packet {
                                    Send::Packet(packet) => SoundMsg::Packet(packet),
                                    Send::Quiet => SoundMsg::Quiet,
                                };
                                write_msg(&mut output, &FromWindow::Sound(msg)).await?;
                            }
                        }
                    }
                }
            }
        };
        let _ = work.await;
        // As with the real one, which ends as a process.
        phone.record(false);
    });
    let (output, input) = tokio::io::split(ours);
    call::window::Window::new(Start { viewer: String::new() }, input, output, ())
}

/// A packet of 440 Hz.
fn tone(number: usize) -> Vec<Sample> {
    let first = number * PACKET;
    let sample = |index| {
        let time = index as f64 / f64::from(RATE);
        [(time * 440.0 * std::f64::consts::TAU).sin() as f32 * 0.5; 2]
    };
    (first..first + PACKET).map(sample).collect()
}

/// A tone of 440 Hz.
pub fn sing(samples: &Samples) -> Result<()> {
    let started = Instant::now();
    for number in 0.. {
        if !samples.send(tone(number)) {
            break;
        }
        let next = Duration::from_millis(20) * number as u32;
        std::thread::sleep(next.saturating_sub(started.elapsed()));
    }
    Ok(())
}

/// Nothing to see. It says that it shows every message, and makes it look as if someone there answers each new one with
/// the same text, with "remote" and the name of who wrote it in front. After "close", they close it, and "quiet" gets no
/// answer.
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
                if message.text.as_str() != "quiet" {
                    let by = message.by.map(|person| person.name).unwrap_or_default();
                    let answer = format!("remote {by} {}", message.text.as_str());
                    write_msg(&mut output, &FromWindow::Wrote(ChatText::from(answer))).await?;
                }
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

#[cfg(test)]
mod tests {
    use cleandesk_proto::{Mark, MarkColor, Shape};

    use super::*;
    use crate::desktop::Marks;

    #[tokio::test]
    async fn whoever_leaves_only_takes_their_own_marks_along() {
        let mut desktop = open(mpsc::unbounded_channel().0, OwnKeyboard::default(), OwnPhone::default());
        let (anna, ben) = ((desktop.marks)("Anna"), (desktop.marks)("Ben"));
        let position = |x: u32, y: u32| ((x * 65535 / 1279) as u16, (y * 65535 / 719) as u16);
        // Where no square moves by.
        let draw = |marks: &Marks, y| {
            let (color, at) = (MarkColor::Blue, position(400, y));
            marks.send(Mark::Start { shape: Shape::Line, color, fades: false, at });
            marks.send(Mark::Extend(vec![position(560, y)]));
        };
        draw(&anna, 600);
        draw(&ben, 200);
        let mut shows = async |expected: [bool; 2]| {
            let wait = desktop.frames.wait_for(|frame| {
                let is_blue = |y: usize| {
                    frame.as_ref().is_some_and(|frame| {
                        let pixel = &frame.bgra[(y * 1280 + 480) * 4..][..3];
                        pixel[0] > 180 && pixel[1] > 100
                    })
                };
                [600, 200].map(is_blue) == expected
            });
            let found = tokio::time::timeout(Duration::from_secs(20), wait).await;
            assert!(found.is_ok(), "never {expected:?}");
        };
        shows([true, true]).await;
        // Each only removes their own.
        ben.send(Mark::Clear);
        shows([true, false]).await;
        draw(&ben, 200);
        shows([true, true]).await;
        drop(anna);
        shows([false, true]).await;
    }
}
