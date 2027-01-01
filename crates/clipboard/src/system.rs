//! The clipboard of the system that this program runs on.

use anyhow::Result;
use tracing::warn;

pub struct Clipboard(arboard::Clipboard);

impl Clipboard {
    pub fn open() -> Result<Self> {
        Ok(Self(arboard::Clipboard::new()?))
    }

    /// The text on the clipboard, unless a password manager marked it as secret. Also returns nothing if the
    /// clipboard changes meanwhile, so look again after the next change.
    pub fn read(&mut self) -> Option<String> {
        let before = change_count();
        if is_secret() {
            return None;
        }
        // Fails when there is something other than text.
        let text = self.text()?;
        // A program may have been in the middle of copying a password when we looked the first time, or
        // have copied something else since then.
        (!is_secret() && change_count() == before).then_some(text)
    }

    fn text(&mut self) -> Option<String> {
        #[cfg(target_os = "linux")]
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            return wayland::text();
        }
        self.0.get_text().ok()
    }

    /// Takes text with the line endings of [`crate::Filter`]. Returns whether it worked.
    pub fn write(&mut self, text: String) -> bool {
        let native = if cfg!(windows) { text.replace('\n', "\r\n") } else { text };
        let result = self.0.set_text(native);
        if let Err(e) = &result {
            warn!("could not set the clipboard: {e}");
        }
        result.is_ok()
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
        // SAFETY: the name ends with a zero and outlives the call. What comes back is a number, also if it did not work.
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
    // SAFETY: it takes nothing and returns a number.
    unsafe { windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber() }.into()
}

#[cfg(target_os = "macos")]
pub fn change_count() -> i64 {
    objc2_app_kit::NSPasteboard::generalPasteboard().changeCount() as i64
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::process::Command;

    use cleandesk_proto::CLIPBOARD_LIMIT;

    use super::*;

    fn wl_copy(args: &[&str]) {
        assert!(Command::new("wl-copy").args(args).status().unwrap().success());
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    #[test]
    #[ignore = "replaces the clipboard, and needs wl-copy and a Wayland desktop"]
    fn reads_text_but_not_secrets() {
        let mut clipboard = Clipboard::open().unwrap();
        wl_copy(&["one"]);
        assert_eq!(clipboard.read().as_deref(), Some("one"));
        wl_copy(&["--sensitive", "password"]);
        assert_eq!(clipboard.read(), None);
        // Would not be too long with other line endings.
        let long = "a\r\n".repeat(CLIPBOARD_LIMIT / 3 + 100_000);
        let mut child = Command::new("wl-copy").stdin(std::process::Stdio::piped()).spawn().unwrap();
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), long.as_bytes()).unwrap();
        assert!(child.wait().unwrap().success());
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(clipboard.read(), None);
        // A program that hangs must not take the reader with it.
        wl_copy(&["frozen"]);
        let signal =
            |name| assert!(Command::new("pkill").args([name, "-x", "wl-copy"]).status().unwrap().success());
        signal("-STOP");
        let started = std::time::Instant::now();
        assert_eq!(clipboard.read(), None);
        assert!(started.elapsed() < std::time::Duration::from_secs(4));
        signal("-CONT");
        assert!(clipboard.write("from\nelsewhere".into()));
        assert_eq!(clipboard.read().as_deref(), Some("from\nelsewhere"));
    }
}
