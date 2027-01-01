//! The directory server. It tracks which computers exist and which are online, and introduces
//! viewers to agents. Screen and input traffic never passes through it.

mod db;
mod guesses;
mod updates;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use cleandesk_proto::net::{self, First, Halves, Limit, Place, read_live, spawn_writer};
use cleandesk_proto::{
    Access, Added, AgentToServer, CONTROL_LIMIT, DIRECTORY_VERSION, Device, DeviceId, Login, LoginReply,
    Person, PersonId, Secret, ServerInfo, ServerSetting, ServerSettings, ServerToAgent, ServerToViewer,
    ViewerToServer, You, write_msg,
};
use cleandesk_update::TOTAL_TIMEOUT;
use tokio::net::TcpListener;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use db::Joined;
pub use db::{Db, Viewer};
use guesses::Guesses;

const OFFER_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a change from the command line can take to reach connected viewers.
const RECHECK: Duration = Duration::from_secs(5);
const MAX_NAME_CHARS: usize = 64;
/// Connections that one viewer can have at the same time. One for each computer that they use would do.
const MAX_CONNECTIONS: usize = 16;
const CHOICE_INTERVAL: Duration = Duration::from_millis(200);

struct Server {
    db: Db,
    agents: Mutex<HashMap<DeviceId, OnlineAgent>>,
    /// Offers waiting for that device to confirm.
    offers: Mutex<HashMap<u64, (DeviceId, oneshot::Sender<()>)>>,
    next_id: AtomicU64,
    /// Ticks whenever the directory changes.
    changed: watch::Sender<()>,
    /// Held while someone's rights are looked up and used, and while a computer's settings are changed and it is
    /// told. Only to be locked in [`Self::blocking`], because that can take as long as the database does.
    order: Mutex<()>,
    /// Of each viewer, by name.
    connections: Limit<String>,
    guesses: Guesses,
    updates: PathBuf,
    address: SocketAddr,
    /// Unix seconds.
    started: i64,
}

/// Everything that a viewer is told without asking.
#[derive(Clone, PartialEq)]
struct View {
    you: You,
    directory: Vec<Device>,
    people: Vec<Person>,
    server: Option<ServerInfo>,
}

struct OnlineAgent {
    connection: u64,
    address: String,
    tx: mpsc::Sender<ServerToAgent>,
    access: watch::Sender<AccessNews>,
    /// Dropped with this entry, which ends the connection if the device was removed or replaced.
    _kick: oneshot::Sender<()>,
}

/// What a computer still has to be told about its access. Not in its queue, where there can be no room: this may not
/// get lost, and only the newest counts.
#[derive(Debug, Default)]
struct AccessNews {
    /// The answer to what was chosen there last. The computer waits for it, so it is said even if an admin has changed
    /// that again already. But not once something else was chosen there, which it could be taken for the answer to.
    answer: Option<Access>,
    /// What is set now, if that has changed since.
    now: Option<Access>,
}

impl AccessNews {
    fn next(&mut self) -> Option<Access> {
        self.answer.take().or_else(|| self.now.take())
    }

    /// Passes it on whenever the queue has room. Ends only when dropped.
    async fn pass_on(news: watch::Sender<Self>, queue: mpsc::Sender<ServerToAgent>) {
        let mut changed = news.subscribe();
        loop {
            // Cannot fail while we have a sender.
            let _ = changed.wait_for(|news| news.answer.is_some() || news.now.is_some()).await;
            let Ok(room) = queue.reserve().await else {
                // The connection is about to end. What the computer has said until then still counts.
                return std::future::pending().await;
            };
            // Only taken now, because it can have changed while we waited.
            news.send_modify(|news| {
                if let Some(access) = news.next() {
                    room.send(ServerToAgent::Access(access));
                }
            });
        }
    }
}

/// `updates` is the folder with newer versions of the programs, which does not have to exist.
pub async fn serve(listener: TcpListener, db: Db, updates: PathBuf) -> Result<()> {
    let server = Arc::new(Server::new(db, updates, listener.local_addr()?));
    let handle = move |first, halves, place| {
        let server = server.clone();
        async move {
            match first {
                First::Message(login) => server.handle(login, halves, place).await,
                // Keeps its place until it is done, because nobody has to show who they are here.
                First::Updates => {
                    let _place = place;
                    let offered = || server.blocking(|server| Ok(server.db.settings()?.offer_updates));
                    tokio::time::timeout(TOTAL_TIMEOUT, updates::serve(&server.updates, offered, halves))
                        .await
                        .context("the download took too long")?
                }
            }
        }
    };
    match net::listen_for_updates_too(listener, DIRECTORY_VERSION, handle).await {}
}

impl Server {
    fn new(db: Db, updates: PathBuf, address: SocketAddr) -> Self {
        Self {
            db,
            agents: Mutex::default(),
            offers: Mutex::default(),
            next_id: AtomicU64::new(1),
            changed: watch::Sender::new(()),
            order: Mutex::default(),
            connections: Limit::new(MAX_CONNECTIONS),
            guesses: Guesses::default(),
            updates,
            address,
            started: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs() as i64),
        }
    }

    /// Runs what uses the database on a thread that may wait, for the disk or for the command line. Once started, it
    /// runs to the end even if the result is dropped, so everything that belongs together has to be in `work`.
    async fn blocking<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Self) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let server = self.clone();
        tokio::task::spawn_blocking(move || work(&server)).await.context("the server has a problem")?
    }

    async fn handle(
        self: &Arc<Self>,
        login: Login,
        (reader, mut writer): Halves,
        place: Place<IpAddr>,
    ) -> Result<()> {
        match login {
            Login::Enroll { code, name, os, access } => {
                let reply = match clean_name(&name) {
                    None => LoginReply::Refused("the computer needs a name".into()),
                    Some(_) if !self.guesses.attempt(*place.who()) => too_many_guesses(),
                    Some(name) => {
                        let (wanted, os) = (name.clone(), clean_os(&os));
                        match self
                            .blocking(move |server| server.db.enroll(&code, &wanted, &os, access))
                            .await?
                        {
                            Some((id, key)) => {
                                self.guesses.was_right(*place.who());
                                info!(name, id, "computer enrolled");
                                self.changed.send_replace(());
                                LoginReply::Enrolled { id, key }
                            }
                            None => {
                                LoginReply::Refused("this enrolment code is wrong, used or expired".into())
                            }
                        }
                    }
                };
                write_msg(&mut writer, &reply).await
            }
            Login::Join { code, name } => {
                let reply = match clean_name(&name) {
                    None => LoginReply::Refused("enter your name too".into()),
                    Some(_) if !self.guesses.attempt(*place.who()) => too_many_guesses(),
                    Some(name) => {
                        let wanted = name.clone();
                        match self.blocking(move |server| server.db.join(&code, &wanted)).await? {
                            Joined::Yes(token) => {
                                self.guesses.was_right(*place.who());
                                info!(name, "viewer joined");
                                self.changed.send_replace(());
                                LoginReply::Joined { token }
                            }
                            Joined::NameTaken => {
                                self.guesses.was_right(*place.who());
                                LoginReply::Refused(format!("there is already someone called {name}"))
                            }
                            Joined::WrongCode => {
                                LoginReply::Refused("this invite code is wrong, used or expired".into())
                            }
                        }
                    }
                };
                write_msg(&mut writer, &reply).await
            }
            Login::Agent { id, key, os, address, locked, version } => {
                let (device, os, version) = (id.clone(), clean_os(&os), clean_os(&version));
                let log_in = move |db: &Db| db.login_device(&device, &key, &os, &version, locked);
                self.run_agent(id, address, log_in, (reader, writer), place).await
            }
            Login::Viewer { token } => {
                let whose = token.clone();
                let look_up = move |server: &Self| {
                    let Some(viewer) = server.db.viewer(&whose)? else { return Ok(None) };
                    let you = you(&viewer, &server.db.settings()?);
                    Ok(Some((viewer, you)))
                };
                let Some((viewer, you)) = self.blocking(look_up).await? else {
                    let reason = "the server does not recognise this access token".into();
                    return write_msg(&mut writer, &LoginReply::Refused(reason)).await;
                };
                // Not an answer that says no, because the viewer would not try again.
                let _connection = self
                    .connections
                    .admit(viewer.name.clone())
                    .with_context(|| format!("{} has too many connections", viewer.name))?;
                drop(place);
                write_msg(&mut writer, &LoginReply::Viewer(you)).await?;
                info!(viewer = viewer.name, "viewer connected");
                self.run_viewer(token, reader, writer).await
            }
        }
    }

    /// `log_in` returns whether it is a computer of this directory.
    async fn run_agent(
        self: &Arc<Self>,
        id: DeviceId,
        address: String,
        log_in: impl FnOnce(&Db) -> Result<bool> + Send + 'static,
        (mut reader, mut writer): Halves,
        place: Place<IpAddr>,
    ) -> Result<()> {
        let (tx, rx) = mpsc::channel(16);
        let connection = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (kick, kicked) = oneshot::channel();
        let access = watch::Sender::default();
        let agent = OnlineAgent { connection, address, tx: tx.clone(), access: access.clone(), _kick: kick };
        let device = id.clone();
        let register = move |server: &Self| {
            // All at once, so that what is left of an old connection cannot undo what this one says, and so that it
            // cannot be removed in between.
            let _order = lock(&server.order);
            if !log_in(&server.db)? {
                return Ok(false);
            }
            let now = server.db.device_access(&device)?;
            agent.access.send_modify(|news| news.now = now);
            lock(&server.agents).insert(device, agent);
            Ok(true)
        };
        if !self.blocking(register).await? {
            let reason = "this computer is not in the directory; enrol it again".into();
            return write_msg(&mut writer, &LoginReply::Refused(reason)).await;
        }
        drop(place);
        self.changed.send_replace(());
        info!(id, "computer online");

        let read_loop = async {
            write_msg(&mut writer, &LoginReply::Agent).await?;
            spawn_writer(writer, rx, ServerToAgent::Ping);
            // What it said last.
            let mut always_allowed: Option<Vec<PersonId>> = None;
            loop {
                let msg = match read_live(&mut reader, CONTROL_LIMIT).await? {
                    AgentToServer::OfferReady { offer } => {
                        let mut offers = lock(&self.offers);
                        if offers.get(&offer).is_some_and(|(device, _)| *device == id)
                            && let Some((_, ready)) = offers.remove(&offer)
                        {
                            let _ = ready.send(());
                        }
                        continue;
                    }
                    msg => msg,
                };
                let device = id.clone();
                let changed;
                (always_allowed, changed) = self
                    .blocking(move |server| {
                        let changed = server.agent_message(msg, &device, connection, &mut always_allowed)?;
                        Ok((always_allowed, changed))
                    })
                    .await?;
                if changed {
                    // Nobody chooses faster than this, and each change is written to the disk.
                    tokio::time::sleep(CHOICE_INTERVAL).await;
                }
            }
        };
        let result = tokio::select! {
            biased;
            // First, so that what is left of an old connection does not count after the new one.
            _ = kicked => Err(anyhow::anyhow!("computer was removed or connected again")),
            // Before reading, or a computer that never stops talking would not hear of it.
            () = AccessNews::pass_on(access, tx) => unreachable!("never ends"),
            result = read_loop => result,
        };

        {
            let mut agents = lock(&self.agents);
            if agents.get(&id).is_some_and(|agent| agent.connection == connection) {
                agents.remove(&id);
            }
        }
        let device = id.clone();
        if let Err(e) = self.blocking(move |server| server.db.touch_device(&device)).await {
            warn!(id, "could not note when it was last seen: {e:#}");
        }
        self.changed.send_replace(());
        info!(id, "computer offline");
        result
    }

    /// Does what a computer says, other than confirming an offer. `always_allowed` is what it said last about that.
    /// Returns whether anything is different now.
    fn agent_message(
        &self,
        msg: AgentToServer,
        id: &str,
        connection: u64,
        always_allowed: &mut Option<Vec<PersonId>>,
    ) -> Result<bool> {
        let _order = lock(&self.order);
        // It can have connected again while this waited. What it says there counts, and not what is left of this.
        let (queue, news) = lock(&self.agents)
            .get(id)
            .filter(|agent| agent.connection == connection)
            .map(|agent| (agent.tx.clone(), agent.access.clone()))
            .context("computer was removed or connected again")?;
        let changed = match msg {
            AgentToServer::OfferReady { .. } => unreachable!("does not need the database"),
            // These come every few seconds. Often enough to say it again if it did not arrive or could not be
            // saved there, and to notice what the command line has changed.
            AgentToServer::Ping => {
                self.remind(id, always_allowed.as_deref().unwrap_or_default(), &queue)?;
                false
            }
            AgentToServer::SetAccess(access) => {
                info!(id, ?access, "chosen at the computer");
                let changed = self.db.choose_access(id, access)?;
                // Instead of whatever it has not been told yet, which was before this.
                news.send_replace(AccessNews { answer: Some(access), now: None });
                changed
            }
            AgentToServer::AlwaysAllowed(people) => {
                let changed = self.db.set_always_allowed(id, &people)?;
                // Only the first time. Later it is an answer, and answering that could go on forever.
                if always_allowed.is_none() {
                    self.remind(id, &people, &queue)?;
                }
                if changed {
                    info!(id, ?people, "always allowed at the computer");
                }
                *always_allowed = Some(people);
                changed
            }
        };
        if changed {
            self.changed.send_replace(());
        }
        Ok(changed)
    }

    async fn run_viewer(
        self: &Arc<Self>,
        token: Secret,
        mut reader: OwnedReadHalf,
        writer: OwnedWriteHalf,
    ) -> Result<()> {
        let (tx, rx) = mpsc::channel(16);
        spawn_writer(writer, rx, ServerToViewer::Ping);

        let read_loop = async {
            loop {
                let msg = read_live::<ViewerToServer>(&mut reader, CONTROL_LIMIT).await?;
                // Looks them up every time, so removing a viewer takes effect while it is connected.
                let whose = token.clone();
                self.blocking(move |server| server.viewer(&whose)).await?;
                self.viewer_message(msg, &token, &tx).await?;
            }
        };
        let push_news = async {
            let mut changed = self.changed.subscribe();
            let mut sent: Option<View> = None;
            loop {
                changed.borrow_and_update();
                let view = self.view(&token).await?;
                for news in view.news_since(sent.as_ref()) {
                    tx.send(news).await?;
                }
                sent = Some(view);
                // The command line changes the database without telling us.
                let _ = tokio::time::timeout(RECHECK, changed.changed()).await;
            }
        };
        tokio::select! {
            result = read_loop => result,
            result = push_news => result,
        }
    }

    async fn viewer_message(
        self: &Arc<Self>,
        msg: ViewerToServer,
        token: &Secret,
        tx: &mpsc::Sender<ServerToViewer>,
    ) -> Result<()> {
        let reply = match msg {
            ViewerToServer::Ping => return Ok(()),
            // One at a time, so that a viewer cannot pile up requests.
            ViewerToServer::Connect { device } => match self.introduce(&device, token).await {
                Ok((address, ticket)) => Some(ServerToViewer::ConnectReady { device, address, ticket }),
                Err(e) => Some(ServerToViewer::ConnectFailed { device, reason: e.to_string() }),
            },
            change => {
                let token = token.clone();
                self.blocking(move |server| server.change(change, &token)).await?
            }
        };
        if let Some(reply) = reply {
            tx.send(reply).await?;
        }
        Ok(())
    }

    /// Does what a viewer wants if they may. Returns what there is to say about it.
    fn change(&self, change: ViewerToServer, token: &Secret) -> Result<Option<ServerToViewer>> {
        const LAST_ADMIN: &str = "there has to be at least one admin; make someone else an admin first";
        let rejected = |reason: &str| Ok(Some(ServerToViewer::Rejected(reason.into())));
        // From looking up what they may do until it is done, so that nobody can take that away in between.
        let _order = lock(&self.order);
        let viewer = self.viewer(token)?;
        let allowed = match &change {
            ViewerToServer::Share { device, .. } => self.db.may_share(&viewer, device)?,
            // Also if members cannot share. This only makes their own computer more careful.
            ViewerToServer::AskAgain { device, .. } => viewer.admin || self.db.owns(&viewer, device)?,
            _ => viewer.admin,
        };
        if !allowed {
            info!(viewer = viewer.name, ?change, "refused: not an admin");
            return rejected("only an admin can do this");
        }

        info!(viewer = viewer.name, ?change, "change");
        let mut reply = None;
        match change {
            ViewerToServer::Ping | ViewerToServer::Connect { .. } => unreachable!("not a change"),
            ViewerToServer::Share { device, person, shared } => {
                self.db.set_shared(&person, &device, shared)?;
            }
            ViewerToServer::AskAgain { device, person } => {
                self.db.ask_again(&device, &person)?;
                // If it does not get this, it hears of it later, and at the latest before this person connects.
                if let Some(agent) = lock(&self.agents).get(&device) {
                    let _ = agent.tx.try_send(ServerToAgent::AskAgain(vec![person]));
                }
            }
            ViewerToServer::SetAccess { device, access } => {
                let refused =
                    !self.db.set_access(&device, access)? && self.db.device_access(&device)?.is_some();
                self.tell_access(&device)?;
                if refused {
                    return rejected(
                        "someone at this computer chose to be asked first; only they can change that",
                    );
                }
            }
            ViewerToServer::Rename { device, name } => match clean_name(&name) {
                Some(name) => self.db.rename_device(&device, &name)?,
                None => return rejected("a computer needs a name"),
            },
            ViewerToServer::Remove { device } => {
                self.db.remove_device(&device)?;
                lock(&self.agents).remove(&device);
            }
            ViewerToServer::SetOwner { device, owner } => self.db.set_owner(&device, owner.as_deref())?,
            ViewerToServer::CreateCode(purpose) => {
                let (code, minutes) = self.db.create_code(purpose)?;
                reply = Some(ServerToViewer::Code { purpose, code, minutes });
            }
            // They are one already. The command line could be taking that away right now, and must not lose.
            ViewerToServer::SetAdmin { person, admin: true } if person == viewer.id => {}
            ViewerToServer::SetAdmin { person, admin } => {
                if !self.db.set_admin(&person, admin)? {
                    return rejected(LAST_ADMIN);
                }
            }
            ViewerToServer::RemovePerson { person } => {
                if !self.db.remove_person(&person)? {
                    return rejected(LAST_ADMIN);
                }
            }
            ViewerToServer::ChangeSetting(ServerSetting::CodeMinutes(minutes))
                if !ServerSettings::CODE_MINUTES.contains(&minutes) =>
            {
                return rejected("codes cannot be valid for that long, or that short");
            }
            ViewerToServer::ChangeSetting(setting) => self.db.change_setting(setting)?,
        }
        self.changed.send_replace(());
        Ok(reply)
    }

    /// Whose token this is, as of now.
    fn viewer(&self, token: &Secret) -> Result<Viewer> {
        self.db.viewer(token)?.context("viewer was removed")
    }

    /// Tells a computer what is set for it now. `order` has to be locked, so that two changes cannot arrive in the
    /// wrong order.
    fn tell_access(&self, device: &str) -> Result<()> {
        if let Some(access) = self.db.device_access(device)?
            && let Some(agent) = lock(&self.agents).get(device)
        {
            agent.access.send_modify(|news| news.now = Some(access));
        }
        Ok(())
    }

    /// Tells a computer whom it has to ask about again, among those that it always allows.
    fn remind(&self, device: &str, allowed: &[PersonId], agent: &mpsc::Sender<ServerToAgent>) -> Result<()> {
        let ask_again = self.db.not_allowed_any_more(device, allowed)?;
        if !ask_again.is_empty() {
            let _ = agent.try_send(ServerToAgent::AskAgain(ask_again));
        }
        Ok(())
    }

    /// Whose token this is and what is set for the computer. Fails if they may not connect to it. `order` has to be
    /// locked.
    fn may_connect(&self, token: &Secret, device: &str) -> Result<(Viewer, Access)> {
        let viewer = self.viewer(token)?;
        let access = match self.db.may_connect(&viewer, device)? {
            true => self.db.device_access(device)?,
            false => None,
        };
        // Does not say whether it exists.
        Ok((viewer, access.context("this computer is no longer in the directory")?))
    }

    /// Gives the agent a fresh ticket and returns where the viewer should present it.
    async fn introduce(self: &Arc<Self>, device: &DeviceId, token: &Secret) -> Result<(String, Secret)> {
        let (to, whose) = (device.clone(), token.clone());
        let look_up = move |server: &Self| {
            let _order = lock(&server.order);
            let (viewer, access) = server.may_connect(&whose, &to)?;
            let ask_again = server.db.must_ask_again(&to, &viewer.id)?;
            let takes_over = viewer.admin || server.db.owns(&viewer, &to)?;
            Ok((viewer, access, ask_again, takes_over))
        };
        let (Viewer { id: person, name: viewer, .. }, access, ask_again, takes_over) =
            self.blocking(look_up).await?;
        let (address, agent, mut news) = lock(&self.agents)
            .get(device)
            .map(|agent| (agent.address.clone(), agent.tx.clone(), agent.access.subscribe()))
            .context("this computer is offline")?;

        info!(viewer, device, "introducing viewer to computer");
        let offer = self.next_id.fetch_add(1, Ordering::Relaxed);
        let ticket = Secret::generate();
        let (ready_tx, ready_rx) = oneshot::channel();
        lock(&self.offers).insert(offer, (device.to_owned(), ready_tx));
        let _pending = PendingOffer { server: self, offer };
        let delivered = tokio::time::timeout(OFFER_TIMEOUT, async {
            let ticket = ticket.clone();
            // First, what is set for it, which it may not know yet, because it has just come online or that has just
            // changed. It would ask although nobody has to, and maybe nobody is there to answer. Once nothing is left here,
            // it is in the queue, see `pass_on`.
            news.wait_for(|news| news.answer.is_none() && news.now.is_none()).await.ok()?;
            // It can have come back just now, and not know yet.
            if ask_again {
                agent.send(ServerToAgent::AskAgain(vec![person.clone()])).await.ok()?;
            }
            let takes_over = Added(takes_over);
            agent
                .send(ServerToAgent::Offer { offer, ticket, person, viewer, access, takes_over })
                .await
                .ok()?;
            ready_rx.await.ok()
        })
        .await;
        delivered.ok().flatten().context("this computer is not responding")?;
        // Can have been taken back while we waited.
        let (to, whose) = (device.clone(), token.clone());
        let check = move |server: &Self| {
            let _order = lock(&server.order);
            let (viewer, access_now) = server.may_connect(&whose, &to)?;
            // The computer has heard of it for sure only if that was before the offer. What it was offered with can be
            // out of date too. Without the ticket, nobody can use that.
            let changed = access_now != access || !ask_again && server.db.must_ask_again(&to, &viewer.id)?;
            anyhow::ensure!(!changed, "whom this computer asks about has just changed; try again");
            Ok(())
        };
        self.blocking(check).await?;
        Ok((address, ticket))
    }

    async fn view(self: &Arc<Self>, token: &Secret) -> Result<View> {
        // First, because what they may see can change while we wait.
        let update = updates::release(&self.updates).await.unwrap_or_else(|e| {
            debug!("{e:#}");
            None
        });
        let token = token.clone();
        let look_up = move |server: &Self| {
            let _order = lock(&server.order);
            let viewer = server.viewer(&token)?;
            let settings = server.db.settings()?;
            Ok(View {
                you: you(&viewer, &settings),
                directory: server.directory(&viewer)?,
                people: server.db.people_for(&viewer)?,
                server: viewer.admin.then(|| ServerInfo {
                    version: env!("CARGO_PKG_VERSION").into(),
                    address: net::reachable(server.address).unwrap_or(server.address).to_string(),
                    started: server.started,
                    update: update.map(|release| release.version.to_string()),
                    settings,
                }),
            })
        };
        self.blocking(look_up).await
    }

    fn directory(&self, viewer: &Viewer) -> Result<Vec<Device>> {
        let mut devices = self.db.devices_for(viewer)?;
        let agents = lock(&self.agents);
        for device in &mut devices {
            let agent = agents.get(&device.id);
            device.online = agent.is_some();
            device.address = agent.map(|agent| agent.address.clone());
        }
        Ok(devices)
    }
}

impl View {
    /// What is different from `before`, or everything.
    fn news_since(&self, before: Option<&Self>) -> Vec<ServerToViewer> {
        // Viewers forget what they know when they are no longer an admin.
        let before = before.filter(|before| before.you.admin == self.you.admin);
        let mut news = Vec::new();
        if before.is_none_or(|before| before.you != self.you) {
            news.push(ServerToViewer::You(self.you.clone()));
        }
        if before.is_none_or(|before| before.people != self.people) {
            news.push(ServerToViewer::People(self.people.clone()));
        }
        if before.is_none_or(|before| before.server != self.server)
            && let Some(server) = &self.server
        {
            news.push(ServerToViewer::Server(server.clone()));
        }
        if before.is_none_or(|before| before.directory != self.directory) {
            news.push(ServerToViewer::Directory(self.directory.clone()));
        }
        news
    }
}

fn you(viewer: &Viewer, settings: &ServerSettings) -> You {
    let Viewer { id, name, admin } = viewer.clone();
    You { id, name, admin, may_share: admin || settings.members_share }
}

fn too_many_guesses() -> LoginReply {
    LoginReply::Refused("too many wrong codes; try again in 10 minutes".into())
}

/// Forgets the offer when dropped, including when the viewer disconnects while waiting.
struct PendingOffer<'a> {
    server: &'a Server,
    offer: u64,
}

impl Drop for PendingOffer<'_> {
    fn drop(&mut self) {
        lock(&self.server.offers).remove(&self.offer);
    }
}

/// A computer's own words, which everybody sees.
fn clean_os(os: &str) -> String {
    clean_name(os).unwrap_or_else(|| "Unknown".into())
}

fn clean_name(name: &str) -> Option<String> {
    let name: String = name.trim().chars().filter(|c| !c.is_control()).take(MAX_NAME_CHARS).collect();
    (!name.is_empty()).then_some(name)
}

/// No code panics while holding these locks in a way that leaves the maps inconsistent.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use Access::{Ask, Unattended};
    use cleandesk_proto::Purpose;

    use super::*;

    /// A server with one computer, whose queue has room for one message and is full.
    struct World {
        server: Arc<Server>,
        admin: Secret,
        device: DeviceId,
        queue: mpsc::Receiver<ServerToAgent>,
    }

    fn world(db: Db) -> World {
        let (code, _) = db.create_code(Purpose::Computer).unwrap();
        let (device, _) = db.enroll(&code, "pc", "Linux", Ask).unwrap().unwrap();
        let admin = db.add_viewer("admin", true).unwrap();
        let server = Arc::new(Server::new(db, PathBuf::new(), "127.0.0.1:1".parse().unwrap()));
        let (tx, queue) = mpsc::channel(1);
        tx.try_send(ServerToAgent::Ping).unwrap();
        let access = watch::Sender::default();
        let agent = OnlineAgent {
            connection: 1,
            address: String::new(),
            tx: tx.clone(),
            access: access.clone(),
            _kick: oneshot::channel().0,
        };
        lock(&server.agents).insert(device.clone(), agent);
        tokio::spawn(AccessNews::pass_on(access, tx));
        World { server, admin, device, queue }
    }

    impl World {
        async fn admin_sets(&self, access: Access) {
            let change = ViewerToServer::SetAccess { device: self.device.clone(), access };
            self.server.change(change, &self.admin).unwrap();
            settle().await;
        }

        async fn computer_chooses(&self, access: Access) {
            self.says(1, AgentToServer::SetAccess(access)).unwrap();
            settle().await;
        }

        fn says(&self, connection: u64, msg: AgentToServer) -> Result<bool> {
            self.server.agent_message(msg, &self.device, connection, &mut None)
        }

        /// What arrives once the computer reads again.
        async fn hears(&mut self) -> Vec<Access> {
            let mut heard = Vec::new();
            loop {
                settle().await;
                match self.queue.try_recv() {
                    Ok(ServerToAgent::Access(access)) => heard.push(access),
                    Ok(ServerToAgent::Ping) => {}
                    Ok(other) => panic!("{other:?}"),
                    Err(_) => return heard,
                }
            }
        }

        fn fill_queue(&self) {
            lock(&self.server.agents)[&self.device].tx.try_send(ServerToAgent::Ping).unwrap();
        }
    }

    /// Lets the other tasks do what they can. They all run on this thread.
    async fn settle() {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn a_computer_with_a_full_queue_hears_the_newest_access() {
        let mut world = world(Db::in_memory().unwrap());
        for _ in 0..50 {
            world.admin_sets(Ask).await;
            world.admin_sets(Unattended).await;
        }
        assert_eq!(world.hears().await, [Unattended]);

        // The answer that it waits for comes first.
        world.fill_queue();
        world.computer_chooses(Ask).await;
        world.computer_chooses(Unattended).await;
        world.admin_sets(Ask).await;
        assert_eq!(world.hears().await, [Unattended, Ask]);
        // Also if nothing is different.
        world.computer_chooses(Ask).await;
        world.hears().await;
        world.fill_queue();
        world.computer_chooses(Ask).await;
        assert_eq!(world.hears().await, [Ask]);
    }

    #[tokio::test]
    async fn what_was_set_before_a_choice_is_not_said_after_it() {
        let mut world = world(Db::in_memory().unwrap());
        // The computer could take either for the answer if it chooses to let people in once more.
        world.admin_sets(Unattended).await;
        world.computer_chooses(Ask).await;
        assert_eq!(world.hears().await, [Ask]);
        world.fill_queue();
        world.computer_chooses(Unattended).await;
        world.computer_chooses(Ask).await;
        // Refused, but it is told again what counts.
        world.admin_sets(Unattended).await;
        assert_eq!(world.hears().await, [Ask, Ask]);
    }

    #[tokio::test]
    async fn nobody_gets_a_ticket_if_the_access_changes_meanwhile() {
        let mut world = world(Db::in_memory().unwrap());
        for (before, after) in [(Unattended, Ask), (Ask, Unattended), (Unattended, Unattended)] {
            world.admin_sets(before).await;
            world.hears().await;
            let (server, device, admin) = (world.server.clone(), world.device.clone(), world.admin.clone());
            let introducing = tokio::spawn(async move { server.introduce(&device, &admin).await });
            let Some(ServerToAgent::Offer { offer, access, .. }) = world.queue.recv().await else { panic!() };
            assert_eq!(access, before);
            world.admin_sets(after).await;
            // The computer confirms it.
            lock(&world.server.offers).remove(&offer).unwrap().1.send(()).unwrap();
            let result = introducing.await.unwrap();
            assert_eq!(result.is_ok(), before == after);
            if let Err(e) = result {
                assert!(e.to_string().contains("just changed"), "{e}");
            }
            world.hears().await;
        }
    }

    #[tokio::test]
    async fn a_computer_hears_what_is_set_before_anybody_comes() {
        let mut world = world(Db::in_memory().unwrap());
        world.admin_sets(Unattended).await;
        world.hears().await;
        // It is online, but what passes this on has not started yet.
        let access = watch::Sender::new(AccessNews { answer: None, now: Some(Unattended) });
        lock(&world.server.agents).get_mut(&world.device).unwrap().access = access.clone();
        let (server, device, admin) = (world.server.clone(), world.device.clone(), world.admin.clone());
        let introducing = tokio::spawn(async move { server.introduce(&device, &admin).await });
        while lock(&world.server.offers).is_empty() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        settle().await;
        let queue = lock(&world.server.agents)[&world.device].tx.clone();
        tokio::spawn(AccessNews::pass_on(access, queue));
        assert!(matches!(world.queue.recv().await, Some(ServerToAgent::Access(Unattended))));
        let Some(ServerToAgent::Offer { offer, .. }) = world.queue.recv().await else { panic!() };
        lock(&world.server.offers).remove(&offer).unwrap().1.send(()).unwrap();
        assert!(introducing.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn the_computer_hears_who_may_take_over() {
        let db = Db::in_memory().unwrap();
        let (owner, guest) = (db.add_viewer("owner", false).unwrap(), db.add_viewer("guest", false).unwrap());
        let owner_id = db.viewer(&owner).unwrap().unwrap().id;
        let mut world = world(db);
        world.server.db.set_owner(&world.device, Some(&owner_id)).unwrap();
        world.server.db.share("guest", &world.device, true).unwrap();
        world.hears().await;
        for (token, expected) in [(world.admin.clone(), true), (owner, true), (guest, false)] {
            let (server, device) = (world.server.clone(), world.device.clone());
            let introducing = tokio::spawn(async move { server.introduce(&device, &token).await });
            let Some(ServerToAgent::Offer { takes_over, .. }) = world.queue.recv().await else { panic!() };
            assert_eq!(takes_over, Added(expected));
            introducing.abort();
        }
    }

    #[tokio::test]
    async fn an_old_connection_does_not_count() {
        let mut world = world(Db::in_memory().unwrap());
        let choice = || AgentToServer::SetAccess(Unattended);
        assert!(world.says(0, choice()).is_err());
        assert_eq!(world.server.db.device_access(&world.device).unwrap(), Some(Ask));
        assert!(world.hears().await.is_empty());
        assert!(world.says(1, choice()).unwrap());
    }

    #[tokio::test]
    async fn waiting_for_the_database_stops_nobody_and_is_not_given_up() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("server.db");
        let world = world(Db::open(&path).unwrap());
        // Someone else is changing it, like the command line.
        let other = rusqlite::Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();

        let (admin, device) = (world.admin.clone(), world.device.clone());
        let change = ViewerToServer::SetAccess { device, access: Unattended };
        let change = world.server.blocking(move |server| server.change(change, &admin));
        // The viewer disconnects. This would not end in time if the change were made on this thread.
        let started = std::time::Instant::now();
        assert!(tokio::time::timeout(Duration::from_millis(300), change).await.is_err());
        assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
        // Nobody else gets in between until it is done.
        assert!(world.server.order.try_lock().is_err());

        other.execute_batch("COMMIT").unwrap();
        let done = world.server.blocking(|server| {
            let _order = lock(&server.order);
            Ok(server.db.devices()?.remove(0).access)
        });
        assert_eq!(done.await.unwrap(), Unattended);
    }

    /// Logs in as the computer and returns its side of the connection.
    async fn log_in(world: &World, key: &Secret, locked: bool) -> Halves {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (ours, theirs) = tokio::join!(tokio::net::TcpStream::connect(address), listener.accept());
        let login = Login::Agent {
            id: world.device.clone(),
            key: key.clone(),
            os: "Linux".into(),
            address: "127.0.0.1:1".into(),
            locked,
            version: "1.0.0".into(),
        };
        let (server, place) = (world.server.clone(), Limit::new(1).admit(address.ip()).unwrap());
        tokio::spawn(async move { server.handle(login, theirs.unwrap().0.into_split(), place).await });
        let (mut reader, writer) = ours.unwrap().into_split();
        let reply: LoginReply = read_live(&mut reader, CONTROL_LIMIT).await.unwrap();
        assert!(matches!(reply, LoginReply::Agent), "{reply:?}");
        (reader, writer)
    }

    async fn next_access(reader: &mut OwnedReadHalf) -> Access {
        let next = async {
            loop {
                if let ServerToAgent::Access(access) = read_live(reader, CONTROL_LIMIT).await.unwrap() {
                    return access;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), next).await.expect("did not hear of it")
    }

    #[tokio::test]
    async fn a_new_connection_counts_more_than_the_old_one() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("server.db");
        let db = Db::open(&path).unwrap();
        let (code, _) = db.create_code(Purpose::Computer).unwrap();
        let (device, key) = db.enroll(&code, "den", "Linux", Ask).unwrap().unwrap();
        let world = World { device, ..world(db) };
        let (mut old, mut to_server) = log_in(&world, &key, false).await;
        assert_eq!(next_access(&mut old).await, Ask);

        // Both wait for the database.
        let other = rusqlite::Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        write_msg(&mut to_server, &AgentToServer::SetAccess(Unattended)).await.unwrap();
        let (new, ()) = tokio::join!(log_in(&world, &key, true), async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            other.execute_batch("COMMIT").unwrap();
        });
        let (mut new, _to_server) = new;
        assert_eq!(next_access(&mut new).await, Ask);
        // The old one ends.
        while read_live::<ServerToAgent>(&mut old, CONTROL_LIMIT).await.is_ok() {}
        let devices = world.server.db.devices().unwrap();
        let den = devices.iter().find(|device| device.id == world.device).unwrap();
        assert!(den.locked && den.access == Ask);
        assert!(lock(&world.server.agents).contains_key(&world.device));
    }

    #[tokio::test]
    async fn a_computer_that_never_stops_talking_hears_of_changes() {
        let db = Db::in_memory().unwrap();
        let (code, _) = db.create_code(Purpose::Computer).unwrap();
        let (device, key) = db.enroll(&code, "den", "Linux", Ask).unwrap().unwrap();
        let world = World { device, ..world(db) };
        let (mut reader, mut writer) = log_in(&world, &key, false).await;
        assert_eq!(next_access(&mut reader).await, Ask);
        let mut many = Vec::new();
        for _ in 0..10_000 {
            write_msg(&mut many, &AgentToServer::OfferReady { offer: 0 }).await.unwrap();
        }
        // On its own thread, so that there is always more to read.
        let runtime = tokio::runtime::Handle::current();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let talking = tokio::task::spawn_blocking({
            let stop = stop.clone();
            move || {
                while !stop.load(Ordering::Relaxed) {
                    let writing = tokio::io::AsyncWriteExt::write_all(&mut writer, &many);
                    runtime.block_on(writing).unwrap();
                }
            }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        world.admin_sets(Unattended).await;
        assert_eq!(next_access(&mut reader).await, Unattended);
        stop.store(true, Ordering::Relaxed);
        talking.await.unwrap();
    }
}
