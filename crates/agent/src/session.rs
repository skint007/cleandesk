use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use cleandesk_proto::net::{Handshake, Handshakes, read_live, spawn_writer};
use cleandesk_proto::{
    Access, AgentToViewer, CLIPBOARD_LIMIT, CONTROL_LIMIT, Hello, InputEvent, MouseButton, SESSION_LIMIT,
    SESSION_VERSION, ViewerToAgent, keys, read_msg, write_msg,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use crate::desktop::Caller;
use crate::flow::Flow;
use crate::{Agent, Offer, lock, video};

/// Includes the time for someone to answer the operating system's own permission dialog.
const OPEN_TIMEOUT: Duration = Duration::from_secs(60);
const POINTER_INTERVAL: Duration = Duration::from_millis(33);

pub(crate) async fn accept(agent: Arc<Agent>, listener: TcpListener) -> Result<()> {
    let handshakes = Handshakes::default();
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                warn!("accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let Some(handshake) = handshakes.admit(peer.ip()) else { continue };
        let agent = agent.clone();
        tokio::spawn(async move {
            if let Err(e) = handle(&agent, stream, handshake).await {
                info!(%peer, "session connection ended: {e:#}");
            }
        });
    }
}

async fn handle(agent: &Agent, stream: TcpStream, handshake: Handshake) -> Result<()> {
    stream.set_nodelay(true)?;
    let (mut reader, mut writer) = stream.into_split();
    let first = tokio::time::timeout(Duration::from_secs(10), async {
        write_msg(&mut writer, &Hello { version: SESSION_VERSION }).await?;
        let hello: Hello = read_msg(&mut reader, CONTROL_LIMIT).await?;
        if let Some(reason) = hello.mismatch(SESSION_VERSION) {
            bail!(reason);
        }
        read_msg(&mut reader, CONTROL_LIMIT).await
    })
    .await
    .context("no ticket within the time limit")??;

    let (ticket, name) = match first {
        ViewerToAgent::Open { ticket, name } => (ticket, name),
        ViewerToAgent::Files { key, request } => {
            drop(handshake);
            agent.files.serve(&key, request, reader, writer).await;
            return Ok(());
        }
        _ => bail!("expected a ticket"),
    };
    let Some(offer) = agent.redeem(&ticket) else {
        return write_msg(&mut writer, &AgentToViewer::Ended("this ticket is not valid".into())).await;
    };

    drop(handshake);
    let caller = Caller::new(&name, &offer.viewer);

    let (tx, queue) = mpsc::channel(2);
    spawn_writer(writer, queue, AgentToViewer::Ping);
    let (incoming_tx, mut incoming) = mpsc::channel(256);
    tokio::spawn(async move {
        while let Ok(msg) = read_live::<ViewerToAgent>(&mut reader, SESSION_LIMIT).await {
            if incoming_tx.send(msg).await.is_err() {
                break;
            }
        }
        // Keep reading for a moment after the session is over. Closing a socket that has unread data
        // resets the connection, and the viewer would miss the reason it ended.
        let drain = async { while read_live::<ViewerToAgent>(&mut reader, SESSION_LIMIT).await.is_ok() {} };
        let _ = tokio::time::timeout(Duration::from_secs(5), drain).await;
    });

    let reason = match Active::claim(agent, &offer.viewer) {
        Err(other) => format!("{other} is already connected to this computer"),
        Ok(_active) => {
            info!(viewer = offer.viewer, "session requested");
            let result = session(agent, &offer, &caller, &tx, &mut incoming).await;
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
    caller: &Caller,
    tx: &mpsc::Sender<AgentToViewer>,
    incoming: &mut mpsc::Receiver<ViewerToAgent>,
) -> Result<&'static str> {
    let prepare = async {
        if offer.access == Access::Ask {
            tx.send(AgentToViewer::AwaitingApproval).await?;
            if !agent.backend.ask(caller).await? {
                bail!("the request was declined or nobody answered");
            }
        }
        tokio::time::timeout(OPEN_TIMEOUT, agent.backend.open(caller))
            .await
            .context("nobody approved screen sharing at the computer")?
    };
    let mut desktop = tokio::select! {
        desktop = prepare => desktop?,
        () = disconnected(incoming) => return Ok("the viewer left"),
    };
    // Someone may have changed their mind while it was opening.
    if offer.access == Access::Unattended && agent.asks_first() {
        bail!("someone at the computer now wants to be asked first");
    }
    let mut ended = agent.ended.subscribe();
    let (number, _connected) = agent.show_connected(caller.who());
    let _notice = agent.backend.announce(caller).await;
    let (files, _allowed) = agent.files.allow();
    tx.send(AgentToViewer::Started { files }).await?;

    let mut next_pointer = tokio::time::Instant::now();
    desktop.screens.all.mark_changed();

    let flow = Arc::new(Flow::new());
    let mut encoder = video::spawn(desktop.frames, flow.clone(), tx.clone());
    let mut held = Held::default();
    let work = async {
        loop {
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
                    Some(ViewerToAgent::ShareClipboard(share)) => {
                        desktop.clipboard.watch.send_replace(share);
                    }
                    Some(ViewerToAgent::Clipboard(text)) => {
                        if text.len() <= CLIPBOARD_LIMIT && *desktop.clipboard.watch.borrow() {
                            // Only the newest matters, so there is no point in waiting for a busy clipboard.
                            let _ = desktop.clipboard.set.try_send(text);
                        }
                    }
                    Some(ViewerToAgent::SelectScreen(screen)) => {
                        // What is held belongs to the old screen.
                        for event in held.track(InputEvent::ReleaseAll) {
                            let _ = desktop.input.send(event).await;
                        }
                        desktop.screens.selected.send_replace(screen as usize);
                        desktop.screens.all.mark_changed();
                    }
                    Some(ViewerToAgent::Mark(mark)) => desktop.marks.send(mark),
                    Some(ViewerToAgent::Ping | ViewerToAgent::Open { .. } | ViewerToAgent::Files { .. }) => {}
                    None => break Ok("the viewer left"),
                },
                Some(text) = desktop.clipboard.copied.recv() => {
                    if *desktop.clipboard.watch.borrow() {
                        let _ = tx.send(AgentToViewer::Clipboard(text)).await;
                    }
                }
                Ok(()) = desktop.screens.all.changed() => {
                    let all = desktop.screens.all.borrow_and_update().clone();
                    let selected = *desktop.screens.selected.borrow();
                    let selected = if selected < all.len() { selected as u32 } else { 0 };
                    let _ = tx.send(AgentToViewer::Screens { all, selected }).await;
                    // The viewer forgets where the pointer was, because that was on the screen before.
                    desktop.screens.pointer.mark_changed();
                }
                moved = pointer_moved(&mut desktop.screens.pointer, next_pointer) => {
                    next_pointer = tokio::time::Instant::now() + POINTER_INTERVAL;
                    match (moved, tx.try_reserve()) {
                        (Some(pointer), Ok(slot)) => slot.send(AgentToViewer::Pointer(pointer)),
                        // The connection is busy. Try again with the position it has by then.
                        (Some(_), Err(_)) => desktop.screens.pointer.mark_changed(),
                        (None, _) => {}
                    }
                }
                // The encoder may be waiting for the viewer and not notice either of these.
                () = tx.closed() => break Ok("the viewer stopped receiving"),
                () = desktop.input.closed() => break Ok("screen sharing was stopped at the computer"),
                result = &mut encoder => break match result {
                    Ok(Err(e)) => Err(e),
                    _ => Ok("screen sharing was stopped at the computer"),
                },
            }
        }
    };
    let reason = tokio::select! {
        biased;
        // On its own, because the work can be waiting for a viewer that does not respond.
        _ = ended.wait_for(|ended| *ended == number) => Ok("the session was ended at the computer"),
        reason = work => reason,
    };
    flow.close();
    for event in held.track(InputEvent::ReleaseAll) {
        let _ = desktop.input.send(event).await;
    }
    reason
}

type Pointer = Option<(u16, u16)>;

/// Waits for a movement, but not less than until `earliest`. Never returns `None` in practice: that
/// would mean that the desktop is gone, which ends the session elsewhere.
async fn pointer_moved(
    pointer: &mut watch::Receiver<Pointer>,
    earliest: tokio::time::Instant,
) -> Option<Pointer> {
    tokio::time::sleep_until(earliest).await;
    pointer.changed().await.ok()?;
    Some(*pointer.borrow_and_update())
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
            InputEvent::Scroll { dx, dy } => {
                // Far more than one movement of a wheel, and safe to convert to any platform's units.
                return vec![InputEvent::Scroll { dx: dx.clamp(-100.0, 100.0), dy: dy.clamp(-100.0, 100.0) }];
            }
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
        let limited = InputEvent::Scroll { dx: 0.0, dy: 100.0 };
        assert_eq!(held.track(InputEvent::Scroll { dx: 0.0, dy: f32::MAX }), [limited]);
    }
}
