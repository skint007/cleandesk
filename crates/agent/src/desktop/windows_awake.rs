//! Keeps the computer and its screen from going to sleep by themselves.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use tracing::warn;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::System::Power::*;
use windows_sys::Win32::System::SystemServices::POWER_REQUEST_CONTEXT_VERSION;
use windows_sys::Win32::System::Threading::*;

use super::native::{check, wide};

/// The computer stays awake until this is dropped. Someone can still put it to sleep.
pub(super) struct Awake {
    /// Windows takes the request back when it is closed, which also happens if we crash.
    _request: Option<OwnedHandle>,
}

impl Awake {
    /// Works without, because a session must not depend on it.
    pub fn start() -> Self {
        let request = create().inspect_err(|e| failed("this computer", e)).ok();
        for (kind, what) in
            [(PowerRequestSystemRequired, "this computer"), (PowerRequestDisplayRequired, "the screen")]
        {
            // SAFETY: the handle is open.
            let set =
                |request: &OwnedHandle| check(unsafe { PowerSetRequest(request.as_raw_handle(), kind) });
            if let Some(Err(e)) = request.as_ref().map(set) {
                failed(what, &e);
            }
        }
        Self { _request: request }
    }
}

fn failed(what: &str, e: &io::Error) {
    warn!("{what} may go to sleep during the session: {e}");
}

/// Unlike `SetThreadExecutionState`, this does not depend on a thread, and `powercfg /requests` shows the reason.
fn create() -> io::Result<OwnedHandle> {
    let mut reason = wide("Someone is connected to this computer through CleanDesk");
    let context = REASON_CONTEXT {
        Version: POWER_REQUEST_CONTEXT_VERSION,
        Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
        Reason: REASON_CONTEXT_0 { SimpleReasonString: reason.as_mut_ptr() },
    };
    // SAFETY: nobody else has the handle. Windows copies the reason: it does not say so, but shows it to other programs
    // later, which cannot see our memory.
    unsafe {
        let handle = PowerCreateRequest(&context);
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedHandle::from_raw_handle(handle))
    }
}
