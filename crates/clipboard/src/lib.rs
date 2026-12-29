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
        let text = self.system.get_text().ok()?.replace("\r\n", "\n");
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

    pub fn write(&mut self, text: String) {
        let native = if cfg!(windows) { text.replace('\n', "\r\n") } else { text.clone() };
        match self.system.set_text(native) {
            Ok(()) => self.last = Some(text),
            Err(e) => warn!("could not set the clipboard: {e}"),
        }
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
    ["ExcludeClipboardContentFromMonitorProcessing", "Clipboard Viewer Ignore"].iter().any(|name| {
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
        clipboard.write("from elsewhere".into());
        assert_eq!(clipboard.read_new(), None);
    }
}
