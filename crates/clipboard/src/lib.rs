//! Text on this computer's clipboard.
//!
//! Agents on Linux do not use this, because their desktop portal has a clipboard of its own.

use anyhow::Result;
use cleandesk_proto::CLIPBOARD_LIMIT;
use tracing::{info, warn};

pub struct Clipboard {
    system: arboard::Clipboard,
    /// What was last read or written, so that text does not travel back to where it came from.
    last: Option<String>,
}

impl Clipboard {
    pub fn open() -> Result<Self> {
        Ok(Self { system: arboard::Clipboard::new()?, last: None })
    }

    /// Makes the next [`Self::read_new`] return the text even if it was read before.
    pub fn forget(&mut self) {
        self.last = None;
    }

    /// The text on the clipboard, if it is new since the last call. Leaves out what a password
    /// manager marked as secret, and text that is too long to share. Also returns nothing if the clipboard
    /// changes meanwhile, so look again after the next change.
    pub fn read_new(&mut self) -> Option<String> {
        let before = change_count();
        if is_secret() {
            return None;
        }
        // Fails when there is something other than text.
        let text = self.text()?.replace("\r\n", "\n");
        // A program may have been in the middle of copying a password when we looked the first time, or
        // have copied something else since then.
        if is_secret() || change_count() != before {
            return None;
        }
        if text.is_empty() || self.last.as_ref() == Some(&text) {
            return None;
        }
        if text.len() > CLIPBOARD_LIMIT {
            info!("not sharing {} bytes of copied text, which is over the limit", text.len());
            return None;
        }
        self.last = Some(text.clone());
        Some(text)
    }

    fn text(&mut self) -> Option<String> {
        #[cfg(target_os = "linux")]
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            return wayland::text();
        }
        self.system.get_text().ok()
    }

    pub fn write(&mut self, text: String) {
        // The same as when reading, so that we recognise it.
        let text = text.replace("\r\n", "\n");
        let native = if cfg!(windows) { text.replace('\n', "\r\n") } else { text.clone() };
        match self.system.set_text(native) {
            Ok(()) => self.last = Some(text),
            Err(e) => warn!("could not set the clipboard: {e}"),
        }
    }
}

#[cfg(target_os = "linux")]
mod wayland {
    use std::io::Read;
    use std::time::{Duration, Instant};

    use cleandesk_proto::CLIPBOARD_LIMIT;
    use rustix::event::{PollFd, PollFlags, poll};
    use tracing::{info, warn};
    use wl_clipboard_rs::paste::{ClipboardType, MimeType, Seat, get_contents};

    const TIMEOUT: Duration = Duration::from_secs(2);

    /// The program that owns the text writes it into a pipe. Does not wait for one that hangs.
    pub fn text() -> Option<String> {
        let (mut pipe, _) = get_contents(ClipboardType::Regular, Seat::Unspecified, MimeType::Text).ok()?;
        let deadline = Instant::now() + TIMEOUT;
        let mut bytes = Vec::new();
        let mut part = [0; 64 * 1024];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let ready = poll(&mut [PollFd::new(&pipe, PollFlags::IN)], Some(&left.try_into().ok()?)).ok()?;
            if ready == 0 {
                warn!("could not read the clipboard: the program did not answer");
                return None;
            }
            match pipe.read(&mut part).ok()? {
                0 => break,
                count => bytes.extend_from_slice(&part[..count]),
            }
            if bytes.len() > CLIPBOARD_LIMIT {
                info!("not sharing the copied text, which is over the limit");
                return None;
            }
        }
        String::from_utf8(bytes).ok()
    }
}

/// Always the same on Linux, which has no such counter.
#[cfg(target_os = "linux")]
fn change_count() -> i64 {
    0
}

/// What password managers put next to a password.
#[cfg(target_os = "linux")]
fn is_secret() -> bool {
    use wl_clipboard_rs::paste::{ClipboardType, Seat, get_mime_types};
    // Fails on X11, where nothing tells us.
    get_mime_types(ClipboardType::Regular, Seat::Unspecified)
        .is_ok_and(|types| types.contains(cleandesk_proto::SECRET_CLIPBOARD_TYPE))
}

#[cfg(windows)]
fn is_secret() -> bool {
    use windows_sys::Win32::System::DataExchange::{IsClipboardFormatAvailable, RegisterClipboardFormatW};
    // The last two say whether Windows may keep the text and send it to other devices. Bitwarden sets
    // only those. In theory they can also say yes, but nobody needs to.
    let marks = [
        "ExcludeClipboardContentFromMonitorProcessing",
        "Clipboard Viewer Ignore",
        "CanIncludeInClipboardHistory",
        "CanUploadToCloudClipboard",
    ];
    marks.iter().any(|name| {
        let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
        unsafe { IsClipboardFormatAvailable(RegisterClipboardFormatW(name.as_ptr())) != 0 }
    })
}

#[cfg(target_os = "macos")]
fn is_secret() -> bool {
    let types = objc2_app_kit::NSPasteboard::generalPasteboard().types();
    types.is_some_and(|types| types.iter().any(|kind| kind.to_string() == "org.nspasteboard.ConcealedType"))
}

/// Goes up whenever anything is copied. Reading it does not count as reading the clipboard, which
/// macOS may ask the user about.
#[cfg(windows)]
pub fn change_count() -> i64 {
    unsafe { windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber() }.into()
}

#[cfg(target_os = "macos")]
pub fn change_count() -> i64 {
    objc2_app_kit::NSPasteboard::generalPasteboard().changeCount() as i64
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::process::Command;

    use super::*;

    fn wl_copy(args: &[&str]) {
        assert!(Command::new("wl-copy").args(args).status().unwrap().success());
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    #[test]
    #[ignore = "replaces the clipboard, and needs wl-copy and a Wayland desktop"]
    fn reads_new_text_but_not_secrets() {
        let mut clipboard = Clipboard::open().unwrap();
        wl_copy(&["one"]);
        assert_eq!(clipboard.read_new().as_deref(), Some("one"));
        assert_eq!(clipboard.read_new(), None);
        clipboard.forget();
        assert_eq!(clipboard.read_new().as_deref(), Some("one"));
        wl_copy(&["--sensitive", "password"]);
        assert_eq!(clipboard.read_new(), None);
        // Too long, but not any more once the line endings are changed.
        let long = "a\r\n".repeat(CLIPBOARD_LIMIT / 3 + 100_000);
        let mut child = Command::new("wl-copy").stdin(std::process::Stdio::piped()).spawn().unwrap();
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), long.as_bytes()).unwrap();
        assert!(child.wait().unwrap().success());
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(clipboard.read_new(), None);
        // A program that hangs must not take the reader with it.
        wl_copy(&["frozen"]);
        let signal =
            |name| assert!(Command::new("pkill").args([name, "-x", "wl-copy"]).status().unwrap().success());
        signal("-STOP");
        let started = std::time::Instant::now();
        assert_eq!(clipboard.read_new(), None);
        assert!(started.elapsed() < std::time::Duration::from_secs(4));
        signal("-CONT");
        clipboard.write("from\r\nelsewhere".into());
        assert_eq!(clipboard.read_new(), None);
    }
}
