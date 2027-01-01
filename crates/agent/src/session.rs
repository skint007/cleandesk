use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use cleandesk_proto::net::{Halves, Place, read_live, spawn_writer};
use cleandesk_proto::{AgentToViewer, CallRequest, CallState, SESSION_LIMIT, ViewerToAgent, write_msg};
use tokio::sync::{mpsc, watch};
use tracing::info;

use crate::call::{self, Call};
use crate::control::{ANOTHER_CALL, CALL, Right};
use crate::desktop::{Answer, Caller};
use crate::door::Connected;
use crate::flow::Flow;
use crate::shared::Action;
use crate::{Active, Agent, Offer, lock, sound, video};

/// Includes the time for someone to answer the operating system's own permission dialog.
const OPEN_TIMEOUT: Duration = Duration::from_secs(60);
const POINTER_INTERVAL: Duration = Duration::from_millis(33);
const CLOSED: &str = "someone at the computer has quit CleanDesk";
const AGAIN: &str = "you have connected again, and there is no room for both";
/// How long a session can take to end, for somebody who waits for its place.
const MAKE_ROOM: Duration = Duration::from_secs(5);
const STOPPED: &str = "screen sharing was stopped at the computer";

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
            agent.files.serve(&key, request, reader, writer, place, &agent.desktop).await;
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

    let reason = match Spot::take(agent, &offer).await {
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
    active: &mut Spot<'_>,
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
            // Looked up when it is their turn.
            let question = async { agent.backend.ask(caller, &agent.connected()).await };
            match agent.desktop.ask(question).await? {
                Answer::No => bail!("the request was declined or nobody answered"),
                Answer::Once => {}
                Answer::Always => agent.door.always_allow(&offer.person, &offer.viewer),
            }
        }
        tokio::time::timeout(OPEN_TIMEOUT, agent.desktop.join(agent.backend.open(), active.number, caller))
            .await
            .context("nobody approved screen sharing at the computer")?
    };
    let mut seat = tokio::select! {
        seat = prepare => seat?,
        () = disconnected(incoming) => return Ok("the viewer left"),
        () = agent.door.closed() => return Ok(CLOSED),
        why = has_to_end(agent, active.number) => return Ok(why),
    };
    let mut open_call = agent.call.subscribe();
    let number = active.number;
    active.show(caller);
    agent.show_connected().await;
    // Someone may have changed their mind in the meantime. Nothing may wait between this and the start.
    if !asked && asks() {
        bail!("this computer has to ask first now; try again");
    }
    seat.enter(offer.person.clone(), offer.takes_over);
    let (files, allowed) = agent.files.allow(number);
    let participant = seat.participant().context("the session is over")?;
    let mut chat = agent.chat.join(&agent.backend, agent.desktop.follow(), participant);
    let mut call = Call::new(agent.lines.clone(), agent.backend.clone(), caller.clone());
    // While whoever is there is asked about the call, and whether there is one or one is about to be.
    let (mut asking, mut is_calling) = (None, false);
    tx.send(AgentToViewer::Started { files }).await?;

    let mut pointer = seat.pointer();
    let mut next_pointer = tokio::time::Instant::now();
    let mut cursor = seat.cursor();
    let mut next_cursor = next_pointer;

    let flow = Arc::new(Flow::new());
    let mut encoder = video::spawn(seat.frames(), flow.clone(), tx.clone());
    let work = async {
        loop {
            tokio::select! {
                msg = incoming.recv() => match msg {
                    Some(ViewerToAgent::Input(event)) => {
                        seat.control(Action::Input(event)).await;
                    }
                    Some(ViewerToAgent::Ack) => flow.acknowledged(),
                    Some(ViewerToAgent::ShareClipboard(share)) => {
                        seat.control(Action::ShareClipboard(share)).await;
                    }
                    Some(ViewerToAgent::Clipboard(text)) => seat.control(Action::Clipboard(text)).await,
                    Some(ViewerToAgent::SelectScreen(screen)) => {
                        seat.control(Action::SelectScreen(screen as usize)).await;
                    }
                    Some(ViewerToAgent::Mark(mark)) => seat.mark(mark),
                    Some(ViewerToAgent::Chat { id, text }) => {
                        if let Some(answer) = chat.show(id, text) {
                            let _ = tx.send(answer).await;
                        }
                    }
                    Some(ViewerToAgent::LockInput(lock)) => seat.control(Action::LockInput(lock)).await,
                    Some(ViewerToAgent::Call(request)) => match seat.may(Right::Call) {
                        Err(reason) if request == CallRequest::Start && !is_calling => {
                            let _ = tx.send(AgentToViewer::Call(CallState::Over(reason.into()))).await;
                        }
                        _ => call.request(request),
                    },
                    Some(ViewerToAgent::Control(wish)) => seat.wish(wish).await,
                    Some(
                        ViewerToAgent::Ping
                        | ViewerToAgent::Open { .. }
                        | ViewerToAgent::Files { .. }
                        | ViewerToAgent::Sound { .. }
                        | ViewerToAgent::Voice { .. },
                    ) => {}
                    None => break Ok("the viewer left"),
                },
                news = seat.news() => match news {
                    Some(news) => {
                        match news {
                            // The viewer forgets where the pointer was, because that was on the screen before.
                            AgentToViewer::Screens { .. } => pointer.mark_changed(),
                            // Whoever had control can be gone, or wait for a viewer that does not respond.
                            AgentToViewer::Everyone(_) => seat.clean_up().await,
                            _ => {}
                        }
                        let _ = tx.send(news).await;
                    }
                    None => break Ok(STOPPED),
                },
                news = chat.news() => {
                    let _ = tx.send(news).await;
                }
                news = call.news() => match news {
                    call::News::Tell(state) => {
                        is_calling = !matches!(state, CallState::Off | CallState::Over(_));
                        if !is_calling {
                            seat.calls(false);
                        }
                        let _ = tx.send(AgentToViewer::Call(state)).await;
                    }
                    // No call gets further without this, wherever it was started. So there is only one.
                    call::News::Ask(question) if !seat.calls(true) => {
                        call.cannot_ask(question, ANOTHER_CALL).await;
                    }
                    call::News::Ask(question) => {
                        let pause = agent.desktop.pause(CALL).await;
                        let is_free = pause.is_free;
                        asking = Some(pause);
                        if is_free {
                            call.ask(question, agent.desktop.turns.clone()).await;
                        } else {
                            call.cannot_ask(question, "its keyboard and mouse stay locked").await;
                        }
                    }
                    call::News::Answered => asking = None,
                },
                Ok(()) = open_call.changed() => {
                    // If somebody else has one, there is nothing to tell this viewer, who has not asked for it.
                    if *open_call.borrow_and_update() == number && !seat.others_call() {
                        call.open();
                    }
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
                // The encoder may be waiting for the viewer and not notice this.
                () = tx.closed() => break Ok("the viewer stopped receiving"),
                result = &mut encoder => break match result {
                    Ok(Err(e)) => Err(e),
                    _ => Ok(STOPPED),
                },
            }
        }
    };
    let reason = tokio::select! {
        biased;
        // On its own, because the work can be waiting for a viewer that does not respond.
        why = has_to_end(agent, number) => Ok(why),
        reason = work => reason,
    };
    // Nobody hears or copies anything from here on, also if the rest takes a moment.
    drop(chat);
    drop(call);
    drop(asking);
    drop(allowed);
    flow.close();
    // Nobody else can connect before this is done.
    seat.leave().await;
    reason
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

/// Waits until this session has to end. Returns why.
async fn has_to_end(agent: &Agent, number: u64) -> &'static str {
    let mut ended = agent.ended.subscribe();
    let is_over = ended.wait_for(|ended| ended.contains_key(&number)).await;
    is_over.ok().and_then(|ended| ended.get(&number).copied()).unwrap_or(CLOSED)
}

/// One of the places for those who are connected, until dropped.
struct Spot<'a> {
    agent: &'a Agent,
    /// Of the session.
    number: u64,
    /// While the tray shows it.
    shown: Option<Connected<'a>>,
}

/// Why there is no place.
enum Refused {
    Closed,
    /// All are taken. Has what to say about that, and the oldest session of the same person, if there is one.
    Full(String, Option<u64>),
}

impl<'a> Spot<'a> {
    /// Fails with the reason why this person cannot connect now.
    ///
    /// Somebody who has lost the connection can be back before the computer notices that. So if all places are taken,
    /// their own old session makes room, but never one of somebody else.
    async fn take(agent: &'a Agent, offer: &Offer) -> Result<Self, String> {
        let started = tokio::time::Instant::now();
        let mut leaving = None;
        loop {
            match Self::claim(agent, offer) {
                Ok(place) => return Ok(place),
                Err(Refused::Closed) => return Err(CLOSED.into()),
                Err(Refused::Full(why, own)) => {
                    let Some(own) = own.filter(|own| leaving.is_none_or(|leaving| leaving == *own)) else {
                        return Err(why);
                    };
                    if started.elapsed() > MAKE_ROOM {
                        return Err(why);
                    }
                    leaving = Some(own);
                    agent.end([own], AGAIN);
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn claim(agent: &'a Agent, offer: &Offer) -> Result<Self, Refused> {
        let mut active = lock(&agent.active);
        if agent.door.is_closed() {
            return Err(Refused::Closed);
        }
        if active.len() >= agent.backend.most_people() {
            let why = match &active[..] {
                [other] => format!("{} is already connected to this computer", other.viewer),
                all => format!(
                    "{} people are connected to this computer, and there is no room for more",
                    all.len()
                ),
            };
            let own = active.iter().find(|other| other.person == offer.person);
            return Err(Refused::Full(why, own.map(|own| own.number)));
        }
        let number = agent.next_session();
        active.push(Active { number, person: offer.person.clone(), viewer: offer.viewer.clone() });
        Ok(Self { agent, number, shown: None })
    }

    /// Shows in the tray that they are connected.
    fn show(&mut self, caller: &Caller) {
        self.shown = Some(self.agent.door.connected(caller.connected(self.number)));
    }
}

impl Drop for Spot<'_> {
    fn drop(&mut self) {
        let mut active = lock(&self.agent.active);
        // At the same time. Whoever sees in the tray that nobody is connected can connect right away.
        self.shown = None;
        active.retain(|other| other.number != self.number);
        self.agent.ended.send_if_modified(|ended| {
            ended.remove(&self.number);
            // Nobody waits for that.
            false
        });
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Instant;

    use cleandesk_proto::{Access, Secret};

    use super::*;
    use crate::desktop::Backend;
    use crate::door::Door;
    use crate::{Config, ENDED};

    fn agent(backend: Backend) -> Agent {
        let config = Config {
            server: String::new(),
            id: String::new(),
            key: Secret::generate(),
            ask_first: false,
            always_allowed: Vec::new(),
        };
        Agent::new(Arc::new(Door::new(config, PathBuf::new(), false)), backend)
    }

    fn offer(person: &str) -> Offer {
        Offer {
            ticket: Secret::generate(),
            person: person.into(),
            viewer: person.into(),
            access: Access::Unattended,
            takes_over: false,
            expires: Instant::now(),
        }
    }

    #[tokio::test]
    async fn only_ones_own_session_makes_room() {
        let agent = agent(Backend::Native);
        let take = |name: &'static str| {
            let agent = &agent;
            async move { Spot::take(agent, &offer(name)).await }
        };
        let mut places = Vec::new();
        for name in ["Anna", "Ben", "Ben", "Cleo"] {
            places.push(take(name).await.ok().unwrap());
        }
        assert!(take("Dora").await.err().unwrap().starts_with("4 people are connected"));
        assert!(lock(&agent.active).len() == 4 && agent.ended.borrow().is_empty());
        // Only one of them, the oldest.
        let (_, back) = tokio::join!(
            async {
                let why = has_to_end(&agent, places[1].number).await;
                assert!(why == AGAIN && agent.ended.borrow().len() == 1);
                places.remove(1);
            },
            take("Ben")
        );
        places.push(back.ok().unwrap());
        assert!(agent.ended.borrow().is_empty());
        let names = |agent: &Agent| -> Vec<_> {
            lock(&agent.active).iter().map(|active| active.viewer.clone()).collect()
        };
        assert_eq!(names(&agent), ["Anna", "Ben", "Cleo", "Ben"]);
        // It does not matter who leaves, and somebody who is gone cannot be ended any more.
        let gone = places.remove(2).number;
        agent.end([gone], ENDED);
        assert!(agent.ended.borrow().is_empty());
        places.push(take("Dora").await.ok().unwrap());
        assert_eq!(names(&agent), ["Anna", "Ben", "Ben", "Dora"]);
    }

    #[tokio::test]
    async fn the_note_names_all_who_are_connected() {
        let backend = Backend::TestPattern {
            people: 2,
            answer: Answer::No,
            input: mpsc::unbounded_channel().0,
            tray: mpsc::unbounded_channel().0,
            keyboard: Default::default(),
            phone: Default::default(),
        };
        let agent = agent(backend);
        let noted = async || {
            agent.show_connected().await;
            let note = agent.note.lock().await;
            assert_eq!(note.shown.is_some(), !note.people.is_empty());
            note.people.iter().map(|person| person.name.clone()).collect::<Vec<_>>()
        };
        let mut places = Vec::new();
        for name in ["Anna", "Ben"] {
            let mut place = Spot::claim(&agent, &offer(name)).ok().unwrap();
            place.show(&Caller::new(name, name));
            places.push(place);
        }
        assert_eq!(noted().await, ["Anna", "Ben"]);
        places.remove(0);
        assert_eq!(noted().await, ["Ben"]);
        places.remove(0);
        assert!(noted().await.is_empty());
    }

    #[test]
    fn whoever_sees_that_nobody_is_connected_can_connect() {
        let agent = agent(Backend::Native);
        let status = agent.door.status();
        let mut active = Spot::claim(&agent, &offer("Anna")).ok().unwrap();
        active.show(&Caller::new("Anna", "Anna"));
        std::thread::scope(|scope| {
            // Until this is free, nobody else can connect.
            let busy = lock(&agent.active);
            let ending = scope.spawn(|| drop(active));
            std::thread::sleep(Duration::from_millis(50));
            assert!(!status.borrow().connected.is_empty());
            drop(busy);
            ending.join().unwrap();
        });
        assert!(status.borrow().connected.is_empty() && lock(&agent.active).is_empty());
    }
}
