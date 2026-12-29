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
use tokio::sync::mpsc;
use tracing::{info, warn};

pub use config::Config;
use desktop::Backend;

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
    pub files: files::Files,
}

impl Agent {
    fn add_offer(&self, offer: Offer) {
        let mut offers = lock(&self.offers);
        offers.retain(|offer| offer.expires > Instant::now());
        offers.push(offer);
    }

    /// Tickets work once, and only until they expire.
    pub fn redeem(&self, ticket: &Secret) -> Option<Offer> {
        let mut offers = lock(&self.offers);
        offers.retain(|offer| offer.expires > Instant::now());
        let index = offers.iter().position(|offer| offer.ticket == *ticket)?;
        Some(offers.swap_remove(index))
    }
}

/// Adds this computer to the directory using a one-time code from the server.
pub async fn enroll(server: &str, code: Secret, name: String, access: Access) -> Result<Config> {
    let login = Login::Enroll { code, name, os: os_name(), access };
    match log_in(server, login).await?.0 {
        LoginReply::Enrolled { id, key } => Ok(Config { server: server.to_owned(), id, key }),
        LoginReply::Refused(reason) => bail!(reason),
        other => bail!("unexpected reply from the server: {other:?}"),
    }
}

/// Runs until the listener fails.
pub async fn run(config: Config, listener: TcpListener, backend: Backend) -> Result<()> {
    let mut address = listener.local_addr()?;
    if address.ip().is_unspecified() {
        // Listening on every address, but viewers need one they can use.
        address.set_ip(tailnet_ip().context("Tailscale is not running; use --bind with a specific address")?);
    }
    let address = address.to_string();
    let agent = Arc::new(Agent {
        backend,
        offers: Mutex::default(),
        active: Mutex::default(),
        files: files::Files::default(),
    });
    tokio::select! {
        result = session::accept(agent.clone(), listener) => result,
        () = stay_connected(&agent, &config, &address) => unreachable!("reconnects forever"),
    }
}

async fn stay_connected(agent: &Agent, config: &Config, address: &str) {
    let mut delay = Duration::from_secs(1);
    loop {
        let started = Instant::now();
        let Err(e) = serve_directory(agent, config, address).await;
        // A connection that lasted a while means the server is fine, so start over quickly.
        if started.elapsed() > Duration::from_secs(60) {
            delay = Duration::from_secs(1);
        }
        warn!("not connected to the server, retrying in {}s: {e:#}", delay.as_secs());
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(30));
    }
}

async fn serve_directory(agent: &Agent, config: &Config, address: &str) -> Result<std::convert::Infallible> {
    let login = Login::Agent {
        id: config.id.clone(),
        key: config.key.clone(),
        os: os_name(),
        address: address.to_owned(),
    };
    let (reply, mut reader, writer) = log_in(&config.server, login).await?;
    match reply {
        LoginReply::Agent => info!("online, accepting sessions on {address}"),
        LoginReply::Refused(reason) => bail!(reason),
        other => bail!("unexpected reply from the server: {other:?}"),
    }

    let (tx, rx) = mpsc::channel(16);
    spawn_writer(writer, rx, AgentToServer::Ping);
    loop {
        match read_live(&mut reader, CONTROL_LIMIT).await? {
            ServerToAgent::Ping => {}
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
