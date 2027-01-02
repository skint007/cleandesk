//! Keeps the viewer up to date. The new version comes from the server and has to be signed by the publisher, see
//! `cleandesk_update`. The window then starts again as the new version once nobody is using it.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use cleandesk_proto::net::server_address;
use cleandesk_update::{
    Source, Version, ask_version, beside, clean_up, current, may_change, retire, try_out,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, watch};
use tokio::task::AbortHandle;
use tracing::info;

use crate::Wake;

const NAME: &str = "cleandesk-viewer";
const FIRST_CHECK: Duration = Duration::from_secs(5);
const INTERVAL: Duration = Duration::from_secs(10 * 60);
/// How often to look whether something else has replaced the program, such as a package manager.
const LOOK: Duration = Duration::from_secs(30);
/// Has a [`Window`] for the new version.
const WINDOW: &str = "CLEANDESK_WINDOW";

/// This program, as it was when we started.
static PROGRAM: OnceLock<(PathBuf, Identity)> = OnceLock::new();
/// Whether we could replace it when we started.
static MAY_CHANGE: OnceLock<bool> = OnceLock::new();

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
    hurry: Arc<Notify>,
    task: AbortHandle,
}

/// Turns updates on. To be called at the start of the program itself, and by nothing else that uses this library.
pub fn enable() {
    if let Ok(program) = std::env::current_exe()
        && let Some(identity) = identity(&program)
    {
        // Only now, because it writes a file, and two of them at once would be in each other's way.
        let _ = MAY_CHANGE.set(may_change(&program));
        let _ = PROGRAM.set((program, identity));
    }
}

/// Whether new versions install themselves. Otherwise something else is in charge, such as a package manager.
pub fn by_itself() -> bool {
    let has_agent = |program: &Path| program.with_file_name("cleandesk-agent.exe").exists();
    MAY_CHANGE.get() == Some(&true) || cfg!(windows) && PROGRAM.get().is_some_and(|(p, _)| has_agent(p))
}

/// What stays the same when the window starts again as a new version.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Window {
    /// Where it was, if the desktop says that.
    pub position: Option<(f32, f32)>,
    pub size: Option<(f32, f32)>,
    pub maximized: bool,
    pub minimized: bool,
    pub focused: bool,
    pub notice: Option<String>,
}

impl Window {
    /// From the version before, if that is how we were started.
    pub fn before() -> Option<Self> {
        serde_json::from_str(&std::env::var(WINDOW).ok()?).ok()
    }
}

/// Set once the window should start again.
static AGAIN: Mutex<Option<Window>> = Mutex::new(None);

/// To be called before closing the window. [`start_again`] does the rest.
pub fn plan_start(window: Window) {
    *AGAIN.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(window);
}

/// Continues as the program that is there now, started like this one was, if that is planned. To be called at the end.
pub fn start_again() -> Result<()> {
    let window = AGAIN.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
    let (Some(window), Some((program, _))) = (window, PROGRAM.get()) else { return Ok(()) };
    let mut command = Command::new(program);
    // With `--show` it would bring another window to the front instead, if there is one.
    command.args(std::env::args_os().skip(1).filter(|arg| arg != "--show"));
    command.env(WINDOW, serde_json::to_string(&window)?);
    // In our place. If we were started as a systemd unit, a new process would end together with us.
    #[cfg(unix)]
    return Err(std::os::unix::process::CommandExt::exec(&mut command).into());
    #[cfg(not(unix))]
    Ok(command.spawn().map(drop)?)
}

/// Of this program, even if a newer one is installed by now.
pub fn version() -> Version {
    current()
}

impl Updates {
    pub fn follow(server: &str, wake: Wake) -> Self {
        let source = Source::new(server_address(server));
        let (tx, news) = watch::channel(None);
        let hurry = Arc::new(Notify::new());
        let hurried = hurry.clone();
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
                // Asking the server takes more than looking at a file.
                let next = Instant::now() + INTERVAL;
                while Instant::now() < next {
                    if tokio::time::timeout(LOOK, hurried.notified()).await.is_ok() {
                        break;
                    }
                    if tx.borrow().as_ref() != Some(&News::Installed) && is_replaced(program, identity) {
                        break;
                    }
                }
            }
        });
        Self { news, hurry, task: task.abort_handle() }
    }

    /// Looks soon, and not only when it is time again. What is being installed already goes on.
    pub fn hurry(&self) {
        self.hurry.notify_one();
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
    let replaced = || is_replaced(program, running);
    if replaced() {
        // A package manager may still be busy with what the program needs.
        ask_version(program).await?;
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

fn is_replaced(program: &Path, running: &Identity) -> bool {
    identity(program).is_some_and(|now| now != *running)
}

fn identity(program: &Path) -> Option<Identity> {
    let file = program.metadata().ok()?;
    Some((file.len(), file.modified().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_from_other_versions_are_understood() {
        let window = Window { size: Some((800.0, 600.0)), notice: Some("Bye".into()), ..Window::default() };
        let text = serde_json::to_string(&window).unwrap();
        assert_eq!(serde_json::from_str::<Window>(&text).unwrap(), window);
        let other: Window = serde_json::from_str(r#"{"size":[800.0,600.0],"new":1}"#).unwrap();
        assert_eq!(other.size, window.size);
    }
}
