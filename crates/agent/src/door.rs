//! Who has the last word on whether people get in without asking: whoever is at the computer. They can choose
//! to be asked, which nobody else can take back, and they can give that up again. They can also always let in single
//! people. Others can take that back, but not give it.

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use cleandesk_proto::{Access, AgentToServer, PersonId};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use crate::desktop::tray::{Allowed, Status};
use crate::{Config, Trusted, lock};

pub(crate) struct Door {
    /// The state of all this, which is also what the tray icon shows. `locked` means that someone here chose to
    /// be asked, and `releasing` that they gave that up and the server has not confirmed it yet.
    status: watch::Sender<Status>,
    /// Keeps `locked` and `always_allowed` for the next start.
    config: Mutex<Config>,
    config_path: PathBuf,
    /// Set while there is a connection to the server.
    server: Mutex<Option<mpsc::Sender<AgentToServer>>>,
    /// Counts those who were ever always allowed.
    numbers: AtomicU64,
    /// Who is always allowed, as the server was last told on this connection.
    said: Mutex<Option<Vec<PersonId>>>,
}

impl Door {
    /// `config_path` is where `config` comes from.
    /// `viewer` says whether the tray can open one.
    pub fn new(config: Config, config_path: PathBuf, viewer: bool) -> Self {
        let access = config.ask_first.then_some(Access::Ask);
        let numbers = AtomicU64::new(0);
        let always_allowed = config.always_allowed.iter().cloned();
        let always_allowed = always_allowed.map(|person| allowed(&numbers, person)).collect();
        let status = Status { access, locked: config.ask_first, always_allowed, viewer, ..Status::default() };
        Self {
            status: watch::Sender::new(status),
            config: Mutex::new(config),
            config_path,
            server: Mutex::default(),
            numbers,
            said: Mutex::default(),
        }
    }

    pub fn status(&self) -> watch::Receiver<Status> {
        self.status.subscribe()
    }

    pub fn config(&self) -> Config {
        lock(&self.config).clone()
    }

    /// Whether someone here has to allow it when `person` connects, given what the server says is set. Can change at
    /// any time, so look again when it matters.
    pub fn asks(&self, server_says: Access, person: &PersonId) -> bool {
        let status = self.status.borrow();
        (status.locked || server_says == Access::Ask)
            && !status.always_allowed.iter().any(|allowed| allowed.id == *person)
    }

    /// Does not ask about this person any more, as someone at the computer has chosen. The name has to be the one
    /// that the server knows, not what they call themselves.
    pub fn always_allow(&self, person: &PersonId, name: &str) {
        info!(name, "always allowed from now on");
        let person = allowed(&self.numbers, Trusted { id: person.clone(), name: name.to_owned() });
        self.change_allowed(|people| {
            people.retain(|other| other.id != person.id);
            people.push(person);
            true
        });
    }

    /// Asks about these again. A session that is already open goes on.
    pub fn ask_again(&self, which: impl Fn(&Allowed) -> bool) {
        self.change_allowed(|people| {
            let before = people.len();
            people.retain(|person| !which(person));
            people.len() != before
        });
    }

    /// `change` returns whether it did something.
    fn change_allowed(&self, change: impl FnOnce(&mut Vec<Allowed>) -> bool) {
        // First, because saving can take a while, and nobody may slip in meanwhile.
        self.status.send_if_modified(|status| change(&mut status.always_allowed));
        self.try_again();
    }

    /// Saves who is always allowed and tells the server, unless that was done already. To be called from time to time,
    /// in case it did not work before.
    pub fn try_again(&self) {
        let mut config = lock(&self.config);
        if config.always_allowed != self.always_allowed() {
            self.save(&mut config);
        }
        self.say(&config);
    }

    /// Tells the server who is always allowed, also if it should know.
    pub fn say_allowed(&self) {
        let config = lock(&self.config);
        *lock(&self.said) = None;
        self.say(&config);
    }

    /// Includes who is saved but should not be any more, because they would be back after a restart. Otherwise the server
    /// would forget that it has to take that back. `config` has to be locked by now, so that the newest is said last.
    fn say(&self, config: &Config) {
        let mut people: Vec<_> = self.always_allowed().into_iter().map(|person| person.id).collect();
        for person in &config.always_allowed {
            if !people.contains(&person.id) {
                people.push(person.id.clone());
            }
        }
        let mut said = lock(&self.said);
        if said.as_ref() != Some(&people)
            && let Some(server) = &*lock(&self.server)
            && server.try_send(AgentToServer::AlwaysAllowed(people.clone())).is_ok()
        {
            *said = Some(people);
        }
    }

    fn always_allowed(&self) -> Vec<Trusted> {
        let status = self.status.borrow();
        let people = status.always_allowed.iter();
        people.map(|person| Trusted { id: person.id.clone(), name: person.name.clone() }).collect()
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
        self.status.send_modify(|status| {
            status.access = Some(if status.locked { Access::Ask } else { access });
        });
    }

    /// To be called after each login. Tells the server again what was chosen here, because that can have been
    /// while we were logging in. The connection counts as usable until the result is dropped.
    pub fn online(&self, server: mpsc::Sender<AgentToServer>) -> Online<'_> {
        let config = lock(&self.config);
        *lock(&self.server) = Some(server.clone());
        *lock(&self.said) = None;
        self.status.send_modify(|status| status.online = true);
        if self.status.borrow().locked {
            // Has room, because nothing else was sent yet.
            let _ = server.try_send(AgentToServer::SetAccess(Access::Ask));
        }
        self.say(&config);
        Online(self)
    }

    /// Lets nobody in any more and takes the icon away, because the agent is about to end.
    pub fn close(&self) {
        self.status.send_modify(|status| status.closing = true);
    }

    pub fn is_closed(&self) -> bool {
        self.status.borrow().closing
    }

    /// Returns once [`Self::close`] was called.
    pub async fn closed(&self) {
        // Fails only when we are gone.
        let _ = self.status().wait_for(|status| status.closing).await;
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
        self.save(&mut config);
        drop(config);
        if !ask_first {
            update();
        }
    }

    /// Notes in `config` who is always allowed once that is saved.
    fn save(&self, config: &mut Config) {
        let new = Config { always_allowed: self.always_allowed(), ..config.clone() };
        // The computer can have been enrolled again since we started. That must not be undone, but being asked
        // has to count there too. The opposite does not, because the new server entry knows nothing of it. Neither
        // does whom to let in, because it can be another server, where the same IDs are other people.
        let saved = match Config::load(&self.config_path) {
            Ok(other) if other.id != config.id => {
                if other.ask_first && !config.ask_first {
                    warn!("this computer was enrolled again, so it will ask first after a restart");
                }
                let ask_first = other.ask_first || config.ask_first;
                Config { ask_first, ..other }.save(&self.config_path)
            }
            _ => new.save(&self.config_path),
        };
        match saved {
            Ok(()) => *config = new,
            Err(e) => warn!("the choice is lost when the agent restarts: {e:#}"),
        }
    }
}

fn allowed(numbers: &AtomicU64, Trusted { id, name }: Trusted) -> Allowed {
    Allowed { number: numbers.fetch_add(1, Ordering::Relaxed), id, name }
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
            let config = Config {
                server: "s".into(),
                id: "old".into(),
                key: Secret::generate(),
                ask_first,
                always_allowed: vec![],
            };
            config.save(&path).unwrap();
            Self { door: Door::new(config, path, false), folder }
        }

        fn saved(&self) -> Config {
            Config::load(&self.folder.path().join("agent.json")).unwrap()
        }

        fn status(&self) -> Status {
            self.door.status.borrow().clone()
        }

        /// What counts for a stranger while the server says that nobody asks.
        fn access(&self) -> Access {
            if self.door.asks(Unattended, &"stranger".into()) { Ask } else { Unattended }
        }

        /// Whether these get in without asking.
        fn lets_in(&self, people: [&str; 2]) -> [bool; 2] {
            people.map(|person| !self.door.asks(Ask, &person.into()))
        }
    }

    /// What the server has been told since the last time.
    fn told(server: &mut mpsc::Receiver<AgentToServer>) -> Vec<Access> {
        std::iter::from_fn(|| server.try_recv().ok())
            .filter_map(|msg| match msg {
                AgentToServer::SetAccess(access) => Some(access),
                AgentToServer::AlwaysAllowed(_) => None,
                other => panic!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn being_asked_counts_immediately_and_for_good() {
        let home = Home::new(false);
        assert_eq!(home.access(), Unattended);
        // Also without a server.
        home.door.choose(Ask);
        assert_eq!(home.access(), Ask);
        assert!(home.saved().ask_first);
        // Whatever the server says.
        home.door.server_says(Unattended);
        assert_eq!((home.access(), home.status().access), (Ask, Some(Ask)));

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
            while home.access() != Ask && started.elapsed().as_secs() < 5 {
                std::thread::yield_now();
            }
            let (access, saved) = (home.access(), choosing.is_finished());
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
        assert_eq!(home.access(), Ask);
        // An answer to something before that.
        home.door.server_says(Ask);
        assert!(home.status().releasing && home.saved().ask_first);
        home.door.server_says(Unattended);
        assert!(!home.status().releasing && !home.status().locked && !home.saved().ask_first);
        assert_eq!(home.access(), Unattended);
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
        assert_eq!(home.access(), Ask);

        // Changing one's mind before the answer comes.
        let (tx, _server) = mpsc::channel(4);
        let _online = home.door.online(tx);
        home.door.choose(Unattended);
        home.door.choose(Ask);
        home.door.server_says(Unattended);
        assert_eq!(home.access(), Ask);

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
    fn single_people_can_always_be_let_in() {
        let home = Home::new(true);
        let (anna, ben) = ("a".to_owned(), "b".to_owned());
        assert_eq!(home.lets_in(["a", "b"]), [false, false]);
        home.door.always_allow(&anna, "Anna");
        home.door.always_allow(&ben, "Ben");
        // Twice changes nothing.
        home.door.always_allow(&anna, "Anna");
        assert_eq!((home.lets_in(["a", "b"]), home.access()), ([true, true], Ask));
        let saved = |home: &Home| -> Vec<_> {
            home.saved().always_allowed.into_iter().map(|person| person.name).collect()
        };
        assert_eq!((saved(&home), home.saved().ask_first), (vec!["Ben".into(), "Anna".into()], true));

        // Also after a restart, and each server connection hears of it.
        let path = home.folder.path().join("agent.json");
        let home = Home { door: Door::new(home.saved(), path, false), folder: home.folder };
        assert_eq!(home.lets_in(["a", "b"]), [true, true]);
        let (tx, mut server) = mpsc::channel(8);
        let _online = home.door.online(tx);
        let mut told = || {
            let messages = std::iter::from_fn(|| server.try_recv().ok());
            let lists = messages.filter_map(|msg| match msg {
                AgentToServer::AlwaysAllowed(people) => Some(people.concat()),
                _ => None,
            });
            lists.collect::<Vec<_>>()
        };
        assert_eq!(told(), ["ba"]);

        // From a menu that was opened before Anna got a new number.
        let old = home.status().always_allowed[1].number;
        home.door.ask_again(|person| person.id == anna);
        assert_eq!((home.lets_in(["a", "b"]), saved(&home)), ([false, true], vec!["Ben".into()]));
        home.door.always_allow(&anna, "Anna");
        home.door.ask_again(|person| person.number == old);
        assert_eq!(home.lets_in(["a", "b"]), [true, true]);
        assert_eq!(told(), ["b", "ba"]);
        home.door.say_allowed();
        assert_eq!(told(), ["ba"]);
        // Choosing to be asked is about everyone else.
        home.door.choose(Ask);
        assert_eq!(home.lets_in(["a", "c"]), [true, false]);
    }

    #[test]
    fn the_server_hears_of_what_could_not_be_saved() {
        let home = Home::new(false);
        let (tx, mut server) = mpsc::channel(8);
        let _online = home.door.online(tx);
        let mut told = move || {
            std::iter::from_fn(|| server.try_recv().ok()).map(|msg| format!("{msg:?}")).collect::<Vec<_>>()
        };
        home.door.always_allow(&"a".into(), "Anna");
        assert_eq!(told(), ["AlwaysAllowed([])", "AlwaysAllowed([\"a\"])"]);
        // Nothing can be saved where there is a folder.
        let path = home.folder.path().join("agent.json");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        home.door.ask_again(|_| true);
        // Counts already. But it would be forgotten after a restart, so the server has to say it again.
        assert_eq!((home.lets_in(["a", "b"]), told()), ([false, false], vec![]));
        home.door.say_allowed();
        assert_eq!(told(), ["AlwaysAllowed([\"a\"])"]);
        // And this counts until then, so others have to see it.
        home.door.always_allow(&"b".into(), "Ben");
        let both = vec!["AlwaysAllowed([\"b\", \"a\"])".into()];
        assert_eq!((home.lets_in(["a", "b"]), told()), ([false, true], both));
        home.door.ask_again(|person| person.id == "b");
        assert_eq!(told(), ["AlwaysAllowed([\"a\"])"]);
        std::fs::remove_dir(&path).unwrap();
        home.door.try_again();
        assert_eq!((told(), home.saved().always_allowed), (vec!["AlwaysAllowed([])".into()], vec![]));
        home.door.try_again();
        assert!(told().is_empty());

        // The connection was busy.
        let (tx, mut server) = mpsc::channel(1);
        let _online = home.door.online(tx);
        home.door.always_allow(&"b".into(), "Ben");
        let mut heard = || server.try_recv().map(|msg| format!("{msg:?}"));
        assert_eq!(heard().unwrap(), "AlwaysAllowed([])");
        assert!(heard().is_err());
        home.door.try_again();
        assert_eq!(heard().unwrap(), "AlwaysAllowed([\"b\"])");
    }

    #[test]
    fn nobody_is_let_in_by_another_enrolment() {
        let home = Home::new(false);
        let new = Config { id: "new".into(), ..home.saved() };
        new.save(&home.folder.path().join("agent.json")).unwrap();
        home.door.always_allow(&"a".into(), "Anna");
        assert_eq!((home.saved().id.as_str(), home.saved().always_allowed), ("new", vec![]));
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
        assert_eq!(home.access(), Unattended);
        assert!(home.saved().ask_first);
    }
}
