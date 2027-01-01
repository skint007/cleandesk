//! Who has the last word on whether people get in without asking: whoever is at the computer. They can choose
//! to be asked, which nobody else can take back, and they can give that up again. They can also always let in single
//! people. Others can take that back, but not give it.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::Result;
use cleandesk_proto::{Access, AgentToServer, PersonId};
use tokio::sync::{Notify, mpsc, watch};
use tracing::{info, warn};

use crate::desktop::tray::{Allowed, Status};
use crate::{Config, Trusted, lock};

/// How long to wait after something could not be saved or said.
const TRY_AGAIN: Duration = Duration::from_secs(10);

/// What is chosen counts at once. [`Self::keep`] then saves it and tells the server, so nobody else has to wait for
/// the disk.
pub(crate) struct Door {
    /// The state of all this, which is also what the tray icon shows. `locked` means that someone here chose to
    /// be asked, and `releasing` that they gave that up and the server has not confirmed it yet.
    status: watch::Sender<Status>,
    /// As it was when we started.
    config: Config,
    /// What is kept for the next start. Locked while that is written, which can take a while. Comes before `server`
    /// if both are needed.
    saved: Mutex<Config>,
    config_path: PathBuf,
    server: Mutex<Server>,
    /// Counts those who were ever always allowed.
    numbers: AtomicU64,
    /// There is something to save or to say.
    changed: Notify,
    /// The sessions that are open, and the names of who is connected.
    connected: Mutex<Vec<(u64, String)>>,
}

#[derive(Default)]
struct Server {
    /// Set while there is one.
    connection: Option<mpsc::Sender<AgentToServer>>,
    /// What it has said last on this connection. Another one says nothing about now, because an admin can have changed
    /// it in between.
    says: Option<Access>,
    /// What someone here has chosen, until the server was told.
    choice: Option<Access>,
    /// Who is always allowed, as the server was last told on this connection.
    said: Option<Vec<PersonId>>,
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
            saved: Mutex::new(config.clone()),
            config,
            config_path,
            server: Mutex::default(),
            numbers,
            changed: Notify::new(),
            connected: Mutex::default(),
        }
    }

    pub fn status(&self) -> watch::Receiver<Status> {
        self.status.subscribe()
    }

    /// As it was when we started. What was chosen since is in [`Self::status`].
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Whether someone here chose to be asked, for telling the server at a login. Tries to save it first, like
    /// everything that the server hears of.
    pub async fn is_locked(self: &Arc<Self>) -> Result<bool> {
        let door = self.clone();
        let save = move || {
            let mut saved = lock(&door.saved);
            let new = door.chosen();
            door.save(&mut saved, &new);
            new.ask_first
        };
        Ok(tokio::task::spawn_blocking(save).await?)
    }

    /// Whether someone here has to allow it when `person` connects. Can change at any time, so look again when it
    /// matters.
    ///
    /// `offered` is what came with the offer. The server can have said something else before that or since, because
    /// the two take different ways and can overtake each other. So nobody gets in unless both agree.
    pub fn asks(&self, offered: Access, person: &PersonId) -> bool {
        let server = lock(&self.server);
        let status = self.status.borrow();
        let is_open =
            !status.locked && offered == Access::Unattended && server.says == Some(Access::Unattended);
        !is_open && !status.always_allowed.iter().any(|allowed| allowed.id == *person)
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
        self.status.send_if_modified(|status| change(&mut status.always_allowed));
        self.changed.notify_one();
    }

    /// Tells the server who is always allowed, also if it should know.
    pub fn say_allowed(&self) {
        lock(&self.server).said = None;
        self.changed.notify_one();
    }

    /// Saves what is chosen and tells the server, and keeps trying if that does not work.
    pub async fn keep(self: &Arc<Self>) -> std::convert::Infallible {
        loop {
            let door = self.clone();
            let done = tokio::task::spawn_blocking(move || door.save_and_say()).await;
            let changed = self.changed.notified();
            if matches!(done, Ok(true)) {
                changed.await;
            } else {
                let _ = tokio::time::timeout(TRY_AGAIN, changed).await;
            }
        }
    }

    /// Returns whether nothing is left to do.
    fn save_and_say(&self) -> bool {
        // Before looking at what there is to save, so that nothing is said that was not saved before.
        let choice = lock(&self.server).choice;
        let mut saved = lock(&self.saved);
        let new = self.chosen();
        let is_saved = self.save(&mut saved, &new);
        // Also if it could not be saved, because then the server is the only one who can remember it.
        self.say(choice, &new, &saved) && is_saved
    }

    /// For whoever is about to end the agent: saves what is not saved yet. Nothing is written while the result is
    /// kept. `None` if it cannot be saved, so the choice would be lost.
    pub fn settle(&self) -> Option<MutexGuard<'_, Config>> {
        let mut saved = lock(&self.saved);
        self.save(&mut saved, &self.chosen()).then_some(saved)
    }

    /// Saves what is not saved yet, before the agent ends. Takes as long as the disk does, because otherwise a choice
    /// would be undone.
    pub async fn finish(self: &Arc<Self>) {
        let door = self.clone();
        let saved = tokio::task::spawn_blocking(move || door.settle().is_some()).await;
        if !matches!(saved, Ok(true)) {
            warn!("the last choice could not be saved, ending anyway");
        }
    }

    /// What should be there at the next start.
    fn chosen(&self) -> Config {
        let status = self.status.borrow();
        let people = status.always_allowed.iter();
        let always_allowed =
            people.map(|person| Trusted { id: person.id.clone(), name: person.name.clone() }).collect();
        Config { ask_first: status.locked, always_allowed, ..self.config.clone() }
    }

    /// Returns whether `new` is saved now. The tray says so if not.
    fn save(&self, saved: &mut Config, new: &Config) -> bool {
        let is_new = (saved.ask_first, &saved.always_allowed) != (new.ask_first, &new.always_allowed);
        let result = if is_new { self.write(new) } else { Ok(()) };
        let is_saved = result.is_ok();
        let changed = self
            .status
            .send_if_modified(|status| std::mem::replace(&mut status.unsaved, !is_saved) == is_saved);
        match result {
            Ok(()) => *saved = new.clone(),
            // Once is enough for the log.
            Err(e) if changed => warn!("the choice is lost if the agent restarts now, trying again: {e:#}"),
            Err(_) => {}
        }
        is_saved
    }

    fn write(&self, new: &Config) -> Result<()> {
        let _changing = Config::lock(&self.config_path)?;
        // The computer can have been enrolled again since we started. That must not be undone, but being asked
        // has to count there too. The opposite does not, because the new server entry knows nothing of it. Neither
        // does whom to let in, because it can be another server, where the same IDs are other people.
        match Config::load(&self.config_path) {
            Ok(other) if other.id != new.id => {
                if other.ask_first && !new.ask_first {
                    warn!("this computer was enrolled again, so it will ask first after a restart");
                }
                let ask_first = other.ask_first || new.ask_first;
                Config { ask_first, ..other }.save(&self.config_path)
            }
            _ => new.save(&self.config_path),
        }
    }

    /// Returns whether the server knows everything, as far as there is a connection. `choice` is what it has not
    /// been told when `new` was chosen.
    ///
    /// Who is always allowed includes those who are saved but should not be any more, because they would be back after a
    /// restart. Otherwise the server would forget that it has to take that back.
    fn say(&self, choice: Option<Access>, new: &Config, saved: &Config) -> bool {
        let mut people: Vec<_> = new.always_allowed.iter().map(|person| person.id.clone()).collect();
        for person in &saved.always_allowed {
            if !people.contains(&person.id) {
                people.push(person.id.clone());
            }
        }
        let mut server = lock(&self.server);
        let Server { connection: Some(connection), choice: unsaid, said, .. } = &mut *server else {
            // The next login says it again.
            return true;
        };
        // If they have changed their mind since, that comes next.
        if let Some(access) = choice
            && *unsaid == choice
        {
            let is_said = connection.try_send(AgentToServer::SetAccess(access)).is_ok();
            if !is_said && access == Access::Unattended {
                // The connection is about to end, most likely. They can choose it again.
                self.status.send_modify(|status| status.releasing = false);
            }
            if is_said || access == Access::Unattended {
                *unsaid = None;
            }
        }
        if said.as_ref() != Some(&people)
            && connection.try_send(AgentToServer::AlwaysAllowed(people.clone())).is_ok()
        {
            *said = Some(people.clone());
        }
        unsaid.is_none() && said.as_ref() == Some(&people)
    }

    /// Does what someone at the computer has chosen.
    pub fn choose(&self, access: Access) {
        match access {
            Access::Ask => {
                info!("someone here wants to be asked first");
                // First, because saving can take a while, and nobody may slip in meanwhile.
                self.status.send_modify(|status| {
                    (status.locked, status.releasing) = (true, false);
                    status.access = Some(Access::Ask);
                });
                lock(&self.server).choice = Some(Access::Ask);
            }
            // From a menu that was opened before. A new one does not offer this.
            Access::Unattended if self.status.borrow().connected.is_some() => {
                warn!(
                    "not letting people in without asking: someone is connected, who could have chosen that"
                );
            }
            Access::Unattended => {
                let mut server = lock(&self.server);
                if server.connection.is_none() {
                    warn!("not letting people in without asking: the server cannot be reached");
                    return;
                }
                info!("someone here wants to let people in without asking");
                // Counts only once the server has confirmed it. Otherwise nobody would keep what was chosen
                // before.
                self.status.send_modify(|status| status.releasing = true);
                server.choice = Some(Access::Unattended);
            }
        }
        self.changed.notify_one();
    }

    /// Notes what the server says is set for this computer.
    pub fn server_says(&self, access: Access) {
        let mut server = lock(&self.server);
        server.says = Some(access);
        self.status.send_modify(|status| {
            // It is no answer if the server has not been asked yet.
            if access == Access::Unattended && status.releasing && server.choice.is_none() {
                (status.locked, status.releasing) = (false, false);
            }
            status.access = Some(if status.locked { Access::Ask } else { access });
        });
        drop(server);
        self.changed.notify_one();
    }

    /// To be called after each login. Tells the server again what was chosen here, because that can have been
    /// while we were logging in. The connection counts as usable until the result is dropped.
    pub fn online(&self, connection: mpsc::Sender<AgentToServer>) -> Online<'_> {
        let mut server = lock(&self.server);
        let choice = self.status.borrow().locked.then_some(Access::Ask);
        *server = Server { connection: Some(connection), says: None, choice, said: None };
        self.status.send_modify(|status| status.online = true);
        drop(server);
        self.changed.notify_one();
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
        self.change_connected(|all| all.push((session, name.to_owned())));
        Connected(self, session)
    }

    /// The tray only knows one of them, which is the one who came first.
    fn change_connected(&self, change: impl FnOnce(&mut Vec<(u64, String)>)) {
        let mut all = lock(&self.connected);
        change(&mut all);
        self.status.send_modify(|status| status.connected = all.first().cloned());
    }
}

fn allowed(numbers: &AtomicU64, Trusted { id, name }: Trusted) -> Allowed {
    Allowed { number: numbers.fetch_add(1, Ordering::Relaxed), id, name }
}

/// Also has the number of the session.
pub(crate) struct Connected<'a>(&'a Door, u64);

impl Drop for Connected<'_> {
    fn drop(&mut self) {
        self.0.change_connected(|all| all.retain(|(session, _)| *session != self.1));
    }
}

pub(crate) struct Online<'a>(&'a Door);

impl Drop for Online<'_> {
    fn drop(&mut self) {
        let mut server = lock(&self.0.server);
        *server = Server::default();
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

        /// What [`Door::keep`] does all the time.
        fn keep(&self) -> bool {
            self.door.save_and_say()
        }

        fn choose(&self, access: Access) {
            self.door.choose(access);
            self.keep();
        }

        fn server_says(&self, access: Access) {
            self.door.server_says(access);
            self.keep();
        }

        fn online(&self, server: mpsc::Sender<AgentToServer>) -> Online<'_> {
            let online = self.door.online(server);
            self.keep();
            online
        }

        fn always_allow(&self, person: &PersonId, name: &str) {
            self.door.always_allow(person, name);
            self.keep();
        }

        fn ask_again(&self, which: impl Fn(&Allowed) -> bool) {
            self.door.ask_again(which);
            self.keep();
        }

        fn say_allowed(&self) {
            self.door.say_allowed();
            self.keep();
        }

        /// Makes saving impossible until the result is removed again.
        fn block(&self) -> PathBuf {
            let path = self.folder.path().join("agent.json");
            std::fs::remove_file(&path).unwrap();
            // Nothing can be saved where there is a folder.
            std::fs::create_dir(&path).unwrap();
            path
        }

        fn status(&self) -> Status {
            self.door.status.borrow().clone()
        }

        /// What counts for a stranger who was offered to get in without asking.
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
        home.server_says(Unattended);
        assert_eq!(home.access(), Unattended);
        home.choose(Ask);
        assert_eq!(home.access(), Ask);
        assert!(home.saved().ask_first);
        // Whatever the server says.
        home.server_says(Unattended);
        assert_eq!((home.access(), home.status().access), (Ask, Some(Ask)));

        let (tx, mut server) = mpsc::channel(4);
        let _online = home.online(tx);
        assert_eq!(told(&mut server), [Ask]);
        assert_eq!(home.status(), Status { online: true, ..Home::new(true).status() });
    }

    #[test]
    fn only_what_the_server_says_now_lets_anybody_in() {
        let home = Home::new(false);
        home.always_allow(&"friend".into(), "Anna");
        let friend_gets_in =
            || !home.door.asks(Unattended, &"friend".into()) && !home.door.asks(Ask, &"friend".into());
        for _ in 0..2 {
            let (tx, _server) = mpsc::channel(4);
            let online = home.online(tx);
            // An offer can come before the server has said what is set, also after connecting again.
            assert!(home.access() == Ask && friend_gets_in());
            home.server_says(Unattended);
            assert!(home.access() == Unattended && friend_gets_in());
            // What was offered when it was still different.
            assert!(home.door.asks(Ask, &"stranger".into()));
            home.server_says(Ask);
            assert!(home.access() == Ask && friend_gets_in());
            home.server_says(Unattended);
            assert_eq!(home.access(), Unattended);
            // From here on, an admin can change it without us.
            drop(online);
            assert!(home.access() == Ask && friend_gets_in());
            // That is no choice of someone here.
            assert!(!home.status().locked && !home.saved().ask_first);
        }
    }

    #[tokio::test]
    async fn being_asked_does_not_wait_for_the_disk() {
        let home = Home::new(false);
        let door = Arc::new(home.door);
        let (tx, mut server) = mpsc::channel(4);
        let _online = door.online(tx);
        let path = home.folder.path().join("agent.json");
        let is_saved = || Config::load(&path).unwrap().ask_first;
        // Saving waits for this.
        let disk = Config::lock(&path).unwrap();
        let test = async {
            // Until it has nothing left to do.
            while !matches!(server.recv().await, Some(AgentToServer::AlwaysAllowed(_))) {}
            // On another thread, so that the time limit works if this waits after all.
            let choosing = door.clone();
            tokio::task::spawn_blocking(move || choosing.choose(Ask)).await.unwrap();
            assert!(door.asks(Unattended, &"stranger".into()));
            // Neither does a login say it before that.
            let login = tokio::time::timeout(Duration::from_millis(200), door.is_locked());
            assert!(login.await.is_err());
            // The server hears of it after that.
            assert!(!is_saved() && server.try_recv().is_err());
            drop(disk);
            assert!(matches!(server.recv().await, Some(AgentToServer::SetAccess(Ask))));
            assert!(is_saved() && door.is_locked().await.unwrap());
        };
        // Fails instead of waiting forever.
        tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(20), test) => result.unwrap(),
            never = door.keep() => match never {},
        }
    }

    #[test]
    fn says_if_a_choice_could_not_be_saved() {
        let home = Home::new(false);
        assert!(home.keep() && !home.status().unsaved);
        let path = home.block();
        home.choose(Ask);
        assert_eq!((home.access(), home.status().unsaved), (Ask, true));
        assert!(home.door.settle().is_none());
        // The server should know, in case we are restarted.
        let (tx, mut server) = mpsc::channel(4);
        let _online = home.online(tx);
        assert_eq!(told(&mut server), [Ask]);
        assert!(!home.keep());
        std::fs::remove_dir(&path).unwrap();
        assert!(home.door.settle().is_some());
        assert!(home.saved().ask_first && !home.status().unsaved && home.keep());
    }

    #[tokio::test(start_paused = true)]
    async fn keeps_trying_to_save_without_a_server() {
        let home = Home::new(false);
        let path = home.block();
        let door = Arc::new(home.door);
        door.choose(Ask);
        let test = async {
            let mut status = door.status();
            status.wait_for(|status| status.unsaved).await.unwrap();
            // Until only time is left as a reason to try again.
            tokio::time::sleep(TRY_AGAIN / 2).await;
            assert!(status.borrow().unsaved);
            std::fs::remove_dir(&path).unwrap();
            status.wait_for(|status| !status.unsaved).await.unwrap();
        };
        tokio::select! {
            result = tokio::time::timeout(3 * TRY_AGAIN, test) => result.unwrap(),
            never = door.keep() => match never {},
        }
        assert!(Config::load(&path).unwrap().ask_first);
    }

    #[tokio::test]
    async fn ending_waits_until_the_last_choice_is_saved() {
        let home = Home::new(false);
        let door = Arc::new(home.door);
        let path = home.folder.path().join("agent.json");
        let disk = Config::lock(&path).unwrap();
        door.choose(Ask);
        assert!(tokio::time::timeout(Duration::from_millis(200), door.finish()).await.is_err());
        drop(disk);
        door.finish().await;
        assert!(Config::load(&path).unwrap().ask_first);
    }

    #[test]
    fn the_last_choice_counts_if_saving_takes_long() {
        let home = Home::new(true);
        let (tx, mut server) = mpsc::channel(4);
        let _online = home.online(tx);
        assert_eq!(told(&mut server), [Ask]);
        home.door.choose(Unattended);
        // Said by someone else, because we have not asked yet.
        home.door.server_says(Unattended);
        assert_eq!(home.access(), Ask);
        home.door.choose(Ask);
        home.keep();
        assert_eq!((told(&mut server), home.status().releasing), (vec![Ask], false));
        home.door.choose(Ask);
        home.door.choose(Unattended);
        home.keep();
        assert_eq!((told(&mut server), home.access()), (vec![Unattended], Ask));
        home.server_says(Unattended);
        assert!(home.access() == Unattended && !home.saved().ask_first);
    }

    #[test]
    fn a_busy_connection_hears_of_it_later() {
        let home = Home::new(false);
        let (tx, mut server) = mpsc::channel(1);
        // Takes the only place.
        let _online = home.online(tx);
        home.choose(Ask);
        assert!(!home.keep() && told(&mut server).is_empty());
        home.keep();
        assert_eq!(told(&mut server), [Ask]);
    }

    #[test]
    fn enrolling_again_at_the_same_moment_loses_nothing() {
        let home = Home::new(false);
        let path = home.folder.path().join("agent.json");
        let new = Config { id: "new".into(), ..home.saved() };
        std::thread::scope(|scope| {
            let other = Config::lock(&path).unwrap();
            scope.spawn(|| new.enrol(&path).unwrap());
            scope.spawn(|| home.choose(Ask));
            std::thread::sleep(Duration::from_millis(200));
            // Both wait for whoever is changing it.
            let saved = home.saved();
            drop(other);
            assert_eq!((saved.id.as_str(), saved.ask_first), ("old", false));
        });
        assert_eq!((home.saved().id.as_str(), home.saved().ask_first), ("new", true));
    }

    #[test]
    fn letting_people_in_needs_the_server() {
        let home = Home::new(true);
        home.choose(Unattended);
        assert!(home.status().locked && !home.status().releasing);

        let (tx, mut server) = mpsc::channel(4);
        let online = home.online(tx);
        home.choose(Unattended);
        assert_eq!(told(&mut server), [Ask, Unattended]);
        assert!(home.status().releasing);
        assert_eq!(home.access(), Ask);
        // An answer to something before that.
        home.server_says(Ask);
        assert!(home.status().releasing && home.saved().ask_first);
        home.server_says(Unattended);
        assert!(!home.status().releasing && !home.status().locked && !home.saved().ask_first);
        assert_eq!(home.access(), Unattended);
        // From now on, the server decides.
        home.server_says(Ask);
        assert_eq!((home.status().access, home.status().locked), (Some(Ask), false));
        drop(online);
        assert!(!home.status().online);
    }

    #[test]
    fn a_choice_that_the_server_did_not_confirm_is_forgotten() {
        let home = Home::new(true);
        let (tx, _server) = mpsc::channel(4);
        let online = home.online(tx);
        home.choose(Unattended);
        drop(online);
        // Set by an admin, who does not have the last word.
        home.server_says(Unattended);
        assert_eq!(home.access(), Ask);

        // Changing one's mind before the answer comes.
        let (tx, _server) = mpsc::channel(4);
        let _online = home.online(tx);
        home.choose(Unattended);
        home.choose(Ask);
        home.server_says(Unattended);
        assert_eq!(home.access(), Ask);

        // The connection has just ended.
        let (tx, server) = mpsc::channel(4);
        let _online = home.online(tx);
        drop(server);
        home.choose(Unattended);
        assert!(!home.status().releasing);
    }

    #[test]
    fn whoever_is_connected_cannot_choose() {
        let home = Home::new(true);
        let (tx, mut server) = mpsc::channel(4);
        let _online = home.online(tx);
        let connected = home.door.connected(7, "Anna");
        assert_eq!(home.status().connected, Some((7, "Anna".into())));
        home.choose(Unattended);
        assert_eq!(told(&mut server), [Ask]);
        assert!(!home.status().releasing);
        drop(connected);
        home.choose(Unattended);
        assert_eq!(told(&mut server), [Unattended]);
    }

    #[test]
    fn single_people_can_always_be_let_in() {
        let home = Home::new(true);
        let (anna, ben) = ("a".to_owned(), "b".to_owned());
        assert_eq!(home.lets_in(["a", "b"]), [false, false]);
        home.always_allow(&anna, "Anna");
        home.always_allow(&ben, "Ben");
        // Twice changes nothing.
        home.always_allow(&anna, "Anna");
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
        let _online = home.online(tx);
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
        home.ask_again(|person| person.id == anna);
        assert_eq!((home.lets_in(["a", "b"]), saved(&home)), ([false, true], vec!["Ben".into()]));
        home.always_allow(&anna, "Anna");
        home.ask_again(|person| person.number == old);
        assert_eq!(home.lets_in(["a", "b"]), [true, true]);
        assert_eq!(told(), ["b", "ba"]);
        home.say_allowed();
        assert_eq!(told(), ["ba"]);
        // Choosing to be asked is about everyone else.
        home.choose(Ask);
        assert_eq!(home.lets_in(["a", "c"]), [true, false]);
    }

    #[test]
    fn the_server_hears_of_what_could_not_be_saved() {
        let home = Home::new(false);
        let (tx, mut server) = mpsc::channel(8);
        let _online = home.online(tx);
        let mut told = move || {
            std::iter::from_fn(|| server.try_recv().ok()).map(|msg| format!("{msg:?}")).collect::<Vec<_>>()
        };
        home.always_allow(&"a".into(), "Anna");
        assert_eq!(told(), ["AlwaysAllowed([])", "AlwaysAllowed([\"a\"])"]);
        let path = home.block();
        home.ask_again(|_| true);
        // Counts already. But it would be forgotten after a restart, so the server has to say it again.
        assert_eq!((home.lets_in(["a", "b"]), told()), ([false, false], vec![]));
        home.say_allowed();
        assert_eq!(told(), ["AlwaysAllowed([\"a\"])"]);
        // And this counts until then, so others have to see it.
        home.always_allow(&"b".into(), "Ben");
        let both = vec!["AlwaysAllowed([\"b\", \"a\"])".into()];
        assert_eq!((home.lets_in(["a", "b"]), told()), ([false, true], both));
        home.ask_again(|person| person.id == "b");
        assert_eq!(told(), ["AlwaysAllowed([\"a\"])"]);
        std::fs::remove_dir(&path).unwrap();
        home.keep();
        assert_eq!((told(), home.saved().always_allowed), (vec!["AlwaysAllowed([])".into()], vec![]));
        home.keep();
        assert!(told().is_empty());

        // The connection was busy.
        let (tx, mut server) = mpsc::channel(1);
        let _online = home.online(tx);
        home.always_allow(&"b".into(), "Ben");
        let mut heard = || server.try_recv().map(|msg| format!("{msg:?}"));
        assert_eq!(heard().unwrap(), "AlwaysAllowed([])");
        assert!(heard().is_err());
        home.keep();
        assert_eq!(heard().unwrap(), "AlwaysAllowed([\"b\"])");
    }

    #[test]
    fn nobody_is_let_in_by_another_enrolment() {
        let home = Home::new(false);
        let new = Config { id: "new".into(), ..home.saved() };
        new.save(&home.folder.path().join("agent.json")).unwrap();
        home.always_allow(&"a".into(), "Anna");
        assert_eq!((home.saved().id.as_str(), home.saved().always_allowed), ("new", vec![]));
    }

    #[test]
    fn a_new_enrolment_is_not_undone() {
        let home = Home::new(false);
        let new = Config { id: "new".into(), ..home.saved() };
        new.save(&home.folder.path().join("agent.json")).unwrap();
        home.choose(Ask);
        assert_eq!((home.saved().id.as_str(), home.saved().ask_first), ("new", true));
        // Only the old entry was released.
        let (tx, _server) = mpsc::channel(4);
        let _online = home.online(tx);
        home.choose(Unattended);
        home.server_says(Unattended);
        assert_eq!(home.access(), Unattended);
        assert!(home.saved().ask_first);
    }
}
