use std::process::Command;

use anyhow::{Context, Result, ensure};

/// Desktops take the app's identity from this name.
pub const NAME: &str = "app-dev.skint007.cleandesk.service";

/// Starts the agent unless it is running. Returns `false` if this computer is not set up to be controlled.
pub fn start() -> Result<bool> {
    if !dirs::config_dir().is_some_and(|dir| dir.join("cleandesk/agent.json").exists()) {
        return Ok(false);
    }
    // Someone who has disabled it does not want it. Without systemd, there is nothing to start either.
    let enabled = systemctl(&["is-enabled", NAME]).output();
    // Also `enabled-runtime`.
    if !enabled.is_ok_and(|output| output.stdout.starts_with(b"enabled")) {
        return Ok(false);
    }
    let output = systemctl(&["start", NAME]).output().context("could not run systemctl")?;
    ensure!(output.status.success(), "{}", crate::complaint(&output));
    Ok(true)
}

/// Stops the service until the next login, if it is what runs this program. Then the end comes from outside, soon
/// after this. Returns `false` if it is not.
pub fn stop() -> Result<bool> {
    let group = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    if !runs_in_service(&group) {
        return Ok(false);
    }
    // Without waiting, because this command belongs to the service too, and ends with it.
    let output = systemctl(&["stop", "--no-block", NAME]).output().context("could not run systemctl")?;
    ensure!(output.status.success(), "{}", crate::complaint(&output));
    Ok(true)
}

fn runs_in_service(group: &str) -> bool {
    group.lines().any(|line| line.rsplit('/').next() == Some(NAME))
}

pub fn systemctl(args: &[&str]) -> Command {
    let mut command = Command::new("systemctl");
    command.arg("--user").args(args);
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_its_own_service() {
        let slice = "0::/user.slice/user-1000.slice/user@1000.service/app.slice";
        assert!(runs_in_service(&format!("{slice}/app-dev.skint007.cleandesk.slice/{NAME}\n")));
        assert!(!runs_in_service(&format!("{slice}/app-org.kde.konsole-1234.scope\n")));
        // The viewer, when the agent has started it.
        assert!(!runs_in_service(&format!("{slice}/app-dev.skint007.cleandesk.viewer@1a2b3c4d.service\n")));
        assert!(!runs_in_service(""));
    }
}
