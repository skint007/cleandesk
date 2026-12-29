use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use cleandesk_proto::{Access, Device, DeviceId, Secret};
use rusqlite::{Connection, OptionalExtension, params};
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
    pub fn choose_access(&self, id: &str, access: Access) -> Result<()> {
        let unattended = access == Access::Unattended;
        self.conn().execute(
            "UPDATE devices SET unattended = ?2, locked = NOT ?2 WHERE id = ?1",
            params![id, unattended],
        )?;
        Ok(())
    }

    pub fn rename_device(&self, id: &str, name: &str) -> Result<()> {
        self.conn().execute("UPDATE devices SET name = ?2 WHERE id = ?1", params![id, name])?;
        Ok(())
    }

    pub fn remove_device(&self, id: &str) -> Result<()> {
        self.conn().execute("DELETE FROM devices WHERE id = ?1", [id])?;
        Ok(())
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
        Ok(self.conn().execute("DELETE FROM viewers WHERE name = ?1", [name])? > 0)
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
        db.choose_access(&id, Access::Ask).unwrap();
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
    fn removed_viewer_loses_access() {
        let db = Db::in_memory().unwrap();
        let token = db.add_viewer("me", true).unwrap();
        assert!(db.add_viewer("me", false).is_err());
        assert_eq!(db.viewer(&token).unwrap(), Some(Viewer { name: "me".into(), admin: true }));
        assert!(db.remove_viewer("me").unwrap());
        assert_eq!(db.viewer(&token).unwrap(), None);
    }
}
