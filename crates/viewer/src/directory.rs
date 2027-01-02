//! The connection to the server.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use cleandesk_proto::net::{self, VersionMismatch, read_live, server_address, spawn_writer};
use cleandesk_proto::{
    DIRECTORY_VERSION, Login, LoginReply, Secret, ServerToViewer, VIDEO_LIMIT, ViewerToServer, You,
};
use tokio::sync::mpsc;

use crate::{Settings, Wake, versions};

#[derive(Debug)]
pub enum Event {
    Connected(You),
    Message(ServerToViewer),
    /// Retrying by itself.
    Disconnected(String),
    /// The settings are wrong, so retrying will not help.
    Refused(String),
}

/// Exchanges an invite code for an access token.
pub async fn join(server: &str, code: Secret, name: String) -> Result<Secret> {
    let login = Login::Join { code, name };
    match net::ask(&server_address(server), DIRECTORY_VERSION, &login).await?.0 {
        LoginReply::Joined { token } => Ok(token),
        LoginReply::Refused(reason) => bail!(reason),
        other => bail!("unexpected reply from the server: {other:?}"),
    }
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
                    Err(e) if e.is::<VersionMismatch>() => {
                        let text = e.downcast().map_or_else(|e| e.to_string(), versions::about_server);
                        return emit(Event::Refused(text));
                    }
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
    let login = Login::Viewer { token: settings.token.clone() };
    let server = server_address(&settings.server);
    let (reply, (mut reader, writer)) = net::ask(&server, DIRECTORY_VERSION, &login).await?;
    match reply {
        LoginReply::Viewer(you) => emit(Event::Connected(you)),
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
