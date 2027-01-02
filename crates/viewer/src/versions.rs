//! What to tell the user if the other side has a version of CleanDesk that ours cannot talk to.

use cleandesk_proto::net::VersionMismatch;

use crate::updates;

/// How every text starts that is over once this program is updated.
const OLDER_HERE: &str = "CleanDesk on this computer is older than ";

/// For a computer with this name and system.
pub fn about_computer(mismatch: VersionMismatch, name: &str, os: &str) -> String {
    if !mismatch.other_is_older() {
        return format!("{OLDER_HERE}on {name}. {}", how_here());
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
        format!("{OLDER_HERE}on the server. {}", how_here())
    }
}

/// Whether this notice is out of date once the window starts again as a newer version.
pub fn is_over_after_update(notice: &str) -> bool {
    notice.starts_with(OLDER_HERE)
}

fn how_here() -> &'static str {
    if updates::by_itself() {
        "It updates itself in a moment. Then connect again."
    } else if cfg!(target_os = "linux") && std::path::Path::new("/usr/bin/pacman").exists() {
        "Run “sudo pacman -Syu” here, then connect again."
    } else {
        "Update it the way you installed it, then connect again."
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLDER: VersionMismatch = VersionMismatch { ours: 8, theirs: 7 };
    const NEWER: VersionMismatch = VersionMismatch { ours: 8, theirs: 9 };

    #[test]
    fn the_text_says_which_side_to_update() {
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
        assert!(about_server(OLDER).starts_with("The server has an older version"));
        for text in [about_computer(NEWER, "den", "Windows"), about_server(NEWER)] {
            assert!(text.starts_with("CleanDesk on this computer is older") && is_over_after_update(&text));
        }
    }
}
