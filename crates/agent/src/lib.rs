//! Runs on a computer that can be controlled. Stays connected to the server so the directory shows
//! it as online, and accepts sessions directly from viewers the server has vouched for.

pub mod call;
pub mod chat;
mod config;
mod control;
pub mod desktop;
mod door;
pub mod files;
mod flow;
#[cfg(windows)]
mod launcher;
#[cfg(windows)]
mod manners;
#[cfg(windows)]
pub mod service;
mod session;
#[cfg(target_os = "linux")]
pub mod setup;
mod shared;
mod sound;
pub mod update;
mod video;
mod window;

use std::any::Any;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use cleandesk_proto::net::{self, VersionMismatch, read_live, spawn_writer};
use cleandesk_proto::{
    Access, AgentToServer, CONTROL_LIMIT, DIRECTORY_VERSION, Login, LoginReply, PersonId, SESSION_VERSION,
    Secret, ServerToAgent,
};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc, watch};
use tracing::{info, warn};

pub use config::{Config, Trusted, data_dir};
use desktop::Backend;
use desktop::tray::{Choice, Connected, Tray};
use door::Door;
use shared::SharedDesktop;

/// How long a viewer has to use a ticket.
const TICKET_LIFETIME: Duration = Duration::from_secs(30);

pub(crate) struct Offer {
    ticket: Secret,
    pub person: PersonId,
    /// Their name.
    pub viewer: String,
    /// What the server had looked up for this offer. Ask [`Door::asks`] what counts.
    pub access: Access,
    /// The server says that they are an admin or the owner of this computer. That counts for the whole session.
    pub takes_over: bool,
    expires: Instant,
}

pub(crate) struct Agent {
    pub backend: Backend,
    /// What the sessions have of it. Only open while there is one.
    pub desktop: Arc<SharedDesktop>,
    offers: Mutex<Vec<Offer>>,
    /// The sessions, also those that are only about to start or to end. As many as [`Backend::most_people`].
    pub active: Mutex<Vec<Active>>,
    pub door: Arc<Door>,
    /// Counts them.
    sessions: AtomicU64,
    /// The sessions that have to end, and why. Each one is in here until it is over.
    pub ended: watch::Sender<HashMap<u64, &'static str>>,
    /// One for everybody.
    pub chat: chat::Chat,
    /// The session whose viewer someone at the computer wants to talk to. Also sent if it is the same again.
    pub call: watch::Sender<u64>,
    /// Takes the viewer's connection for that.
    pub lines: Arc<call::Lines>,
    pub files: files::Files,
    pub sounds: sound::Sounds,
    note: tokio::sync::Mutex<Note>,
    /// Held while someone is asked whether to quit.
    quitting: tokio::sync::Mutex<()>,
}

/// What shows at the computer who is connected.
#[derive(Default)]
struct Note {
    people: Vec<Connected>,
    /// The note goes away with this.
    shown: Option<Box<dyn Any + Send>>,
}

/// A session that takes a place.
pub(crate) struct Active {
    pub number: u64,
    pub person: PersonId,
    /// The name of their viewer.
    pub viewer: String,
}

/// Why a session is over that someone at the computer has ended.
const ENDED: &str = "the session was ended at the computer";

impl Agent {
    fn new(door: Arc<Door>, backend: Backend) -> Self {
        Self {
            door,
            sessions: AtomicU64::new(0),
            ended: watch::Sender::default(),
            note: tokio::sync::Mutex::default(),
            chat: chat::Chat::default(),
            call: watch::Sender::new(0),
            lines: Arc::default(),
            backend,
            desktop: Arc::default(),
            offers: Mutex::default(),
            active: Mutex::default(),
            files: files::Files::default(),
            sounds: sound::Sounds::default(),
            quitting: tokio::sync::Mutex::default(),
        }
    }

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
            Choice::Disconnect(session) => self.end([session], ENDED),
            Choice::DisconnectAll => self.end_all(),
            Choice::Chat(session) => self.chat.open(Some(session)),
            Choice::ChatWithAll => self.chat.open(None),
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
        if !self.connected().is_empty() {
            // Who is there can change while another question is open.
            let question = async {
                match self.connected() {
                    nobody if nobody.is_empty() => Ok(true),
                    people => self.backend.confirm_quit(&people).await,
                }
            };
            match self.desktop.ask(question).await {
                Ok(true) => {}
                Ok(false) => return false,
                Err(e) => {
                    warn!("not quitting while somebody is connected: {e:#}");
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
            while !lock(&self.active).is_empty() {
                self.end_all();
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        if tokio::time::timeout(Duration::from_secs(5), end).await.is_err() {
            warn!("not all sessions end, quitting anyway");
        }
        self.door.finish().await;
        // For the icon.
        tokio::time::sleep(Duration::from_millis(300)).await;
        true
    }

    /// Ends these sessions, unless they are over already.
    pub fn end(&self, sessions: impl IntoIterator<Item = u64>, why: &'static str) {
        let active = lock(&self.active);
        let is_there = |session: &u64| active.iter().any(|other| other.number == *session);
        let sessions: Vec<_> = sessions.into_iter().filter(is_there).collect();
        self.ended.send_if_modified(|ended| {
            let before = ended.len();
            for session in sessions {
                ended.entry(session).or_insert(why);
            }
            ended.len() != before
        });
    }

    /// Ends the sessions of all who are connected.
    fn end_all(&self) {
        self.end(self.connected().into_iter().map(|person| person.session), ENDED);
    }

    /// Who is connected.
    pub fn connected(&self) -> Vec<Connected> {
        self.door.status().borrow().connected.clone()
    }

    /// Makes sure that whoever is at the computer can see who is connected.
    pub async fn show_connected(&self) {
        let mut note = self.note.lock().await;
        let people = self.connected();
        if people == note.people {
            return;
        }
        // The one before only goes once the new one is there, so nobody is connected without a sign of it.
        note.shown = match &people[..] {
            [] => None,
            people => Some(self.backend.announce(desktop::announcement(people)).await),
        };
        note.people = people;
    }

    /// Keeps the note and the tray up to date.
    async fn follow_sessions(&self) {
        let (mut status, mut control) = (self.door.status(), self.desktop.follow());
        loop {
            self.show_connected().await;
            self.door.calls(control.borrow_and_update().is_calling());
            tokio::select! {
                Ok(()) = status.changed() => {}
                Ok(()) = control.changed() => {}
                else => return,
            }
        }
    }

    /// The number of a new session, also for [`Self::ended`].
    pub fn next_session(&self) -> u64 {
        self.sessions.fetch_add(1, Ordering::Relaxed) + 1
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

/// Runs until someone at the computer quits. `path` is where the configuration comes from. `listener` can take its time,
/// for example until Tailscale is connected. Whoever is at the computer can already see the icon and choose meanwhile.
pub async fn run(
    config: Config,
    path: PathBuf,
    listener: impl Future<Output = TcpListener>,
    backend: Backend,
) -> Result<()> {
    let door = Arc::new(Door::new(config, path, backend.has_viewer()));
    let (choices_tx, mut choices) = mpsc::unbounded_channel();
    backend.show_tray(Tray { status: door.status(), choices: choices_tx });
    let agent = Arc::new(Agent::new(door, backend));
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
    let follow_sessions = async {
        agent.follow_sessions().await;
        std::future::pending().await
    };
    // Goes on after this function, because quitting stops the service, which ends us in the same way.
    #[cfg(unix)]
    tokio::spawn(end_when_told(agent.door.clone()));
    let serve = async {
        let listener = listener.await;
        let bound = listener.local_addr()?;
        // Viewers need an address they can use, also if we listen on every one.
        let address = loop {
            match net::reachable(bound) {
                Some(address) => break address.to_string(),
                None => warn!("Tailscale is not running; retrying in 5s"),
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        };
        let sessions = net::listen(listener, SESSION_VERSION, {
            let agent = agent.clone();
            move |first, halves, place| session::serve(agent.clone(), first, halves, place)
        });
        tokio::select! {
            never = sessions => Ok(never),
            () = stay_connected(&agent, &address) => unreachable!("reconnects forever"),
        }
    };
    tokio::select! {
        result = serve => result.map(|never| match never {}),
        never = agent.door.keep() => match never {},
        () = choose => unreachable!("never ends"),
        () = follow_sessions => unreachable!("never ends"),
        () = quit.notified() => {
            info!("someone here has quit CleanDesk");
            Ok(())
        }
    }
}

/// Ends the program when the system says so, for example because `cleandesk-agent setup` starts the service again. What
/// someone has just chosen is saved first.
#[cfg(unix)]
async fn end_when_told(door: Arc<Door>) {
    use tokio::signal::unix::{SignalKind, signal};

    // Without this, the signal ends us right away.
    let Ok(mut told) = signal(SignalKind::terminate()) else { return };
    told.recv().await;
    door.finish().await;
    std::process::exit(0);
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
        id: config.id.clone(),
        key: config.key.clone(),
        os: os_name(),
        address: address.to_owned(),
        locked: agent.door.is_locked().await?,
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
            ServerToAgent::Ping => {}
            ServerToAgent::Access(access) => agent.door.server_says(access),
            ServerToAgent::AskAgain(people) => {
                agent.door.ask_again(|person| people.contains(&person.id));
                agent.door.say_allowed();
            }
            ServerToAgent::Offer { offer, ticket, person, viewer, access, takes_over } => {
                let expires = Instant::now() + TICKET_LIFETIME;
                agent.add_offer(Offer { ticket, person, viewer, access, takes_over: takes_over.0, expires });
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

#[cfg(test)]
mod tests {
    use desktop::{Answer, OwnKeyboard, OwnPhone};

    use super::*;

    #[tokio::test]
    async fn whoever_is_there_can_choose_before_tailscale_is_connected() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("agent.json");
        let config = Config {
            server: "127.0.0.1:1".into(),
            id: "pc".into(),
            key: Secret::generate(),
            ask_first: false,
            always_allowed: Vec::new(),
        };
        config.save(&path).unwrap();
        let (tray, mut trays) = mpsc::unbounded_channel();
        let input = mpsc::unbounded_channel().0;
        let (keyboard, phone) = (OwnKeyboard::default(), OwnPhone::default());
        let backend = Backend::TestPattern { people: 1, answer: Answer::No, input, tray, keyboard, phone };
        let agent = tokio::spawn(run(config, path.clone(), std::future::pending(), backend));
        let test = async {
            let tray = trays.recv().await.unwrap();
            tray.choices.send(Choice::Access(Access::Ask)).unwrap();
            // Right after that, so it may still be being saved.
            tray.choices.send(Choice::Quit).unwrap();
            agent.await.unwrap().unwrap();
            assert!(tray.status.borrow().locked && tray.status.borrow().closing);
        };
        tokio::time::timeout(Duration::from_secs(20), test).await.unwrap();
        assert!(Config::load(&path).unwrap().ask_first);
    }
}
