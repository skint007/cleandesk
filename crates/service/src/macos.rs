use std::process::{Command, Output};

use anyhow::{Context, Result, ensure};

/// Of the launch agent, from packaging/macos/install.sh.
pub const NAME: &str = "dev.skint007.cleandesk.agent";

/// Starts the agent unless it is running. Returns `false` if this computer is not set up to be controlled.
pub fn start() -> Result<bool> {
    let Some(plist) = dirs::home_dir().map(|home| home.join(format!("Library/LaunchAgents/{NAME}.plist")))
    else {
        return Ok(false);
    };
    if !plist.exists() {
        return Ok(false);
    }
    if !launchctl(&["print", &service()])?.status.success() {
        let output = launchctl(&["bootstrap", &user(), &plist.to_string_lossy()])?;
        ensure!(output.status.success(), "{}", crate::complaint(&output));
    }
    // Does nothing if it is running.
    let output = launchctl(&["kickstart", &service()])?;
    ensure!(output.status.success(), "{}", crate::complaint(&output));
    Ok(true)
}

/// Stops the launch agent until the next login, if it is what runs this program. Then the end comes from outside,
/// soon after this. Returns `false` if it is not.
pub fn stop() -> Result<bool> {
    if std::env::var("XPC_SERVICE_NAME").ok().as_deref() != Some(NAME) {
        return Ok(false);
    }
    // Can end us before it is done itself, so it may never return.
    let output = launchctl(&["bootout", &service()])?;
    ensure!(output.status.success(), "{}", crate::complaint(&output));
    Ok(true)
}

fn user() -> String {
    format!("gui/{}", rustix::process::getuid().as_raw())
}

fn service() -> String {
    format!("{}/{NAME}", user())
}

fn launchctl(args: &[&str]) -> Result<Output> {
    Command::new("/bin/launchctl").args(args).output().context("could not run launchctl")
}
