use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use cleandesk_proto::{
    Access, Device, DeviceId, Person, PersonId, Purpose, Secret, ServerSetting, ServerSettings,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

/// Devices, viewers and codes. Secrets are stored only as hashes. Most are 160 random bits, so a plain SHA-256 is
/// enough. Codes are shorter, but whoever can read the database would have to find one before it expires.
pub struct Db(Mutex<Connection>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Viewer {
    pub id: PersonId,
    pub name: String,
    pub admin: bool,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        // The command line edits the database while the server is running.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Self::init(conn)
    }

    pub fn in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(mut conn: Connection) -> Result<Self> {
        // The command line and the server can both be the first to open it after an update.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS devices (
                 id TEXT PRIMARY KEY,
                 key_hash TEXT NOT NULL,
                 name TEXT NOT NULL,
                 os TEXT NOT NULL,
                 unattended INTEGER NOT NULL,
                 last_seen INTEGER
             );
             CREATE TABLE IF NOT EXISTS viewers (
                 name TEXT PRIMARY KEY,
                 token_hash TEXT NOT NULL UNIQUE,
                 admin INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS enroll_codes (
                 code_hash TEXT PRIMARY KEY,
                 expires INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS invite_codes (
                 code_hash TEXT PRIMARY KEY,
                 expires INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS settings (
                 name TEXT PRIMARY KEY,
                 value NOT NULL
             );
             CREATE TABLE IF NOT EXISTS shares (
                 viewer TEXT NOT NULL,
                 device TEXT NOT NULL,
                 PRIMARY KEY (viewer, device)
             );
             CREATE TABLE IF NOT EXISTS always_allowed (
                 device TEXT NOT NULL,
                 person TEXT NOT NULL,
                 revoked INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY (device, person)
             );",
        )?;
        // Added later.
        for (table, column, kind) in [
            ("devices", "locked", "INTEGER NOT NULL DEFAULT 0"),
            ("devices", "version", "TEXT"),
            ("devices", "owner", "TEXT"),
            ("viewers", "id", "TEXT"),
        ] {
            let known = "SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2";
            if !tx.prepare(known)?.exists([table, column])? {
                tx.execute(&format!("ALTER TABLE {table} ADD COLUMN {column} {kind}"), [])?;
            }
        }
        let without_id: Vec<String> = tx
            .prepare("SELECT name FROM viewers WHERE id IS NULL")?
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        for name in without_id {
            tx.execute("UPDATE viewers SET id = ?2 WHERE name = ?1", params![name, new_id()])?;
        }
        tx.commit()?;
        Ok(Self(Mutex::new(conn)))
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn settings(&self) -> Result<ServerSettings> {
        let conn = self.conn();
        let mut query = conn.prepare("SELECT name, value FROM settings")?;
        let mut settings = ServerSettings::default();
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            match row.get::<_, String>(0)?.as_str() {
                "offer_updates" => settings.offer_updates = row.get(1)?,
                "code_minutes" => settings.code_minutes = row.get(1)?,
                "members_share" => settings.members_share = row.get(1)?,
                // From a newer version.
                _ => {}
            }
        }
        Ok(settings)
    }

    pub fn change_setting(&self, setting: ServerSetting) -> Result<()> {
        let (name, value) = match setting {
            ServerSetting::OfferUpdates(on) => ("offer_updates", i64::from(on)),
            ServerSetting::CodeMinutes(minutes) => ("code_minutes", minutes.into()),
            ServerSetting::MembersShare(on) => ("members_share", on.into()),
        };
        self.conn()
            .execute("INSERT OR REPLACE INTO settings (name, value) VALUES (?1, ?2)", params![name, value])?;
        Ok(())
    }

    /// Notes where the server can be reached, for the command line.
    pub fn set_address(&self, address: SocketAddr) -> Result<()> {
        let change = "INSERT OR REPLACE INTO settings (name, value) VALUES ('address', ?1)";
        self.conn().execute(change, [address.to_string()])?;
        Ok(())
    }

    /// Where the server was when it last ran. `None` if it has not run yet.
    pub fn address(&self) -> Result<Option<SocketAddr>> {
        let query = "SELECT value FROM settings WHERE name = 'address'";
        let address: Option<String> = self.conn().query_row(query, [], |row| row.get(0)).optional()?;
        Ok(address.and_then(|address| address.parse().ok()))
    }

    /// Returns a code that works once, and for how many minutes.
    pub fn create_code(&self, purpose: Purpose) -> Result<(Secret, u32)> {
        let minutes = self.settings()?.code_minutes;
        let code = Secret::generate_code();
        let table = codes(purpose);
        let conn = self.conn();
        conn.execute(&format!("DELETE FROM {table} WHERE expires < ?1"), [now()])?;
        conn.execute(
            &format!("INSERT INTO {table} (code_hash, expires) VALUES (?1, ?2)"),
            params![hash(&code.normalized()), now() + i64::from(minutes) * 60],
        )?;
        Ok((code, minutes))
    }

    /// Uses up `code` and creates a device. `None` if the code is unknown, used or expired.
    pub fn enroll(
        &self,
        code: &Secret,
        name: &str,
        os: &str,
        access: Access,
    ) -> Result<Option<(DeviceId, Secret)>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let used = tx.execute(
            "DELETE FROM enroll_codes WHERE code_hash = ?1 AND expires >= ?2",
            params![hash(&code.normalized()), now()],
        )?;
        if used == 0 {
            return Ok(None);
        }
        let id = new_id();
        let key = Secret::generate();
        tx.execute(
            "INSERT INTO devices (id, key_hash, name, os, unattended) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, hash(&key), name, os, access == Access::Unattended],
        )?;
        tx.commit()?;
        Ok(Some((id, key)))
    }

    /// Checks a device's key and records that it is here now. `locked` says that someone there chose to be asked.
    /// The opposite changes nothing: the computer could have lost what they chose.
    pub fn login_device(
        &self,
        id: &str,
        key: &Secret,
        os: &str,
        version: &str,
        locked: bool,
    ) -> Result<bool> {
        let updated = self.conn().execute(
            "UPDATE devices SET os = ?3, last_seen = ?4, locked = locked OR ?5, unattended = unattended AND NOT ?5,
                 version = ?6
             WHERE id = ?1 AND key_hash = ?2",
            params![id, hash(key), os, now(), locked, version],
        )?;
        Ok(updated == 1)
    }

    pub fn touch_device(&self, id: &str) -> Result<()> {
        self.conn().execute("UPDATE devices SET last_seen = ?2 WHERE id = ?1", params![id, now()])?;
        Ok(())
    }

    /// The devices that `viewer` may see and connect to: all for an admin, otherwise their own and what was shared
    /// with them.
    pub fn devices_for(&self, viewer: &Viewer) -> Result<Vec<Device>> {
        let mut devices = self.devices()?;
        let always_allowed = self.always_allowed(&viewer.id)?;
        for device in &mut devices {
            device.always_allowed = always_allowed.contains(&device.id);
        }
        if !viewer.admin {
            let shared = self.shared_with(&viewer.name)?;
            devices.retain_mut(|device| {
                // Whose it is otherwise is none of their business.
                device.owner.take_if(|owner| *owner != viewer.id);
                device.owner.is_some() || shared.contains(&device.id)
            });
        }
        Ok(devices)
    }

    fn shared_with(&self, viewer: &str) -> Result<HashSet<DeviceId>> {
        let conn = self.conn();
        let mut query = conn.prepare("SELECT device FROM shares WHERE viewer = ?1")?;
        let rows = query.query_map([viewer], |row| row.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The devices that let someone in without asking, because a person there chose that.
    fn always_allowed(&self, person: &str) -> Result<HashSet<DeviceId>> {
        let conn = self.conn();
        let mut query =
            conn.prepare("SELECT device FROM always_allowed WHERE person = ?1 AND NOT revoked")?;
        let rows = query.query_map([person], |row| row.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Notes whom a device always lets in, as it says itself. Returns whether that is new.
    pub fn set_always_allowed(&self, device: &str, people: &[PersonId]) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let before: Vec<PersonId> = tx
            .prepare("SELECT person FROM always_allowed WHERE device = ?1")?
            .query_map([device], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        let mut changed = 0;
        for person in before.iter().filter(|person| !people.contains(person)) {
            let change = "DELETE FROM always_allowed WHERE device = ?1 AND person = ?2";
            changed += tx.execute(change, [device, person])?;
        }
        for person in people {
            // Only if both are still there.
            changed += tx.execute(
                "INSERT OR IGNORE INTO always_allowed (device, person)
                 SELECT devices.id, viewers.id FROM devices, viewers WHERE devices.id = ?1 AND viewers.id = ?2",
                [device, person],
            )?;
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Whom a device still always lets in although it should not: `people` are those that it said last. They are gone,
    /// or [`Self::ask_again`] was called for them.
    pub fn not_allowed_any_more(&self, device: &str, people: &[PersonId]) -> Result<Vec<PersonId>> {
        let conn = self.conn();
        let mut query =
            conn.prepare("SELECT 1 FROM always_allowed WHERE device = ?1 AND person = ?2 AND NOT revoked")?;
        let mut found = Vec::new();
        for person in people {
            if !query.exists([device, person])? {
                found.push(person.clone());
            }
        }
        Ok(found)
    }

    /// Whether [`Self::ask_again`] was called and the device has not confirmed it yet.
    pub fn must_ask_again(&self, device: &str, person: &str) -> Result<bool> {
        let query = "SELECT 1 FROM always_allowed WHERE device = ?1 AND person = ?2 AND revoked";
        Ok(self.conn().prepare(query)?.exists([device, person])?)
    }

    /// Takes back that a device always lets someone in. Kept until the device has confirmed it, which can be offline.
    pub fn ask_again(&self, device: &str, person: &str) -> Result<()> {
        let change = "UPDATE always_allowed SET revoked = 1 WHERE device = ?1 AND person = ?2";
        self.conn().execute(change, [device, person])?;
        Ok(())
    }

    pub fn may_connect(&self, viewer: &Viewer, device: &str) -> Result<bool> {
        Ok(viewer.admin || self.owns(viewer, device)? || self.shared_with(&viewer.name)?.contains(device))
    }

    pub fn owns(&self, viewer: &Viewer, device: &str) -> Result<bool> {
        let query = "SELECT 1 FROM devices WHERE id = ?1 AND owner = ?2";
        Ok(self.conn().prepare(query)?.exists([device, viewer.id.as_str()])?)
    }

    /// Whether `viewer` may choose who else can connect to a device.
    pub fn may_share(&self, viewer: &Viewer, device: &str) -> Result<bool> {
        Ok(viewer.admin || (self.settings()?.members_share && self.owns(viewer, device)?))
    }

    /// Everyone, for `viewer` to choose whom to share with. Says only about their own devices with whom those are shared,
    /// except to admins. Owners who may not share only learn who is always allowed there, to take that back.
    pub fn people_for(&self, viewer: &Viewer) -> Result<Vec<Person>> {
        let shares = viewer.admin || self.settings()?.members_share;
        let devices = self.devices()?.into_iter();
        let own: HashSet<DeviceId> = devices
            .filter(|device| device.owner.as_ref() == Some(&viewer.id))
            .map(|device| device.id)
            .collect();
        if !viewer.admin && own.is_empty() {
            return Ok(Vec::new());
        }
        let mut people = Vec::new();
        for Viewer { id, name, admin } in self.viewers()? {
            let mut shared: Vec<_> = self.shared_with(&name)?.into_iter().collect();
            shared.retain(|device| viewer.admin || own.contains(device));
            shared.sort();
            let mut always_allowed: Vec<_> = self.always_allowed(&id)?.into_iter().collect();
            always_allowed.retain(|device| viewer.admin || own.contains(device));
            always_allowed.sort();
            if !shares {
                shared.clear();
                if always_allowed.is_empty() {
                    continue;
                }
            }
            people.push(Person { id, name, admin, shared, always_allowed });
        }
        Ok(people)
    }

    /// Like [`Self::share`], but with IDs. Changes nothing for an admin, or if one of the two is gone. Also not for
    /// the owner, who would otherwise keep access when the computer gets another one.
    pub fn set_shared(&self, person: &str, device: &str, shared: bool) -> Result<()> {
        let change = if shared {
            "INSERT OR IGNORE INTO shares (viewer, device)
             SELECT viewers.name, devices.id FROM viewers, devices
             WHERE viewers.id = ?1 AND NOT viewers.admin AND devices.id = ?2 AND devices.owner IS NOT viewers.id"
        } else {
            "DELETE FROM shares WHERE viewer = (SELECT name FROM viewers WHERE id = ?1) AND device = ?2"
        };
        self.conn().execute(change, [person, device])?;
        Ok(())
    }

    /// Changes nothing if there is no such person.
    pub fn set_owner(&self, device: &str, owner: Option<&str>) -> Result<()> {
        self.conn().execute(
            "UPDATE devices SET owner = ?2
             WHERE id = ?1 AND (?2 IS NULL OR EXISTS (SELECT 1 FROM viewers WHERE id = ?2))",
            params![device, owner],
        )?;
        Ok(())
    }

    /// Lets a viewer that is not an admin see and connect to a device, or takes that back.
    /// `device` is a name or an ID. Returns the name of the device.
    pub fn share(&self, viewer: &str, device: &str, shared: bool) -> Result<String> {
        let mut conn = self.conn();
        // Nobody else can change anything until this is done, or a share could outlive its viewer.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let admin = tx
            .query_row("SELECT admin FROM viewers WHERE name = ?1", [viewer], |row| row.get(0))
            .optional()?;
        match admin {
            None => bail!("there is no viewer called {viewer}"),
            Some(true) => bail!("{viewer} is an admin, who can connect to every computer"),
            Some(false) => {}
        }
        let devices: Vec<(DeviceId, String)> = tx
            .prepare("SELECT id, name FROM devices")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        let found: Vec<_> = match devices.iter().find(|(id, _)| id == device) {
            Some(device) => vec![device],
            None => devices.iter().filter(|(_, name)| name.to_lowercase() == device.to_lowercase()).collect(),
        };
        let (id, name) = match found[..] {
            [device] => device,
            [] => bail!("there is no computer called {device}"),
            _ => {
                let ids: Vec<_> = found.iter().map(|(id, _)| id.as_str()).collect();
                bail!("several computers are called {device}; use one of these IDs: {}", ids.join(", "));
            }
        };
        let change = if shared {
            "INSERT OR IGNORE INTO shares (viewer, device) VALUES (?1, ?2)"
        } else {
            "DELETE FROM shares WHERE viewer = ?1 AND device = ?2"
        };
        tx.execute(change, params![viewer, id])?;
        tx.commit()?;
        Ok(name.clone())
    }

    /// All devices by name. `online` is always false and `address` missing here; only the running server knows.
    /// So is `always_allowed`, which depends on who is asking.
    pub fn devices(&self) -> Result<Vec<Device>> {
        let conn = self.conn();
        let mut query = conn.prepare(
            "SELECT id, name, os, unattended, last_seen, locked, version, owner FROM devices
             ORDER BY name COLLATE NOCASE, id",
        )?;
        let rows = query.query_map([], |row| {
            Ok(Device {
                id: row.get(0)?,
                name: row.get(1)?,
                os: row.get(2)?,
                access: if row.get(3)? { Access::Unattended } else { Access::Ask },
                online: false,
                last_seen: row.get(4)?,
                locked: row.get(5)?,
                version: row.get(6)?,
                owner: row.get(7)?,
                address: None,
                always_allowed: false,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn device_access(&self, id: &str) -> Result<Option<Access>> {
        let unattended = self
            .conn()
            .query_row("SELECT unattended FROM devices WHERE id = ?1", [id], |row| row.get(0))
            .optional()?;
        Ok(unattended.map(|u: bool| if u { Access::Unattended } else { Access::Ask }))
    }

    /// For an admin. Returns whether it was allowed: not if someone at the computer chose to be asked.
    pub fn set_access(&self, id: &str, access: Access) -> Result<bool> {
        let unattended = access == Access::Unattended;
        let updated = self.conn().execute(
            "UPDATE devices SET unattended = ?2 WHERE id = ?1 AND NOT (locked AND ?2)",
            params![id, unattended],
        )?;
        Ok(updated == 1)
    }

    /// For someone at the computer.
    pub fn choose_access(&self, id: &str, access: Access) -> Result<bool> {
        let unattended = access == Access::Unattended;
        let changed = self.conn().execute(
            "UPDATE devices SET unattended = ?2, locked = NOT ?2
             WHERE id = ?1 AND (unattended != ?2 OR locked != NOT ?2)",
            params![id, unattended],
        )?;
        Ok(changed > 0)
    }

    pub fn rename_device(&self, id: &str, name: &str) -> Result<()> {
        self.conn().execute("UPDATE devices SET name = ?2 WHERE id = ?1", params![id, name])?;
        Ok(())
    }

    pub fn remove_device(&self, id: &str) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM devices WHERE id = ?1", [id])?;
        tx.execute("DELETE FROM shares WHERE device = ?1", [id])?;
        tx.execute("DELETE FROM always_allowed WHERE device = ?1", [id])?;
        Ok(tx.commit()?)
    }

    pub fn add_viewer(&self, name: &str, admin: bool) -> Result<Secret> {
        let mut conn = self.conn();
        // Nobody else can take the name until this is done.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let token = insert_viewer(&tx, name, admin)?
            .with_context(|| format!("there is already a viewer called {name}"))?;
        tx.commit()?;
        Ok(token)
    }

    /// Uses up `code` and adds someone who is not an admin.
    pub fn join(&self, code: &Secret, name: &str) -> Result<Joined> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let used = tx.execute(
            "DELETE FROM invite_codes WHERE code_hash = ?1 AND expires >= ?2",
            params![hash(&code.normalized()), now()],
        )?;
        if used == 0 {
            return Ok(Joined::WrongCode);
        }
        // Without a commit, the code can be used again.
        let Some(token) = insert_viewer(&tx, name, false)? else { return Ok(Joined::NameTaken) };
        tx.commit()?;
        Ok(Joined::Yes(token))
    }

    pub fn viewer(&self, token: &Secret) -> Result<Option<Viewer>> {
        Ok(self
            .conn()
            .query_row("SELECT id, name, admin FROM viewers WHERE token_hash = ?1", [hash(token)], to_viewer)
            .optional()?)
    }

    pub fn viewers(&self) -> Result<Vec<Viewer>> {
        let conn = self.conn();
        let mut query = conn.prepare("SELECT id, name, admin FROM viewers ORDER BY name COLLATE NOCASE")?;
        let rows = query.query_map([], to_viewer)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Returns whether there is someone with that name.
    pub fn remove_viewer(&self, name: &str) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let removed = delete_viewer(&tx, name)?;
        tx.commit()?;
        Ok(removed)
    }

    /// Like [`Self::remove_viewer`], but never the last admin. Returns whether it was allowed.
    pub fn remove_person(&self, id: &str) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if is_last_admin(&tx, id)? {
            return Ok(false);
        }
        let query = "SELECT name FROM viewers WHERE id = ?1";
        if let Some(name) = tx.query_row(query, [id], |row| row.get::<_, String>(0)).optional()? {
            delete_viewer(&tx, &name)?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// Returns whether it was allowed: there always has to be an admin.
    /// What was shared with someone before they became an admin counts again when they no longer are.
    pub fn set_admin(&self, id: &str, admin: bool) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !admin && is_last_admin(&tx, id)? {
            return Ok(false);
        }
        tx.execute("UPDATE viewers SET admin = ?2 WHERE id = ?1", params![id, admin])?;
        tx.commit()?;
        Ok(true)
    }
}

pub enum Joined {
    Yes(Secret),
    WrongCode,
    /// The code still works.
    NameTaken,
}

/// The table with the codes for this.
fn codes(purpose: Purpose) -> &'static str {
    match purpose {
        Purpose::Person => "invite_codes",
        Purpose::Computer => "enroll_codes",
    }
}

fn new_id() -> String {
    Secret::generate().expose()[..12].to_owned()
}

fn to_viewer(row: &rusqlite::Row<'_>) -> rusqlite::Result<Viewer> {
    Ok(Viewer { id: row.get(0)?, name: row.get(1)?, admin: row.get(2)? })
}

/// `None` if the name is taken. Nobody should be able to pass for someone else with a capital letter.
fn insert_viewer(conn: &Connection, name: &str, admin: bool) -> Result<Option<Secret>> {
    let names: Vec<String> = conn
        .prepare("SELECT name FROM viewers")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    if names.iter().any(|other| other.to_lowercase() == name.to_lowercase()) {
        return Ok(None);
    }
    let token = Secret::generate();
    let added = conn.execute(
        "INSERT OR IGNORE INTO viewers (id, name, token_hash, admin) VALUES (?1, ?2, ?3, ?4)",
        params![new_id(), name, hash(&token), admin],
    )?;
    Ok((added > 0).then_some(token))
}

fn delete_viewer(conn: &Connection, name: &str) -> Result<bool> {
    conn.execute(
        "UPDATE devices SET owner = NULL WHERE owner = (SELECT id FROM viewers WHERE name = ?1)",
        [name],
    )?;
    conn.execute(
        "DELETE FROM always_allowed WHERE person = (SELECT id FROM viewers WHERE name = ?1)",
        [name],
    )?;
    // Someone else can get the same name later.
    conn.execute("DELETE FROM shares WHERE viewer = ?1", [name])?;
    Ok(conn.execute("DELETE FROM viewers WHERE name = ?1", [name])? > 0)
}

fn is_last_admin(conn: &Connection, id: &str) -> Result<bool> {
    let query =
        "SELECT 1 FROM viewers WHERE id = ?1 AND admin AND (SELECT count(*) FROM viewers WHERE admin) = 1";
    Ok(conn.prepare(query)?.exists([id])?)
}

fn hash(secret: &Secret) -> String {
    Sha256::digest(secret.expose().as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add_viewer(db: &Db, name: &str, admin: bool) -> Viewer {
        let token = db.add_viewer(name, admin).unwrap();
        db.viewer(&token).unwrap().unwrap()
    }

    #[test]
    fn enroll_code_works_once() {
        let db = Db::in_memory().unwrap();
        let code = db.create_code(Purpose::Computer).unwrap().0;
        let (id, key) = db.enroll(&code, "pc", "Linux", Access::Ask).unwrap().unwrap();
        assert!(db.enroll(&code, "other", "Linux", Access::Ask).unwrap().is_none());
        assert!(db.login_device(&id, &key, "Linux", "1.0.0", false).unwrap());
        assert!(!db.login_device(&id, &Secret::generate(), "Linux", "1.0.0", false).unwrap());
        assert_eq!(db.device_access(&id).unwrap(), Some(Access::Ask));
    }

    #[test]
    fn someone_at_the_computer_has_the_last_word() {
        let db = Db::in_memory().unwrap();
        let code = db.create_code(Purpose::Computer).unwrap().0;
        let (id, key) = db.enroll(&code, "pc", "Linux", Access::Unattended).unwrap().unwrap();
        let now = || (db.devices().unwrap()[0].access, db.devices().unwrap()[0].locked);
        // An admin can change it either way at first.
        assert!(db.set_access(&id, Access::Ask).unwrap());
        assert!(db.set_access(&id, Access::Unattended).unwrap());
        assert!(db.choose_access(&id, Access::Ask).unwrap());
        assert!(!db.choose_access(&id, Access::Ask).unwrap());
        assert!(!db.set_access(&id, Access::Unattended).unwrap());
        assert_eq!(now(), (Access::Ask, true));
        // Given back.
        db.choose_access(&id, Access::Unattended).unwrap();
        assert_eq!(now(), (Access::Unattended, false));
        // Chosen while the server could not be reached.
        assert!(db.login_device(&id, &key, "Linux", "1.0.0", true).unwrap());
        assert_eq!(now(), (Access::Ask, true));
        // The computer has forgotten it.
        assert!(db.login_device(&id, &key, "Linux", "1.0.0", false).unwrap());
        assert_eq!(now(), (Access::Ask, true));
    }

    #[test]
    fn databases_from_before_are_updated() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE devices (id TEXT PRIMARY KEY, key_hash TEXT NOT NULL, name TEXT NOT NULL,
                 os TEXT NOT NULL, unattended INTEGER NOT NULL, last_seen INTEGER);
             INSERT INTO devices VALUES ('a', 'h', 'pc', 'Linux', 1, NULL);
             CREATE TABLE viewers (name TEXT PRIMARY KEY, token_hash TEXT NOT NULL UNIQUE, admin INTEGER NOT NULL);
             INSERT INTO viewers VALUES ('me', 'h', 1), ('guest', 'i', 0);",
        )
        .unwrap();
        let db = Db::init(Db::init(conn).unwrap().0.into_inner().unwrap()).unwrap();
        assert_eq!(
            (db.devices().unwrap()[0].access, db.devices().unwrap()[0].locked),
            (Access::Unattended, false)
        );
        let ids: HashSet<_> = db.viewers().unwrap().into_iter().map(|viewer| viewer.id).collect();
        assert!(ids.len() == 2 && ids.iter().all(|id| id.len() == 12), "{ids:?}");
        // They stay the same.
        let db = Db::init(db.0.into_inner().unwrap()).unwrap();
        assert!(db.viewers().unwrap().iter().all(|viewer| ids.contains(&viewer.id)));
    }

    #[test]
    fn expired_code_is_refused() {
        let db = Db::in_memory().unwrap();
        let code = db.create_code(Purpose::Computer).unwrap().0;
        db.conn().execute("UPDATE enroll_codes SET expires = 1", []).unwrap();
        assert!(db.enroll(&code, "pc", "Linux", Access::Ask).unwrap().is_none());
    }

    #[test]
    fn others_only_see_what_is_shared_with_them() {
        let db = Db::in_memory().unwrap();
        let add = |name: &str| {
            let code = db.create_code(Purpose::Computer).unwrap().0;
            db.enroll(&code, name, "Linux", Access::Ask).unwrap().unwrap().0
        };
        let (pc, den, other_den) = (add("PC"), add("den"), add("Den"));
        let admin = add_viewer(&db, "me", true);
        let guest = add_viewer(&db, "guest", false);
        let seen = |viewer: &Viewer| -> Vec<_> {
            db.devices_for(viewer).unwrap().into_iter().map(|device| device.id).collect()
        };
        assert_eq!(seen(&admin).len(), 3);
        assert!(seen(&guest).is_empty());
        assert!(!db.may_connect(&guest, &pc).unwrap());

        assert_eq!(db.share("guest", "pc", true).unwrap(), "PC");
        db.share("guest", "pc", true).unwrap();
        assert_eq!(seen(&guest), std::slice::from_ref(&pc));
        assert!(db.may_connect(&guest, &pc).unwrap());
        assert!(!db.may_connect(&guest, &den).unwrap());

        let error = db.share("guest", "den", true).unwrap_err().to_string();
        assert!(error.contains(&den) && error.contains(&other_den), "{error}");
        db.share("guest", &den, true).unwrap();
        assert!(db.may_connect(&guest, &den).unwrap() && !db.may_connect(&guest, &other_den).unwrap());
        assert!(db.share("guest", "nothing", true).is_err());
        assert!(db.share("nobody", "pc", true).is_err());
        assert!(db.share("me", "pc", true).is_err());

        db.share("guest", &den, false).unwrap();
        assert_eq!(seen(&guest), [pc]);
        // Whoever gets the name next starts with nothing.
        db.remove_viewer("guest").unwrap();
        let guest = add_viewer(&db, "guest", false);
        assert!(seen(&guest).is_empty());
    }

    #[test]
    fn sharing_with_someone_who_is_being_removed_leaves_nothing_behind() {
        let dir = std::env::temp_dir().join(Secret::generate().expose());
        let db = Db::open(&dir.join("server.db")).unwrap();
        let other = Db::open(&dir.join("server.db")).unwrap();
        let code = db.create_code(Purpose::Computer).unwrap().0;
        db.enroll(&code, "pc", "Linux", Access::Ask).unwrap().unwrap();
        let mut left = 0;
        for _ in 0..200 {
            db.add_viewer("guest", false).unwrap();
            let together = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    together.wait();
                    let _ = other.share("guest", "pc", true);
                });
                together.wait();
                db.remove_viewer("guest").unwrap();
            });
            left += db.shared_with("guest").unwrap().len();
        }
        drop((db, other));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn removed_viewer_loses_access() {
        let db = Db::in_memory().unwrap();
        let token = db.add_viewer("me", true).unwrap();
        assert!(db.add_viewer("me", false).is_err());
        assert!(db.add_viewer("Me", false).is_err());
        let me = db.viewer(&token).unwrap().unwrap();
        assert_eq!((me.name.as_str(), me.admin), ("me", true));
        assert!(db.remove_viewer("me").unwrap());
        assert_eq!(db.viewer(&token).unwrap(), None);
    }

    #[test]
    fn invite_codes_work_once_and_only_for_people() {
        let db = Db::in_memory().unwrap();
        db.add_viewer("Me", true).unwrap();
        let (code, minutes) = db.create_code(Purpose::Person).unwrap();
        assert_eq!(minutes, 60);
        assert!(db.enroll(&code, "pc", "Linux", Access::Ask).unwrap().is_none());
        // Can be tried again with another name.
        assert!(matches!(db.join(&code, "me").unwrap(), Joined::NameTaken));
        let typed = Secret::from(code.expose().to_uppercase().replace('-', ""));
        let Joined::Yes(token) = db.join(&typed, "Anna").unwrap() else { panic!("refused") };
        let anna = db.viewer(&token).unwrap().unwrap();
        assert_eq!((anna.name.as_str(), anna.admin), ("Anna", false));
        assert!(matches!(db.join(&code, "Ben").unwrap(), Joined::WrongCode));

        let (code, _) = db.create_code(Purpose::Computer).unwrap();
        assert!(matches!(db.join(&code, "Ben").unwrap(), Joined::WrongCode));
        let (code, _) = db.create_code(Purpose::Person).unwrap();
        db.conn().execute("UPDATE invite_codes SET expires = 1", []).unwrap();
        assert!(matches!(db.join(&code, "Ben").unwrap(), Joined::WrongCode));
    }

    #[test]
    fn owners_share_only_their_own_computers() {
        let db = Db::in_memory().unwrap();
        let [pc, den] = ["pc", "den"].map(|name| {
            let (code, _) = db.create_code(Purpose::Computer).unwrap();
            db.enroll(&code, name, "Linux", Access::Ask).unwrap().unwrap().0
        });
        let admin = add_viewer(&db, "me", true);
        let [anna, ben] = ["Anna", "Ben"].map(|name| add_viewer(&db, name, false));
        assert!(db.people_for(&anna).unwrap().is_empty());
        db.set_owner(&pc, Some(&anna.id)).unwrap();
        db.set_owner(&den, Some("nobody")).unwrap();
        assert_eq!(db.devices().unwrap().iter().filter(|device| device.owner.is_some()).count(), 1);
        assert!(db.may_connect(&anna, &pc).unwrap() && !db.may_connect(&anna, &den).unwrap());
        assert!(db.may_share(&anna, &pc).unwrap() && !db.may_share(&anna, &den).unwrap());
        assert!(!db.may_share(&ben, &pc).unwrap() && db.may_share(&admin, &den).unwrap());

        db.set_shared(&ben.id, &pc, true).unwrap();
        db.set_shared(&ben.id, &den, true).unwrap();
        db.set_shared(&admin.id, &pc, true).unwrap();
        assert!(db.shared_with("me").unwrap().is_empty());
        // Or they would keep it when someone else becomes the owner.
        db.set_shared(&anna.id, &pc, true).unwrap();
        assert!(db.shared_with("Anna").unwrap().is_empty());
        // Neither learns more than they need.
        let shown = |viewer| {
            let people = db.people_for(viewer).unwrap().into_iter();
            people.map(|person| (person.name, person.shared.len())).collect::<Vec<_>>()
        };
        assert_eq!(shown(&anna), [("Anna".into(), 0), ("Ben".into(), 1), ("me".into(), 0)]);
        assert_eq!(shown(&admin)[1], ("Ben".into(), 2));
        assert!(shown(&ben).is_empty());
        assert!(db.devices_for(&ben).unwrap().iter().all(|device| device.owner.is_none()));

        db.change_setting(ServerSetting::MembersShare(false)).unwrap();
        assert!(!db.may_share(&anna, &pc).unwrap() && shown(&anna).is_empty());
        // What is shared already stays, and so does their own computer.
        assert!(db.may_connect(&ben, &pc).unwrap() && db.may_connect(&anna, &pc).unwrap());
        db.remove_viewer("Anna").unwrap();
        assert!(db.devices().unwrap().iter().all(|device| device.owner.is_none()));
    }

    #[test]
    fn only_the_computer_adds_someone_who_is_always_allowed() {
        let db = Db::in_memory().unwrap();
        let [pc, den] = ["pc", "den"].map(|name| {
            let (code, _) = db.create_code(Purpose::Computer).unwrap();
            db.enroll(&code, name, "Linux", Access::Ask).unwrap().unwrap().0
        });
        let admin = add_viewer(&db, "me", true);
        let [anna, ben] = ["Anna", "Ben"].map(|name| add_viewer(&db, name, false));
        db.set_owner(&pc, Some(&anna.id)).unwrap();
        db.set_shared(&ben.id, &pc, true).unwrap();
        let of = |viewer: &Viewer, person: &Viewer| {
            let people = db.people_for(viewer).unwrap().into_iter();
            people.filter(|other| other.id == person.id).flat_map(|person| person.always_allowed).count()
        };
        let shown = |viewer: &Viewer| {
            db.devices_for(viewer).unwrap().iter().filter(|device| device.always_allowed).count()
        };

        let both = [ben.id.clone(), admin.id.clone()];
        assert!(db.set_always_allowed(&pc, &both).unwrap());
        assert!(!db.set_always_allowed(&pc, &both).unwrap());
        assert!(db.not_allowed_any_more(&pc, &both).unwrap().is_empty());
        db.set_always_allowed(&den, &both[..1]).unwrap();
        assert_eq!((shown(&ben), shown(&admin), shown(&anna)), (1, 1, 0));
        // Owners only learn about their own.
        assert_eq!((of(&admin, &ben), of(&anna, &ben), of(&anna, &admin)), (2, 1, 1));

        // Counts here at once, and until the computer has done it too.
        db.ask_again(&pc, &ben.id).unwrap();
        assert_eq!((shown(&ben), of(&anna, &ben)), (0, 0));
        assert!(!db.set_always_allowed(&pc, &both).unwrap() && db.must_ask_again(&pc, &ben.id).unwrap());
        assert_eq!(db.not_allowed_any_more(&pc, &both).unwrap(), both[..1]);
        assert!(db.set_always_allowed(&pc, &both[1..]).unwrap() && !db.must_ask_again(&pc, &ben.id).unwrap());
        // This does not add anyone.
        db.ask_again(&pc, &ben.id).unwrap();
        assert_eq!(shown(&ben), 0);
        // Chosen again at the computer.
        assert!(db.set_always_allowed(&pc, &both).unwrap());
        assert_eq!(shown(&ben), 1);

        // Owners who may not share can still take it back, and learn nothing else.
        let _joe = add_viewer(&db, "Joe", false);
        db.change_setting(ServerSetting::MembersShare(false)).unwrap();
        let people = db.people_for(&anna).unwrap();
        assert_eq!(people.iter().map(|person| person.name.as_str()).collect::<Vec<_>>(), ["Ben", "me"]);
        assert!(
            people.iter().all(|person| person.shared.is_empty() && person.always_allowed == [pc.clone()])
        );
        assert!(db.owns(&anna, &pc).unwrap() && !db.owns(&anna, &den).unwrap());

        // Gone, also if someone else gets the name.
        db.remove_viewer("Ben").unwrap();
        let new_ben = add_viewer(&db, "Ben", false);
        db.set_shared(&new_ben.id, &pc, true).unwrap();
        assert!(!db.set_always_allowed(&pc, &both).unwrap());
        assert_eq!(db.not_allowed_any_more(&pc, &both).unwrap(), [ben.id]);
        assert_eq!((shown(&new_ben), of(&admin, &new_ben)), (0, 0));
        db.remove_device(&pc).unwrap();
        assert!(!db.set_always_allowed(&pc, &both[1..]).unwrap());
        assert_eq!(of(&admin, &admin), 0);
    }

    #[test]
    fn there_is_always_an_admin() {
        let db = Db::in_memory().unwrap();
        let (me, anna) = (add_viewer(&db, "me", true), add_viewer(&db, "Anna", false));
        assert!(!db.set_admin(&me.id, false).unwrap() && !db.remove_person(&me.id).unwrap());
        assert!(db.set_admin(&anna.id, true).unwrap() && db.set_admin(&me.id, false).unwrap());
        assert!(!db.remove_person(&anna.id).unwrap() && db.remove_person(&me.id).unwrap());
        assert_eq!(db.viewers().unwrap(), [Viewer { admin: true, ..anna }]);
    }

    #[test]
    fn settings_are_kept() {
        let db = Db::in_memory().unwrap();
        assert_eq!(db.settings().unwrap(), ServerSettings::default());
        db.change_setting(ServerSetting::OfferUpdates(false)).unwrap();
        db.change_setting(ServerSetting::CodeMinutes(1440)).unwrap();
        let settings = ServerSettings { offer_updates: false, code_minutes: 1440, members_share: true };
        assert_eq!(db.settings().unwrap(), settings);
        assert_eq!(db.create_code(Purpose::Person).unwrap().1, 1440);
        assert_eq!(db.address().unwrap(), None);
        let address = "[fd7a:115c:a1e0::1]:9000".parse().unwrap();
        db.set_address(address).unwrap();
        assert_eq!((db.address().unwrap(), db.settings().unwrap()), (Some(address), settings));
    }

    #[test]
    fn several_can_open_a_database_from_before_together() {
        for _ in 0..20 {
            let dir = std::env::temp_dir().join(Secret::generate().expose());
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("server.db");
            let old = Connection::open(&path).unwrap();
            old.execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE viewers (name TEXT PRIMARY KEY, token_hash TEXT NOT NULL UNIQUE, admin INTEGER NOT NULL);
                 INSERT INTO viewers VALUES ('me', 'h', 1);",
            )
            .unwrap();
            drop(old);
            let together = std::sync::Barrier::new(4);
            let ids: HashSet<PersonId> = std::thread::scope(|scope| {
                let open = || {
                    together.wait();
                    Db::open(&path).unwrap().viewers().unwrap().remove(0).id
                };
                let threads: Vec<_> = (0..4).map(|_| scope.spawn(open)).collect();
                threads.into_iter().map(|thread| thread.join().unwrap()).collect()
            });
            std::fs::remove_dir_all(&dir).unwrap();
            assert_eq!(ids.len(), 1);
        }
    }
}
