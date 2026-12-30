//! Opens the program for seeing other computers from the tray, if it is installed on this one.

use std::path::PathBuf;

#[cfg(not(target_os = "macos"))]
use tracing::warn;

const NAME: &str = if cfg!(windows) { "cleandesk-viewer.exe" } else { "cleandesk-viewer" };

/// Where it is. `None` if it is not installed.
pub fn find() -> Option<PathBuf> {
    // There is no package with the viewer for Macs yet.
    if cfg!(target_os = "macos") {
        return None;
    }
    let beside = std::env::current_exe().ok().and_then(|agent| Some(agent.parent()?.join(NAME)));
    // On Windows, the agent has more rights than the user, so only a place counts that belongs to administrators.
    let others = if cfg!(windows) { None } else { std::env::var_os("PATH") };
    let others: Vec<_> =
        others.iter().flat_map(std::env::split_paths).map(|folder| folder.join(NAME)).collect();
    beside.into_iter().chain(others).find(|path| path.is_file())
}

/// Shows its window, or starts it. `token` is what the desktop gave us for that, so that it allows the window to
/// come to the front.
#[cfg(target_os = "linux")]
pub fn open(token: Option<String>) {
    use cleandesk_proto::Secret;
    use tokio::process::Command;

    let Some(viewer) = find() else { return warn!("the viewer is not installed any more") };
    tokio::spawn(async move {
        // As an app of its own. If it belonged to our service, it would end together with it.
        let unit = format!("app-dev.skint007.cleandesk.viewer@{}.service", &Secret::generate().expose()[..8]);
        let mut command = Command::new("systemd-run");
        command.args(["--user", "--collect", "--quiet"]).arg(format!("--unit={unit}"));
        if let Some(token) = &token {
            command.arg(format!("--setenv=XDG_ACTIVATION_TOKEN={token}"));
        }
        let started = command.arg("--").arg(&viewer).arg("--show").status().await;
        if started.is_ok_and(|status| status.success()) {
            return;
        }
        // No systemd. Waits for the end, or there would be a process left that nobody has asked about.
        let mut command = Command::new(&viewer);
        command.arg("--show").envs(token.map(|token| ("XDG_ACTIVATION_TOKEN", token)));
        if let Err(e) = command.status().await {
            warn!("could not open the viewer: {e}");
        }
    });
}

#[cfg(windows)]
pub fn open(_: Option<String>) {
    let Some(viewer) = find() else { return warn!("the viewer is not installed any more") };
    // Windows can take a moment, for example to check the program for viruses.
    tokio::task::spawn_blocking(move || {
        if let Err(e) = crate::service::open_as_user(&viewer, "--show") {
            warn!("could not open the viewer: {e}");
        }
    });
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn open(_: Option<String>) {}
