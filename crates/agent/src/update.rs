//! Package managers replace the program while it runs, and cannot restart what a user has started.

use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tracing::{info, warn};

use crate::{Agent, lock};

/// Also how long a new program has to be there before it is used, so that an update can finish.
const INTERVAL: Duration = Duration::from_secs(60);

type Version = (u64, u64, i64, i64);

static RUNNING: OnceLock<(PathBuf, Version)> = OnceLock::new();

/// Turns on [`follow`]. To be called first, because the path is lost once the program has been replaced.
pub fn remember_program() {
    if let Ok(program) = std::env::current_exe()
        && let Some(version) = version(&program)
    {
        let _ = RUNNING.set((program, version));
    }
}

/// Continues as the new program once this one has been replaced and nobody is connected.
pub(crate) async fn follow(agent: Arc<Agent>) {
    let Some((program, running)) = RUNNING.get() else { return };
    let mut last = *running;
    loop {
        tokio::time::sleep(INTERVAL).await;
        // Missing for a moment, or for good if it was uninstalled.
        let Some(now) = version(program) else { continue };
        let settled = now == std::mem::replace(&mut last, now);
        if now == *running || !settled {
            continue;
        }
        // Held so that nobody can connect in between.
        let active = lock(&agent.active);
        if active.is_none() {
            info!("continuing as the updated program");
            let error = Command::new(program).args(std::env::args_os().skip(1)).exec();
            warn!("could not start the updated program: {error}");
        }
    }
}

/// Differs for every file that was ever at this path.
fn version(path: &Path) -> Option<Version> {
    let file = path.metadata().ok()?;
    Some((file.dev(), file.ino(), file.mtime(), file.mtime_nsec()))
}
