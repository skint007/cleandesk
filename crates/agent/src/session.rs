use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use cleandesk_proto::net::{read_live, spawn_writer};
use cleandesk_proto::{
    Access, AgentToViewer, CONTROL_LIMIT, Hello, InputEvent, MouseButton, ViewerToAgent, keys, read_msg,
    write_msg,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::flow::Flow;
use crate::{Agent, Offer, lock, video};

/// Includes the time for someone to answer the operating system's own permission dialog.
const OPEN_TIMEOUT: Duration = Duration::from_secs(60);

pub(crate) async fn accept(agent: Arc<Agent>, listener: TcpListener) -> Result<()> {
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                warn!("accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let agent = agent.clone();
        tokio::spawn(async move {
            if let Err(e) = handle(&agent, stream).await {
                info!(%peer, "session connection ended: {e:#}");
            }
        });
    }
}

async fn handle(agent: &Agent, stream: TcpStream) -> Result<()> {
    stream.set_nodelay(true)?;
    let (mut reader, mut writer) = stream.into_split();
    let ticket = tokio::time::timeout(Duration::from_secs(10), async {
        write_msg(&mut writer, &Hello::current()).await?;
        let hello: Hello = read_msg(&mut reader, CONTROL_LIMIT).await?;
        if let Some(reason) = hello.mismatch() {
            bail!(reason);
        }
        match read_msg(&mut reader, CONTROL_LIMIT).await? {
            ViewerToAgent::Open { ticket } => Ok(ticket),
            _ => bail!("expected a ticket"),
        }
    })
    .await
    .context("no ticket within the time limit")??;

    let Some(offer) = agent.redeem(&ticket) else {
        return write_msg(&mut writer, &AgentToViewer::Ended("this ticket is not valid".into())).await;
    };

    let (tx, queue) = mpsc::channel(2);
    spawn_writer(writer, queue, AgentToViewer::Ping);
    let (incoming_tx, mut incoming) = mpsc::channel(256);
    tokio::spawn(async move {
        // Keeps reading after the session is over. Closing a socket that has unread data resets the
        // connection, and the viewer would miss the reason it ended.
        while let Ok(msg) = read_live::<ViewerToAgent>(&mut reader, CONTROL_LIMIT).await {
            let _ = incoming_tx.send(msg).await;
        }
    });

    let reason = match Active::claim(agent, &offer.viewer) {
        Err(other) => format!("{other} is already connected to this computer"),
        Ok(_active) => {
            info!(viewer = offer.viewer, "session requested");
            let result = session(agent, &offer, &tx, &mut incoming).await;
            info!(viewer = offer.viewer, "session over: {result:?}");
            match result {
                Ok(reason) => reason.to_owned(),
                Err(e) => format!("{e:#}"),
            }
        }
    };
    let _ = tx.send(AgentToViewer::Ended(reason)).await;
    Ok(())
}

/// Returns why the session ended.
async fn session(
    agent: &Agent,
    offer: &Offer,
    tx: &mpsc::Sender<AgentToViewer>,
    incoming: &mut mpsc::Receiver<ViewerToAgent>,
) -> Result<&'static str> {
    let prepare = async {
        if offer.access == Access::Ask {
            tx.send(AgentToViewer::AwaitingApproval).await?;
            if !agent.backend.ask(&offer.viewer).await? {
                bail!("the request was declined or nobody answered");
            }
        }
        tokio::time::timeout(OPEN_TIMEOUT, agent.backend.open())
            .await
            .context("nobody approved screen sharing at the computer")?
    };
    let desktop = tokio::select! {
        desktop = prepare => desktop?,
        () = disconnected(incoming) => return Ok("the viewer left"),
    };
    let _notice = agent.backend.announce(&offer.viewer).await;
    tx.send(AgentToViewer::Started).await?;

    let flow = Arc::new(Flow::new());
    let mut encoder = video::spawn(desktop.frames, flow.clone(), tx.clone());
    let mut held = Held::default();
    let reason = loop {
        tokio::select! {
            msg = incoming.recv() => match msg {
                Some(ViewerToAgent::Input(event)) => {
                    for event in held.track(event) {
                        if desktop.input.send(event).await.is_err() {
                            break;
                        }
                    }
                }
                Some(ViewerToAgent::Ack) => flow.acknowledged(),
                Some(ViewerToAgent::Ping | ViewerToAgent::Open { .. }) => {}
                None => break Ok("the viewer left"),
            },
            result = &mut encoder => break match result {
                Ok(Err(e)) => Err(e),
                _ => Ok("screen sharing was stopped at the computer"),
            },
        }
    };
    flow.close();
    for event in held.track(InputEvent::ReleaseAll) {
        let _ = desktop.input.send(event).await;
    }
    reason
}

async fn disconnected(incoming: &mut mpsc::Receiver<ViewerToAgent>) {
    while incoming.recv().await.is_some() {}
}

/// Marks the computer as in use until dropped.
struct Active<'a>(&'a Agent);

impl<'a> Active<'a> {
    /// Fails with the name of the viewer that is already connected.
    fn claim(agent: &'a Agent, viewer: &str) -> Result<Self, String> {
        let mut active = lock(&agent.active);
        match &*active {
            Some(other) => Err(other.clone()),
            None => {
                *active = Some(viewer.to_owned());
                Ok(Self(agent))
            }
        }
    }
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        *lock(&self.0.active) = None;
    }
}

/// Remembers what the viewer is holding down so nothing stays stuck when it disconnects.
#[derive(Default)]
struct Held {
    keys: HashSet<u16>,
    buttons: HashSet<MouseButton>,
}

impl Held {
    /// Turns an event from the viewer into the events to inject.
    fn track(&mut self, event: InputEvent) -> Vec<InputEvent> {
        match event {
            InputEvent::Key { code, .. } if code == 0 || code > keys::MAX_KEY => return vec![],
            InputEvent::Key { code, pressed: true } => _ = self.keys.insert(code),
            InputEvent::PointerButton { button, pressed: true } => _ = self.buttons.insert(button),
            // Something pressed before the viewer connected is not ours to release.
            InputEvent::Key { code, pressed: false } if !self.keys.remove(&code) => return vec![],
            InputEvent::PointerButton { button, pressed: false } if !self.buttons.remove(&button) => {
                return vec![];
            }
            InputEvent::Scroll { dx, dy } if !dx.is_finite() || !dy.is_finite() => return vec![],
            InputEvent::ReleaseAll => {
                let keys = self.keys.drain().map(|code| InputEvent::Key { code, pressed: false });
                let buttons =
                    self.buttons.drain().map(|button| InputEvent::PointerButton { button, pressed: false });
                return keys.chain(buttons).collect();
            }
            _ => {}
        }
        vec![event]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_only_what_is_held() {
        let key = |code, pressed| InputEvent::Key { code, pressed };
        let mut held = Held::default();
        assert_eq!(held.track(key(keys::A, true)), [key(keys::A, true)]);
        assert_eq!(held.track(key(keys::B, true)), [key(keys::B, true)]);
        assert_eq!(held.track(key(keys::B, false)), [key(keys::B, false)]);
        assert_eq!(held.track(key(keys::B, false)), []);
        assert_eq!(held.track(InputEvent::ReleaseAll), [key(keys::A, false)]);
        assert_eq!(held.track(InputEvent::ReleaseAll), []);
    }

    #[test]
    fn drops_invalid_input() {
        let mut held = Held::default();
        assert_eq!(held.track(InputEvent::Key { code: 0x110, pressed: true }), []);
        assert_eq!(held.track(InputEvent::Scroll { dx: f32::NAN, dy: 0.0 }), []);
    }
}
