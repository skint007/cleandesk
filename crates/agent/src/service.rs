//! The Windows service.
//!
//! Services run in their own session without a screen. So this one only starts the real agent inside
//! whichever session owns the physical screen, as SYSTEM, and starts it again when that changes.
//!
//! It stays when someone quits the agent. That way the agent can come back at the next login. A service that has
//! stopped would not: when a computer is turned off and on, Windows often continues with the services as they were.

use std::ffi::{OsStr, OsString, c_void};
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use cleandesk_proto::{AGENT_PORT, Secret};
use cleandesk_service::{NAME, RUN_AGAIN};
use tokio::fs::File;
use tracing::{error, info, warn};
use windows_service::service::{
    Service, ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept,
    ServiceErrorControl, ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod, ServiceInfo,
    ServiceStartType, ServiceState, ServiceStatus, ServiceType, SessionChangeReason,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::Authorization::*;
use windows_sys::Win32::Security::*;
use windows_sys::Win32::Storage::FileSystem::{
    CreateDirectoryW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, READ_CONTROL,
};
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTSGetActiveConsoleSessionId, WTSQueryUserToken,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

use crate::desktop::native::{check, wide};
use crate::{config, launcher, lock, update};

/// Tells the service that someone has quit the agent.
pub const QUIT: i32 = 76;
const VIEWER: &str = "cleandesk-viewer.exe";
const NO_SESSION: u32 = u32::MAX;

/// Copies this program to Program Files and starts it as a service. Needs an administrator.
pub fn install() -> Result<()> {
    let data = config::data_dir()?;
    if !data.join("agent.json").exists() {
        bail!("enrol this computer first: cleandesk-agent enroll --server SERVER --code CODE");
    }
    if !is_private(&data) {
        bail!("{} is not protected from other users; enrol this computer again", data.display());
    }
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .context("run this as an administrator")?;
    // SYSTEM will run this file, so it has to be somewhere only administrators can change.
    let program = program_path()?;
    let current = std::env::current_exe()?;
    if current != program {
        std::fs::create_dir_all(program.parent().context("no program directory")?)?;
        // If it came together with the viewer, the tray can open that.
        let (viewer, installed) = (current.with_file_name(VIEWER), program.with_file_name(VIEWER));
        if viewer.is_file() {
            install_viewer(&viewer, &installed)
                .with_context(|| format!("copying to {}", installed.display()))?;
        }
    }
    remove(&manager)?;
    if current != program {
        std::fs::copy(&current, &program).with_context(|| format!("copying to {}", program.display()))?;
    }

    let info = ServiceInfo {
        name: NAME.into(),
        display_name: "CleanDesk agent".into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: program.clone(),
        launch_arguments: vec!["service".into()],
        dependencies: vec![],
        account_name: None,
        account_password: None,
    };
    let access = ServiceAccess::START | ServiceAccess::CHANGE_CONFIG | CHANGE_PERMISSIONS;
    let service = manager.create_service(&info, access)?;
    restart_when_it_ends(&service)?;
    let_users_start(&service).context("letting users start the service")?;
    service.set_description("Lets this computer be controlled through CleanDesk")?;

    // Only the tailnet can reach the agent.
    let rule = format!("name={NAME}");
    firewall(&["delete", "rule", &rule]).ok();
    let port = format!("localport={AGENT_PORT}");
    firewall(&[
        "add",
        "rule",
        &rule,
        "dir=in",
        "action=allow",
        "protocol=TCP",
        &port,
        "remoteip=100.64.0.0/10",
    ])
    .context("adding the firewall rule")?;
    service.start::<&OsStr>(&[])?;
    if let Err(e) = launcher::add(program.parent().context("no program directory")?) {
        // Everything else works without it.
        println!("CleanDesk is not in the Start menu or cannot be started as a command: {e:#}");
    }
    Ok(())
}

/// Also works while the one before is still open.
fn install_viewer(viewer: &Path, installed: &Path) -> Result<()> {
    if !installed.exists() {
        std::fs::copy(viewer, installed)?;
        return Ok(());
    }
    let new = cleandesk_update::beside(installed, "new");
    std::fs::copy(viewer, &new)?;
    cleandesk_update::retire(installed, &new).inspect_err(|_| _ = std::fs::remove_file(&new))
}

/// Stops and removes the service. Leaves the program and its configuration.
pub fn uninstall() -> Result<()> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .context("run this as an administrator")?;
    if remove(&manager)? {
        println!("The CleanDesk agent has been removed.");
    } else {
        println!("The CleanDesk agent was not installed as a service.");
    }
    if let Err(e) = firewall(&["delete", "rule", &format!("name={NAME}")]) {
        // Also if there is none. Nothing listens there any more in any case.
        println!("There may still be a firewall rule called {NAME}: {e:#}");
    }
    if let Err(e) = launcher::remove(program_path()?.parent().context("no program directory")?) {
        println!("CleanDesk may still be in the Start menu: {e:#}");
    }
    Ok(())
}

/// Returns whether there was one.
fn remove(manager: &ServiceManager) -> Result<bool> {
    let access = ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE;
    let service = match manager.open_service(NAME, access) {
        Ok(service) => service,
        Err(windows_service::Error::Winapi(e))
            if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) =>
        {
            return Ok(false);
        }
        // Most likely access is denied. The service is still there then.
        Err(e) => return Err(e).context("could not open the service; run this as an administrator"),
    };
    if service.query_status()?.current_state != ServiceState::Stopped {
        service.stop()?;
        for _ in 0..50 {
            if service.query_status()?.current_state == ServiceState::Stopped {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    service.delete()?;
    Ok(true)
}

/// Full access for SYSTEM and Administrators, also for everything inside, and nothing for others.
const PRIVATE_ACCESS: [&str; 2] = ["(A;OICI;FA;;;SY)", "(A;OICI;FA;;;BA)"];

/// Makes sure that only SYSTEM and administrators can use the directory with this computer's key.
///
/// Any user may create directories in ProgramData. One that someone else made is moved aside rather
/// than repaired, because they could still have files in it open.
pub fn prepare_data_dir() -> Result<()> {
    let dir = config::data_dir()?;
    if is_private(&dir) {
        return Ok(());
    }
    if std::fs::symlink_metadata(&dir).is_ok() {
        let aside = dir.with_extension(format!("untrusted-{}", &Secret::generate().expose()[..8]));
        std::fs::rename(&dir, &aside)
            .with_context(|| format!("{} belongs to someone else and could not be moved", dir.display()))?;
        println!("Moved a directory that others could change to {}", aside.display());
    }
    // Fails if someone creates it again in the meantime.
    create_private(&dir).with_context(|| format!("creating {}; run this as an administrator", dir.display()))
}

fn create_private(dir: &Path) -> io::Result<()> {
    let sddl = wide(&format!("O:BAD:P{}", PRIVATE_ACCESS.concat()));
    let path = wide(&dir.to_string_lossy());
    // SAFETY: both strings end with a zero and outlive the calls. Windows gives us the descriptor, which is ours to free,
    // and only reads it while it creates the directory.
    unsafe {
        let mut descriptor = null_mut();
        check(ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        ))?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: FALSE,
        };
        let created = check(CreateDirectoryW(path.as_ptr(), &attributes));
        LocalFree(descriptor);
        created
    }
}

/// Whether this is a real directory that belongs to administrators and that only they and SYSTEM can
/// use.
fn is_private(dir: &Path) -> bool {
    // Opened once for both questions. By its path, someone could put another one there in between. One that
    // belongs to administrators cannot be replaced by others afterwards.
    let opened = std::fs::OpenOptions::new()
        .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(dir);
    let Ok(opened) = opened else { return false };
    // Links and junctions do not count as directories here.
    let real = opened
        .metadata()
        .is_ok_and(|data| data.is_dir() && data.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0);
    real && access_description(&opened).is_some_and(|text| describes_private(&text))
}

/// `P` means that nothing is inherited. Windows does not keep the entries in any particular order.
fn describes_private(description: &str) -> bool {
    let entries = ["O:BAD:PAI", "O:BAD:P"].iter().find_map(|start| description.strip_prefix(start));
    let [system, administrators] = PRIVATE_ACCESS;
    entries.is_some_and(|entries| {
        entries == [system, administrators].concat() || entries == [administrators, system].concat()
    })
}

/// Owner and permissions, in Windows' text format.
fn access_description(opened: &impl AsRawHandle) -> Option<String> {
    let parts = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    // SAFETY: the handle is open for as long as we borrow `opened`. If the calls work, Windows gives us a descriptor and a
    // text with this length, which are ours to free, and we do that once, after their last use.
    unsafe {
        let mut descriptor = null_mut();
        let error = GetSecurityInfo(
            opened.as_raw_handle(),
            SE_FILE_OBJECT,
            parts,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        );
        if error != ERROR_SUCCESS {
            return None;
        }
        let (mut text, mut length) = (null_mut(), 0);
        let converted = ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            parts,
            &mut text,
            &mut length,
        );
        LocalFree(descriptor);
        if converted == 0 {
            return None;
        }
        // The length may count the terminator.
        let description = String::from_utf16_lossy(std::slice::from_raw_parts(text, length as usize));
        LocalFree(text.cast());
        Some(description.trim_end_matches('\0').to_owned())
    }
}

/// Runs `netsh advfirewall firewall`.
fn firewall(args: &[&str]) -> Result<()> {
    let netsh = system_directory()?.join("netsh.exe");
    let output = Command::new(netsh).args(["advfirewall", "firewall"]).args(args).output()?;
    if !output.status.success() {
        bail!("netsh failed: {}", String::from_utf8_lossy(&output.stdout).trim());
    }
    Ok(())
}

/// For starting the programs in it. Without the full path, Windows would first look next to this program, where anyone
/// might have put a file with that name.
pub(crate) fn system_directory() -> Result<PathBuf> {
    let mut buffer = [0u16; 260];
    // SAFETY: Windows writes at most as many characters as we say, which is the size of the buffer.
    let length = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if length == 0 || length > buffer.len() {
        bail!("Windows did not say where its system directory is");
    }
    Ok(PathBuf::from(OsString::from_wide(&buffer[..length])))
}

fn program_path() -> Result<PathBuf> {
    let root = std::env::var_os("ProgramFiles").context("ProgramFiles is not set")?;
    Ok(PathBuf::from(root).join("CleanDesk").join("cleandesk-agent.exe"))
}

/// Entry point when started by the service manager.
pub fn run() -> Result<()> {
    service_dispatcher::start(NAME, ffi_service_main).context("this command is for the service manager")
}

define_windows_service!(ffi_service_main, service_main);

fn service_main(_args: Vec<OsString>) {
    if let Err(e) = supervise() {
        error!("the service failed: {e:#}");
    }
}

/// What Windows tells the service.
enum Event {
    Stop,
    /// Run the agent, also if someone has quit it.
    Run,
    /// The screen belongs to another user now.
    Switched,
}

/// Reaches [`supervise`].
static EVENTS: OnceLock<Sender<Event>> = OnceLock::new();

fn supervise() -> Result<()> {
    info!("this is the service of CleanDesk {}", env!("CARGO_PKG_VERSION"));
    let (events_tx, events) = channel();
    let _ = EVENTS.set(events_tx);
    let tell = |event| {
        if let Some(events) = EVENTS.get() {
            let _ = events.send(event);
        }
        ServiceControlHandlerResult::NoError
    };
    // Must not own anything. The library frees it after the first of these events, but Windows can send another
    // one until we have stopped.
    let status = service_control_handler::register(NAME, move |event| match event {
        ServiceControl::Stop | ServiceControl::Shutdown => tell(Event::Stop),
        ServiceControl::UserEvent(number) if number.to_raw() == RUN_AGAIN => tell(Event::Run),
        // The agent comes back at the next login.
        ServiceControl::SessionChange(change) if change.reason == SessionChangeReason::SessionLogon => {
            tell(Event::Run)
        }
        ServiceControl::SessionChange(change)
            if matches!(
                change.reason,
                SessionChangeReason::ConsoleConnect | SessionChangeReason::ConsoleDisconnect
            ) =>
        {
            tell(Event::Switched)
        }
        ServiceControl::SessionChange(_) | ServiceControl::Interrogate => {
            ServiceControlHandlerResult::NoError
        }
        _ => ServiceControlHandlerResult::NotImplemented,
    })?;
    let report = |state, accepted, wait| {
        status.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: accepted,
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint: wait,
            process_id: None,
        })
    };
    let accepted =
        ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN | ServiceControlAccept::SESSION_CHANGE;
    report(ServiceState::Running, accepted, Duration::ZERO)?;
    // Not only when installing, because those installed before need it too.
    let restarts = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .and_then(|manager| manager.open_service(NAME, ServiceAccess::START | ServiceAccess::CHANGE_CONFIG))
        .and_then(|service| restart_when_it_ends(&service))
        .inspect_err(|e| warn!("this service will stay the old version after an update: {e}"))
        .is_ok();
    update::SERVICE_RUNS.store(true, Ordering::Relaxed);
    // On a thread of its own, because the agent should not have to wait for it.
    std::thread::spawn(prepare_starting);
    let result = keep_running(&events, restarts, || {
        // Ending the agent can take a moment.
        report(ServiceState::StopPending, ServiceControlAccept::empty(), Duration::from_secs(10))
    });
    if matches!(result, Ok(End::Replaced)) {
        info!("starting again as the other version");
        // Windows starts us again, because we have not said that we stopped.
        std::process::exit(update::REPLACED);
    }
    if let (Err(e), true) = (&result, restarts) {
        error!("the service failed, starting again: {e:#}");
        std::process::exit(1);
    }
    report(ServiceState::Stopped, ServiceControlAccept::empty(), Duration::ZERO)?;
    result.map(drop)
}

/// Not only when installing, because those installed before need it too.
fn prepare_starting() {
    let allowed = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .and_then(|manager| manager.open_service(NAME, CHANGE_PERMISSIONS))
        .map_err(anyhow::Error::from)
        .and_then(|service| Ok(let_users_start(&service)?));
    if let Err(e) = allowed {
        warn!("only administrators can start this service: {e:#}");
    }
    if let Some(folder) = std::env::current_exe().ok().as_deref().and_then(Path::parent) {
        launcher::add_if_new(folder);
    }
}

const CHANGE_PERMISSIONS: ServiceAccess = ServiceAccess::READ_CONTROL.union(ServiceAccess::WRITE_DAC);

/// Lets everyone who is signed in at the computer start the service, but not stop or change it. Keeps all other
/// permissions as they are.
fn let_users_start(service: &Service) -> io::Result<()> {
    let handle = service.raw_handle();
    // SAFETY: the handle is open, and everything that Windows allocates is freed once, after its last use.
    unsafe {
        let (mut before, mut descriptor) = (null_mut(), null_mut());
        succeeded(GetSecurityInfo(
            handle,
            SE_SERVICE,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut before,
            null_mut(),
            &mut descriptor,
        ))?;
        let mut users = [0u32; SECURITY_MAX_SID_SIZE as usize / 4];
        let mut size = size_of_val(&users) as u32;
        let known =
            check(CreateWellKnownSid(WinInteractiveSid, null_mut(), users.as_mut_ptr().cast(), &mut size));
        let entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: ServiceAccess::START.bits(),
            // On top of what they may do already.
            grfAccessMode: GRANT_ACCESS,
            grfInheritance: NO_INHERITANCE,
            Trustee: TRUSTEE_W {
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_WELL_KNOWN_GROUP,
                ptstrName: users.as_mut_ptr().cast(),
                ..TRUSTEE_W::default()
            },
        };
        let mut after = null_mut();
        let changed =
            known.and_then(|()| succeeded(SetEntriesInAclW(1, &entry, before, &mut after))).and_then(|()| {
                succeeded(SetSecurityInfo(
                    handle,
                    SE_SERVICE,
                    DACL_SECURITY_INFORMATION,
                    null_mut(),
                    null_mut(),
                    after,
                    null(),
                ))
            });
        LocalFree(after.cast());
        LocalFree(descriptor);
        changed
    }
}

fn succeeded(error: WIN32_ERROR) -> io::Result<()> {
    if error == ERROR_SUCCESS { Ok(()) } else { Err(io::Error::from_raw_os_error(error as i32)) }
}

/// Makes Windows start the service again if it ends without having been told to.
fn restart_when_it_ends(service: &Service) -> windows_service::Result<()> {
    let restart = ServiceAction { action_type: ServiceActionType::Restart, delay: Duration::from_secs(1) };
    service.update_failure_actions(ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(24 * 60 * 60)),
        reboot_msg: None,
        command: None,
        // The last one counts for all that follow.
        actions: Some(vec![restart]),
    })
}

/// Why the service ends.
enum End {
    Stopped,
    /// There is another version now.
    Replaced,
}

/// Calls `stopping` before it ends the agent. `restarts` says whether Windows starts us again.
fn keep_running(
    events: &Receiver<Event>,
    restarts: bool,
    stopping: impl FnOnce() -> windows_service::Result<()>,
) -> Result<End> {
    let program = std::env::current_exe()?;
    let log = config::data_dir()?.join("agent.log");
    let command = format!("\"{}\" run --log-file \"{}\"", program.display(), log.display());
    let mut agent: Option<(u32, Agent)> = None;
    let mut started = Instant::now();
    // Someone at the computer does not want the agent for now.
    let mut quit = false;
    // Why it could not be started the last time, so that the log does not repeat it every second.
    let mut problem = None;
    loop {
        // SAFETY: it takes nothing and returns a number.
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        let running = agent.as_ref().is_some_and(|(_, agent)| !agent.0.has_exited());
        if quit || session == NO_SESSION || running && started.elapsed() > Duration::from_secs(60) {
            update::AGENT_RUNS.store(true, Ordering::Relaxed);
        }
        if agent.as_ref().is_some_and(|(running_in, agent)| *running_in != session || agent.0.has_exited()) {
            let code = agent.as_ref().and_then(|(_, agent)| agent.0.exit_code());
            // Dropping it ends the process if it is still running.
            agent = None;
            if code == Some(update::REPLACED as u32) && restarts {
                return Ok(End::Replaced);
            }
            if code == Some(QUIT as u32) {
                info!("someone has quit the agent, so it stays away until the next login");
                quit = true;
            }
        } else if agent.is_none() && !quit && session != NO_SESSION {
            update::repair(&program);
            match Process::start(&command, session) {
                Ok(process) => {
                    (agent, problem, started) = (Some((session, Agent(process))), None, Instant::now());
                }
                Err(e) => {
                    let reason = Some(format!("{e:#}"));
                    if problem != reason {
                        warn!("could not start the agent, retrying: {e:#}");
                        problem = reason;
                    }
                }
            }
        }
        // Also the delay before trying again after a failure.
        match events.recv_timeout(Duration::from_secs(1)) {
            // For the second, looking at once is enough.
            Err(RecvTimeoutError::Timeout) | Ok(Event::Switched) => {}
            Ok(Event::Run) => {
                quit = false;
                // It has just ended because someone quit it, but this came after that.
                agent.take_if(|(_, agent)| agent.0.exit_code() == Some(QUIT as u32));
            }
            Ok(Event::Stop) | Err(RecvTimeoutError::Disconnected) => {
                stopping()?;
                return Ok(End::Stopped);
            }
        }
    }
}

fn open(handle: OwnedHandle) -> File {
    File::from_std(handle.into())
}

/// The reading and the writing end.
fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let (reader, writer) = io::pipe()?;
    Ok((reader.into(), writer.into()))
}

/// An open Windows handle that nobody else closes.
struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: it is open until here, and nobody can use it through `self` any more.
        unsafe { CloseHandle(self.0) };
    }
}

pub(crate) struct Token(Owned);

impl Token {
    /// Valid as long as this is.
    pub fn handle(&self) -> HANDLE {
        self.0.0
    }

    /// Runs `action` with this user's rights and settings.
    pub fn act_as<T: Default>(&self, action: impl FnOnce() -> T) -> T {
        // SAFETY: the token is open for as long as `self`.
        if unsafe { ImpersonateLoggedOnUser(self.0.0) } == 0 {
            return T::default();
        }
        let _acting = Acting;
        action()
    }
}

/// Makes the thread itself again when dropped, also after a panic.
struct Acting;

impl Drop for Acting {
    fn drop(&mut self) {
        // SAFETY: it takes nothing and only concerns this thread.
        if unsafe { RevertToSelf() } == 0 {
            // The thread would go on as someone else.
            std::process::abort();
        }
    }
}

/// The answer to who is signed in where the agent runs.
pub(crate) enum UserToken {
    Token(Token),
    Nobody,
    /// Only SYSTEM may ask.
    NotAllowed,
}

impl UserToken {
    /// Asks about our own session, not about the one that has the screen. Right after someone has switched to another
    /// user, that one is somebody else's, until the service has noticed and ends us.
    pub fn signed_in() -> Self {
        let (mut session, mut token) = (NO_SESSION, null_mut());
        // SAFETY: Windows writes a number and a handle there. The handle is ours to close if the call works.
        unsafe {
            if ProcessIdToSessionId(GetCurrentProcessId(), &mut session) == 0 {
                return Self::Nobody;
            }
            if WTSQueryUserToken(session, &mut token) != 0 {
                return Self::Token(Token(Owned(token)));
            }
            if GetLastError() == ERROR_PRIVILEGE_NOT_HELD { Self::NotAllowed } else { Self::Nobody }
        }
    }
}

/// Starts a program that the user sees and that goes on without us. With the rights of the signed-in user, also
/// if we have more.
pub(crate) fn open_as_user(program: &Path, argument: &str) -> io::Result<()> {
    let token = match UserToken::signed_in() {
        UserToken::Token(token) => token,
        UserToken::Nobody => return Err(io::Error::other("nobody is signed in")),
        UserToken::NotAllowed => return Command::new(program).arg(argument).spawn().map(drop),
    };
    let mut command = wide(&format!("\"{}\" {argument}", program.display()));
    let mut desktop = wide("winsta0\\default");
    // SAFETY: both strings end with a zero and outlive the call. The command is in a buffer of our own, because Windows may
    // change it while the call lasts. The structures only have numbers, pointers and handles, which may be zero. The
    // environment is made of 16-bit characters, as the flag says, and is freed after its last use, as are the two handles,
    // which are ours once the program has started.
    unsafe {
        // Ours is that of SYSTEM.
        let mut environment = null_mut();
        check(CreateEnvironmentBlock(&mut environment, token.0.0, FALSE))?;
        let mut startup: STARTUPINFOW = std::mem::zeroed();
        startup.cb = size_of::<STARTUPINFOW>() as u32;
        startup.lpDesktop = desktop.as_mut_ptr();
        let mut info: PROCESS_INFORMATION = std::mem::zeroed();
        let started = check(CreateProcessAsUserW(
            token.0.0,
            null(),
            command.as_mut_ptr(),
            null(),
            null(),
            FALSE,
            // Not in our job, or it would end together with us.
            CREATE_UNICODE_ENVIRONMENT | CREATE_BREAKAWAY_FROM_JOB,
            environment,
            null(),
            &startup,
            &mut info,
        ));
        DestroyEnvironmentBlock(environment);
        started?;
        // The user has just clicked on us, so we may pass that on.
        AllowSetForegroundWindow(info.dwProcessId);
        CloseHandle(info.hThread);
        CloseHandle(info.hProcess);
    }
    Ok(())
}

/// Ends every process in it when its handle is closed.
fn create_job() -> io::Result<Owned> {
    // SAFETY: the limits have the type that belongs to this question, and Windows copies them.
    unsafe {
        let job = CreateJobObjectW(null(), null());
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = Owned(job);
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        // What these processes start belongs to the job too, unless it says otherwise, as `open_as_user` does.
        limits.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        check(SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        ))?;
        Ok(job)
    }
}

/// A process that ends when this is dropped, or if the service itself dies. Dropping it does not wait for the end.
/// Starting one can take a while, for example because Windows checks the program for viruses.
pub(crate) struct Process {
    handle: Owned,
    /// Nobody else has it, so closing it ends the process.
    job: Owned,
}

// SAFETY: handles can be used from any thread.
unsafe impl Send for Process {}

impl Process {
    /// Starts a program as SYSTEM in another session.
    fn start(command: &str, session: u32) -> io::Result<Self> {
        // SAFETY: Windows writes each new handle where we say, and `Owned` closes it after its last use. That of our own
        // process always stands for it, and does not have to be closed. A session is a number of this size. Without an
        // environment and pipes, there is nothing else that `start_with` could ask for.
        unsafe {
            let mut own = null_mut();
            check(OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut own))?;
            let own = Owned(own);
            let mut token = null_mut();
            check(DuplicateTokenEx(
                own.0,
                TOKEN_ALL_ACCESS,
                null(),
                SecurityImpersonation,
                TokenPrimary,
                &mut token,
            ))?;
            let token = Owned(token);
            check(SetTokenInformation(
                token.0,
                TokenSessionId,
                (&raw const session).cast(),
                size_of::<u32>() as u32,
            ))?;
            Self::start_with(token.0, command, None, null())
        }
    }

    /// Starts a program as the signed-in user. Also returns its standard input and output.
    pub fn start_as_user(token: &Token, command: &str) -> io::Result<(Self, File, File)> {
        // SAFETY: there is no environment.
        unsafe { Self::start_with_pipes(token, command, null()) }
    }

    /// The same for a program with a window, which needs more from the user: the drivers for the graphics keep files in
    /// the folders that these settings name.
    pub fn start_window_as_user(token: &Token, command: &str) -> io::Result<(Self, File, File)> {
        // SAFETY: the token is open for as long as we borrow it. The environment is one that Windows has made, and is freed
        // after its last use.
        unsafe {
            // Ours is that of SYSTEM.
            let mut environment = null_mut();
            check(CreateEnvironmentBlock(&mut environment, token.0.0, FALSE))?;
            let started = Self::start_with_pipes(token, command, environment);
            DestroyEnvironmentBlock(environment);
            started
        }
    }

    /// Lets it bring its window to the front, for when the user has just clicked on us.
    pub fn allow_foreground(&self) {
        // SAFETY: the handle is open for as long as `self`. The rest are numbers.
        unsafe { AllowSetForegroundWindow(GetProcessId(self.handle.0)) };
    }

    /// Without an `environment`, the program gets ours. Otherwise, it has to be one from `CreateEnvironmentBlock`.
    unsafe fn start_with_pipes(
        token: &Token,
        command: &str,
        environment: *const c_void,
    ) -> io::Result<(Self, File, File)> {
        // While a pipe can be inherited, any other program started here would get it as well.
        static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
        let _guard = lock(&ONE_AT_A_TIME);
        let (their_input, our_output) = pipe()?;
        let (our_input, their_output) = pipe()?;
        // The program gets these two and nothing else: all other handles of ours are not inheritable.
        for theirs in [&their_input, &their_output] {
            // SAFETY: the handle is open for as long as we borrow it.
            check(unsafe {
                SetHandleInformation(theirs.as_raw_handle(), HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT)
            })?;
        }
        let pipes = (their_input.as_raw_handle(), their_output.as_raw_handle());
        // SAFETY: the token is open for as long as we borrow it, and the pipes until the next line. The caller answers for
        // the environment.
        let process = unsafe { Self::start_with(token.0.0, command, Some(pipes), environment) };
        drop((their_input, their_output));
        let process = process?;
        Ok((process, open(our_output), open(our_input)))
    }

    /// The token and the pipes have to be open, and the pipes inheritable. The `environment` is null or one from
    /// `CreateEnvironmentBlock`.
    unsafe fn start_with(
        token: HANDLE,
        command: &str,
        pipes: Option<(HANDLE, HANDLE)>,
        environment: *const c_void,
    ) -> io::Result<Self> {
        // SAFETY: both strings end with a zero and outlive the call. The command is in a buffer of our own, because Windows
        // may change it while the call lasts. The structures only have numbers, pointers and handles, which may be zero.
        // The environment is made of 16-bit characters, as the flag says. The handles are ours once the program has
        // started, and open until `Owned` closes them.
        unsafe {
            let job = create_job()?;
            let mut command = wide(command);
            let mut desktop = wide("winsta0\\default");
            let mut startup: STARTUPINFOW = std::mem::zeroed();
            startup.cb = size_of::<STARTUPINFOW>() as u32;
            startup.lpDesktop = desktop.as_mut_ptr();
            if let Some((input, output)) = pipes {
                startup.dwFlags = STARTF_USESTDHANDLES;
                (startup.hStdInput, startup.hStdOutput) = (input, output);
            }
            let mut info: PROCESS_INFORMATION = std::mem::zeroed();
            check(CreateProcessAsUserW(
                token,
                null(),
                command.as_mut_ptr(),
                null(),
                null(),
                pipes.is_some().into(),
                CREATE_NO_WINDOW | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT,
                environment,
                null(),
                &startup,
                &mut info,
            ))?;
            let (handle, thread) = (Owned(info.hProcess), Owned(info.hThread));
            // In the job before it runs, so it cannot outlive us.
            if let Err(e) = check(AssignProcessToJobObject(job.0, handle.0)) {
                TerminateProcess(handle.0, 1);
                return Err(e);
            }
            ResumeThread(thread.0);
            Ok(Self { handle, job })
        }
    }

    fn has_exited(&self) -> bool {
        // SAFETY: the handle is open for as long as `self`.
        unsafe { WaitForSingleObject(self.handle.0, 0) == WAIT_OBJECT_0 }
    }

    /// `None` while it is running.
    fn exit_code(&self) -> Option<u32> {
        let mut code = 0;
        // SAFETY: the handle is open for as long as `self`, and Windows writes one number there.
        (self.has_exited() && unsafe { GetExitCodeProcess(self.handle.0, &mut code) } != 0).then_some(code)
    }
}

/// The one that the service runs. Dropping it waits until it has ended, because the next one needs its port.
struct Agent(Process);

impl Drop for Agent {
    fn drop(&mut self) {
        // SAFETY: both handles are open for as long as the process is ours.
        unsafe {
            TerminateJobObject(self.0.job.0, 1);
            WaitForSingleObject(self.0.handle.0, 5000);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "needs an administrator"]
    fn private_directories_are_recognised() {
        let dir = std::env::temp_dir().join(format!("cleandesk-{}", Secret::generate().expose()));
        assert!(!is_private(&dir));
        std::fs::create_dir(&dir).unwrap();
        assert!(!is_private(&dir));
        std::fs::remove_dir(&dir).unwrap();
        create_private(&dir).unwrap();
        assert!(is_private(&dir));
        assert!(create_private(&dir).is_err());
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn private_descriptions() {
        for private in
            ["O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)", "O:BAD:PAI(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)"]
        {
            assert!(describes_private(private), "{private}");
        }
        for open in [
            "O:BUD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)",
            "O:BAD:AI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)",
            "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;BU)",
            "O:BAD:P(A;OICI;FA;;;SY)",
            "O:BAD:NO_ACCESS_CONTROL",
        ] {
            assert!(!describes_private(open), "{open}");
        }
    }

    #[test]
    fn firewall_tool_is_found() {
        firewall(&["show", "rule", "name=all", "dir=in", "profile=domain"]).unwrap();
    }

    #[test]
    #[ignore = "has to run as SYSTEM"]
    fn only_the_end_of_the_agent_is_waited_for() {
        let start = || {
            let program = system_directory().unwrap().join("ping.exe");
            // SAFETY: it takes nothing and returns a number.
            let session = unsafe { WTSGetActiveConsoleSessionId() };
            let command = format!("\"{}\" -n 60 127.0.0.1", program.display());
            let process = Process::start(&command, session).unwrap();
            // SAFETY: the process is there, and nobody else has the new handle.
            let other = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, FALSE, GetProcessId(process.handle.0)) };
            assert!(!other.is_null());
            (process, Owned(other))
        };
        // SAFETY: the handle is open for as long as we borrow it.
        let ends_within =
            |process: &Owned, time| unsafe { WaitForSingleObject(process.0, time) } == WAIT_OBJECT_0;

        let (agent, process) = start();
        assert!(!ends_within(&process, 200));
        drop(Agent(agent));
        assert!(ends_within(&process, 0));

        let (helper, process) = start();
        assert!(!ends_within(&process, 200));
        let dropped = Instant::now();
        drop(helper);
        assert!(dropped.elapsed() < Duration::from_millis(100), "{:?}", dropped.elapsed());
        assert!(ends_within(&process, 2000));
    }

    #[test]
    #[ignore = "has to run as SYSTEM while somebody is signed in"]
    fn the_viewer_belongs_to_the_user() {
        // As the agent does.
        let job = create_job().unwrap();
        // SAFETY: the job is open, and the other handle always stands for our own process.
        unsafe { check(AssignProcessToJobObject(job.0, GetCurrentProcess())).unwrap() };
        // Closing it would end us.
        std::mem::forget(job);
        let shared = PathBuf::from(std::env::var_os("PUBLIC").unwrap()).join("cleandesk-test.txt");
        let _ = std::fs::remove_file(&shared);
        let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
        let command = format!("/c (whoami & echo %APPDATA%) > \"{}\"", shared.display());
        // Fails if it may not leave the job.
        open_as_user(&system.join("cmd.exe"), &command).unwrap();
        std::thread::sleep(Duration::from_secs(3));
        let said = std::fs::read_to_string(&shared).unwrap().to_lowercase();
        std::fs::remove_file(&shared).unwrap();
        println!("{said}");
        assert!(!said.contains("system") && said.contains("\\users\\"), "{said}");
    }
}
