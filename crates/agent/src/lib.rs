//! Runs on a computer that can be controlled. Stays connected to the server so the directory shows
//! it as online, and accepts sessions directly from viewers the server has vouched for.

mod config;
pub mod desktop;
pub mod files;
mod flow;
#[cfg(windows)]
pub mod service;
mod session;
#[cfg(target_os = "linux")]
pub mod setup;
#[cfg(target_os = "linux")]
mod update;
mod video;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use cleandesk_proto::net::{connect, read_live, spawn_writer, tailnet_ip};
use cleandesk_proto::{
    Access, AgentToServer, CONTROL_LIMIT, DIRECTORY_VERSION, Hello, Login, LoginReply, Secret, ServerToAgent,
    read_msg, write_msg,
};
use tokio::net::TcpListener;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

pub use config::Config;
use desktop::Backend;
use desktop::tray::{Choice, Status, Tray};

/// How long a viewer has to use a ticket.
const TICKET_LIFETIME: Duration = Duration::from_secs(30);

pub(crate) struct Offer {
    ticket: Secret,
    pub viewer: String,
    pub access: Access,
    expires: Instant,
}

pub(crate) struct Agent {
    pub backend: Backend,
    offers: Mutex<Vec<Offer>>,
    /// Name of the connected viewer. Only one can connect at a time.
    pub active: Mutex<Option<String>>,
    config: Mutex<Config>,
    config_path: PathBuf,
    /// What the tray icon shows.
    status: watch::Sender<Status>,
    /// Set while there is a connection to the server.
    server: Mutex<Option<mpsc::Sender<AgentToServer>>>,
    /// Counts them.
    sessions: AtomicU64,
    /// The session that someone at the computer wants to end.
    pub ended: watch::Sender<u64>,
    pub files: files::Files,
}

impl Agent {
    fn add_offer(&self, offer: Offer) {
        let mut offers = lock(&self.offers);
        offers.retain(|offer| offer.expires > Instant::now());
        offers.push(offer);
    }

    pub fn asks_first(&self) -> bool {
        lock(&self.config).ask_first
    }

    /// Does what someone at the computer has chosen.
    fn choose(&self, choice: Choice) {
        let server = lock(&self.server).clone();
        match (choice, server) {
            (Choice::Disconnect(session), _) => _ = self.ended.send_replace(session),
            (Choice::Access(Access::Ask), server) => {
                info!("someone here wants to be asked first");
                self.set_ask_first(true);
                if let Some(server) = server {
                    // If this fails, the connection is about to end. The next login says it again.
                    let _ = server.try_send(AgentToServer::SetAccess(Access::Ask));
                }
            }
            // From a menu that was opened before. A new one does not offer this.
            (Choice::Access(Access::Unattended), _) if self.status.borrow().connected.is_some() => {
                warn!(
                    "not letting people in without asking: someone is connected, who could have chosen that"
                );
            }
            (Choice::Access(Access::Unattended), Some(server)) => {
                info!("someone here wants to let people in without asking");
                // Counts only once the server has confirmed it. Otherwise nobody would keep what was chosen before.
                if server.try_send(AgentToServer::SetAccess(Access::Unattended)).is_ok() {
                    self.status.send_modify(|status| status.releasing = true);
                }
            }
            (Choice::Access(Access::Unattended), None) => {
                warn!("not letting people in without asking: the server cannot be reached");
            }
        }
    }

    /// Notes what the server says is set for this computer.
    fn access_is(&self, access: Access) {
        if access == Access::Unattended && self.status.borrow().releasing {
            self.set_ask_first(false);
        }
        let access = if self.asks_first() { Access::Ask } else { access };
        self.status.send_modify(|status| status.access = Some(access));
    }

    fn set_ask_first(&self, ask_first: bool) {
        let mut config = lock(&self.config);
        config.ask_first = ask_first;
        // The computer can have been enrolled again since we started. That must not be undone, but being asked
        // has to count there too. The opposite does not, because the new server entry knows nothing of it.
        let saved = match Config::load(&self.config_path) {
            Ok(other) if other.id != config.id => {
                if other.ask_first && !ask_first {
                    warn!("this computer was enrolled again, so it will ask first after a restart");
                }
                let ask_first = other.ask_first || ask_first;
                Config { ask_first, ..other }.save(&self.config_path)
            }
            _ => config.save(&self.config_path),
        };
        if let Err(e) = saved {
            warn!("the choice is lost when the agent restarts: {e:#}");
        }
        drop(config);
        self.status.send_modify(|status| {
            (status.locked, status.releasing) = (ask_first, false);
            if ask_first {
                status.access = Some(Access::Ask);
            }
        });
    }

    /// Shows in the tray that someone is connected until the result is dropped.
    /// The number is for [`Self::ended`].
    pub fn show_connected(&self, name: &str) -> (u64, Connected<'_>) {
        let session = self.sessions.fetch_add(1, Ordering::Relaxed) + 1;
        self.status.send_modify(|status| status.connected = Some((session, name.to_owned())));
        (session, Connected(self))
    }

    /// Tickets work once, and only until they expire.
    pub fn redeem(&self, ticket: &Secret) -> Option<Offer> {
        let mut offers = lock(&self.offers);
        offers.retain(|offer| offer.expires > Instant::now());
        let index = offers.iter().position(|offer| offer.ticket == *ticket)?;
        let mut offer = offers.swap_remove(index);
        // Whatever the server says, and also if it was chosen after the offer came.
        if self.asks_first() {
            offer.access = Access::Ask;
        }
        Some(offer)
    }
}

pub(crate) struct Connected<'a>(&'a Agent);

impl Drop for Connected<'_> {
    fn drop(&mut self) {
        self.0.status.send_modify(|status| status.connected = None);
    }
}

/// Marks the connection to the server as usable until dropped.
struct Online<'a>(&'a Agent);

impl<'a> Online<'a> {
    fn new(agent: &'a Agent, server: mpsc::Sender<AgentToServer>) -> Self {
        *lock(&agent.server) = Some(server);
        agent.status.send_modify(|status| status.online = true);
        Self(agent)
    }
}

impl Drop for Online<'_> {
    fn drop(&mut self) {
        *lock(&self.0.server) = None;
        // Whether the server has heard of the last choice comes out at the next login.
        self.0.status.send_modify(|status| (status.online, status.releasing) = (false, false));
    }
}

/// Adds this computer to the directory using a one-time code from the server.
pub async fn enroll(server: &str, code: Secret, name: String, access: Access) -> Result<Config> {
    let login = Login::Enroll { code, name, os: os_name(), access };
    match log_in(server, login).await?.0 {
        LoginReply::Enrolled { id, key } => {
            Ok(Config { server: server.to_owned(), id, key, ask_first: false })
        }
        LoginReply::Refused(reason) => bail!(reason),
        other => bail!("unexpected reply from the server: {other:?}"),
    }
}

/// Runs until the listener fails. `path` is where the configuration comes from.
pub async fn run(config: Config, path: PathBuf, listener: TcpListener, backend: Backend) -> Result<()> {
    let mut address = listener.local_addr()?;
    if address.ip().is_unspecified() {
        // Listening on every address, but viewers need one they can use.
        address.set_ip(tailnet_ip().context("Tailscale is not running; use --bind with a specific address")?);
    }
    let address = address.to_string();
    let access = config.ask_first.then_some(Access::Ask);
    let (status_tx, status) =
        watch::channel(Status { access, locked: config.ask_first, ..Status::default() });
    let (choices_tx, mut choices) = mpsc::unbounded_channel();
    backend.show_tray(Tray { status, choices: choices_tx });
    let agent = Arc::new(Agent {
        config: Mutex::new(config),
        config_path: path,
        status: status_tx,
        server: Mutex::default(),
        sessions: AtomicU64::new(0),
        ended: watch::Sender::new(0),
        backend,
        offers: Mutex::default(),
        active: Mutex::default(),
        files: files::Files::default(),
    });
    let choose = async {
        while let Some(choice) = choices.recv().await {
            agent.choose(choice);
        }
        // There is no icon.
        std::future::pending().await
    };
    #[cfg(target_os = "linux")]
    if matches!(agent.backend, Backend::Native) {
        tokio::spawn(update::follow(agent.clone()));
    }
    tokio::select! {
        result = session::accept(agent.clone(), listener) => result,
        () = stay_connected(&agent, &address) => unreachable!("reconnects forever"),
        () = choose => unreachable!("never ends"),
    }
}

async fn stay_connected(agent: &Agent, address: &str) {
    let mut delay = Duration::from_secs(1);
    loop {
        let started = Instant::now();
        let Err(e) = serve_directory(agent, address).await;
        // A connection that lasted a while means the server is fine, so start over quickly.
        if started.elapsed() > Duration::from_secs(60) {
            delay = Duration::from_secs(1);
        }
        warn!("not connected to the server, retrying in {}s: {e:#}", delay.as_secs());
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(30));
    }
}

async fn serve_directory(agent: &Agent, address: &str) -> Result<std::convert::Infallible> {
    let config = lock(&agent.config).clone();
    let login = Login::Agent {
        id: config.id,
        key: config.key,
        os: os_name(),
        address: address.to_owned(),
        locked: config.ask_first,
    };
    let (reply, mut reader, writer) = log_in(&config.server, login).await?;
    match reply {
        LoginReply::Agent => info!("online, accepting sessions on {address}"),
        LoginReply::Refused(reason) => bail!(reason),
        other => bail!("unexpected reply from the server: {other:?}"),
    }

    let (tx, rx) = mpsc::channel(16);
    spawn_writer(writer, rx, AgentToServer::Ping);
    let _online = Online::new(agent, tx.clone());
    // Again, because it can have been chosen while we were logging in.
    if agent.asks_first() {
        tx.send(AgentToServer::SetAccess(Access::Ask)).await?;
    }
    loop {
        match read_live(&mut reader, CONTROL_LIMIT).await? {
            ServerToAgent::Ping => {}
            ServerToAgent::Access(access) => agent.access_is(access),
            ServerToAgent::Offer { offer, ticket, viewer, access } => {
                let expires = Instant::now() + TICKET_LIFETIME;
                agent.add_offer(Offer { ticket, viewer, access, expires });
                tx.send(AgentToServer::OfferReady { offer }).await.context("connection closed")?;
            }
        }
    }
}

async fn log_in(server: &str, login: Login) -> Result<(LoginReply, OwnedReadHalf, OwnedWriteHalf)> {
    let (mut reader, mut writer) = connect(server).await?.into_split();
    let exchange = async {
        write_msg(&mut writer, &Hello { version: DIRECTORY_VERSION }).await?;
        let hello: Hello = read_msg(&mut reader, CONTROL_LIMIT).await?;
        if let Some(reason) = hello.mismatch(DIRECTORY_VERSION) {
            bail!(reason);
        }
        write_msg(&mut writer, &login).await?;
        read_msg::<LoginReply>(&mut reader, CONTROL_LIMIT).await
    };
    let reply = tokio::time::timeout(Duration::from_secs(10), exchange)
        .await
        .context("the server did not answer")??;
    Ok((reply, reader, writer))
}

fn os_name() -> String {
    #[cfg(target_os = "linux")]
    if let Ok(release) = std::fs::read_to_string("/etc/os-release") {
        let name = release.lines().find_map(|line| line.strip_prefix("PRETTY_NAME="));
        if let Some(name) = name {
            return name.trim_matches('"').to_owned();
        }
    }
    #[cfg(target_os = "macos")]
    if let Ok(output) = std::process::Command::new("/usr/bin/sw_vers").arg("-productVersion").output() {
        return format!("macOS {}", String::from_utf8_lossy(&output.stdout).trim());
    }
    match std::env::consts::OS {
        "windows" => "Windows",
        "macos" => "macOS",
        other => other,
    }
    .to_owned()
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}
