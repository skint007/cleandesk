//! A connection to one computer: video in, input out.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use cleandesk_proto::net::{connect, read_live, spawn_writer};
use cleandesk_proto::{
    AgentToViewer, CONTROL_LIMIT, Hello, InputEvent, Secret, VIDEO_LIMIT, ViewerToAgent, read_msg, write_msg,
};
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;
use tokio::sync::mpsc;

use crate::Wake;

/// Agents send at most 3840. Graphics cards have a limit too, and going over it is fatal.
const MAX_SIDE: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Connecting,
    AwaitingApproval,
    Active,
    Ended(String),
}

pub struct Picture {
    pub size: [usize; 2],
    pub rgba: Vec<u8>,
}

struct Shared {
    phase: Phase,
    /// The newest picture that has not been taken yet.
    picture: Option<Picture>,
    frames: u64,
}

/// Disconnects when dropped.
pub struct Session {
    shared: Arc<Mutex<Shared>>,
    input: mpsc::UnboundedSender<InputEvent>,
    task: tokio::task::AbortHandle,
}

impl Session {
    pub fn open(address: String, ticket: Secret, wake: Wake) -> Self {
        let shared = Arc::new(Mutex::new(Shared { phase: Phase::Connecting, picture: None, frames: 0 }));
        let (input, input_rx) = mpsc::unbounded_channel();
        let task = tokio::spawn({
            let shared = shared.clone();
            async move {
                let reason = match run(&address, ticket, input_rx, &shared, &wake).await {
                    Ok(reason) => reason,
                    Err(e) => format!("{e:#}"),
                };
                lock(&shared).phase = Phase::Ended(reason);
                wake();
            }
        })
        .abort_handle();
        Self { shared, input, task }
    }

    pub fn phase(&self) -> Phase {
        lock(&self.shared).phase.clone()
    }

    pub fn take_picture(&self) -> Option<Picture> {
        lock(&self.shared).picture.take()
    }

    /// Total frames decoded so far.
    pub fn frames(&self) -> u64 {
        lock(&self.shared).frames
    }

    pub fn input(&self) -> &mpsc::UnboundedSender<InputEvent> {
        &self.input
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Returns the reason the agent gave for ending the session.
async fn run(
    address: &str,
    ticket: Secret,
    mut input: mpsc::UnboundedReceiver<InputEvent>,
    shared: &Arc<Mutex<Shared>>,
    wake: &Wake,
) -> Result<String> {
    let (mut reader, mut writer) = connect(address).await?.into_split();
    let exchange = async {
        write_msg(&mut writer, &Hello::current()).await?;
        let hello: Hello = read_msg(&mut reader, CONTROL_LIMIT).await?;
        if let Some(reason) = hello.mismatch() {
            bail!(reason);
        }
        write_msg(&mut writer, &ViewerToAgent::Open { ticket }).await
    };
    tokio::time::timeout(Duration::from_secs(10), exchange)
        .await
        .context("the computer did not answer")??;

    let (tx, rx) = mpsc::channel(256);
    spawn_writer(writer, rx, ViewerToAgent::Ping);
    let (video_tx, video_rx) = mpsc::channel(8);
    std::thread::spawn({
        let (shared, wake, tx) = (shared.clone(), wake.clone(), tx.clone());
        move || {
            if let Err(e) = decode(video_rx, &tx, &shared, &wake) {
                lock(&shared).phase = Phase::Ended(format!("could not decode the video: {e:#}"));
                wake();
            }
        }
    });

    let read_loop = async {
        loop {
            let phase = match read_live(&mut reader, VIDEO_LIMIT).await? {
                AgentToViewer::Ping => continue,
                AgentToViewer::Frame(data) => {
                    video_tx.send(data).await.context("the video decoder stopped")?;
                    continue;
                }
                AgentToViewer::AwaitingApproval => Phase::AwaitingApproval,
                AgentToViewer::Started => Phase::Active,
                AgentToViewer::Ended(reason) => return Ok(reason),
            };
            lock(shared).phase = phase;
            wake();
        }
    };
    let forward_input = async {
        while let Some(event) = input.recv().await {
            if tx.send(ViewerToAgent::Input(event)).await.is_err() {
                break;
            }
        }
        // The read loop reports why the connection ended.
        std::future::pending().await
    };
    tokio::select! {
        result = read_loop => result,
        result = forward_input => result,
    }
}

/// Runs until the connection closes.
fn decode(
    mut video: mpsc::Receiver<Vec<u8>>,
    tx: &mpsc::Sender<ViewerToAgent>,
    shared: &Mutex<Shared>,
    wake: &Wake,
) -> Result<()> {
    let mut decoder = Decoder::new()?;
    while let Some(data) = video.blocking_recv() {
        if let Some(yuv) = decoder.decode(&data)? {
            let (width, height) = yuv.dimensions();
            if width.max(height) > MAX_SIDE {
                bail!("the picture is too large ({width}x{height})");
            }
            let mut rgba = vec![0; width * height * 4];
            yuv.write_rgba8(&mut rgba);
            let mut shared = lock(shared);
            shared.picture = Some(Picture { size: [width, height], rgba });
            shared.frames += 1;
        }
        let _ = tx.blocking_send(ViewerToAgent::Ack);
        wake();
    }
    Ok(())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}
