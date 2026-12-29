//! What an installed package leaves to the person at a Linux computer: the desktop's approval and
//! starting the agent with the desktop.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail, ensure};
use cleandesk_proto::net::tailnet_ip;

use crate::desktop::native::token_path;

/// Desktops take the app's identity from this name.
const SERVICE: &str = "app-dev.skint007.cleandesk.service";
/// Has the same identity.
const APPROVAL: &str = "app-dev.skint007.cleandesk@setup.service";

/// Fails if this could not work here, before anything is changed.
pub fn check() -> Result<()> {
    ensure!(!rustix::process::geteuid().is_root(), "run this as the user who uses the desktop, without sudo");
    ensure!(
        tailnet_ip().is_some(),
        "Tailscale is not connected; run `sudo systemctl enable --now tailscaled` and `sudo tailscale up` first"
    );
    // systemd remembers units that have been removed since.
    let _ = systemctl(&["daemon-reload"]).status();
    // Units in the user's own folder come before those of a package.
    let shown = systemctl(&["show", "--property=ExecStart", "--value", SERVICE]).output();
    let shown = String::from_utf8_lossy(&shown.context("could not run systemctl")?.stdout).into_owned();
    let Some(program) = started_program(&shown) else {
        bail!("{SERVICE} is not installed; it is part of the cleandesk package");
    };
    let this = std::env::current_exe()?;
    ensure!(
        program.canonicalize().ok() == this.canonicalize().ok(),
        "{SERVICE} starts {}, but this is {}. If that is from an older installation, remove it and \
         ~/.config/systemd/user/{SERVICE}, and try again",
        program.display(),
        this.display()
    );
    Ok(())
}

/// The program in what systemd shows for `ExecStart`: `{ path=/usr/bin/x ; argv[]=/usr/bin/x run ; ... }`.
fn started_program(shown: &str) -> Option<PathBuf> {
    let (_, rest) = shown.split_once("path=")?;
    Some(rest.split_once(" ;")?.0.into())
}

/// Shows the desktop's dialog for sharing the screen. The approval belongs to the program that asks, and that is
/// the terminal for anything started here, so this has to run as a service like the agent does.
pub fn approve() -> Result<()> {
    // Still waiting for an answer if an earlier attempt was interrupted.
    let _ = systemctl(&["stop", APPROVAL]).stderr(Stdio::null()).status();
    let before = SystemTime::now();
    let approved = Command::new("systemd-run")
        .args(["--user", "--wait", "--pipe", "--collect", "--quiet", "--property=RuntimeMaxSec=300"])
        .arg(format!("--unit={APPROVAL}"))
        .arg(std::env::current_exe()?)
        .arg("authorize")
        .status()
        .context("could not run systemd-run")?;
    ensure!(
        approved.success(),
        "the desktop did not approve screen sharing. CleanDesk needs KDE Plasma, or another desktop that can \
         share its screen and accept input, on Wayland"
    );
    if !token_path().is_some_and(|path| changed_since(&path, before)) {
        println!(
            "Your desktop will ask again each time someone connects. To avoid that, run \
             `cleandesk-agent setup` once more afterwards, without options, and let it remember the approval."
        );
    }
    Ok(())
}

fn changed_since(path: &Path, time: SystemTime) -> bool {
    // File systems can round down.
    let time = time - Duration::from_secs(2);
    path.metadata().and_then(|file| file.modified()).is_ok_and(|modified| modified >= time)
}

/// Starts the agent, now and whenever the desktop starts.
pub fn start() -> Result<()> {
    // "enable" would keep a link to a unit that is gone, from an older installation.
    for args in [["reenable", "--quiet", SERVICE].as_slice(), &["restart", SERVICE]] {
        ensure!(systemctl(args).status()?.success(), "systemctl --user {} failed", args.join(" "));
    }
    // Long enough to notice that it cannot start.
    std::thread::sleep(Duration::from_secs(2));
    if !systemctl(&["is-active", "--quiet", SERVICE]).status()?.success() {
        bail!(
            "the agent does not keep running; see `journalctl --user -u {SERVICE}`. Then run \
             `cleandesk-agent setup` again, without options"
        );
    }
    Ok(())
}

fn systemctl(args: &[&str]) -> Command {
    let mut command = Command::new("systemctl");
    command.arg("--user").args(args);
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_program_of_a_unit() {
        let shown =
            "{ path=/usr/bin/cleandesk-agent ; argv[]=/usr/bin/cleandesk-agent run ; ignore_errors=no }\n";
        assert_eq!(started_program(shown), Some("/usr/bin/cleandesk-agent".into()));
        assert_eq!(started_program("\n"), None);
    }
}
