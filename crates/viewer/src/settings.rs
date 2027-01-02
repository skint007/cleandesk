use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use cleandesk_proto::{Outline, Quality, Secret, write_private};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub server: String,
    pub token: Secret,
    /// What people see when we ask to connect. If empty, they see the name of this viewer on the server.
    #[serde(default)]
    pub name: String,
    #[serde(default = "yes")]
    pub share_clipboard: bool,
    #[serde(default = "yes")]
    pub send_shortcuts: bool,
    /// Whether the bar of a session stays open.
    #[serde(default)]
    pub pin_bar: bool,
    /// How good the picture of a session should be.
    #[serde(default)]
    pub quality: Quality,
}

fn yes() -> bool {
    true
}

impl Settings {
    pub fn new(server: String, token: Secret) -> Self {
        Self {
            server,
            token,
            name: String::new(),
            share_clipboard: true,
            send_shortcuts: true,
            pin_bar: false,
            quality: Quality::default(),
        }
    }

    pub fn default_path() -> Result<PathBuf> {
        Ok(dirs::config_dir().context("no configuration directory")?.join("cleandesk/viewer.json"))
    }

    /// Where the agent on this computer looks for the outline, if these are the settings at the default path.
    pub fn outline_path(path: &Path) -> PathBuf {
        path.with_file_name(Outline::FILE)
    }

    /// `None` if nothing usable is saved, in which case the app asks.
    pub fn load(path: &Path) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        write_private(path, &serde_json::to_vec_pretty(self)?)
    }
}
