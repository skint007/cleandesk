//! Keeps the viewer up to date. The new version comes from the server and has to be signed by the publisher, see
//! `cleandesk_update`. It is used the next time that the viewer starts, because someone may be using it now.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use anyhow::Result;
use cleandesk_proto::net::server_address;
use cleandesk_update::{Source, Version, beside, clean_up, current, may_change, retire, try_out};
use tokio::sync::watch;
use tokio::task::AbortHandle;
use tracing::info;

use crate::Wake;

const NAME: &str = "cleandesk-viewer";
const FIRST_CHECK: Duration = Duration::from_secs(5);
const INTERVAL: Duration = Duration::from_secs(10 * 60);

/// This program, as it was when we started.
static PROGRAM: OnceLock<(PathBuf, Identity)> = OnceLock::new();

type Identity = (u64, SystemTime);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum News {
    /// Installed. Starting again is all that is left to do.
    Installed,
    /// The server has it, but something else is in charge of this program, such as a package manager.
    Available(Version),
}

/// Looks for updates until dropped.
pub struct Updates {
    news: watch::Receiver<Option<News>>,
    task: AbortHandle,
}

/// Turns updates on. To be called at the start of the program itself, and by nothing else that uses this library.
pub fn enable() {
    if let Ok(program) = std::env::current_exe()
        && let Some(identity) = identity(&program)
    {
        let _ = PROGRAM.set((program, identity));
    }
}

/// Starts the program that is there now, like this one was started.
pub fn start_again() -> Result<()> {
    if let Some((program, _)) = PROGRAM.get() {
        // With `--show` it would only bring this window to the front.
        Command::new(program).args(std::env::args_os().skip(1).filter(|arg| arg != "--show")).spawn()?;
    }
    Ok(())
}

/// Of this program, even if a newer one is installed by now.
pub fn version() -> Version {
    current()
}

impl Updates {
    pub fn follow(server: &str, wake: Wake) -> Self {
        let source = Source::new(server_address(server));
        let (tx, news) = watch::channel(None);
        let task = tokio::spawn(async move {
            let Some((program, identity)) = PROGRAM.get() else { return };
            tokio::time::sleep(FIRST_CHECK).await;
            // One that does not run here. It would be the same the next time.
            let mut useless = None;
            loop {
                match check(&source, program, identity, &mut useless).await {
                    Ok(news) => {
                        if tx.send_if_modified(|last| std::mem::replace(last, news.clone()) != news) {
                            wake();
                        }
                    }
                    // Not worth a message. The next time is soon.
                    Err(e) => info!("no update: {e:#}"),
                }
                tokio::time::sleep(INTERVAL).await;
            }
        });
        Self { news, task: task.abort_handle() }
    }

    pub fn news(&self) -> Option<News> {
        self.news.borrow().clone()
    }
}

impl Drop for Updates {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn check(
    source: &Source,
    program: &Path,
    running: &Identity,
    useless: &mut Option<Version>,
) -> Result<Option<News>> {
    // By another window, the agent or a package manager.
    let replaced = || identity(program).is_some_and(|now| now != *running);
    if replaced() {
        return Ok(Some(News::Installed));
    }
    clean_up(program);
    let Some(release) = source.latest().await?.filter(|release| release.version > current()) else {
        return Ok(None);
    };
    if useless.as_ref() == Some(&release.version) {
        return Ok(None);
    }
    if cfg!(windows) && !may_change(program) && program.with_file_name("cleandesk-agent.exe").exists() {
        // The agent will replace us soon.
        return Ok(None);
    }
    let Some(file) = release.program(NAME).filter(|_| may_change(program)) else {
        return Ok(Some(News::Available(release.version)));
    };
    // Another window can be doing the same.
    let new = beside(program, &format!("new-{}", std::process::id()));
    source.download(file, &new).await?;
    let installed = match try_out(&new, NAME, &release.version).await {
        Ok(()) if replaced() => Ok(()),
        Ok(()) => retire(program, &new),
        Err(e) => {
            *useless = Some(release.version);
            Err(e)
        }
    };
    let _ = std::fs::remove_file(&new);
    installed.map(|()| Some(News::Installed))
}

fn identity(program: &Path) -> Option<Identity> {
    let file = program.metadata().ok()?;
    Some((file.len(), file.modified().ok()?))
}
