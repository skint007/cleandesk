//! Keeps the agent up to date, without anyone at the computer having to do something.
//!
//! The new version comes from the server and has to be signed by the publisher, see `cleandesk_update`. It takes
//! over once nobody is connected. Since nobody may be able to reach the computer if it does not work, the one
//! before is kept until the new one was online for a while, and comes back otherwise.
//!
//! Where a package manager is in charge, this leaves the files alone and continues as the new program once the
//! package manager has replaced it.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use cleandesk_proto::write_private;
use cleandesk_update::{
    File, Release, Source, Version, beside, clean_up, current, may_change, remove, retire, swap, try_out,
};
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

use crate::door::Door;
use crate::{Agent, Config, lock};

const NAME: &str = "cleandesk-agent";
const FIRST_CHECK: Duration = Duration::from_secs(60);
const INTERVAL: Duration = Duration::from_secs(10 * 60);
/// How long a new version has to be online before the old one is given up.
const PROBATION: Duration = Duration::from_secs(60);
/// How long it can be offline until then, before the old one comes back.
const PATIENCE: Duration = Duration::from_secs(5 * 60);
/// The same for the Windows service, if no agent keeps running.
const SERVICE_PATIENCE: Duration = Duration::from_secs(6 * 60);
/// How often [`watch`] looks.
const TICK: Duration = Duration::from_secs(10);
/// How often a new version may start until then.
const MAX_STARTS: u32 = 8;
/// What a start of the Windows service counts for. If it fails early, there is only one with each start of the
/// computer.
const SERVICE_START: u32 = 3;
/// How long to stay away from a version that did not work. Maybe the reason was something else.
const PAUSE: Duration = Duration::from_secs(24 * 60 * 60);
/// Tells whoever started us that the program was replaced, so that they start the new one, and on Windows also
/// become the new one themselves.
pub const REPLACED: i32 = 75;

/// Whether a new version is online.
static ONLINE: AtomicBool = AtomicBool::new(false);

/// Whether the server speaks another version than we do, so that we cannot get in.
pub(crate) static OTHER_PROTOCOL: AtomicBool = AtomicBool::new(false);

/// Set by the service all the time while there is an agent that keeps running, or nothing for it to show.
pub(crate) static AGENT_RUNS: AtomicBool = AtomicBool::new(false);

/// Why it went back.
const CRASHED: &str = "it did not keep running";
const OFFLINE: &str = "it could not stay connected to the server";

/// Set once Windows knows that the service runs. Before that, it would not start it again.
#[cfg(windows)]
pub(crate) static SERVICE_RUNS: AtomicBool = AtomicBool::new(false);

/// This program, as it was when we started. The path would be lost once it is replaced.
static PROGRAM: OnceLock<Program> = OnceLock::new();

/// Has to save what was chosen before we continue as another program. Not set for the service.
static DOOR: OnceLock<Arc<Door>> = OnceLock::new();

struct Program {
    path: PathBuf,
    /// Where [`State`] is kept.
    state: PathBuf,
    config: PathBuf,
    /// Whether this is the Windows service, which starts the agent.
    service: bool,
}

/// Held while [`State`] is changed.
static CHANGING: Mutex<()> = Mutex::new(());

/// Survives restarts.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
struct State {
    /// The new version that still has to prove itself.
    #[serde(default)]
    trial: Option<Trial>,
    /// One that did not.
    #[serde(default)]
    failed: Option<Failed>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Trial {
    version: Version,
    /// The one before.
    old: PathBuf,
    starts: u32,
    /// Why it is over for this version.
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Failed {
    version: Version,
    /// In Unix seconds.
    when: u64,
    reason: String,
}

impl State {
    fn load(path: &Path) -> Self {
        Self::read(path).unwrap_or_default()
    }

    fn read(path: &Path) -> Result<Self> {
        Ok(serde_json::from_slice(&std::fs::read(path)?)?)
    }

    fn save(&self, path: &Path) -> Result<()> {
        write_private(path, &serde_json::to_vec_pretty(self)?)
    }

    /// Notes a start of this version, which counts for `count`. Returns whether it has failed too often.
    fn start(&mut self, version: &Version, count: u32, now: u64) -> bool {
        // Another one than the one on trial: either that has gone back to us, or someone has replaced it by hand.
        // If it never started, we were interrupted just before replacing the program.
        if let Some(trial) = self.trial.take_if(|trial| trial.version != *version)
            && trial.starts > 0
        {
            let reason = trial.reason.unwrap_or_else(|| "someone has replaced it".into());
            self.failed = Some(Failed { version: trial.version, when: now, reason });
        }
        let Some(trial) = &mut self.trial else { return false };
        trial.starts += count;
        trial.starts > MAX_STARTS
    }

    /// `other_protocol` is [`OTHER_PROTOCOL`].
    fn may_try(&self, version: &Version, other_protocol: bool, now: u64) -> bool {
        // Still there only if the state could not be saved since. Without this, it would be tried again and again.
        let gave_up = self.trial.as_ref().is_some_and(|trial| trial.version == *version && trial.starts > 0);
        let paused = self.failed.as_ref().is_some_and(|failed| {
            // The server may have changed since, so that now we are the ones who are too old for it.
            let other_way_round = other_protocol && failed.reason == OFFLINE;
            // Not if the clock was wrong then.
            failed.version == *version && now.abs_diff(failed.when) <= PAUSE.as_secs() && !other_way_round
        });
        !gave_up && !paused
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// Turns on [`stay_current`], and makes sure that the version before comes back if this one does not work. Does not
/// return if that is so already.
///
/// To be called by the program itself, before anything that could go wrong in a new version, even reading the
/// arguments. That is why it looks for what it needs in them by itself.
pub fn enable() {
    let args: Vec<_> = std::env::args_os().skip(1).map(|arg| arg.to_string_lossy().into_owned()).collect();
    let service = cfg!(windows) && args.iter().any(|arg| arg == "service");
    if !service && !args.iter().any(|arg| arg == "run") {
        return;
    }
    let config = config_among(&args)
        .or_else(|| std::env::var_os("CLEANDESK_AGENT_CONFIG").map(PathBuf::from))
        .or_else(|| Config::default_path().ok());
    let (Some(config), Ok(path)) = (config, std::env::current_exe()) else { return };
    #[cfg(target_os = "linux")]
    replaced::remember(&path);
    let state = config.with_file_name("agent-update.json");
    let program = PROGRAM.get_or_init(|| Program { path, state, config, service });

    let mut state = State::load(&program.state);
    if state.trial.is_none() {
        return;
    }
    let failed = state.start(&current(), if service { SERVICE_START } else { 1 }, now());
    // If this does not work, there is still the time limit.
    let _ = state.save(&program.state);
    if state.trial.is_none() {
        return;
    }
    // The service has to go on until Windows knows that it runs.
    if failed && !service {
        go_back(program, CRASHED);
    }
    // A thread of its own, so that it works whatever happens to the rest.
    std::thread::spawn(move || watch(program, failed));
}

/// Goes back once it is clear that this version does not work. Ends when it has proved itself.
fn watch(program: &Program, mut failed: bool) {
    let mut reason = CRASHED;
    // Counted in steps, so that time while the computer sleeps does not count.
    let mut waited = Duration::ZERO;
    // For how long the server could be reached lately. We need a moment to connect once it is back.
    let mut reachable = Duration::ZERO;
    loop {
        if failed {
            if !go_back(program, reason) {
                return;
            }
            // Something is in the way.
            std::thread::sleep(Duration::from_secs(30));
            continue;
        }
        std::thread::sleep(TICK);
        // Only if it really says so, because nobody else would go back.
        if State::read(&program.state).is_ok_and(|state| state.trial.is_none()) {
            return;
        }
        waited += TICK;
        if program.service {
            // An agent that runs watches itself. Two that decide would only get in each other's way.
            if AGENT_RUNS.swap(false, Ordering::Relaxed) {
                waited = Duration::ZERO;
            }
            failed = waited >= SERVICE_PATIENCE;
            reason = "its service could not keep the agent running";
        } else {
            if ONLINE.load(Ordering::Relaxed) {
                // It has not failed while it is about to prove itself.
                waited -= TICK;
                // Slowly, so that being online now and then is not enough.
                reachable = reachable.saturating_sub(TICK);
            } else if waited >= PATIENCE {
                reachable = if server_answers(program) { reachable + TICK } else { Duration::ZERO };
            }
            failed = reachable >= PROBATION && !ONLINE.load(Ordering::Relaxed);
            reason = OFFLINE;
        }
    }
}

fn config_among(args: &[String]) -> Option<PathBuf> {
    args.iter().enumerate().find_map(|(index, arg)| match arg.strip_prefix("--config")? {
        "" => args.get(index + 1).map(PathBuf::from),
        rest => rest.strip_prefix('=').map(PathBuf::from),
    })
}

/// Runs for as long as the agent does.
pub(crate) async fn stay_current(agent: Arc<Agent>) {
    let Some(program) = PROGRAM.get() else { return };
    let _ = DOOR.set(agent.door.clone());
    #[cfg(target_os = "linux")]
    tokio::spawn(replaced::follow(agent.clone()));
    let state = State::load(&program.state);
    if state.trial.is_some_and(|trial| trial.version == current()) {
        prove_itself(&agent, program).await;
    } else {
        // From going back.
        let _ = remove(&beside(&unit(&program.path), "failed"));
    }
    if let Some(Failed { version, reason, .. }) = state.failed.filter(|failed| failed.version != current()) {
        warn!("version {version} did not work on this computer: {reason}");
    }
    tokio::time::sleep(FIRST_CHECK).await;
    // What was already said about a version, so that the log does not repeat it.
    let mut problem = None;
    loop {
        let said = check(&agent, program).await.err().map(|e| format!("{e:#}"));
        if let Some(text) = &said
            && problem != said
        {
            warn!("no update: {text}");
        }
        problem = said;
        tokio::time::sleep(INTERVAL).await;
    }
}

/// Whether the server can be reached. If not, being offline says nothing about this version.
fn server_answers(program: &Program) -> bool {
    use std::net::{TcpStream, ToSocketAddrs};

    // If it cannot even read this, it is not the network.
    let Ok(config) = Config::load(&program.config) else { return true };
    let Ok(addresses) = config.server.to_socket_addrs() else { return false };
    addresses.into_iter().any(|address| TcpStream::connect_timeout(&address, Duration::from_secs(8)).is_ok())
}

/// Gives up the old version once this one works. If that takes too long, [`watch`] goes back to it.
async fn prove_itself(agent: &Agent, program: &Program) {
    info!("this is a new version, {}", current());
    let mut status = agent.door.status();
    loop {
        let _ = status.wait_for(|status| status.online).await;
        ONLINE.store(true, Ordering::Relaxed);
        // Somebody who got in is proof enough.
        let change = status.wait_for(|status| !status.online || !status.connected.is_empty());
        let lost = matches!(tokio::time::timeout(PROBATION, change).await, Ok(Ok(status)) if !status.online);
        if !lost {
            break;
        }
        ONLINE.store(false, Ordering::Relaxed);
    }
    while let Err(e) = keep(program) {
        warn!("could not note that this version works: {e:#}");
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

fn keep(program: &Program) -> Result<()> {
    let _changing = lock(&CHANGING);
    let mut state = State::load(&program.state);
    let Some(trial) = state.trial.take() else { return Ok(()) };
    // From an earlier try.
    state.failed.take_if(|failed| failed.version == trial.version);
    state.save(&program.state)?;
    if let Err(e) = remove(&trial.old) {
        // On Windows, if the service did not start again.
        warn!("could not remove the version before: {e}");
    }
    Ok(())
}

/// Puts the old version back and continues as that. If it returns, that was impossible, and the result says whether
/// it should be tried again.
fn go_back(program: &Program, reason: &str) -> bool {
    let _changing = lock(&CHANGING);
    let mut state = State::load(&program.state);
    let Some(trial) = state.trial.as_mut().filter(|trial| trial.version == current()) else { return false };
    if DOOR.get().is_some_and(|door| door.settle().is_none()) {
        // Otherwise people could get in who would have been asked about.
        error!("not going back to the version before yet, because what was chosen here cannot be saved");
        return true;
    }
    error!("going back to the version before {}, because {reason}", current());
    let old = trial.old.clone();
    // The old version makes sense of this when it starts. It still has to come back if this cannot be saved.
    trial.reason = Some(reason.into());
    let _ = state.save(&program.state);
    let unit = unit(&program.path);
    match swap(&unit, &old, &beside(&unit, "failed")) {
        Ok(()) => restart(program),
        Err(e) => error!("could not go back: {e:#}"),
    }
    true
}

/// Continues as the program that is there now.
fn restart(program: &Program) -> ! {
    // Someone can have chosen something since the last look, and it may be just being saved. Kept until we are gone.
    let _saved = DOOR.get().map(|door| {
        loop {
            match door.settle() {
                Some(saved) => break saved,
                None => std::thread::sleep(Duration::from_secs(1)),
            }
        }
    });
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        let error = std::process::Command::new(&program.path).args(std::env::args_os().skip(1)).exec();
        error!("could not start the other version: {error}");
    }
    // The service or launchd starts it again, and Windows the service.
    #[cfg(windows)]
    for _ in 0..300 {
        if !program.service || SERVICE_RUNS.load(Ordering::Relaxed) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    #[cfg(target_os = "macos")]
    let _ = program;
    std::process::exit(REPLACED);
}

/// Puts a program back in its place if the agent was ended just while it was replacing itself. For the service.
#[cfg(windows)]
pub(crate) fn repair(program: &Path) {
    // It is also missing for a moment while we go back ourselves.
    let _changing = lock(&CHANGING);
    if !program.exists() {
        let others = [beside(program, "old"), beside(program, "new"), beside(program, "failed")];
        if let Some(other) = others.iter().find(|other| other.exists()) {
            let result = std::fs::rename(other, program);
            warn!("the program was missing, using {}: {result:?}", other.display());
        }
    }
}

async fn check(agent: &Agent, program: &Program) -> Result<()> {
    let source = Source::new(agent.door.config().server.clone());
    let Some(release) = source.latest().await? else { return Ok(()) };
    if release.version > current() {
        let other_protocol = OTHER_PROTOCOL.load(Ordering::Relaxed);
        if State::load(&program.state).may_try(&release.version, other_protocol, now())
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

/// To be called when someone quits the agent. A new version that still has to prove itself has not failed then.
pub fn quit() {
    let Some(program) = PROGRAM.get() else { return };
    let _changing = lock(&CHANGING);
    let mut state = State::load(&program.state);
    if let Some(trial) = state.trial.as_mut().filter(|trial| trial.version == current()) {
        // At least one, which says that it was started at all.
        trial.starts = trial.starts.saturating_sub(1).max(1);
        // It only counts a little too much otherwise.
        let _ = state.save(&program.state);
    }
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
    let new = staged(&unit);
    let ready = match prepare(&unit, &new, source, file, version).await {
        Ok(()) => match try_out(&program_in(&unit, &new, program), NAME, version).await {
            Err(e) => {
                // It would be the same the next time, so do not download it every ten minutes.
                let _changing = lock(&CHANGING);
                let mut state = State::load(&program.state);
                state.failed =
                    Some(Failed { version: version.clone(), when: now(), reason: format!("{e:#}") });
                let _ = state.save(&program.state);
                Err(e)
            }
            ready => ready,
        },
        failed => failed,
    };
    ready.inspect_err(|_| _ = remove(&new))?;
    // Writes to the disk, and waits if a choice is just being saved.
    while !tokio::task::block_in_place(|| take_over(agent, program, &unit, &new, version))? {
        nobody_connected(agent).await;
        // Someone may just be asked whether to let them in.
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Ok(true)
}

/// Returns `false` if someone is connected, or about to be, or has quit the agent, or if what was chosen here cannot be
/// saved, because then it would be lost.
fn take_over(agent: &Agent, program: &Program, unit: &Path, new: &Path, version: &Version) -> Result<bool> {
    let active = lock(&agent.active);
    if !active.is_empty() || agent.is_expecting() || agent.door.is_closed() || agent.door.settle().is_none() {
        return Ok(false);
    }
    let _changing = lock(&CHANGING);
    info!("updating to version {version}");
    let mut old = beside(unit, "old");
    if remove(&old).is_err() {
        // Still in use, if the service could not start again the last time.
        old = beside(unit, &format!("old-{}", now()));
    }
    let mut state = State::load(&program.state);
    state.trial = Some(Trial { version: version.clone(), old: old.clone(), starts: 0, reason: None });
    // First, because without it nothing would go back.
    state.save(&program.state)?;
    if let Err(e) = swap(unit, new, &old) {
        state.trial = None;
        let _ = state.save(&program.state);
        // Unless nothing else is left.
        if unit.exists() {
            let _ = remove(new);
        }
        return Err(e);
    }
    // Until we are gone.
    std::mem::forget(active);
    Ok(true)
}

async fn nobody_connected(agent: &Agent) {
    let mut status = agent.door.status();
    // Fails only when the agent ends.
    let _ = status.wait_for(|status| status.connected.is_empty()).await;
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

/// Where the program is in another version of the unit.
fn program_in(unit: &Path, other: &Path, program: &Program) -> PathBuf {
    match program.path.strip_prefix(unit) {
        Ok(inside) if !inside.as_os_str().is_empty() => other.join(inside),
        _ => other.to_owned(),
    }
}

/// Downloads the new version, so that it only has to be moved to its place.
async fn prepare(unit: &Path, new: &Path, source: &Source, file: &File, version: &Version) -> Result<()> {
    remove(new)?;
    #[cfg(target_os = "macos")]
    if unit.is_dir() {
        return macos::prepare(unit, new, source, file, version).await;
    }
    let _ = (unit, version);
    source.download(file, new).await
}

/// If the viewer lies next to the agent, only administrators can change it, so it cannot update itself.
async fn update_viewer(program: &Program, source: &Source, release: &Release) -> Result<()> {
    const VIEWER: &str = "cleandesk-viewer";
    let viewer = program.path.with_file_name(format!("{VIEWER}{}", std::env::consts::EXE_SUFFIX));
    clean_up(&viewer);
    // One that does not run here. It would be the same the next time.
    static USELESS: Mutex<Option<Version>> = Mutex::new(None);
    if lock(&USELESS).as_ref() == Some(&release.version) {
        return Ok(());
    }
    let Some(file) = release.program(VIEWER).filter(|_| viewer.exists()) else { return Ok(()) };
    let installed = viewer.clone();
    if tokio::task::spawn_blocking(move || cleandesk_update::sha256(&installed)).await?? == file.sha256 {
        return Ok(());
    }
    info!("updating the viewer to version {}", release.version);
    let new = staged(&viewer);
    source.download(file, &new).await?;
    if let Err(e) = try_out(&new, VIEWER, &release.version).await {
        *lock(&USELESS) = Some(release.version.clone());
        let _ = remove(&new);
        return Err(e);
    }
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
        // What signing needs comes first, so that nothing is downloaded in vain.
        let data = crate::data_dir()?;
        let keychain = data.join("signing.keychain-db");
        let password = std::fs::read_to_string(data.join("signing.password"))
            .context("this Mac's own certificate is missing; run packaging/macos/install.sh again")?;
        // Its permissions belong to whatever meets this, so without it they would be lost.
        let requirement = requirement(app).await?;

        run("/bin/cp", &["-R".as_ref(), app.as_ref(), new.as_ref()]).await?;
        let program = new.join("Contents/MacOS").join(NAME);
        source.download(file, &program).await?;
        let plist = new.join("Contents/Info.plist");
        // What the new version has to tell macOS can be more, such as what it needs a permission for. If it does not say
        // it, everything stays as it is.
        let said = Command::new(&program).arg("info-plist").kill_on_drop(true).output();
        if let Ok(Ok(said)) = tokio::time::timeout(Duration::from_secs(30), said).await
            && said.status.success()
            && said.stdout.starts_with(b"<?xml")
        {
            std::fs::write(&plist, said.stdout)?;
        }
        for key in ["CFBundleShortVersionString", "CFBundleVersion"] {
            let set = format!("Set :{key} {version}");
            // Not everything has to be in there.
            let _ = run("/usr/libexec/PlistBuddy", &["-c".as_ref(), set.as_ref(), plist.as_ref()]).await;
        }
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
        run(
            "/usr/bin/codesign",
            &["--verify".as_ref(), "--strict".as_ref(), format!("-R={requirement}").as_ref(), new.as_ref()],
        )
        .await
        .context("the new version would lose its permissions")?;
        // Or a power failure right after the swap could leave half of it.
        run("/bin/sync", &[]).await
    }

    async fn requirement(app: &Path) -> Result<String> {
        let output =
            Command::new("/usr/bin/codesign").args(["-d", "-r-"]).arg(app).kill_on_drop(true).output();
        let output = tokio::time::timeout(Duration::from_secs(60), output).await??;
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

    use tokio::signal::unix::{SignalKind, signal};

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

    /// Continues as the new program once this one has been replaced and nobody is connected. A package can say that
    /// its update is complete, see packaging/cleandesk.hook. Otherwise that takes a little longer to notice.
    pub async fn follow(agent: Arc<Agent>) {
        let (Some(program), Some(running)) = (PROGRAM.get(), RUNNING.get()) else { return };
        let mut complete = signal(SignalKind::window_change()).ok();
        let mut last = *running;
        loop {
            let told = async {
                match &mut complete {
                    Some(signal) => _ = signal.recv().await,
                    None => std::future::pending().await,
                }
            };
            let told = tokio::select! {
                () = told => true,
                () = tokio::time::sleep(INTERVAL) => false,
            };
            // Missing for a moment, or for good if it was uninstalled.
            let Some(now) = identity(&program.path) else { continue };
            let settled = now == std::mem::replace(&mut last, now);
            if now == *running || !(settled || told) {
                continue;
            }
            info!("the program was updated, waiting until nobody is connected");
            continue_as_new(&agent, program).await;
        }
    }

    async fn continue_as_new(agent: &Agent, program: &Program) -> ! {
        loop {
            nobody_connected(agent).await;
            // Waits if a choice is just being saved.
            tokio::task::block_in_place(|| {
                // Held so that nobody can connect in between.
                let active = lock(&agent.active);
                if active.is_empty()
                    && !agent.is_expecting()
                    && !agent.door.is_closed()
                    // Otherwise what was chosen here would be lost.
                    && agent.door.settle().is_some()
                {
                    info!("continuing as the updated program");
                    restart(program);
                }
            });
            // Someone may just be asked whether to let them in.
            tokio::time::sleep(Duration::from_secs(1)).await;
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
        State { trial: Some(Trial { version, old: "old".into(), starts: 0, reason: None }), failed: None }
    }

    #[test]
    fn a_new_version_may_not_start_too_often() {
        let version = Version::new(1, 0, 0);
        let mut state = trial(version.clone());
        assert!(state.may_try(&version, false, 0));
        for _ in 0..MAX_STARTS {
            assert!(!state.start(&version, 1, 0));
        }
        assert!(state.start(&version, 1, 0));
        // Also if nothing can be saved any more.
        assert!(!state.may_try(&version, false, 0));
    }

    #[test]
    fn a_version_that_was_replaced_gets_a_break() {
        let (new, old) = (Version::new(1, 0, 1), Version::new(1, 0, 0));
        let mut state = trial(new.clone());
        state.start(&new, 1, 1_000_000);
        // The version before is back.
        assert!(!state.start(&old, 1, 1_000_000));
        assert!(state.trial.is_none());
        assert!(!state.may_try(&new, false, 1_000_600));
        assert!(state.may_try(&new, false, 1_000_000 + PAUSE.as_secs() + 1));
        assert!(state.may_try(&Version::new(1, 0, 2), false, 1_000_600));

        // The server was updated after it, and does not let the version before in any more.
        state.failed.as_mut().unwrap().reason = OFFLINE.into();
        assert!(!state.may_try(&new, false, 1_000_600));
        assert!(state.may_try(&new, true, 1_000_600));

        // Interrupted before the new version was in place.
        let mut state = trial(new.clone());
        assert!(!state.start(&old, 1, 1_000_000));
        assert_eq!(state, State::default());
        assert!(state.may_try(&new, false, 1_000_000));
    }

    #[test]
    fn finds_the_configuration() {
        let find = |args: &[&str]| config_among(&args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>());
        assert_eq!(find(&["run", "--config", "/a/b"]), Some("/a/b".into()));
        assert_eq!(find(&["--config=/a/b", "run"]), Some("/a/b".into()));
        assert_eq!(find(&["run", "--log-file", "x"]), None);
        assert_eq!(find(&["run", "--config"]), None);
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
        let at = |path: &str| Program {
            path: path.into(),
            state: PathBuf::new(),
            config: PathBuf::new(),
            service: false,
        };
        let (app, new) = (Path::new("/A.app"), Path::new("/new"));
        assert_eq!(program_in(app, new, &at("/A.app/Contents/MacOS/x")), Path::new("/new/Contents/MacOS/x"));
        assert_eq!(program_in(Path::new("/x"), new, &at("/x")), new);
    }
}
