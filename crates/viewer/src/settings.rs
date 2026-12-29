use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use cleandesk_proto::{Secret, write_private};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub server: String,
    pub token: Secret,
    #[serde(default = "yes")]
    pub share_clipboard: bool,
    #[serde(default = "yes")]
    pub send_shortcuts: bool,
}

fn yes() -> bool {
    true
}

impl Settings {
    pub fn new(server: String, token: Secret) -> Self {
        Self { server, token, share_clipboard: true, send_shortcuts: true }
    }

    pub fn default_path() -> Result<PathBuf> {
        Ok(dirs::config_dir().context("no configuration directory")?.join("cleandesk/viewer.json"))
    }

    /// `None` if nothing usable is saved, in which case the app asks.
    pub fn load(path: &Path) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        write_private(path, &serde_json::to_vec_pretty(self)?)
    }
}
