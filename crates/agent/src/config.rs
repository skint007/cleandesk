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
