use std::ffi::OsStr;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use windows_service::Error;
use windows_service::service::{Service, ServiceAccess, ServiceState, UserEventCode};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

pub const NAME: &str = "CleanDeskAgent";

/// Tells the service to run the agent again after someone has quit it. Windows lets everyone who is signed in at
/// the computer send such a number to a service.
pub const RUN_AGAIN: u32 = 128;

const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_CALL_NOT_IMPLEMENTED: i32 = 120;
const ERROR_SERVICE_ALREADY_RUNNING: i32 = 1056;
const ERROR_SERVICE_DISABLED: i32 = 1058;
const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;

/// Starts the agent unless it is running. Returns `false` if this computer is not set up to be controlled.
pub fn start() -> Result<bool> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    let service = match manager.open_service(NAME, ServiceAccess::QUERY_STATUS) {
        Err(e) if code(&e) == Some(ERROR_SERVICE_DOES_NOT_EXIST) => return Ok(false),
        service => service?,
    };
    match settled(&service)? {
        ServiceState::Running => {
            let service = manager.open_service(NAME, ServiceAccess::USER_DEFINED_CONTROL)?;
            let run_again = UserEventCode::from_raw(RUN_AGAIN).context("not a number for this")?;
            match service.notify(run_again) {
                // An older version, which always runs the agent.
                Err(e) if code(&e) == Some(ERROR_CALL_NOT_IMPLEMENTED) => {}
                result => _ = result?,
            }
        }
        ServiceState::Stopped => {
            let started = manager
                .open_service(NAME, ServiceAccess::START)
                .and_then(|service| service.start::<&OsStr>(&[]));
            match started {
                Err(e) if code(&e) == Some(ERROR_SERVICE_ALREADY_RUNNING) => {}
                // Someone does not want it.
                Err(e) if code(&e) == Some(ERROR_SERVICE_DISABLED) => return Ok(false),
                Err(e) if code(&e) == Some(ERROR_ACCESS_DENIED) => {
                    bail!("only an administrator can start the service {NAME} on this computer")
                }
                result => result?,
            }
        }
        state => bail!("the service {NAME} is in the state {state:?}"),
    }
    Ok(true)
}

/// Waits for a service that is just starting or stopping.
fn settled(service: &Service) -> Result<ServiceState> {
    let mut state = service.query_status()?.current_state;
    for _ in 0..100 {
        if !matches!(state, ServiceState::StartPending | ServiceState::StopPending) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
        state = service.query_status()?.current_state;
    }
    Ok(state)
}

fn code(error: &Error) -> Option<i32> {
    match error {
        Error::Winapi(e) => e.raw_os_error(),
        _ => None,
    }
}
