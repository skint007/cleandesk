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
    AgentToServer, CONTROL_LIMIT, DIRECTORY_VERSION, Device, DeviceId, Login, LoginReply, Person, PersonId,
    Secret, ServerInfo, ServerSetting, ServerSettings, ServerToAgent, ServerToViewer, ViewerToServer, You,
    write_msg,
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
    /// Held while someone's rights are looked up and used.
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
    /// Dropped with this entry, which ends the connection if the device was removed or replaced.
    _kick: oneshot::Sender<()>,
}

/// `updates` is the folder with newer versions of the programs, which does not have to exist.
pub async fn serve(listener: TcpListener, db: Db, updates: PathBuf) -> Result<()> {
    let server = Arc::new(Server {
        db,
        agents: Mutex::default(),
        offers: Mutex::default(),
        next_id: AtomicU64::new(1),
        changed: watch::Sender::new(()),
        order: Mutex::default(),
        connections: Limit::new(MAX_CONNECTIONS),
        guesses: Guesses::default(),
        updates,
        address: listener.local_addr()?,
        started: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs() as i64),
    });
    let handle = move |first, halves, place| {
        let server = server.clone();
        async move {
            match first {
                First::Message(login) => server.handle(login, halves, place).await,
                // Keeps its place until it is done, because nobody has to show who they are here.
                First::Updates => {
                    let _place = place;
                    let offered = || Ok(server.db.settings()?.offer_updates);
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
    async fn handle(&self, login: Login, (reader, mut writer): Halves, place: Place<IpAddr>) -> Result<()> {
        match login {
            Login::Enroll { code, name, os, access } => {
                let reply = match clean_name(&name) {
                    None => LoginReply::Refused("the computer needs a name".into()),
                    Some(_) if !self.guesses.attempt(*place.who()) => too_many_guesses(),
                    Some(name) => match self.db.enroll(&code, &name, &clean_os(&os), access)? {
                        Some((id, key)) => {
                            self.guesses.was_right(*place.who());
                            info!(name, id, "computer enrolled");
                            self.changed.send_replace(());
                            LoginReply::Enrolled { id, key }
                        }
                        None => LoginReply::Refused("this enrolment code is wrong, used or expired".into()),
                    },
                };
                write_msg(&mut writer, &reply).await
            }
            Login::Join { code, name } => {
                let reply = match clean_name(&name) {
                    None => LoginReply::Refused("enter your name too".into()),
                    Some(_) if !self.guesses.attempt(*place.who()) => too_many_guesses(),
                    Some(name) => match self.db.join(&code, &name)? {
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
                    },
                };
                write_msg(&mut writer, &reply).await
            }
            Login::Agent { id, key, os, address, locked, version } => {
                if !self.db.login_device(&id, &key, &clean_os(&os), &clean_os(&version), locked)? {
                    let reason = "this computer is not in the directory; enrol it again".into();
                    return write_msg(&mut writer, &LoginReply::Refused(reason)).await;
                }
                drop(place);
                write_msg(&mut writer, &LoginReply::Agent).await?;
                self.run_agent(id, address, reader, writer).await
            }
            Login::Viewer { token } => match self.db.viewer(&token)? {
                None => {
                    let reason = "the server does not recognise this access token".into();
                    write_msg(&mut writer, &LoginReply::Refused(reason)).await
                }
                Some(viewer) => {
                    // Not an answer that says no, because the viewer would not try again.
                    let _connection = self
                        .connections
                        .admit(viewer.name.clone())
                        .with_context(|| format!("{} has too many connections", viewer.name))?;
                    drop(place);
                    let you = you(&viewer, &self.db.settings()?);
                    write_msg(&mut writer, &LoginReply::Viewer(you)).await?;
                    info!(viewer = viewer.name, "viewer connected");
                    self.run_viewer(token, reader, writer).await
                }
            },
        }
    }

    async fn run_agent(
        &self,
        id: DeviceId,
        address: String,
        mut reader: OwnedReadHalf,
        writer: OwnedWriteHalf,
    ) -> Result<()> {
        let (tx, rx) = mpsc::channel(16);
        spawn_writer(writer, rx, ServerToAgent::Ping);
        let connection = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (kick, kicked) = oneshot::channel();
        lock(&self.agents)
            .insert(id.clone(), OnlineAgent { connection, address, tx: tx.clone(), _kick: kick });
        let confirm = tx;
        self.changed.send_replace(());
        info!(id, "computer online");

        let read_loop = async {
            self.tell_access(&id)?;
            // What it said last.
            let mut always_allowed: Option<Vec<PersonId>> = None;
            loop {
                match read_live(&mut reader, CONTROL_LIMIT).await? {
                    // These come every few seconds. Often enough to say it again if it did not arrive or could not be
                    // saved there, and to notice what the command line has changed.
                    AgentToServer::Ping => {
                        self.remind(&id, always_allowed.as_deref().unwrap_or_default(), &confirm)?;
                    }
                    AgentToServer::SetAccess(access) => {
                        info!(id, ?access, "chosen at the computer");
                        let changed = self.db.choose_access(&id, access)?;
                        // The computer waits for this. An admin can have changed it again already, which it
                        // hears of right after.
                        let _ = confirm.try_send(ServerToAgent::Access(access));
                        self.tell_access(&id)?;
                        if changed {
                            self.changed.send_replace(());
                            // Nobody chooses faster than this, and each change is written to the disk.
                            tokio::time::sleep(CHOICE_INTERVAL).await;
                        }
                    }
                    AgentToServer::AlwaysAllowed(people) => {
                        let changed = self.db.set_always_allowed(&id, &people)?;
                        // Only the first time. Later it is an answer, and answering that could go on forever.
                        if always_allowed.is_none() {
                            self.remind(&id, &people, &confirm)?;
                        }
                        if changed {
                            info!(id, ?people, "always allowed at the computer");
                            self.changed.send_replace(());
                        }
                        always_allowed = Some(people);
                        if changed {
                            tokio::time::sleep(CHOICE_INTERVAL).await;
                        }
                    }
                    AgentToServer::OfferReady { offer } => {
                        let mut offers = lock(&self.offers);
                        if offers.get(&offer).is_some_and(|(device, _)| *device == id)
                            && let Some((_, ready)) = offers.remove(&offer)
                        {
                            let _ = ready.send(());
                        }
                    }
                }
            }
        };
        let result = tokio::select! {
            biased;
            // First, so that what is left of an old connection does not count after the new one.
            _ = kicked => Err(anyhow::anyhow!("computer was removed or connected again")),
            result = read_loop => result,
        };

        {
            let mut agents = lock(&self.agents);
            if agents.get(&id).is_some_and(|agent| agent.connection == connection) {
                agents.remove(&id);
            }
        }
        if let Err(e) = self.db.touch_device(&id) {
            warn!(id, "could not note when it was last seen: {e:#}");
        }
        self.changed.send_replace(());
        info!(id, "computer offline");
        result
    }

    async fn run_viewer(
        &self,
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
                self.viewer(&token)?;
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
        &self,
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
            change => self.change(change, token)?,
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

    /// Tells a computer what is set for it now.
    fn tell_access(&self, device: &str) -> Result<()> {
        // Locked until it is on its way, so that two changes cannot arrive in the wrong order.
        let agents = lock(&self.agents);
        if let (Some(agent), Some(access)) = (agents.get(device), self.db.device_access(device)?) {
            // Fails if it is just leaving. It hears of it when it comes back.
            let _ = agent.tx.try_send(ServerToAgent::Access(access));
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

    /// Gives the agent a fresh ticket and returns where the viewer should present it.
    async fn introduce(&self, device: &str, token: &Secret) -> Result<(String, Secret)> {
        let viewer = self.viewer(token)?;
        let access = match self.db.may_connect(&viewer, device)? {
            true => self.db.device_access(device)?,
            false => None,
        };
        // Does not say whether it exists.
        let access = access.context("this computer is no longer in the directory")?;
        let Viewer { id: person, name: viewer, .. } = viewer;
        let (address, agent) = lock(&self.agents)
            .get(device)
            .map(|agent| (agent.address.clone(), agent.tx.clone()))
            .context("this computer is offline")?;

        info!(viewer, device, "introducing viewer to computer");
        let ask_again = self.db.must_ask_again(device, &person)?;
        let offer = self.next_id.fetch_add(1, Ordering::Relaxed);
        let ticket = Secret::generate();
        let (ready_tx, ready_rx) = oneshot::channel();
        lock(&self.offers).insert(offer, (device.to_owned(), ready_tx));
        let _pending = PendingOffer { server: self, offer };
        let delivered = tokio::time::timeout(OFFER_TIMEOUT, async {
            let ticket = ticket.clone();
            // It can have come back just now, and not know yet.
            if ask_again {
                agent.send(ServerToAgent::AskAgain(vec![person.clone()])).await.ok()?;
            }
            agent.send(ServerToAgent::Offer { offer, ticket, person, viewer, access }).await.ok()?;
            ready_rx.await.ok()
        })
        .await;
        delivered.ok().flatten().context("this computer is not responding")?;
        // Can have been taken back while we waited.
        let viewer = self.viewer(token)?;
        anyhow::ensure!(self.db.may_connect(&viewer, device)?, "this computer is no longer in the directory");
        // The computer has heard of it for sure only if that was before the offer.
        let changed = !ask_again && self.db.must_ask_again(device, &viewer.id)?;
        anyhow::ensure!(!changed, "whom this computer asks about has just changed; try again");
        Ok((address, ticket))
    }

    async fn view(&self, token: &Secret) -> Result<View> {
        // First, because what they may see can change while we wait.
        let update = updates::release(&self.updates).await.unwrap_or_else(|e| {
            debug!("{e:#}");
            None
        });
        let _order = lock(&self.order);
        let viewer = self.viewer(token)?;
        let settings = self.db.settings()?;
        Ok(View {
            you: you(&viewer, &settings),
            directory: self.directory(&viewer)?,
            people: self.db.people_for(&viewer)?,
            server: viewer.admin.then(|| ServerInfo {
                version: env!("CARGO_PKG_VERSION").into(),
                address: net::reachable(self.address).unwrap_or(self.address).to_string(),
                started: self.started,
                update: update.map(|release| release.version.to_string()),
                settings,
            }),
        })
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
