//! What makes CleanDesk easy to start on Windows: an entry in the Start menu, and the command `cleandesk`.

use std::io;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{null, null_mut};

use anyhow::{Context, Result, bail, ensure};
use tracing::warn;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::desktop::native::wide;
use crate::service::system_directory;

const AGENT: &str = "cleandesk-agent.exe";
const VIEWER: &str = "cleandesk-viewer.exe";
const COMMAND: &str = "cleandesk.cmd";
/// The viewer starts the agent too, if that is not running.
const SCRIPT: &str = "@echo off\r\n\
    if exist \"%~dp0cleandesk-viewer.exe\" (\r\n\
    \x20 start \"\" \"%~dp0cleandesk-viewer.exe\" --show %*\r\n\
    ) else (\r\n\
    \x20 \"%~dp0cleandesk-agent.exe\" start\r\n\
    )\r\n";

/// For computers where CleanDesk was installed before it had these. Does nothing if they were there once, because
/// someone may have removed one of them on purpose.
pub(crate) fn add_if_new(folder: &Path) {
    if std::fs::read(folder.join(COMMAND)).is_ok_and(|script| script == SCRIPT.as_bytes()) {
        return;
    }
    if let Err(e) = add(folder) {
        warn!("CleanDesk is not in the Start menu or cannot be started as a command: {e:#}");
    }
}

/// `folder` is where the programs are.
pub(crate) fn add(folder: &Path) -> Result<()> {
    add_to_start_menu(folder).context("adding it to the Start menu")?;
    change_path(folder, true).context("adding it to the PATH")?;
    // Last, because it says that the others are there.
    std::fs::write(folder.join(COMMAND), SCRIPT).context("writing the command")
}

pub(crate) fn remove(folder: &Path) -> Result<()> {
    for file in [start_menu_entry()?, folder.join(COMMAND)] {
        match std::fs::remove_file(&file) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("removing {}", file.display()));
            }
            _ => {}
        }
    }
    change_path(folder, false).context("removing it from the PATH")
}

/// For everyone who uses this computer.
fn start_menu_entry() -> Result<PathBuf> {
    let data = std::env::var_os("ProgramData").context("ProgramData is not set")?;
    Ok(PathBuf::from(data).join(r"Microsoft\Windows\Start Menu\Programs\CleanDesk.lnk"))
}

fn add_to_start_menu(folder: &Path) -> Result<()> {
    // The window of the agent's command would only be in the way.
    const MINIMIZED: &str = "7";
    const NORMAL: &str = "1";
    let viewer = folder.join(VIEWER);
    let (program, argument, window) =
        if viewer.is_file() { (viewer, "--show", NORMAL) } else { (folder.join(AGENT), "start", MINIMIZED) };
    let shell = system_directory()?.join(r"WindowsPowerShell\v1.0\powershell.exe");
    // The paths are not part of the script, so that nothing in them can be taken for one.
    let output = Command::new(shell)
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(
            "$ErrorActionPreference = 'Stop'; \
             $entry = (New-Object -ComObject WScript.Shell).CreateShortcut($env:CLEANDESK_ENTRY); \
             $entry.TargetPath = $env:CLEANDESK_PROGRAM; \
             $entry.Arguments = $env:CLEANDESK_ARGUMENT; \
             $entry.WindowStyle = [int]$env:CLEANDESK_WINDOW; \
             $entry.Description = 'See and control your computers'; \
             $entry.Save()",
        )
        .env("CLEANDESK_ENTRY", start_menu_entry()?)
        .env("CLEANDESK_PROGRAM", program)
        .env("CLEANDESK_ARGUMENT", argument)
        .env("CLEANDESK_WINDOW", window)
        .creation_flags(CREATE_NO_WINDOW)
        .output()?;
    ensure!(output.status.success(), "PowerShell failed: {}", String::from_utf8_lossy(&output.stderr).trim());
    Ok(())
}

/// Adds the folder to where Windows looks for commands, or takes it away again.
fn change_path(folder: &Path, present: bool) -> Result<()> {
    let folder = folder.to_str().context("the folder has an unusual name")?;
    let key = Key::open(r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment")?;
    let (kind, path) = key.text("Path")?;
    let Some(path) = with_folder(&path, folder, present) else { return Ok(()) };
    key.set_text("Path", kind, &path)?;
    let mut result = 0;
    // SAFETY: the text lives until the call is over. Programs that do not answer are skipped.
    unsafe {
        let name = wide("Environment");
        let flags = SMTO_ABORTIFHUNG;
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            name.as_ptr() as LPARAM,
            flags,
            1000,
            &mut result,
        );
    }
    Ok(())
}

/// `None` if nothing has to change.
fn with_folder(path: &str, folder: &str, present: bool) -> Option<String> {
    let is_folder = |entry: &str| entry.trim_end_matches('\\').eq_ignore_ascii_case(folder);
    if path.split(';').any(is_folder) == present {
        return None;
    }
    if present {
        let separator = if path.is_empty() || path.ends_with(';') { "" } else { ";" };
        return Some(format!("{path}{separator}{folder}"));
    }
    Some(path.split(';').filter(|entry| !is_folder(entry)).collect::<Vec<_>>().join(";"))
}

/// Of the whole computer.
struct Key(HKEY);

impl Key {
    fn open(name: &str) -> Result<Self> {
        let mut key = null_mut();
        // SAFETY: the pointers are valid for the call.
        succeeded(unsafe {
            RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                wide(name).as_ptr(),
                0,
                KEY_QUERY_VALUE | KEY_SET_VALUE,
                &mut key,
            )
        })?;
        Ok(Self(key))
    }

    /// Also returns which of the two kinds of text it is. In one of them, Windows replaces the names of variables,
    /// so it has to stay the same.
    fn text(&self, name: &str) -> Result<(REG_VALUE_TYPE, String)> {
        let name = wide(name);
        let (mut kind, mut size) = (0, 0);
        // SAFETY: without a buffer, this only asks for the size.
        succeeded(unsafe {
            RegQueryValueExW(self.0, name.as_ptr(), null(), &mut kind, null_mut(), &mut size)
        })?;
        if kind != REG_SZ && kind != REG_EXPAND_SZ {
            bail!("it is not text");
        }
        let mut text = vec![0u16; (size as usize).div_ceil(2)];
        // SAFETY: the buffer has at least this size.
        succeeded(unsafe {
            RegQueryValueExW(self.0, name.as_ptr(), null(), &mut kind, text.as_mut_ptr().cast(), &mut size)
        })?;
        text.truncate(size as usize / 2);
        // May or may not have an end.
        while text.last() == Some(&0) {
            text.pop();
        }
        // Rather not at all than with something else in it.
        Ok((kind, String::from_utf16(&text).context("it is not valid text")?))
    }

    fn set_text(&self, name: &str, kind: REG_VALUE_TYPE, text: &str) -> Result<()> {
        let text = wide(text);
        let size = size_of_val(text.as_slice()) as u32;
        // SAFETY: the text has this size, with its end.
        succeeded(unsafe { RegSetValueExW(self.0, wide(name).as_ptr(), 0, kind, text.as_ptr().cast(), size) })
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: open until here.
        unsafe { RegCloseKey(self.0) };
    }
}

fn succeeded(result: WIN32_ERROR) -> Result<()> {
    if result != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(result as i32).into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_our_part_of_the_path_changes() {
        let folder = r"C:\Program Files\CleanDesk";
        let before = r"%SystemRoot%\system32;C:\Tools\;";
        let added = with_folder(before, folder, true).unwrap();
        assert_eq!(added, r"%SystemRoot%\system32;C:\Tools\;C:\Program Files\CleanDesk");
        assert_eq!(with_folder(&added, folder, true), None);
        assert_eq!(with_folder(&added, folder, false).unwrap(), r"%SystemRoot%\system32;C:\Tools\");
        assert_eq!(with_folder(before, folder, false), None);
        assert_eq!(with_folder(r"C:\Tools", folder, true).unwrap(), r"C:\Tools;C:\Program Files\CleanDesk");
        // Added by hand.
        assert_eq!(with_folder(r"c:\program files\cleandesk\;C:\Tools", folder, true), None);
        assert_eq!(with_folder(r"c:\program files\cleandesk\;C:\Tools", folder, false).unwrap(), r"C:\Tools");
        assert_eq!(with_folder("", folder, true).unwrap(), folder);
    }
}
