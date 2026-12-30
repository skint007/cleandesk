//! Keeps the agent up to date, without anyone at the computer having to do something.
//!
//! The new version comes from the server and has to be signed by the publisher, see `cleandesk_update`. It takes
//! over once nobody is connected. Since nobody may be able to reach the computer if it does not work, the one
//! before is kept until the new one was online for a while, and comes back otherwise.
//!
//! Where a package manager is in charge, this leaves the files alone and continues as the new program once the
//! package manager has replaced it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use cleandesk_proto::write_private;
use cleandesk_update::{
    File, Release, Source, Version, beside, clean_up, current, may_change, remove, retire, swap, try_out,
};
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

use crate::{Agent, lock};

const NAME: &str = "cleandesk-agent";
const FIRST_CHECK: Duration = Duration::from_secs(60);
const INTERVAL: Duration = Duration::from_secs(10 * 60);
/// How long a new version has to be online before the old one is given up.
const PROBATION: Duration = Duration::from_secs(60);
/// How long it can take until that is achieved, before the old one comes back.
const PATIENCE: Duration = Duration::from_secs(5 * 60);
/// How often a new version may start until then. On Windows this includes the service.
const MAX_STARTS: u32 = 8;
/// How long to stay away from a version that did not work. Maybe the reason was something else.
const PAUSE: Duration = Duration::from_secs(24 * 60 * 60);
/// Tells whoever started us that the program was replaced, so that they start the new one, and on Windows also
/// become the new one themselves.
pub const REPLACED: i32 = 75;

/// This program, as it was when we started. The path would be lost once it is replaced.
static PROGRAM: OnceLock<Program> = OnceLock::new();

struct Program {
    path: PathBuf,
    /// Where [`State`] is kept.
    state: PathBuf,
}

/// Survives restarts.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
struct State {
    /// The new version that still has to prove itself.
    #[serde(default)]
    trial: Option<Trial>,
    /// One that did not, and when that was in Unix seconds.
    #[serde(default)]
    failed: Option<(Version, u64)>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Trial {
    version: Version,
    /// The one before.
    old: PathBuf,
    starts: u32,
}

impl State {
    fn load(path: &Path) -> Self {
        std::fs::read(path).ok().and_then(|json| serde_json::from_slice(&json).ok()).unwrap_or_default()
    }

    fn save(&self, path: &Path) -> Result<()> {
        write_private(path, &serde_json::to_vec_pretty(self)?)
    }

    /// Counts a start of this version. Returns whether it is over for it.
    fn start(&mut self, version: &Version) -> bool {
        // Someone has installed another one in the meantime.
        self.trial.take_if(|trial| trial.version != *version);
        let Some(trial) = &mut self.trial else { return false };
        trial.starts += 1;
        trial.starts > MAX_STARTS
    }

    fn may_try(&self, version: &Version, now: u64) -> bool {
        self.failed.as_ref().is_none_or(|(failed, when)| {
            // Also if the clock was wrong then.
            failed != version || now.abs_diff(*when) > PAUSE.as_secs()
        })
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// Turns on [`stay_current`]. To be called at the start of the program itself, and by nothing else that uses this
/// library. `config` is the configuration file. If this version has failed too often, goes back to the one before
/// and does not return.
pub fn enable(config: &Path) {
    let Ok(path) = std::env::current_exe() else { return };
    #[cfg(target_os = "linux")]
    replaced::remember(&path);
    let state = config.with_file_name("agent-update.json");
    let program = PROGRAM.get_or_init(|| Program { path, state });
    let mut state = State::load(&program.state);
    if state.trial.is_none() {
        return;
    }
    let failed = state.start(&current());
    if let Err(e) = state.save(&program.state) {
        warn!("could not count the starts of this version: {e:#}");
    }
    if failed {
        go_back(program, "it did not keep running");
    }
}

/// Runs for as long as the agent does.
pub(crate) async fn stay_current(agent: Arc<Agent>) {
    let Some(program) = PROGRAM.get() else { return };
    #[cfg(target_os = "linux")]
    tokio::spawn(replaced::follow(agent.clone()));
    if State::load(&program.state).trial.is_some() {
        prove_itself(&agent, program).await;
    }
    tokio::time::sleep(FIRST_CHECK).await;
    // What was already said about a version, so that the log does not repeat it.
    let mut problem = None;
    loop {
        if let Err(e) = check(&agent, program).await {
            let said = Some(format!("{e:#}"));
            if problem != said {
                warn!("no update: {e:#}");
                problem = said;
            }
        }
        tokio::time::sleep(INTERVAL).await;
    }
}

/// Gives up the old version, or goes back to it.
async fn prove_itself(agent: &Agent, program: &Program) {
    info!("this is a new version, {}", current());
    let mut status = agent.door.status();
    let online = async {
        loop {
            let _ = status.wait_for(|status| status.online).await;
            let lost = status.wait_for(|status| !status.online);
            if tokio::time::timeout(PROBATION, lost).await.is_err() {
                return;
            }
        }
    };
    if tokio::time::timeout(PATIENCE, online).await.is_err() {
        // Nobody can connect in between, or else it does work after all.
        let active = lock(&agent.active);
        if active.is_none() {
            go_back(program, "it could not stay connected to the server");
        }
    }
    let mut state = State::load(&program.state);
    let Some(trial) = state.trial.take() else { return };
    match state.save(&program.state) {
        // Is still in use on Windows if the service did not start again.
        Ok(()) => _ = remove(&trial.old),
        Err(e) => warn!("could not note that this version works: {e:#}"),
    }
}

/// Puts the old version back and continues as that. Returns only if that is impossible.
fn go_back(program: &Program, reason: &str) {
    error!("going back to the version before {}, because {reason}", current());
    let mut state = State::load(&program.state);
    let Some(trial) = state.trial.take() else { return };
    state.failed = Some((trial.version, now()));
    let unit = unit(&program.path);
    let result = swap(&unit, &trial.old, &beside(&unit, "failed")).and_then(|()| state.save(&program.state));
    match result {
        Ok(()) => restart(program),
        Err(e) => error!("could not go back: {e:#}"),
    }
}

/// Continues as the program that is there now.
fn restart(program: &Program) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        let error = std::process::Command::new(&program.path).args(std::env::args_os().skip(1)).exec();
        error!("could not start the other version: {error}");
    }
    // The service or launchd starts it again.
    #[cfg(not(target_os = "linux"))]
    let _ = program;
    std::process::exit(REPLACED);
}

async fn check(agent: &Agent, program: &Program) -> Result<()> {
    let source = Source::new(agent.door.config().server);
    let Some(release) = source.latest().await? else { return Ok(()) };
    if release.version > current() {
        if State::load(&program.state).may_try(&release.version, now())
            && let Some(file) = release.program(NAME)
            && install(agent, program, &source, &release, file).await?
        {
            restart(program);
        }
    } else if cfg!(windows) && release.version == current() {
        update_viewer(program, &source, &release).await?;
    }
    Ok(())
}

/// Returns whether the new version is in place. Nobody can connect from then on.
async fn install(
    agent: &Agent,
    program: &Program,
    source: &Source,
    release: &Release,
    file: &File,
) -> Result<bool> {
    let unit = unit(&program.path);
    if !may_change(&unit) {
        // A package manager, most likely.
        return Ok(false);
    }
    nobody_connected(agent).await;
    let version = &release.version;
    info!("downloading version {version}");
    let new = prepare(&unit, source, file, version).await.inspect_err(|_| _ = remove(&staged(&unit)))?;
    while !take_over(agent, program, &unit, &new, version)? {
        nobody_connected(agent).await;
        // Someone may just be asked whether to let them in.
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Ok(true)
}

/// Returns `false` if someone is connected.
fn take_over(agent: &Agent, program: &Program, unit: &Path, new: &Path, version: &Version) -> Result<bool> {
    let active = lock(&agent.active);
    if active.is_some() {
        return Ok(false);
    }
    info!("updating to version {version}");
    let old = beside(unit, "old");
    let mut state = State::load(&program.state);
    state.trial = Some(Trial { version: version.clone(), old: old.clone(), starts: 0 });
    // First, because without it nothing would go back.
    state.save(&program.state)?;
    if let Err(e) = swap(unit, new, &old) {
        state.trial = None;
        let _ = state.save(&program.state);
        let _ = remove(new);
        return Err(e);
    }
    // Until we are gone.
    std::mem::forget(active);
    Ok(true)
}

async fn nobody_connected(agent: &Agent) {
    let mut status = agent.door.status();
    // Fails only when the agent ends.
    let _ = status.wait_for(|status| status.connected.is_none()).await;
}

/// What is replaced as a whole: the program, or on a Mac the app that it is in.
fn unit(program: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    if let Some(app) = program.ancestors().nth(3)
        && app.extension().is_some_and(|extension| extension == "app")
    {
        return app.to_owned();
    }
    program.to_owned()
}

fn staged(unit: &Path) -> PathBuf {
    beside(unit, "new")
}

/// Downloads the new version, so that it only has to be moved to its place.
async fn prepare(unit: &Path, source: &Source, file: &File, version: &Version) -> Result<PathBuf> {
    let new = staged(unit);
    #[cfg(target_os = "macos")]
    if unit.is_dir() {
        macos::prepare(unit, &new, source, file, version).await?;
        return Ok(new);
    }
    remove(&new)?;
    source.download(file, &new).await?;
    try_out(&new, NAME, version).await?;
    Ok(new)
}

/// If the viewer lies next to the agent, only administrators can change it, so it cannot update itself.
async fn update_viewer(program: &Program, source: &Source, release: &Release) -> Result<()> {
    const VIEWER: &str = "cleandesk-viewer";
    let viewer = program.path.with_file_name(format!("{VIEWER}{}", std::env::consts::EXE_SUFFIX));
    clean_up(&viewer);
    let Some(file) = release.program(VIEWER).filter(|_| viewer.exists()) else { return Ok(()) };
    if cleandesk_update::sha256(&viewer)? == file.sha256 {
        return Ok(());
    }
    info!("updating the viewer to version {}", release.version);
    let new = staged(&viewer);
    source.download(file, &new).await?;
    retire(&viewer, &new).inspect_err(|_| _ = remove(&new))
}

#[cfg(target_os = "macos")]
mod macos {
    use anyhow::{Context, ensure};
    use tokio::process::Command;

    use super::*;

    /// Makes a copy of the app with the new program in it, signed like the one before. See
    /// `packaging/macos/install.sh`.
    pub async fn prepare(
        app: &Path,
        new: &Path,
        source: &Source,
        file: &File,
        version: &Version,
    ) -> Result<()> {
        remove(new)?;
        run("/bin/cp", &["-R".as_ref(), app.as_ref(), new.as_ref()]).await?;
        let program = new.join("Contents/MacOS").join(NAME);
        source.download(file, &program).await?;
        try_out(&program, NAME, version).await?;

        let plist = new.join("Contents/Info.plist");
        for key in ["CFBundleShortVersionString", "CFBundleVersion"] {
            let set = format!("Set :{key} {version}");
            // Not everything has to be in there.
            let _ = run("/usr/libexec/PlistBuddy", &["-c".as_ref(), set.as_ref(), plist.as_ref()]).await;
        }
        let data = crate::data_dir()?;
        let keychain = data.join("signing.keychain-db");
        let password = std::fs::read_to_string(data.join("signing.password"))
            .context("this Mac's own certificate is missing; run packaging/macos/install.sh again")?;
        run(
            "/usr/bin/security",
            &["unlock-keychain".as_ref(), "-p".as_ref(), password.trim().as_ref(), keychain.as_ref()],
        )
        .await?;
        run(
            "/usr/bin/codesign",
            &[
                "--force".as_ref(),
                "--keychain".as_ref(),
                keychain.as_ref(),
                "--sign".as_ref(),
                "CleanDesk local signing".as_ref(),
                "--identifier".as_ref(),
                "dev.skint007.cleandesk.agent".as_ref(),
                new.as_ref(),
            ],
        )
        .await?;
        // Its permissions belong to whatever meets this, so without it they would be lost.
        let requirement = requirement(app).await?;
        run(
            "/usr/bin/codesign",
            &["--verify".as_ref(), "--strict".as_ref(), format!("-R={requirement}").as_ref(), new.as_ref()],
        )
        .await
        .context("the new version would lose its permissions")
    }

    async fn requirement(app: &Path) -> Result<String> {
        let output = Command::new("/usr/bin/codesign")
            .args(["-d", "-r-"])
            .arg(app)
            .kill_on_drop(true)
            .output()
            .await?;
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        let requirement =
            text.lines().find_map(|line| line.trim_start_matches("# ").strip_prefix("designated => "));
        requirement.map(str::to_owned).context("the app is not signed")
    }

    async fn run(program: &str, args: &[&std::ffi::OsStr]) -> Result<()> {
        let output = Command::new(program).args(args).kill_on_drop(true).output();
        let output = tokio::time::timeout(Duration::from_secs(60), output)
            .await
            .with_context(|| format!("{program} does not end"))??;
        // Without its arguments, because one is a password.
        ensure!(
            output.status.success(),
            "{program} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(())
    }
}

/// Package managers replace the program while it runs, and cannot restart what a user has started.
#[cfg(target_os = "linux")]
mod replaced {
    use std::os::unix::fs::MetadataExt;

    use super::*;

    /// Also how long a new program has to be there before it is used, so that an update can finish.
    const INTERVAL: Duration = Duration::from_secs(60);

    type Identity = (u64, u64, i64, i64);

    static RUNNING: OnceLock<Identity> = OnceLock::new();

    pub fn remember(program: &Path) {
        if let Some(identity) = identity(program) {
            let _ = RUNNING.set(identity);
        }
    }

    /// Continues as the new program once this one has been replaced and nobody is connected.
    pub async fn follow(agent: Arc<Agent>) {
        let (Some(program), Some(running)) = (PROGRAM.get(), RUNNING.get()) else { return };
        let mut last = *running;
        loop {
            tokio::time::sleep(INTERVAL).await;
            // Missing for a moment, or for good if it was uninstalled.
            let Some(now) = identity(&program.path) else { continue };
            let settled = now == std::mem::replace(&mut last, now);
            if now == *running || !settled {
                continue;
            }
            // Held so that nobody can connect in between.
            let active = lock(&agent.active);
            if active.is_none() {
                info!("continuing as the updated program");
                restart(program);
            }
        }
    }

    /// Differs for every file that was ever at this path.
    fn identity(path: &Path) -> Option<Identity> {
        let file = path.metadata().ok()?;
        Some((file.dev(), file.ino(), file.mtime(), file.mtime_nsec()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trial(version: Version) -> State {
        State { trial: Some(Trial { version, old: "old".into(), starts: 0 }), failed: None }
    }

    #[test]
    fn a_new_version_may_not_start_too_often() {
        let version = Version::new(1, 0, 0);
        let mut state = trial(version.clone());
        for _ in 0..MAX_STARTS {
            assert!(!state.start(&version));
        }
        assert!(state.start(&version));
        // Someone has installed another one by hand.
        let mut state = trial(version);
        assert!(!state.start(&Version::new(1, 0, 1)));
        assert_eq!(state, State::default());
    }

    #[test]
    fn a_failed_version_gets_a_break() {
        let version = Version::new(1, 0, 0);
        let state = State { trial: None, failed: Some((version.clone(), 1_000_000)) };
        assert!(!state.may_try(&version, 1_000_600));
        assert!(state.may_try(&version, 1_000_000 + PAUSE.as_secs() + 1));
        assert!(state.may_try(&Version::new(1, 0, 1), 1_000_600));
        assert!(State::default().may_try(&version, 0));
    }

    #[test]
    fn state_survives() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent-update.json");
        assert_eq!(State::load(&path), State::default());
        let state = trial(Version::new(1, 2, 3));
        state.save(&path).unwrap();
        assert_eq!(State::load(&path), state);
        std::fs::write(&path, "{").unwrap();
        assert_eq!(State::load(&path), State::default());
    }

    #[test]
    fn a_mac_app_is_replaced_as_a_whole() {
        let program = Path::new("/Applications/A.app/Contents/MacOS/cleandesk-agent");
        let app = if cfg!(target_os = "macos") { Path::new("/Applications/A.app") } else { program };
        assert_eq!(unit(program), app);
        assert_eq!(unit(Path::new("/x/cleandesk-agent")), Path::new("/x/cleandesk-agent"));
    }
}
