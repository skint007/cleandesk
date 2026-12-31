//! How the agent is run on each system, for the programs that start it again after someone has quit it.

#[cfg_attr(target_os = "linux", path = "linux.rs")]
#[cfg_attr(target_os = "macos", path = "macos.rs")]
#[cfg_attr(windows, path = "windows.rs")]
#[cfg_attr(not(any(target_os = "linux", target_os = "macos", windows)), path = "unsupported.rs")]
mod system;

pub use system::*;

/// The last thing that a program said about why it failed.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn complaint(output: &std::process::Output) -> String {
    let text = String::from_utf8_lossy(&output.stderr);
    text.trim().lines().last().unwrap_or("it does not say why").to_owned()
}
