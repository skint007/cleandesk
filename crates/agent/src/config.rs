use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use cleandesk_proto::{PersonId, Secret, write_private};
use serde::{Deserialize, Serialize};

/// This computer's identity, created by enrolling.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub server: String,
    pub id: String,
    pub key: Secret,
    /// Someone at the computer chose to be asked before each session. Nobody else can change that.
    #[serde(default)]
    pub ask_first: bool,
    /// Whom someone at the computer chose to let in without asking from then on.
    #[serde(default)]
    pub always_allowed: Vec<Trusted>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trusted {
    pub id: PersonId,
    /// Only to be shown.
    pub name: String,
}

impl Config {
    pub fn default_path() -> Result<PathBuf> {
        Ok(data_dir()?.join("agent.json"))
    }

    pub fn load(path: &Path) -> Result<Self> {
        let json = std::fs::read(path).with_context(|| {
            format!("could not read {}; run `cleandesk-agent enroll` first", path.display())
        })?;
        serde_json::from_slice(&json).with_context(|| format!("{} is damaged", path.display()))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        write_private(path, &serde_json::to_vec_pretty(self)?)
    }

    /// Takes the place of what is there, after enrolling.
    pub fn enrol(mut self, path: &Path) -> Result<()> {
        let _changing = Self::lock(path)?;
        // What someone here has chosen stays.
        self.ask_first = match Self::load(path) {
            Ok(before) => before.ask_first,
            // It is there but damaged, so nobody knows. Being asked too often does no harm.
            Err(_) => path.exists(),
        };
        self.save(path)
    }

    /// To be held while reading and then changing what is at `path`. The agent and someone who enrols the computer
    /// again are two processes, and one could undo what the other has just saved.
    pub(crate) fn lock(path: &Path) -> Result<File> {
        // Of its own, because saving replaces the other one.
        let mut name = path.file_name().context("path has no file name")?.to_owned();
        name.push(".lock");
        let path = path.with_file_name(name);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let mut options = File::options();
        options.write(true).create(true).truncate(false);
        // Whoever can open it can lock it, and then nothing could be saved.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(&path).with_context(|| format!("opening {}", path.display()))?;
        // Not every file system can do this. Saving matters more then.
        let _ = file.lock();
        Ok(file)
    }
}

/// Per user, except on Windows, where the agent runs as a service for the whole computer.
pub fn data_dir() -> Result<PathBuf> {
    #[cfg(windows)]
    let dir =
        PathBuf::from(std::env::var_os("ProgramData").context("ProgramData is not set")?).join("CleanDesk");
    #[cfg(not(windows))]
    let dir = dirs::config_dir().context("no configuration directory")?.join("cleandesk");
    Ok(dir)
}
