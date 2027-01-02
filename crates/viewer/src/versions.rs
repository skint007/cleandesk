//! What to tell the user if the other side has a version of CleanDesk that ours cannot talk to.

use cleandesk_proto::net::VersionMismatch;

use crate::updates;

/// How every text starts that is over once this program is updated.
const OUT_OF_DATE: &str = "CleanDesk is out of date.";

/// For a computer with this name and system.
pub fn about_computer(mismatch: VersionMismatch, name: &str, os: &str) -> String {
    if !mismatch.other_is_older() {
        return about_us(Way::here());
    }
    let how = match os {
        // Nothing else is in charge of the program there.
        _ if os.starts_with("Windows") || os.starts_with("macOS") => {
            "It will update once nobody is connected."
        }
        _ if os.starts_with("Arch") => "Run “sudo pacman -Syu” there.",
        _ => "Update it there.",
    };
    format!("CleanDesk on {name} is out of date. {how}")
}

pub fn about_server(mismatch: VersionMismatch) -> String {
    if mismatch.other_is_older() {
        "CleanDesk on the server is out of date. Update it there.".into()
    } else {
        about_us(Way::here())
    }
}

/// Whether this notice is out of date once the window starts again as a newer version.
pub fn is_over_after_update(notice: &str) -> bool {
    notice.starts_with(OUT_OF_DATE)
}

fn about_us(way: Way) -> String {
    let how = match way {
        // The other side can have it from somewhere else, and before the server.
        Way::ByItself => "It will update once the new version is ready.",
        Way::Pacman => "Run “sudo pacman -Syu”.",
        Way::Other => "Update it the way you installed it.",
    };
    format!("{OUT_OF_DATE} {how}")
}

/// How this program is updated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    ByItself,
    Pacman,
    Other,
}

impl Way {
    fn here() -> Self {
        if updates::by_itself() {
            Self::ByItself
        } else if cfg!(target_os = "linux") && std::path::Path::new("/usr/bin/pacman").exists() {
            Self::Pacman
        } else {
            Self::Other
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLDER: VersionMismatch = VersionMismatch { ours: 8, theirs: 7 };
    const NEWER: VersionMismatch = VersionMismatch { ours: 8, theirs: 9 };

    #[test]
    fn an_older_computer_or_server_has_to_be_updated() {
        for (os, how) in [
            ("Windows", "It will update once nobody is connected."),
            ("macOS 27.3.1", "It will update once nobody is connected."),
            ("Arch Linux", "Run “sudo pacman -Syu” there."),
            ("Debian GNU/Linux 13 (trixie)", "Update it there."),
        ] {
            let text = about_computer(OLDER, "den", os);
            assert_eq!(text, format!("CleanDesk on den is out of date. {how}"));
            // Updating this computer does not help.
            assert!(!is_over_after_update(&text));
        }
        let text = about_server(OLDER);
        assert!(text.starts_with("CleanDesk on the server is out of date.") && !is_over_after_update(&text));
    }

    #[test]
    fn an_older_viewer_has_to_be_updated() {
        for (way, how) in [
            (Way::ByItself, "It will update once the new version is ready."),
            (Way::Pacman, "Run “sudo pacman -Syu”."),
            (Way::Other, "Update it the way you installed it."),
        ] {
            let text = about_us(way);
            assert_eq!(text, format!("CleanDesk is out of date. {how}"));
            assert!(is_over_after_update(&text));
        }
        for text in [about_computer(NEWER, "den", "Windows"), about_server(NEWER)] {
            assert!(is_over_after_update(&text), "{text}");
        }
    }
}
