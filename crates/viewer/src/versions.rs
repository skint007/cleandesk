//! What to tell the user if the other side has a version of CleanDesk that ours cannot talk to.

use cleandesk_proto::net::VersionMismatch;

use crate::updates;

/// How every text starts that is over once this program is updated.
const OLDER_HERE: &str = "CleanDesk on this computer is older than ";

/// For a computer with this name and system.
pub fn about_computer(mismatch: VersionMismatch, name: &str, os: &str) -> String {
    if !mismatch.other_is_older() {
        return older_than_computer(name, Way::here());
    }
    let how = match os {
        // Nothing else is in charge of the program there.
        _ if os.starts_with("Windows") || os.starts_with("macOS") => {
            "It updates itself within about ten minutes, once nobody is connected to it."
        }
        _ if os.starts_with("Arch") => "Run “sudo pacman -Syu” there, then connect again.",
        _ => "Update it there, then connect again.",
    };
    format!("{name} has an older version of CleanDesk than this computer. {how}")
}

pub fn about_server(mismatch: VersionMismatch) -> String {
    if mismatch.other_is_older() {
        "The server has an older version of CleanDesk than this computer, and has to be updated.".into()
    } else {
        older_than_server(Way::here())
    }
}

/// Whether this notice is out of date once the window starts again as a newer version.
pub fn is_over_after_update(notice: &str) -> bool {
    notice.starts_with(OLDER_HERE)
}

fn older_than_computer(name: &str, way: Way) -> String {
    // The window has started again by then.
    let then = if way == Way::ByItself { ". Then" } else { ", then" };
    format!("{OLDER_HERE}on {name}. {}{then} connect again.", way.text())
}

/// It connects again by itself after the update.
fn older_than_server(way: Way) -> String {
    format!("{OLDER_HERE}on the server. {}.", way.text())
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

    fn text(self) -> &'static str {
        match self {
            // The other side can have it from somewhere else, and before the server.
            Self::ByItself => "It updates itself as soon as the server has the new version",
            Self::Pacman => "Run “sudo pacman -Syu” here",
            Self::Other => "Update it the way you installed it",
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
            ("Windows", "updates itself"),
            ("macOS 27.3.1", "updates itself"),
            ("Arch Linux", "pacman -Syu” there"),
            ("Debian GNU/Linux 13 (trixie)", "Update it there"),
        ] {
            let text = about_computer(OLDER, "den", os);
            assert!(text.starts_with("den has an older version") && text.contains(how), "{text}");
            // Updating this computer does not help.
            assert!(!is_over_after_update(&text));
        }
        let text = about_server(OLDER);
        assert!(text.starts_with("The server has an older version") && !is_over_after_update(&text));
    }

    #[test]
    fn an_older_viewer_has_to_be_updated() {
        for (way, how) in [
            (
                Way::ByItself,
                "It updates itself as soon as the server has the new version. Then connect again.",
            ),
            (Way::Pacman, "Run “sudo pacman -Syu” here, then connect again."),
            (Way::Other, "Update it the way you installed it, then connect again."),
        ] {
            let text = older_than_computer("den", way);
            assert_eq!(text, format!("CleanDesk on this computer is older than on den. {how}"));
            assert!(is_over_after_update(&text) && is_over_after_update(&older_than_server(way)));
        }
        for text in [about_computer(NEWER, "den", "Windows"), about_server(NEWER)] {
            assert!(text.starts_with(OLDER_HERE), "{text}");
        }
    }
}
