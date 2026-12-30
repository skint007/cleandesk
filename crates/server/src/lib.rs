//! The directory server. It tracks which computers exist and which are online, and introduces
//! viewers to agents. Screen and input traffic never passes through it.

mod db;
mod updates;

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result};
use cleandesk_proto::net::{self, First, Halves, Limit, Place, read_live, spawn_writer};
use cleandesk_proto::{
    AgentToServer, CONTROL_LIMIT, DIRECTORY_VERSION, Device, DeviceId, Login, LoginReply, Secret,
    ServerToAgent, ServerToViewer, ViewerToServer, write_msg,
};
use cleandesk_update::TOTAL_TIMEOUT;
use tokio::net::TcpListener;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{info, warn};

pub use db::{Db, Viewer};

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
    /// Of each viewer, by name.
    connections: Limit<String>,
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
        connections: Limit::new(MAX_CONNECTIONS),
    });
    let updates = Arc::new(updates);
    let handle = move |first, halves, place| {
        let (server, updates) = (server.clone(), updates.clone());
        async move {
            match first {
                First::Message(login) => server.handle(login, halves, place).await,
                // Keeps its place until it is done, because nobody has to show who they are here.
                First::Updates => {
                    let _place = place;
                    tokio::time::timeout(TOTAL_TIMEOUT, updates::serve(&updates, halves))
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
                    Some(name) => match self.db.enroll(&code, &name, &clean_os(&os), access)? {
                        Some((id, key)) => {
                            info!(name, id, "computer enrolled");
                            self.changed.send_replace(());
                            LoginReply::Enrolled { id, key }
                        }
                        None => LoginReply::Refused("this enrolment code is wrong, used or expired".into()),
                    },
                };
                write_msg(&mut writer, &reply).await
            }
            Login::Agent { id, key, os, address, locked } => {
                if !self.db.login_device(&id, &key, &clean_os(&os), locked)? {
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
                    let reply = LoginReply::Viewer { name: viewer.name.clone(), admin: viewer.admin };
                    write_msg(&mut writer, &reply).await?;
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
            loop {
                match read_live(&mut reader, CONTROL_LIMIT).await? {
                    AgentToServer::Ping => {}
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
            result = read_loop => result,
            _ = kicked => Err(anyhow::anyhow!("computer was removed or connected again")),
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
                // Checked every time, so removing a viewer takes effect while it is connected.
                let viewer = self.db.viewer(&token)?.context("viewer was removed")?;
                self.viewer_message(msg, viewer, &token, &tx).await?;
            }
        };
        let push_directory = async {
            let mut changed = self.changed.subscribe();
            let mut sent = None;
            loop {
                changed.borrow_and_update();
                let viewer = self.db.viewer(&token)?.context("viewer was removed")?;
                let directory = self.directory(&viewer)?;
                if sent.as_ref() != Some(&directory) {
                    tx.send(ServerToViewer::Directory(directory.clone())).await?;
                    sent = Some(directory);
                }
                // The command line changes the database without telling us.
                let _ = tokio::time::timeout(RECHECK, changed.changed()).await;
            }
        };
        tokio::select! {
            result = read_loop => result,
            result = push_directory => result,
        }
    }

    async fn viewer_message(
        &self,
        msg: ViewerToServer,
        viewer: Viewer,
        token: &Secret,
        tx: &mpsc::Sender<ServerToViewer>,
    ) -> Result<()> {
        let change = match msg {
            ViewerToServer::Ping => return Ok(()),
            ViewerToServer::Connect { device } => {
                // One at a time, so that a viewer cannot pile up requests.
                let reply = match self.introduce(&device, viewer, token).await {
                    Ok((address, ticket)) => ServerToViewer::ConnectReady { device, address, ticket },
                    Err(e) => ServerToViewer::ConnectFailed { device, reason: e.to_string() },
                };
                tx.send(reply).await?;
                return Ok(());
            }
            change if !viewer.admin => {
                info!(viewer = viewer.name, ?change, "refused: not an admin");
                let reason = "only an admin viewer can change the directory".into();
                tx.send(ServerToViewer::Rejected(reason)).await?;
                return Ok(());
            }
            change => change,
        };

        info!(viewer = viewer.name, ?change, "directory change");
        match change {
            ViewerToServer::Ping | ViewerToServer::Connect { .. } => unreachable!("handled above"),
            ViewerToServer::SetAccess { device, access } => {
                if !self.db.set_access(&device, access)? && self.db.device_access(&device)?.is_some() {
                    let reason =
                        "someone at this computer chose to be asked first; only they can change that";
                    tx.send(ServerToViewer::Rejected(reason.into())).await?;
                }
                self.tell_access(&device)?;
            }
            ViewerToServer::Rename { device, name } => match clean_name(&name) {
                Some(name) => self.db.rename_device(&device, &name)?,
                None => tx.send(ServerToViewer::Rejected("a computer needs a name".into())).await?,
            },
            ViewerToServer::Remove { device } => {
                self.db.remove_device(&device)?;
                lock(&self.agents).remove(&device);
            }
        }
        self.changed.send_replace(());
        Ok(())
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

    /// Gives the agent a fresh ticket and returns where the viewer should present it.
    async fn introduce(&self, device: &str, viewer: Viewer, token: &Secret) -> Result<(String, Secret)> {
        let access = match self.db.may_connect(&viewer, device)? {
            true => self.db.device_access(device)?,
            false => None,
        };
        // Does not say whether it exists.
        let access = access.context("this computer is no longer in the directory")?;
        let viewer = viewer.name;
        let (address, agent) = lock(&self.agents)
            .get(device)
            .map(|agent| (agent.address.clone(), agent.tx.clone()))
            .context("this computer is offline")?;

        info!(viewer, device, "introducing viewer to computer");
        let offer = self.next_id.fetch_add(1, Ordering::Relaxed);
        let ticket = Secret::generate();
        let (ready_tx, ready_rx) = oneshot::channel();
        lock(&self.offers).insert(offer, (device.to_owned(), ready_tx));
        let _pending = PendingOffer { server: self, offer };
        let delivered = tokio::time::timeout(OFFER_TIMEOUT, async {
            agent.send(ServerToAgent::Offer { offer, ticket: ticket.clone(), viewer, access }).await.ok()?;
            ready_rx.await.ok()
        })
        .await;
        delivered.ok().flatten().context("this computer is not responding")?;
        // Can have been taken back while we waited.
        let viewer = self.db.viewer(token)?.context("viewer was removed")?;
        anyhow::ensure!(self.db.may_connect(&viewer, device)?, "this computer is no longer in the directory");
        Ok((address, ticket))
    }

    fn directory(&self, viewer: &Viewer) -> Result<Vec<Device>> {
        let mut devices = self.db.devices_for(viewer)?;
        let agents = lock(&self.agents);
        for device in &mut devices {
            device.online = agents.contains_key(&device.id);
        }
        Ok(devices)
    }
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
