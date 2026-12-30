use std::collections::HashSet;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use cleandesk_proto::{Access, Device, DeviceId, Secret};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

const ENROLL_CODE_SECONDS: i64 = 60 * 60;

/// Devices, viewers and enrolment codes. Secrets are stored only as hashes; they are 160 random
/// bits, so a plain SHA-256 is enough.
pub struct Db(Mutex<Connection>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Viewer {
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

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(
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
             CREATE TABLE IF NOT EXISTS shares (
                 viewer TEXT NOT NULL,
                 device TEXT NOT NULL,
                 PRIMARY KEY (viewer, device)
             );",
        )?;
        // Added later.
        let known =
            conn.prepare("SELECT 1 FROM pragma_table_info('devices') WHERE name = 'locked'")?.exists([])?;
        if !known {
            conn.execute("ALTER TABLE devices ADD COLUMN locked INTEGER NOT NULL DEFAULT 0", [])?;
        }
        Ok(Self(Mutex::new(conn)))
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn create_enroll_code(&self) -> Result<Secret> {
        let code = Secret::generate();
        let conn = self.conn();
        conn.execute("DELETE FROM enroll_codes WHERE expires < ?1", [now()])?;
        conn.execute(
            "INSERT INTO enroll_codes (code_hash, expires) VALUES (?1, ?2)",
            params![hash(&code), now() + ENROLL_CODE_SECONDS],
        )?;
        Ok(code)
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
            params![hash(code), now()],
        )?;
        if used == 0 {
            return Ok(None);
        }
        let id = Secret::generate().expose()[..12].to_owned();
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
    pub fn login_device(&self, id: &str, key: &Secret, os: &str, locked: bool) -> Result<bool> {
        let updated = self.conn().execute(
            "UPDATE devices SET os = ?3, last_seen = ?4, locked = locked OR ?5, unattended = unattended AND NOT ?5
             WHERE id = ?1 AND key_hash = ?2",
            params![id, hash(key), os, now(), locked],
        )?;
        Ok(updated == 1)
    }

    pub fn touch_device(&self, id: &str) -> Result<()> {
        self.conn().execute("UPDATE devices SET last_seen = ?2 WHERE id = ?1", params![id, now()])?;
        Ok(())
    }

    /// The devices that `viewer` may see and connect to: all for an admin, otherwise what was shared with them.
    pub fn devices_for(&self, viewer: &Viewer) -> Result<Vec<Device>> {
        let mut devices = self.devices()?;
        if !viewer.admin {
            let shared = self.shared_with(&viewer.name)?;
            devices.retain(|device| shared.contains(&device.id));
        }
        Ok(devices)
    }

    fn shared_with(&self, viewer: &str) -> Result<HashSet<DeviceId>> {
        let conn = self.conn();
        let mut query = conn.prepare("SELECT device FROM shares WHERE viewer = ?1")?;
        let rows = query.query_map([viewer], |row| row.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn may_connect(&self, viewer: &Viewer, device: &str) -> Result<bool> {
        Ok(viewer.admin || self.shared_with(&viewer.name)?.contains(device))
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

    /// All devices by name. `online` is always false here; only the running server knows.
    pub fn devices(&self) -> Result<Vec<Device>> {
        let conn = self.conn();
        let mut query = conn.prepare(
            "SELECT id, name, os, unattended, last_seen, locked FROM devices ORDER BY name COLLATE NOCASE, id",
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
        Ok(tx.commit()?)
    }

    pub fn add_viewer(&self, name: &str, admin: bool) -> Result<Secret> {
        let token = Secret::generate();
        let added = self.conn().execute(
            "INSERT OR IGNORE INTO viewers (name, token_hash, admin) VALUES (?1, ?2, ?3)",
            params![name, hash(&token), admin],
        )?;
        if added == 0 {
            bail!("there is already a viewer called {name}");
        }
        Ok(token)
    }

    pub fn viewer(&self, token: &Secret) -> Result<Option<Viewer>> {
        Ok(self
            .conn()
            .query_row("SELECT name, admin FROM viewers WHERE token_hash = ?1", [hash(token)], |row| {
                Ok(Viewer { name: row.get(0)?, admin: row.get(1)? })
            })
            .optional()?)
    }

    pub fn viewers(&self) -> Result<Vec<Viewer>> {
        let conn = self.conn();
        let mut query = conn.prepare("SELECT name, admin FROM viewers ORDER BY name")?;
        let rows = query.query_map([], |row| Ok(Viewer { name: row.get(0)?, admin: row.get(1)? }))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn remove_viewer(&self, name: &str) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let removed = tx.execute("DELETE FROM viewers WHERE name = ?1", [name])? > 0;
        // Someone else can get the same name later.
        tx.execute("DELETE FROM shares WHERE viewer = ?1", [name])?;
        tx.commit()?;
        Ok(removed)
    }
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

    #[test]
    fn enroll_code_works_once() {
        let db = Db::in_memory().unwrap();
        let code = db.create_enroll_code().unwrap();
        let (id, key) = db.enroll(&code, "pc", "Linux", Access::Ask).unwrap().unwrap();
        assert!(db.enroll(&code, "other", "Linux", Access::Ask).unwrap().is_none());
        assert!(db.login_device(&id, &key, "Linux", false).unwrap());
        assert!(!db.login_device(&id, &Secret::generate(), "Linux", false).unwrap());
        assert_eq!(db.device_access(&id).unwrap(), Some(Access::Ask));
    }

    #[test]
    fn someone_at_the_computer_has_the_last_word() {
        let db = Db::in_memory().unwrap();
        let code = db.create_enroll_code().unwrap();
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
        assert!(db.login_device(&id, &key, "Linux", true).unwrap());
        assert_eq!(now(), (Access::Ask, true));
        // The computer has forgotten it.
        assert!(db.login_device(&id, &key, "Linux", false).unwrap());
        assert_eq!(now(), (Access::Ask, true));
    }

    #[test]
    fn databases_from_before_are_updated() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE devices (id TEXT PRIMARY KEY, key_hash TEXT NOT NULL, name TEXT NOT NULL,
                 os TEXT NOT NULL, unattended INTEGER NOT NULL, last_seen INTEGER);
             INSERT INTO devices VALUES ('a', 'h', 'pc', 'Linux', 1, NULL);",
        )
        .unwrap();
        let db = Db::init(Db::init(conn).unwrap().0.into_inner().unwrap()).unwrap();
        assert_eq!(
            (db.devices().unwrap()[0].access, db.devices().unwrap()[0].locked),
            (Access::Unattended, false)
        );
    }

    #[test]
    fn expired_code_is_refused() {
        let db = Db::in_memory().unwrap();
        let code = db.create_enroll_code().unwrap();
        db.conn().execute("UPDATE enroll_codes SET expires = 1", []).unwrap();
        assert!(db.enroll(&code, "pc", "Linux", Access::Ask).unwrap().is_none());
    }

    #[test]
    fn others_only_see_what_is_shared_with_them() {
        let db = Db::in_memory().unwrap();
        let add = |name: &str| {
            let code = db.create_enroll_code().unwrap();
            db.enroll(&code, name, "Linux", Access::Ask).unwrap().unwrap().0
        };
        let (pc, den, other_den) = (add("PC"), add("den"), add("Den"));
        let admin = Viewer { name: "me".into(), admin: true };
        let guest = Viewer { name: "guest".into(), admin: false };
        db.add_viewer("me", true).unwrap();
        db.add_viewer("guest", false).unwrap();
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
        db.add_viewer("guest", false).unwrap();
        assert!(seen(&guest).is_empty());
    }

    #[test]
    fn sharing_with_someone_who_is_being_removed_leaves_nothing_behind() {
        let dir = std::env::temp_dir().join(Secret::generate().expose());
        let db = Db::open(&dir.join("server.db")).unwrap();
        let other = Db::open(&dir.join("server.db")).unwrap();
        let code = db.create_enroll_code().unwrap();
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
        assert_eq!(db.viewer(&token).unwrap(), Some(Viewer { name: "me".into(), admin: true }));
        assert!(db.remove_viewer("me").unwrap());
        assert_eq!(db.viewer(&token).unwrap(), None);
    }
}
