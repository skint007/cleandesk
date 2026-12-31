//! Runs on a computer that can be controlled. Stays connected to the server so the directory shows
//! it as online, and accepts sessions directly from viewers the server has vouched for.

pub mod call;
pub mod chat;
mod config;
pub mod desktop;
mod door;
pub mod files;
mod flow;
#[cfg(windows)]
mod launcher;
#[cfg(windows)]
pub mod service;
mod session;
#[cfg(target_os = "linux")]
pub mod setup;
mod sound;
pub mod update;
mod video;
mod window;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use cleandesk_proto::net::{self, VersionMismatch, read_live, spawn_writer, tailnet_ip};
use cleandesk_proto::{
    Access, AgentToServer, CONTROL_LIMIT, DIRECTORY_VERSION, Login, LoginReply, PersonId, SESSION_VERSION,
    Secret, ServerToAgent,
};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc, watch};
use tracing::{info, warn};

pub use config::{Config, Trusted, data_dir};
use desktop::Backend;
use desktop::tray::{Choice, Tray};
use door::{Connected, Door};

/// How long a viewer has to use a ticket.
const TICKET_LIFETIME: Duration = Duration::from_secs(30);

pub(crate) struct Offer {
    ticket: Secret,
    pub person: PersonId,
    /// Their name.
    pub viewer: String,
    /// What the server says. Ask [`Door::asks`] what counts.
    pub access: Access,
    expires: Instant,
}

pub(crate) struct Agent {
    pub backend: Backend,
    offers: Mutex<Vec<Offer>>,
    /// Name of the connected viewer. Only one can connect at a time.
    pub active: Mutex<Option<String>>,
    pub door: Door,
    /// Counts them.
    sessions: AtomicU64,
    /// The session that someone at the computer wants to end.
    pub ended: watch::Sender<u64>,
    /// The session whose chat someone at the computer wants to see. Also sent if it is the same again.
    pub chat: watch::Sender<u64>,
    /// The same for talking to the viewer.
    pub call: watch::Sender<u64>,
    /// Takes the viewer's connection for that.
    pub lines: call::Lines,
    pub files: files::Files,
    pub sound: sound::Turns,
    /// Held while someone is asked whether to quit.
    quitting: tokio::sync::Mutex<()>,
}

impl Agent {
    fn add_offer(&self, offer: Offer) {
        let mut offers = lock(&self.offers);
        offers.retain(|offer| offer.expires > Instant::now());
        offers.push(offer);
    }

    /// Whether a viewer was told to connect and has not done so yet.
    fn is_expecting(&self) -> bool {
        lock(&self.offers).iter().any(|offer| offer.expires > Instant::now())
    }

    /// Does what someone at the computer has chosen, except for quitting.
    fn choose(&self, choice: Choice) {
        match choice {
            Choice::Disconnect(session) => _ = self.ended.send_replace(session),
            Choice::Chat(session) => _ = self.chat.send_replace(session),
            Choice::Call(session) => _ = self.call.send_replace(session),
            Choice::Access(access) => self.door.choose(access),
            Choice::AskAgain(number) => self.door.ask_again(|person| person.number == number),
            Choice::OpenViewer => desktop::viewer::open(None),
            Choice::Quit => {}
        }
    }

    /// Gets ready to end, because someone at the computer wants that. Returns `false` if they have changed their mind.
    async fn quit(&self) -> bool {
        // They may click again while the question is there.
        let Ok(_asking) = self.quitting.try_lock() else { return false };
        let status = self.door.status();
        let connected = || status.borrow().connected.clone();
        if let Some((_, name)) = connected() {
            match self.backend.confirm_quit(&name).await {
                Ok(true) => {}
                Ok(false) => return false,
                Err(e) => {
                    warn!("not quitting while {name} is connected: {e:#}");
                    return false;
                }
            }
        }
        // Waits while an update is being put in place. That ends us itself.
        let active = lock(&self.active);
        self.door.close();
        drop(active);
        // In good order, or a key that the viewer holds down would stay pressed.
        let end = async {
            while lock(&self.active).is_some() {
                if let Some((session, _)) = connected() {
                    self.ended.send_replace(session);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        if tokio::time::timeout(Duration::from_secs(5), end).await.is_err() {
            warn!("the session does not end, quitting anyway");
        }
        // For the icon.
        tokio::time::sleep(Duration::from_millis(300)).await;
        true
    }

    /// Shows in the tray that someone is connected until the result is dropped.
    /// The number is for [`Self::ended`].
    pub fn show_connected(&self, name: &str) -> (u64, Connected<'_>) {
        let session = self.sessions.fetch_add(1, Ordering::Relaxed) + 1;
        (session, self.door.connected(session, name))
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
    match net::ask(server, DIRECTORY_VERSION, &login).await?.0 {
        LoginReply::Enrolled { id, key } => {
            Ok(Config { server: server.to_owned(), id, key, ask_first: false, always_allowed: Vec::new() })
        }
        LoginReply::Refused(reason) => bail!(reason),
        other => bail!("unexpected reply from the server: {other:?}"),
    }
}

/// Runs until someone at the computer quits. `path` is where the configuration comes from.
pub async fn run(config: Config, path: PathBuf, listener: TcpListener, backend: Backend) -> Result<()> {
    let mut address = listener.local_addr()?;
    if address.ip().is_unspecified() {
        // Listening on every address, but viewers need one they can use.
        address.set_ip(tailnet_ip().context("Tailscale is not running; use --bind with a specific address")?);
    }
    let address = address.to_string();
    let door = Door::new(config, path, backend.has_viewer());
    let (choices_tx, mut choices) = mpsc::unbounded_channel();
    backend.show_tray(Tray { status: door.status(), choices: choices_tx });
    let agent = Arc::new(Agent {
        door,
        sessions: AtomicU64::new(0),
        ended: watch::Sender::new(0),
        chat: watch::Sender::new(0),
        call: watch::Sender::new(0),
        lines: call::Lines::default(),
        backend,
        offers: Mutex::default(),
        active: Mutex::default(),
        files: files::Files::default(),
        sound: sound::Turns::default(),
        quitting: tokio::sync::Mutex::default(),
    });
    let quit = Arc::new(Notify::new());
    let choose = async {
        while let Some(choice) = choices.recv().await {
            if choice == Choice::Quit {
                let (agent, quit) = (agent.clone(), quit.clone());
                // Other choices still count while someone is asked.
                tokio::spawn(async move {
                    if agent.quit().await {
                        quit.notify_one();
                    }
                });
            } else {
                agent.choose(choice);
            }
        }
        // There is no icon.
        std::future::pending().await
    };
    tokio::spawn(update::stay_current(agent.clone()));
    let sessions = net::listen(listener, SESSION_VERSION, {
        let agent = agent.clone();
        move |first, halves, place| session::serve(agent.clone(), first, halves, place)
    });
    tokio::select! {
        never = sessions => match never {},
        () = stay_connected(&agent, &address) => unreachable!("reconnects forever"),
        () = choose => unreachable!("never ends"),
        () = quit.notified() => {
            info!("someone here has quit CleanDesk");
            Ok(())
        }
    }
}

async fn stay_connected(agent: &Agent, address: &str) {
    let mut delay = Duration::from_secs(1);
    loop {
        let started = Instant::now();
        let Err(e) = serve_directory(agent, address).await;
        update::OTHER_PROTOCOL.store(e.is::<VersionMismatch>(), Ordering::Relaxed);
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
    let config = agent.door.config();
    let login = Login::Agent {
        id: config.id,
        key: config.key,
        os: os_name(),
        address: address.to_owned(),
        locked: config.ask_first,
        version: env!("CARGO_PKG_VERSION").into(),
    };
    let (reply, (mut reader, writer)) = net::ask(&config.server, DIRECTORY_VERSION, &login).await?;
    match reply {
        LoginReply::Agent => info!("online, accepting sessions on {address}"),
        LoginReply::Refused(reason) => bail!(reason),
        other => bail!("unexpected reply from the server: {other:?}"),
    }

    let (tx, rx) = mpsc::channel(16);
    spawn_writer(writer, rx, AgentToServer::Ping);
    let _online = agent.door.online(tx.clone());
    update::OTHER_PROTOCOL.store(false, Ordering::Relaxed);
    loop {
        match read_live(&mut reader, CONTROL_LIMIT).await? {
            ServerToAgent::Ping => agent.door.try_again(),
            ServerToAgent::Access(access) => agent.door.server_says(access),
            ServerToAgent::AskAgain(people) => {
                agent.door.ask_again(|person| people.contains(&person.id));
                agent.door.say_allowed();
            }
            ServerToAgent::Offer { offer, ticket, person, viewer, access } => {
                let expires = Instant::now() + TICKET_LIFETIME;
                agent.add_offer(Offer { ticket, person, viewer, access, expires });
                tx.send(AgentToServer::OfferReady { offer }).await.context("connection closed")?;
            }
        }
    }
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
