use std::collections::HashSet;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use cleandesk_proto::net::{Halves, Place, read_live, spawn_writer};
use cleandesk_proto::{
    AgentToViewer, CallState, InputEvent, Mark, MarkColor, MouseButton, SESSION_LIMIT, ViewerToAgent, keys,
    write_msg,
};
use tokio::sync::{mpsc, watch};
use tracing::info;

use crate::call::{self, Call};
use crate::chat::Chat;
use crate::desktop::{Answer, Caller};
use crate::door::Connected;
use crate::flow::Flow;
use crate::{Agent, Offer, lock, sound, video};

/// Includes the time for someone to answer the operating system's own permission dialog.
const OPEN_TIMEOUT: Duration = Duration::from_secs(60);
const POINTER_INTERVAL: Duration = Duration::from_millis(33);
/// Why the viewer cannot lock the keyboard and mouse there.
const CALL: &str = "whoever is there needs their keyboard and mouse to answer a call, or to end it";
const CLOSED: &str = "someone at the computer has quit CleanDesk";

/// Handles a connection from a viewer, up to its end.
pub(crate) async fn serve(
    agent: Arc<Agent>,
    first: ViewerToAgent,
    (mut reader, mut writer): Halves,
    place: Place<IpAddr>,
) -> Result<()> {
    let agent = &*agent;
    let (ticket, name) = match first {
        ViewerToAgent::Open { ticket, name } => (ticket, name),
        ViewerToAgent::Files { key, request } => {
            agent.files.serve(&key, request, reader, writer, place).await;
            return Ok(());
        }
        ViewerToAgent::Sound { key } => return sound::serve(agent, &key, (reader, writer), place).await,
        ViewerToAgent::Voice { key } => return call::serve(agent, &key, (reader, writer), place).await,
        _ => bail!("expected a ticket"),
    };
    let Some(offer) = agent.redeem(&ticket) else {
        return write_msg(&mut writer, &AgentToViewer::Ended("this ticket is not valid".into())).await;
    };
    drop(place);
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
        // The session ends now, also if the rest takes a moment.
        drop(incoming_tx);
        // Keep reading for a moment after the session is over. Closing a socket that has unread data
        // resets the connection, and the viewer would miss the reason it ended.
        let drain = async { while read_live::<ViewerToAgent>(&mut reader, SESSION_LIMIT).await.is_ok() {} };
        let _ = tokio::time::timeout(Duration::from_secs(5), drain).await;
    });

    let reason = match Active::claim(agent, &offer.viewer) {
        Err(reason) => reason,
        Ok(mut active) => {
            info!(viewer = offer.viewer, "session requested");
            let result = session(agent, &mut active, &offer, &caller, &tx, &mut incoming).await;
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
    active: &mut Active<'_>,
    offer: &Offer,
    caller: &Caller,
    tx: &mpsc::Sender<AgentToViewer>,
    incoming: &mut mpsc::Receiver<ViewerToAgent>,
) -> Result<&'static str> {
    // Looked up now, because someone here or an admin can have chosen something else after the offer came.
    let asks = || agent.door.asks(offer.access, &offer.person);
    let asked = asks();
    let prepare = async {
        if asked {
            tx.send(AgentToViewer::AwaitingApproval).await?;
            match agent.backend.ask(caller).await? {
                Answer::No => bail!("the request was declined or nobody answered"),
                Answer::Once => {}
                Answer::Always => agent.door.always_allow(&offer.person, &offer.viewer),
            }
        }
        tokio::time::timeout(OPEN_TIMEOUT, agent.backend.open(caller))
            .await
            .context("nobody approved screen sharing at the computer")?
    };
    let mut desktop = tokio::select! {
        desktop = prepare => desktop?,
        () = disconnected(incoming) => return Ok("the viewer left"),
        () = agent.door.closed() => return Ok(CLOSED),
    };
    let mut ended = agent.ended.subscribe();
    let (mut open_chat, mut open_call) = (agent.chat.subscribe(), agent.call.subscribe());
    let number = active.show(caller.who());
    let _notice = agent.backend.announce(caller).await;
    // Someone may have changed their mind in the meantime. Nothing may wait between this and the start.
    if !asked && asks() {
        bail!("this computer has to ask first now; try again");
    }
    let (files, allowed) = agent.files.allow();
    let mut chat = Chat::new(agent.backend.clone(), caller.who().to_owned());
    let mut call = Call::new(agent.lines.clone(), agent.backend.clone(), caller.clone());
    // Whoever is there is asked something that the viewer must not answer, and whether there is a call or one is about
    // to be.
    let (mut is_asking, mut is_calling) = (false, false);
    tx.send(AgentToViewer::Started { files }).await?;

    let mut pointer = desktop.screens.pointer.clone();
    let mut next_pointer = tokio::time::Instant::now();
    let mut cursor = desktop.screens.cursor.clone();
    let mut next_cursor = next_pointer;

    let flow = Arc::new(Flow::new());
    let mut encoder = video::spawn(desktop.frames, flow.clone(), tx.clone());
    let mut held = Held::default();
    let work = async {
        loop {
            tokio::select! {
                msg = incoming.recv() => match msg {
                    // Neither can it cover the question.
                    Some(ViewerToAgent::Input(_) | ViewerToAgent::Mark(_)) if is_asking => {}
                    Some(ViewerToAgent::Input(event)) => {
                        held.pass_on(event, &desktop.input).await;
                    }
                    Some(ViewerToAgent::Ack) => flow.acknowledged(),
                    Some(ViewerToAgent::ShareClipboard(share)) => {
                        desktop.clipboard.share(share);
                    }
                    Some(ViewerToAgent::Clipboard(text)) => desktop.clipboard.set(text),
                    Some(ViewerToAgent::SelectScreen(screen)) => {
                        // What is held belongs to the old screen.
                        held.pass_on(InputEvent::ReleaseAll, &desktop.input).await;
                        desktop.screens.select(screen as usize);
                    }
                    Some(ViewerToAgent::Mark(mark)) => desktop.marks.send(mark),
                    Some(ViewerToAgent::Chat { id, text }) => {
                        if let Some(answer) = chat.show(id, text) {
                            let _ = tx.send(answer).await;
                        }
                    }
                    Some(ViewerToAgent::LockInput(true)) if is_asking || is_calling => {
                        desktop.lock.refuse(CALL).await;
                    }
                    Some(ViewerToAgent::LockInput(lock)) => desktop.lock.set(lock),
                    Some(ViewerToAgent::Call(request)) => call.request(request),
                    Some(
                        ViewerToAgent::Ping
                        | ViewerToAgent::Open { .. }
                        | ViewerToAgent::Files { .. }
                        | ViewerToAgent::Sound { .. }
                        | ViewerToAgent::Voice { .. },
                    ) => {}
                    None => break Ok("the viewer left"),
                },
                text = desktop.clipboard.copied() => {
                    let _ = tx.send(AgentToViewer::Clipboard(text)).await;
                }
                news = chat.news() => {
                    let _ = tx.send(news).await;
                }
                Ok(()) = open_chat.changed() => {
                    if *open_chat.borrow_and_update() == number {
                        chat.open();
                    }
                }
                news = call.news() => match news {
                    call::News::Tell(state) => {
                        is_calling = !matches!(state, CallState::Off | CallState::Over(_));
                        let _ = tx.send(AgentToViewer::Call(state)).await;
                    }
                    call::News::Ask(question) => {
                        is_asking = true;
                        let_go(&mut held, &desktop.input).await;
                        desktop.marks.send(Mark::Pointer { at: None, color: MarkColor::default() });
                        desktop.marks.send(Mark::Clear);
                        let is_free = if desktop.lock.is_wanted() {
                            desktop.lock.refuse(CALL).await
                        } else {
                            desktop.lock.end().await
                        };
                        if is_free {
                            call.ask(question).await;
                        } else {
                            call.cannot_ask(question, "its keyboard and mouse stay locked").await;
                        }
                    }
                    call::News::Answered => is_asking = false,
                },
                Ok(()) = open_call.changed() => {
                    if *open_call.borrow_and_update() == number {
                        call.open();
                    }
                }
                (all, shown) = desktop.screens.changed() => {
                    let _ = tx.send(AgentToViewer::Screens { all, selected: shown as u32 }).await;
                    // The viewer forgets where the pointer was, because that was on the screen before.
                    pointer.mark_changed();
                }
                lock = desktop.lock.changed() => {
                    let _ = tx.send(AgentToViewer::Lock(lock)).await;
                }
                moved = next_change(&mut pointer, next_pointer) => {
                    next_pointer = tokio::time::Instant::now() + POINTER_INTERVAL;
                    match (moved, tx.try_reserve()) {
                        (Some(at), Ok(slot)) => slot.send(AgentToViewer::Pointer(at)),
                        // The connection is busy. Try again with the position it has by then.
                        (Some(_), Err(_)) => pointer.mark_changed(),
                        (None, _) => {}
                    }
                }
                changed = next_change(&mut cursor, next_cursor) => {
                    next_cursor = tokio::time::Instant::now() + POINTER_INTERVAL;
                    match (changed, tx.try_reserve()) {
                        (Some(shape), Ok(slot)) => slot.send(AgentToViewer::Cursor(shape)),
                        (Some(_), Err(_)) => cursor.mark_changed(),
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
    // Nobody hears or copies anything from here on, also if the rest takes a moment.
    drop(call);
    drop(allowed);
    // Before the rest, because whoever sits there needs their keyboard and mouse back. Nobody else can connect before
    // that either.
    desktop.lock.end().await;
    flow.close();
    // A click that is still waiting could answer the question about the next one, who can be the same.
    let_go(&mut held, &desktop.input).await;
    reason
}

/// Lets go of what the viewer holds, and waits until everything has happened that it did.
async fn let_go(held: &mut Held, input: &mpsc::Sender<InputEvent>) {
    held.pass_on(InputEvent::ReleaseAll, input).await;
    // Does nothing itself, but once it was taken, the one before is done. This ends, because a desktop that does not
    // respond to input ends too.
    let _ = input.send(InputEvent::ReleaseAll).await;
    let _ = input.reserve_many(input.max_capacity()).await;
}

/// Waits for a change, but not less than until `earliest`. Never returns `None` in practice: that
/// would mean that the desktop is gone, which ends the session elsewhere.
async fn next_change<T: Copy>(value: &mut watch::Receiver<T>, earliest: tokio::time::Instant) -> Option<T> {
    tokio::time::sleep_until(earliest).await;
    value.changed().await.ok()?;
    Some(*value.borrow_and_update())
}

async fn disconnected(incoming: &mut mpsc::Receiver<ViewerToAgent>) {
    while incoming.recv().await.is_some() {}
}

/// Marks the computer as in use until dropped.
struct Active<'a> {
    agent: &'a Agent,
    /// While the tray shows it.
    shown: Option<Connected<'a>>,
}

impl<'a> Active<'a> {
    /// Fails with the reason why nobody can connect now.
    fn claim(agent: &'a Agent, viewer: &str) -> Result<Self, String> {
        let mut active = lock(&agent.active);
        match &*active {
            Some(other) => Err(format!("{other} is already connected to this computer")),
            None if agent.door.is_closed() => Err(CLOSED.into()),
            None => {
                *active = Some(viewer.to_owned());
                Ok(Self { agent, shown: None })
            }
        }
    }

    /// Shows in the tray who is connected. Returns the number of the session.
    fn show(&mut self, name: &str) -> u64 {
        let (number, connected) = self.agent.show_connected(name);
        self.shown = Some(connected);
        number
    }
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        let mut active = lock(&self.agent.active);
        // At the same time. Whoever sees in the tray that nobody is connected can connect right away.
        self.shown = None;
        *active = None;
    }
}

/// Remembers what the viewer is holding down so nothing stays stuck when it disconnects.
#[derive(Default)]
struct Held {
    keys: HashSet<u16>,
    buttons: HashSet<MouseButton>,
}

impl Held {
    /// Gives an event from the viewer to the desktop. If this is dropped while the desktop is busy, what was not
    /// delivered counts as not done, so a key whose release was waiting is still held.
    async fn pass_on(&mut self, event: InputEvent, input: &mpsc::Sender<InputEvent>) {
        for event in self.allowed(event) {
            if input.send(event).await.is_err() {
                return;
            }
            self.delivered(event);
        }
    }

    /// Turns an event from the viewer into the events to inject.
    fn allowed(&self, event: InputEvent) -> Vec<InputEvent> {
        match event {
            InputEvent::Key { code, .. } if code == 0 || code > keys::MAX_KEY => vec![],
            // Something pressed before the viewer connected is not ours to release.
            InputEvent::Key { code, pressed: false } if !self.keys.contains(&code) => vec![],
            InputEvent::PointerButton { button, pressed: false } if !self.buttons.contains(&button) => {
                vec![]
            }
            InputEvent::Scroll { dx, dy } if !dx.is_finite() || !dy.is_finite() => vec![],
            InputEvent::Scroll { dx, dy } => {
                // Far more than one movement of a wheel, and safe to convert to any platform's units.
                vec![InputEvent::Scroll { dx: dx.clamp(-100.0, 100.0), dy: dy.clamp(-100.0, 100.0) }]
            }
            InputEvent::ReleaseAll => {
                let keys = self.keys.iter().map(|&code| InputEvent::Key { code, pressed: false });
                let buttons = self.buttons.iter();
                let buttons = buttons.map(|&button| InputEvent::PointerButton { button, pressed: false });
                keys.chain(buttons).collect()
            }
            _ => vec![event],
        }
    }

    fn delivered(&mut self, event: InputEvent) {
        match event {
            InputEvent::Key { code, pressed: true } => _ = self.keys.insert(code),
            InputEvent::Key { code, pressed: false } => _ = self.keys.remove(&code),
            InputEvent::PointerButton { button, pressed: true } => _ = self.buttons.insert(button),
            InputEvent::PointerButton { button, pressed: false } => _ = self.buttons.remove(&button),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use cleandesk_proto::Secret;

    use super::*;
    use crate::Config;
    use crate::desktop::Backend;
    use crate::door::Door;

    /// What the desktop gets for an event while it is not busy.
    fn pass_on(held: &mut Held, event: InputEvent) -> Vec<InputEvent> {
        let events = held.allowed(event);
        for event in &events {
            held.delivered(*event);
        }
        events
    }

    #[test]
    fn releases_only_what_is_held() {
        let key = |code, pressed| InputEvent::Key { code, pressed };
        let mut held = Held::default();
        assert_eq!(pass_on(&mut held, key(keys::A, true)), [key(keys::A, true)]);
        assert_eq!(pass_on(&mut held, key(keys::B, true)), [key(keys::B, true)]);
        assert_eq!(pass_on(&mut held, key(keys::B, false)), [key(keys::B, false)]);
        assert_eq!(pass_on(&mut held, key(keys::B, false)), []);
        assert_eq!(pass_on(&mut held, InputEvent::ReleaseAll), [key(keys::A, false)]);
        assert_eq!(pass_on(&mut held, InputEvent::ReleaseAll), []);
    }

    #[test]
    fn drops_invalid_input() {
        let held = Held::default();
        assert_eq!(held.allowed(InputEvent::Key { code: 0x110, pressed: true }), []);
        assert_eq!(held.allowed(InputEvent::Scroll { dx: f32::NAN, dy: 0.0 }), []);
        let limited = InputEvent::Scroll { dx: 0.0, dy: 100.0 };
        assert_eq!(held.allowed(InputEvent::Scroll { dx: 0.0, dy: f32::MAX }), [limited]);
    }

    #[test]
    fn whoever_sees_that_nobody_is_connected_can_connect() {
        let config = Config {
            server: String::new(),
            id: String::new(),
            key: Secret::generate(),
            ask_first: false,
            always_allowed: Vec::new(),
        };
        let agent = Agent::new(Arc::new(Door::new(config, PathBuf::new(), false)), Backend::Native);
        let status = agent.door.status();
        let mut active = Active::claim(&agent, "Anna").ok().unwrap();
        active.show("Anna");
        std::thread::scope(|scope| {
            // Until this is free, nobody else can connect.
            let busy = lock(&agent.active);
            let ending = scope.spawn(|| drop(active));
            std::thread::sleep(Duration::from_millis(50));
            assert!(status.borrow().connected.is_some());
            drop(busy);
            ending.join().unwrap();
        });
        assert!(status.borrow().connected.is_none() && Active::claim(&agent, "Ben").is_ok());
    }

    #[tokio::test]
    async fn nothing_stays_pressed_if_the_session_ends_while_the_desktop_is_busy() {
        let key = |pressed| InputEvent::Key { code: keys::A, pressed };
        let button = |pressed| InputEvent::PointerButton { button: MouseButton::Left, pressed };
        for [press, release] in [[key(true), key(false)], [button(true), button(false)]] {
            for waiting in [release, InputEvent::ReleaseAll] {
                let (input, mut desktop) = mpsc::channel(1);
                let mut held = Held::default();
                held.pass_on(press, &input).await;
                // The press still takes the only place.
                let wait = held.pass_on(waiting, &input);
                assert!(tokio::time::timeout(Duration::from_millis(10), wait).await.is_err());
                let taken = tokio::spawn(async move {
                    let mut taken = Vec::new();
                    while let Some(event) = desktop.recv().await {
                        taken.push(event);
                    }
                    taken
                });
                let_go(&mut held, &input).await;
                drop(input);
                assert_eq!(taken.await.unwrap(), [press, release, InputEvent::ReleaseAll]);
            }
        }
        // What never arrived is not ours to release.
        let (input, mut desktop) = mpsc::channel(1);
        input.try_send(InputEvent::ReleaseAll).unwrap();
        let mut held = Held::default();
        let wait = held.pass_on(key(true), &input);
        assert!(tokio::time::timeout(Duration::from_millis(10), wait).await.is_err());
        desktop.recv().await.unwrap();
        held.pass_on(InputEvent::ReleaseAll, &input).await;
        assert!(desktop.try_recv().is_err());
    }
}
