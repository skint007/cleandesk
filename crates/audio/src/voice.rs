use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::echo::Echo;
use crate::recording::{Recorder, Switch};
use crate::{Incoming, Kind, Outgoing, Player, RATE, Resampler, Sample, Send, Volume};

/// How many pieces of sound can wait. They only do if this computer is very busy.
const WAITING: usize = 256;
/// If nothing comes from the microphone for this long, it is off.
const PAUSE: Duration = Duration::from_millis(200);

/// What the other side of a call has to hear of.
#[derive(Debug)]
pub enum News {
    /// Sound from the microphone.
    Send(Send),
    /// The microphone was turned on and works, or why it does not. In that case it can still work later.
    Microphone(Result<()>),
    /// The voice of the other side cannot be played, so this is over.
    Failed(anyhow::Error),
}

/// One side of a call, until dropped: plays the voice of the other one and records from the microphone.
pub struct Voice {
    incoming: Arc<Mutex<Incoming>>,
    /// How many packets the other side has got that [`Outgoing`] has not heard of yet. Not in the queue with the rest,
    /// which leaves something out when it is full.
    confirmed: Arc<AtomicUsize>,
    switch: Switch,
    /// These are last, because both use the thread that the work goes to.
    _recorder: Recorder,
    _player: Player,
}

enum Work {
    Played(Vec<Sample>, u32),
    Recorded(Vec<f32>),
}

impl Voice {
    /// The microphone is off until `switch` says something else.
    pub fn start(
        volume: Volume,
        switch: Switch,
        tell: impl Fn(News) + Clone + std::marker::Send + 'static,
    ) -> Result<Self> {
        let incoming = Arc::new(Mutex::new(Incoming::new()?));
        let outgoing = Outgoing::new(Kind::Voice)?;
        let (work, todo) = sync_channel(WAITING);
        let confirmed = Arc::new(AtomicUsize::new(0));
        // On its own, because devices must not have to wait for it.
        std::thread::Builder::new().name("voice".into()).spawn({
            let (tell, switch, confirmed) = (tell.clone(), switch.clone(), confirmed.clone());
            move || run(&todo, outgoing, &confirmed, &switch, |send| tell(News::Send(send)))
        })?;
        let recorder = Recorder::start(
            switch.clone(),
            {
                let work = work.clone();
                move |samples| _ = work.try_send(Work::Recorded(samples))
            },
            {
                let tell = tell.clone();
                move |result| tell(News::Microphone(result))
            },
        )?;
        let listener: crate::playback::Listener = Arc::new({
            let work = work.clone();
            move |samples, rate| _ = work.try_send(Work::Played(samples.to_vec(), rate))
        });
        let failed = move |e| tell(News::Failed(e));
        let player = Player::start_with(incoming.clone(), volume, Some(listener), failed)?;
        Ok(Self { incoming, confirmed, switch, _recorder: recorder, _player: player })
    }

    /// Something that the other side has sent.
    pub fn packet(&self, packet: &[u8]) -> Result<()> {
        lock(&self.incoming).packet(packet)
    }

    /// Nothing follows from the other side for now.
    pub fn quiet(&self) {
        lock(&self.incoming).quiet();
    }

    /// The other side has got one more packet.
    pub fn confirmed(&self) {
        self.confirmed.fetch_add(1, Ordering::Relaxed);
    }
}

impl Drop for Voice {
    fn drop(&mut self) {
        // The recorder needs a moment to hear that this is over.
        self.switch.set(false);
    }
}

/// Until nobody has any work for it.
fn run(
    todo: &Receiver<Work>,
    mut outgoing: Outgoing,
    confirmed: &AtomicUsize,
    switch: &Switch,
    tell: impl Fn(Send),
) {
    let mut echo = Echo::new();
    let mut played = Resampler::default();
    let mut heard = Instant::now();
    loop {
        let work = match todo.recv_timeout(PAUSE) {
            Ok(work) => Some(work),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        (0..confirmed.swap(0, Ordering::Relaxed)).for_each(|_| outgoing.confirmed());
        // An error of the encoder leaves out a packet, which is what the other side has to live with anyway.
        let _ = match work {
            Some(Work::Played(samples, rate)) => {
                // Everything is mono from here on, as the microphone.
                played.add(samples.iter().map(|[left, right]| [(left + right) / 2.0; 2]));
                let step = f64::from(rate) / f64::from(RATE);
                let mono: Vec<_> = std::iter::from_fn(|| played.next(step)).map(|[value, _]| value).collect();
                echo.played(&mono);
                Ok(())
            }
            Some(Work::Recorded(samples)) => {
                heard = Instant::now();
                let clean: Vec<_> = echo.recorded(&samples).into_iter().map(|value| [value; 2]).collect();
                // What was recorded before it was turned off can still be waiting here.
                if switch.is_on() { outgoing.add(&clean, &tell) } else { Ok(()) }
            }
            None => Ok(()),
        };
        if heard.elapsed() > PAUSE && !outgoing.is_paused() {
            let _ = outgoing.pause(&tell);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}
