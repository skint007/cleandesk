//! Plays what the other computer plays. It has its own connection, so that large pictures do not hold it up.

use std::convert::Infallible;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Result, anyhow, bail};
use cleandesk_audio::{Incoming, MAX_IN_FLIGHT, Player, Volume};
use cleandesk_proto::net::{self, read_live, spawn_writer};
use cleandesk_proto::{SESSION_VERSION, SOUND_LIMIT, Secret, SoundMsg, ViewerToAgent, shortened};
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;

use crate::Wake;

/// Where the sound of a session comes from, and the voice in a call.
#[derive(Clone)]
pub struct Source {
    pub(crate) address: String,
    pub(crate) key: Secret,
}

impl Source {
    /// `key` is from [`cleandesk_proto::AgentToViewer::Started`], or from [`cleandesk_proto::CallState::On`] for a voice.
    pub fn new(address: String, key: Secret) -> Self {
        Self { address, key }
    }

    /// Fills `incoming` until something goes wrong. The other computer captures sound for as long as this runs.
    pub async fn receive(&self, incoming: &Mutex<Incoming>) -> Result<Infallible> {
        let first = ViewerToAgent::Sound { key: self.key.clone() };
        let (mut reader, writer) = net::open_another(&self.address, SESSION_VERSION, &first).await?;
        let (tx, queue) = mpsc::channel(MAX_IN_FLIGHT);
        spawn_writer(writer, queue, SoundMsg::Ping);
        loop {
            match read_live(&mut reader, SOUND_LIMIT).await? {
                SoundMsg::Packet(packet) => {
                    lock(incoming).packet(&packet)?;
                    tx.send(SoundMsg::Ack).await?;
                }
                SoundMsg::Quiet => lock(incoming).quiet(),
                SoundMsg::Failed(reason) => bail!(shortened(reason)),
                SoundMsg::Ping | SoundMsg::Ack => {}
            }
        }
    }
}

/// Plays the sound of a session until dropped.
pub struct Sound {
    problem: Arc<Mutex<Option<String>>>,
    task: AbortHandle,
}

impl Sound {
    pub fn start(source: Source, volume: Volume, wake: Wake) -> Self {
        let problem = Arc::new(Mutex::new(None));
        let task = tokio::spawn({
            let problem = problem.clone();
            async move {
                let Err(e) = play(&source, volume).await;
                *lock(&problem) = Some(format!("{e:#}"));
                wake();
            }
        });
        Self { problem, task: task.abort_handle() }
    }

    /// Why there is no sound any more, if that is so.
    pub fn problem(&self) -> Option<String> {
        lock(&self.problem).clone()
    }
}

impl Drop for Sound {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn play(source: &Source, volume: Volume) -> Result<Infallible> {
    if net::is_this_computer(&source.address) {
        bail!("this is the computer that you are using, and it would hear itself");
    }
    let incoming = Arc::new(Mutex::new(Incoming::new()?));
    let (failed_tx, failed) = oneshot::channel();
    let _player = Player::start(incoming.clone(), volume, |e| _ = failed_tx.send(e))?;
    tokio::select! {
        result = source.receive(&incoming) => result,
        // Without a reason if its thread has crashed.
        failed = failed => {
            let e = failed.unwrap_or_else(|_| anyhow!("something went wrong in CleanDesk"));
            Err(e.context("it cannot be played on your side"))
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}
