//! The connection to the server.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use cleandesk_proto::net::{connect, read_live, server_address, spawn_writer};
use cleandesk_proto::{
    CONTROL_LIMIT, DIRECTORY_VERSION, Hello, Login, LoginReply, ServerToViewer, VIDEO_LIMIT, ViewerToServer,
    read_msg, write_msg,
};
use tokio::sync::mpsc;

use crate::{Settings, Wake};

#[derive(Debug)]
pub enum Event {
    Connected {
        admin: bool,
    },
    Message(ServerToViewer),
    /// Retrying by itself.
    Disconnected(String),
    /// The settings are wrong, so retrying will not help.
    Refused(String),
}

/// Stays connected until dropped.
pub struct Directory {
    pub events: mpsc::UnboundedReceiver<Event>,
    requests: mpsc::UnboundedSender<ViewerToServer>,
}

impl Directory {
    pub fn connect(settings: Settings, wake: Wake) -> Self {
        let (events_tx, events) = mpsc::unbounded_channel();
        let (requests, mut requests_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let emit = |event| {
                let _ = events_tx.send(event);
                wake();
            };
            loop {
                match run(&settings, &emit, &mut requests_rx).await {
                    Ok(()) => return,
                    Err(e) if e.is::<Refused>() => return emit(Event::Refused(e.to_string())),
                    Err(e) => emit(Event::Disconnected(format!("{e:#}"))),
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
                // Requests made while offline are stale by the time we are back.
                while requests_rx.try_recv().is_ok() {}
                if requests_rx.is_closed() {
                    return;
                }
            }
        });
        Self { events, requests }
    }

    pub fn send(&self, request: ViewerToServer) {
        let _ = self.requests.send(request);
    }
}

#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// Returns `Ok` when the owner has dropped the [`Directory`].
async fn run(
    settings: &Settings,
    emit: &impl Fn(Event),
    requests: &mut mpsc::UnboundedReceiver<ViewerToServer>,
) -> Result<()> {
    let (mut reader, mut writer) = connect(&server_address(&settings.server)).await?.into_split();
    let exchange = async {
        write_msg(&mut writer, &Hello { version: DIRECTORY_VERSION }).await?;
        let hello: Hello = read_msg(&mut reader, CONTROL_LIMIT).await?;
        if let Some(reason) = hello.mismatch(DIRECTORY_VERSION) {
            bail!(Refused(reason));
        }
        write_msg(&mut writer, &Login::Viewer { token: settings.token.clone() }).await?;
        read_msg::<LoginReply>(&mut reader, CONTROL_LIMIT).await
    };
    let reply = tokio::time::timeout(Duration::from_secs(10), exchange)
        .await
        .context("the server did not answer")??;
    match reply {
        LoginReply::Viewer { admin, .. } => emit(Event::Connected { admin }),
        LoginReply::Refused(reason) => bail!(Refused(reason)),
        other => bail!("unexpected reply from the server: {other:?}"),
    }

    let (tx, rx) = mpsc::channel(16);
    spawn_writer(writer, rx, ViewerToServer::Ping);
    let read_loop = async {
        loop {
            match read_live(&mut reader, VIDEO_LIMIT).await? {
                ServerToViewer::Ping => {}
                msg => emit(Event::Message(msg)),
            }
        }
    };
    let forward = async {
        while let Some(request) = requests.recv().await {
            tx.send(request).await.context("connection closed")?;
        }
        Ok(())
    };
    tokio::select! {
        result = read_loop => result,
        result = forward => result,
    }
}
