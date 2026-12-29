//! Runs on a computer that can be controlled. Stays connected to the server so the directory shows
//! it as online, and accepts sessions directly from viewers the server has vouched for.

mod config;
pub mod desktop;
pub mod files;
mod flow;
#[cfg(windows)]
pub mod service;
mod session;
mod video;

use std::path::PathBuf;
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
use tokio::sync::{Notify, mpsc, watch};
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
    /// Someone at the computer wants the session to end.
    pub ended: Notify,
    pub files: files::Files,
}

impl Agent {
    fn add_offer(&self, offer: Offer) {
        let mut offers = lock(&self.offers);
        offers.retain(|offer| offer.expires > Instant::now());
        offers.push(offer);
    }

    fn asks_first(&self) -> bool {
        lock(&self.config).ask_first
    }

    /// Does what someone at the computer has chosen.
    fn choose(&self, choice: Choice) {
        match choice {
            Choice::Disconnect => self.ended.notify_waiters(),
            Choice::Access(access) => {
                let server = lock(&self.server).clone();
                if access == Access::Unattended && server.is_none() {
                    return warn!("not letting people in without asking: the server cannot be reached");
                }
                {
                    let mut config = lock(&self.config);
                    config.ask_first = access == Access::Ask;
                    if let Err(e) = config.save(&self.config_path) {
                        warn!("the choice is lost when the agent restarts: {e:#}");
                    }
                }
                info!(?access, "chosen at the computer");
                // Being asked is in effect now. The other only once the server confirms it.
                if access == Access::Ask {
                    self.show_access(access);
                }
                if let Some(server) = server {
                    // If this fails, the connection is about to end. The next login says it again, or shows that
                    // it is still as before.
                    let _ = server.try_send(AgentToServer::SetAccess(access));
                }
            }
        }
    }

    fn show_access(&self, access: Access) {
        self.status.send_modify(|status| status.access = Some(access));
    }

    /// Shows in the tray that someone is connected until the result is dropped.
    pub fn show_connected(&self, name: &str) -> Connected<'_> {
        self.status.send_modify(|status| status.connected = Some(name.to_owned()));
        Connected(self)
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
        self.0.status.send_modify(|status| status.online = false);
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
    let (status_tx, status) = watch::channel(Status { access, ..Status::default() });
    let (choices_tx, mut choices) = mpsc::unbounded_channel();
    backend.show_tray(Tray { status, choices: choices_tx });
    let agent = Arc::new(Agent {
        config: Mutex::new(config),
        config_path: path,
        status: status_tx,
        server: Mutex::default(),
        ended: Notify::new(),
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
            ServerToAgent::Access(access) => {
                agent.show_access(if agent.asks_first() { Access::Ask } else { access });
            }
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
