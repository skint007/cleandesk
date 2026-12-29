//! The Windows service.
//!
//! Services run in their own session without a screen. So this one only starts the real agent inside
//! whichever session owns the physical screen, as SYSTEM, and starts it again when that changes.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::PathBuf;
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use cleandesk_proto::AGENT_PORT;
use windows_service::service::{
    ServiceAccess, ServiceControl, ServiceControlAccept, ServiceErrorControl, ServiceExitCode, ServiceInfo,
    ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::*;
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows_sys::Win32::System::Threading::*;

use crate::config;
use crate::desktop::native::{check, wide};

const NAME: &str = "CleanDeskAgent";
const NO_SESSION: u32 = u32::MAX;

/// Copies this program to Program Files and starts it as a service. Needs an administrator.
pub fn install() -> Result<()> {
    let data = config::data_dir()?;
    if !data.join("agent.json").exists() {
        bail!("enrol this computer first: cleandesk-agent enroll --server SERVER --code CODE");
    }
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .context("run this as an administrator")?;
    remove(&manager)?;

    // SYSTEM will run this file, so it has to be somewhere only administrators can change.
    let program = program_path()?;
    let current = std::env::current_exe()?;
    if current != program {
        std::fs::create_dir_all(program.parent().context("no program directory")?)?;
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
    let service = manager.create_service(&info, ServiceAccess::START | ServiceAccess::CHANGE_CONFIG)?;
    service.set_description("Lets this computer be controlled through CleanDesk")?;

    // Only the tailnet can reach the agent.
    let rule = format!("name={NAME}");
    quiet("netsh", ["advfirewall", "firewall", "delete", "rule", &rule]).ok();
    let port = format!("localport={AGENT_PORT}");
    quiet(
        "netsh",
        [
            "advfirewall",
            "firewall",
            "add",
            "rule",
            &rule,
            "dir=in",
            "action=allow",
            "protocol=TCP",
            &port,
            "remoteip=100.64.0.0/10",
        ],
    )
    .context("adding the firewall rule")?;
    service.start::<&OsStr>(&[])?;
    Ok(())
}

/// Stops and removes the service. Leaves the program and its configuration.
pub fn uninstall() -> Result<()> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .context("run this as an administrator")?;
    remove(&manager)?;
    quiet("netsh", ["advfirewall", "firewall", "delete", "rule", &format!("name={NAME}")]).ok();
    Ok(())
}

fn remove(manager: &ServiceManager) -> Result<()> {
    let access = ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE;
    let Ok(service) = manager.open_service(NAME, access) else { return Ok(()) };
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
    Ok(())
}

/// Lets only SYSTEM and administrators into the directory that holds this computer's key.
pub fn restrict(dir: &std::path::Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    // Well-known ids for SYSTEM and Administrators, whose names depend on the Windows language.
    let args = [
        dir.as_os_str(),
        OsStr::new("/inheritance:r"),
        OsStr::new("/grant:r"),
        OsStr::new("*S-1-5-18:(OI)(CI)F"),
        OsStr::new("*S-1-5-32-544:(OI)(CI)F"),
    ];
    quiet("icacls", args).context("protecting the configuration; run this as an administrator")
}

fn quiet<S: AsRef<OsStr>>(program: &str, args: impl IntoIterator<Item = S>) -> Result<()> {
    let output = Command::new(program).args(args).output()?;
    if !output.status.success() {
        bail!("{program} failed: {}", String::from_utf8_lossy(&output.stdout).trim());
    }
    Ok(())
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
    // There is nowhere to report a failure except the service's own state.
    let _ = supervise();
}

fn supervise() -> Result<()> {
    let (stop_tx, stop) = channel();
    let status = service_control_handler::register(NAME, move |event| match event {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            let _ = stop_tx.send(());
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    })?;
    let report = |state, accepted| {
        status.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: accepted,
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint: Duration::default(),
            process_id: None,
        })
    };
    report(ServiceState::Running, ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN)?;
    let result = keep_running(&stop);
    report(ServiceState::Stopped, ServiceControlAccept::empty())?;
    result
}

fn keep_running(stop: &Receiver<()>) -> Result<()> {
    let program = std::env::current_exe()?;
    let log = config::data_dir()?.join("agent.log");
    let command = format!("\"{}\" run --log-file \"{}\"", program.display(), log.display());
    let mut agent: Option<(u32, Process)> = None;
    loop {
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        if agent.as_ref().is_some_and(|(running_in, process)| *running_in != session || process.has_exited())
        {
            // Dropping it ends the process if it is still running.
            agent = None;
        } else if agent.is_none() && session != NO_SESSION {
            agent = Process::start(&command, session).ok().map(|process| (session, process));
        }
        // Also the delay before trying again after a failure.
        match stop.recv_timeout(Duration::from_secs(1)) {
            Err(RecvTimeoutError::Timeout) => {}
            _ => return Ok(()),
        }
    }
}

/// A process that ends when this is dropped, or if the service itself dies.
struct Process {
    handle: HANDLE,
    job: HANDLE,
}

impl Process {
    /// Starts a program as SYSTEM in another session.
    fn start(command: &str, session: u32) -> io::Result<Self> {
        unsafe {
            let mut own = null_mut();
            check(OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut own))?;
            let mut token = null_mut();
            let copied = check(DuplicateTokenEx(
                own,
                TOKEN_ALL_ACCESS,
                null(),
                SecurityImpersonation,
                TokenPrimary,
                &mut token,
            ));
            CloseHandle(own);
            copied?;

            let result = Self::start_with(token, command, session);
            CloseHandle(token);
            result
        }
    }

    unsafe fn start_with(token: HANDLE, command: &str, session: u32) -> io::Result<Self> {
        unsafe {
            check(SetTokenInformation(
                token,
                TokenSessionId,
                (&raw const session).cast(),
                size_of::<u32>() as u32,
            ))?;
            let job = CreateJobObjectW(null(), null());
            if job.is_null() {
                return Err(io::Error::last_os_error());
            }
            let mut started = Self { handle: null_mut(), job };
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            check(SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            ))?;

            let mut command = wide(command);
            let mut desktop = wide("winsta0\\default");
            let mut startup: STARTUPINFOW = std::mem::zeroed();
            startup.cb = size_of::<STARTUPINFOW>() as u32;
            startup.lpDesktop = desktop.as_mut_ptr();
            let mut info: PROCESS_INFORMATION = std::mem::zeroed();
            check(CreateProcessAsUserW(
                token,
                null(),
                command.as_mut_ptr(),
                null(),
                null(),
                FALSE,
                CREATE_NO_WINDOW | CREATE_SUSPENDED,
                null(),
                null(),
                &startup,
                &mut info,
            ))?;
            started.handle = info.hProcess;
            // In the job before it runs, so it cannot outlive us.
            let assigned = check(AssignProcessToJobObject(job, info.hProcess));
            if assigned.is_err() {
                TerminateProcess(info.hProcess, 1);
            }
            ResumeThread(info.hThread);
            CloseHandle(info.hThread);
            assigned.map(|()| started)
        }
    }

    fn has_exited(&self) -> bool {
        unsafe { WaitForSingleObject(self.handle, 0) == WAIT_OBJECT_0 }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.job);
            if !self.handle.is_null() {
                // The new process needs the port this one is using.
                WaitForSingleObject(self.handle, 5000);
                CloseHandle(self.handle);
            }
        }
    }
}
