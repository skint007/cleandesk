//! The viewer's side of talking to whoever is at the other computer. The voices have their own connection. The microphone
//! is only on while there is one, which the user has to have asked for or accepted, see [`crate::session::Session::call`].

use std::convert::Infallible;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Context, Result, anyhow, bail};
use cleandesk_audio::{MAX_IN_FLIGHT, News, Send, Switch, Voice, Volume};
use cleandesk_proto::net::{self, read_live, spawn_writer};
use cleandesk_proto::{Microphone, SESSION_VERSION, SOUND_LIMIT, SoundMsg, ViewerToAgent, shortened};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

use crate::Wake;
use crate::sound::Source;

/// Enough for all that can be unconfirmed on both sides, and for the pauses.
const WAITING: usize = 4 * MAX_IN_FLIGHT;

const LOST: &str = "the connection for the voices was lost";

/// The connection for the voices, until dropped.
pub struct Line {
    pub say: mpsc::Sender<SoundMsg>,
    /// Ends when the other side does.
    pub heard: mpsc::Receiver<SoundMsg>,
}

impl Line {
    /// The other computer only takes it during a call. Then its microphone goes on.
    pub async fn open(source: &Source) -> Result<Self> {
        let first = ViewerToAgent::Voice { key: source.key.clone() };
        let (mut reader, writer) = net::open_another(&source.address, SESSION_VERSION, &first).await?;
        let (say, queue) = mpsc::channel(WAITING);
        spawn_writer(writer, queue, SoundMsg::Ping);
        let (heard_tx, heard) = mpsc::channel(WAITING);
        tokio::spawn(async move {
            // Would wait for the next message otherwise, although nobody listens any more.
            let work = async {
                while let Ok(msg) = read_live(&mut reader, SOUND_LIMIT).await {
                    if !matches!(msg, SoundMsg::Ping) && heard_tx.send(msg).await.is_err() {
                        return;
                    }
                }
            };
            tokio::select! {
                () = heard_tx.closed() => {}
                () = work => {}
            }
        });
        Ok(Self { say, heard })
    }
}

/// Talks until dropped, or until the other side ends it.
pub struct Call {
    switch: Switch,
    state: Arc<Mutex<State>>,
    tell: mpsc::UnboundedSender<ViewerToAgent>,
    task: AbortHandle,
}

#[derive(Default)]
struct State {
    microphone: Microphone,
    is_muted: bool,
    /// Why this is over.
    problem: Option<String>,
}

impl Call {
    /// Turns on the microphone. `tell` is for the session.
    pub(crate) fn start(
        source: Source,
        volume: Volume,
        tell: mpsc::UnboundedSender<ViewerToAgent>,
        wake: Wake,
    ) -> Self {
        let (switch, state) = (Switch::default(), Arc::new(Mutex::new(State::default())));
        let task = tokio::spawn({
            let (switch, state, tell) = (switch.clone(), state.clone(), tell.clone());
            async move {
                let Err(e) = talk(&source, volume, &switch, &state, &tell, &wake).await;
                switch.set(false);
                lock(&state).problem = Some(format!("{e:#}"));
                wake();
            }
        });
        Self { switch, state, tell, task: task.abort_handle() }
    }

    pub fn microphone(&self) -> Microphone {
        lock(&self.state).microphone.clone()
    }

    /// Turns the own microphone off, or on again.
    pub fn mute(&self, on: bool) {
        let mut state = lock(&self.state);
        if state.problem.is_some() {
            return;
        }
        self.switch.set(!on);
        state.is_muted = on;
        state.microphone = if on { Microphone::Muted } else { Microphone::Starting };
        say(&self.tell, &state.microphone);
    }

    /// Why the call cannot go on, if that is so.
    pub fn problem(&self) -> Option<String> {
        lock(&self.state).problem.clone()
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        self.switch.set(false);
        self.task.abort();
    }
}

fn say(tell: &mpsc::UnboundedSender<ViewerToAgent>, microphone: &Microphone) {
    let request = cleandesk_proto::CallRequest::Microphone(microphone.clone());
    let _ = tell.send(ViewerToAgent::Call(request));
}

async fn talk(
    source: &Source,
    volume: Volume,
    switch: &Switch,
    state: &Arc<Mutex<State>>,
    tell: &mpsc::UnboundedSender<ViewerToAgent>,
    wake: &Wake,
) -> Result<Infallible> {
    let mut line = Line::open(source).await?;
    let (failed_tx, mut failed) = mpsc::unbounded_channel();
    let news = {
        let (say_there, state, tell, wake) = (line.say.clone(), state.clone(), tell.clone(), wake.clone());
        move |news| match news {
            // There is room for everything, unless the other side is gone.
            News::Send(Send::Packet(packet)) => _ = say_there.try_send(SoundMsg::Packet(packet)),
            News::Send(Send::Quiet) => _ = say_there.try_send(SoundMsg::Quiet),
            News::Microphone(result) => {
                let mut state = lock(&state);
                // It can have been turned off since.
                if !state.is_muted {
                    state.microphone = match result {
                        Ok(()) => Microphone::On,
                        Err(e) => Microphone::Broken(format!("{e:#}")),
                    };
                    say(&tell, &state.microphone);
                    wake();
                }
            }
            News::Failed(e) => _ = failed_tx.send(e),
        }
    };
    let voice = Voice::start(volume, switch.clone(), news)?;
    {
        let state = lock(state);
        switch.set(!state.is_muted);
    }
    loop {
        let msg = tokio::select! {
            msg = line.heard.recv() => msg.context(LOST)?,
            // Also if that only shows when we send something.
            () = line.say.closed() => bail!(LOST),
            e = failed.recv() => {
                let e = e.unwrap_or_else(|| anyhow!("something went wrong in CleanDesk"));
                return Err(e.context("the other voice cannot be played on your side"));
            }
        };
        match msg {
            SoundMsg::Packet(packet) => {
                // One that is broken is left out. Not confirming it would count as a slow connection.
                let _ = voice.packet(&packet);
                let _ = line.say.try_send(SoundMsg::Ack);
            }
            SoundMsg::Quiet => voice.quiet(),
            SoundMsg::Ack => voice.confirmed(),
            SoundMsg::Failed(reason) => bail!(shortened(reason)),
            SoundMsg::Ping => {}
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}
