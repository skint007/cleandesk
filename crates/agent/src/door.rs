//! Who has the last word on whether people get in without asking: whoever is at the computer. They can choose
//! to be asked, which nobody else can take back, and they can give that up again.

use std::path::PathBuf;
use std::sync::Mutex;

use cleandesk_proto::{Access, AgentToServer};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use crate::desktop::tray::Status;
use crate::{Config, lock};

pub(crate) struct Door {
    /// The state of all this, which is also what the tray icon shows. `locked` means that someone here chose to
    /// be asked, and `releasing` that they gave that up and the server has not confirmed it yet.
    status: watch::Sender<Status>,
    /// Keeps `locked` for the next start.
    config: Mutex<Config>,
    config_path: PathBuf,
    /// Set while there is a connection to the server.
    server: Mutex<Option<mpsc::Sender<AgentToServer>>>,
}

impl Door {
    /// `config_path` is where `config` comes from.
    /// `viewer` says whether the tray can open one.
    pub fn new(config: Config, config_path: PathBuf, viewer: bool) -> Self {
        let access = config.ask_first.then_some(Access::Ask);
        let status = Status { access, locked: config.ask_first, viewer, ..Status::default() };
        Self {
            status: watch::Sender::new(status),
            config: Mutex::new(config),
            config_path,
            server: Mutex::default(),
        }
    }

    pub fn status(&self) -> watch::Receiver<Status> {
        self.status.subscribe()
    }

    pub fn config(&self) -> Config {
        lock(&self.config).clone()
    }

    /// What really counts when the server says that this is set. Can change at any time, so look again when it
    /// matters.
    pub fn access(&self, server_says: Access) -> Access {
        if self.status.borrow().locked { Access::Ask } else { server_says }
    }

    /// Does what someone at the computer has chosen.
    pub fn choose(&self, access: Access) {
        let server = lock(&self.server).clone();
        match (access, server) {
            (Access::Ask, server) => {
                info!("someone here wants to be asked first");
                self.lock(true);
                if let Some(server) = server {
                    // If this fails, the connection is about to end. The next login says it again.
                    let _ = server.try_send(AgentToServer::SetAccess(Access::Ask));
                }
            }
            // From a menu that was opened before. A new one does not offer this.
            (Access::Unattended, _) if self.status.borrow().connected.is_some() => {
                warn!(
                    "not letting people in without asking: someone is connected, who could have chosen that"
                );
            }
            (Access::Unattended, Some(server)) => {
                info!("someone here wants to let people in without asking");
                // Counts only once the server has confirmed it. Otherwise nobody would keep what was chosen
                // before. Set first, because the answer can be quick.
                self.status.send_modify(|status| status.releasing = true);
                if server.try_send(AgentToServer::SetAccess(Access::Unattended)).is_err() {
                    self.status.send_modify(|status| status.releasing = false);
                }
            }
            (Access::Unattended, None) => {
                warn!("not letting people in without asking: the server cannot be reached");
            }
        }
    }

    /// Notes what the server says is set for this computer.
    pub fn server_says(&self, access: Access) {
        if access == Access::Unattended && self.status.borrow().releasing {
            self.lock(false);
        }
        let access = self.access(access);
        self.status.send_modify(|status| status.access = Some(access));
    }

    /// To be called after each login. Tells the server again what was chosen here, because that can have been
    /// while we were logging in. The connection counts as usable until the result is dropped.
    pub fn online(&self, server: mpsc::Sender<AgentToServer>) -> Online<'_> {
        *lock(&self.server) = Some(server.clone());
        self.status.send_modify(|status| status.online = true);
        if self.status.borrow().locked {
            // Has room, because nothing else was sent yet.
            let _ = server.try_send(AgentToServer::SetAccess(Access::Ask));
        }
        Online(self)
    }

    /// Notes that someone is connected until the result is dropped. `session` is its number.
    pub fn connected(&self, session: u64, name: &str) -> Connected<'_> {
        self.status.send_modify(|status| status.connected = Some((session, name.to_owned())));
        Connected(self)
    }

    fn lock(&self, ask_first: bool) {
        let update = || {
            self.status.send_modify(|status| {
                (status.locked, status.releasing) = (ask_first, false);
                if ask_first {
                    status.access = Some(Access::Ask);
                }
            });
        };
        // First, because saving can take a while, and nobody may slip in meanwhile.
        if ask_first {
            update();
        }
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
        if !ask_first {
            update();
        }
    }
}

pub(crate) struct Connected<'a>(&'a Door);

impl Drop for Connected<'_> {
    fn drop(&mut self) {
        self.0.status.send_modify(|status| status.connected = None);
    }
}

pub(crate) struct Online<'a>(&'a Door);

impl Drop for Online<'_> {
    fn drop(&mut self) {
        *lock(&self.0.server) = None;
        // Whether the server has heard of the last choice comes out at the next login.
        self.0.status.send_modify(|status| (status.online, status.releasing) = (false, false));
    }
}

#[cfg(test)]
mod tests {
    use Access::{Ask, Unattended};
    use cleandesk_proto::Secret;

    use super::*;

    struct Home {
        door: Door,
        folder: tempfile::TempDir,
    }

    impl Home {
        fn new(ask_first: bool) -> Self {
            let folder = tempfile::tempdir().unwrap();
            let path = folder.path().join("agent.json");
            let config = Config { server: "s".into(), id: "old".into(), key: Secret::generate(), ask_first };
            config.save(&path).unwrap();
            Self { door: Door::new(config, path, false), folder }
        }

        fn saved(&self) -> Config {
            Config::load(&self.folder.path().join("agent.json")).unwrap()
        }

        fn status(&self) -> Status {
            self.door.status.borrow().clone()
        }
    }

    /// What the server has been told since the last time.
    fn told(server: &mut mpsc::Receiver<AgentToServer>) -> Vec<Access> {
        std::iter::from_fn(|| server.try_recv().ok())
            .map(|msg| match msg {
                AgentToServer::SetAccess(access) => access,
                other => panic!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn being_asked_counts_immediately_and_for_good() {
        let home = Home::new(false);
        assert_eq!(home.door.access(Unattended), Unattended);
        // Also without a server.
        home.door.choose(Ask);
        assert_eq!(home.door.access(Unattended), Ask);
        assert!(home.saved().ask_first);
        // Whatever the server says.
        home.door.server_says(Unattended);
        assert_eq!((home.door.access(Unattended), home.status().access), (Ask, Some(Ask)));

        let (tx, mut server) = mpsc::channel(4);
        let _online = home.door.online(tx);
        assert_eq!(told(&mut server), [Ask]);
        assert_eq!(home.status(), Status { online: true, ..Home::new(true).status() });
    }

    #[test]
    #[cfg(unix)]
    fn being_asked_does_not_wait_for_the_disk() {
        let home = Home::new(false);
        let path = home.folder.path().join("agent.json");
        std::fs::remove_file(&path).unwrap();
        // Reading this waits until someone writes to it.
        assert!(std::process::Command::new("mkfifo").arg(&path).status().unwrap().success());
        std::thread::scope(|scope| {
            let choosing = scope.spawn(|| home.door.choose(Ask));
            let started = std::time::Instant::now();
            while home.door.access(Unattended) != Ask && started.elapsed().as_secs() < 5 {
                std::thread::yield_now();
            }
            let (access, saved) = (home.door.access(Unattended), choosing.is_finished());
            std::fs::write(&path, "").unwrap();
            assert_eq!((access, saved), (Ask, false));
        });
        assert!(home.saved().ask_first);
    }

    #[test]
    fn letting_people_in_needs_the_server() {
        let home = Home::new(true);
        home.door.choose(Unattended);
        assert!(home.status().locked && !home.status().releasing);

        let (tx, mut server) = mpsc::channel(4);
        let online = home.door.online(tx);
        home.door.choose(Unattended);
        assert_eq!(told(&mut server), [Ask, Unattended]);
        assert!(home.status().releasing);
        assert_eq!(home.door.access(Unattended), Ask);
        // An answer to something before that.
        home.door.server_says(Ask);
        assert!(home.status().releasing && home.saved().ask_first);
        home.door.server_says(Unattended);
        assert!(!home.status().releasing && !home.status().locked && !home.saved().ask_first);
        assert_eq!(home.door.access(Unattended), Unattended);
        // From now on, the server decides.
        home.door.server_says(Ask);
        assert_eq!((home.status().access, home.status().locked), (Some(Ask), false));
        drop(online);
        assert!(!home.status().online);
    }

    #[test]
    fn a_choice_that_the_server_did_not_confirm_is_forgotten() {
        let home = Home::new(true);
        let (tx, _server) = mpsc::channel(4);
        let online = home.door.online(tx);
        home.door.choose(Unattended);
        drop(online);
        // Set by an admin, who does not have the last word.
        home.door.server_says(Unattended);
        assert_eq!(home.door.access(Unattended), Ask);

        // Changing one's mind before the answer comes.
        let (tx, _server) = mpsc::channel(4);
        let _online = home.door.online(tx);
        home.door.choose(Unattended);
        home.door.choose(Ask);
        home.door.server_says(Unattended);
        assert_eq!(home.door.access(Unattended), Ask);

        // The connection has just ended.
        let (tx, server) = mpsc::channel(4);
        let _online = home.door.online(tx);
        drop(server);
        home.door.choose(Unattended);
        assert!(!home.status().releasing);
    }

    #[test]
    fn whoever_is_connected_cannot_choose() {
        let home = Home::new(true);
        let (tx, mut server) = mpsc::channel(4);
        let _online = home.door.online(tx);
        let connected = home.door.connected(7, "Anna");
        assert_eq!(home.status().connected, Some((7, "Anna".into())));
        home.door.choose(Unattended);
        assert_eq!(told(&mut server), [Ask]);
        assert!(!home.status().releasing);
        drop(connected);
        home.door.choose(Unattended);
        assert_eq!(told(&mut server), [Unattended]);
    }

    #[test]
    fn a_new_enrolment_is_not_undone() {
        let home = Home::new(false);
        let new = Config { id: "new".into(), ..home.saved() };
        new.save(&home.folder.path().join("agent.json")).unwrap();
        home.door.choose(Ask);
        assert_eq!((home.saved().id.as_str(), home.saved().ask_first), ("new", true));
        // Only the old entry was released.
        let (tx, _server) = mpsc::channel(4);
        let _online = home.door.online(tx);
        home.door.choose(Unattended);
        home.door.server_says(Unattended);
        assert_eq!(home.door.access(Unattended), Unattended);
        assert!(home.saved().ask_first);
    }
}
