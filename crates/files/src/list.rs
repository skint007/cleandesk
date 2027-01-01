use std::path::{MAIN_SEPARATOR_STR, Path};

use anyhow::{Context, Result};
use cleandesk_proto::{Entry, Listing};

use crate::names;

pub const MAX_ENTRIES: usize = 10_000;

/// Lists a folder, or the user's own one. An empty path means the list of drives on Windows. Paths and names are
/// written as in [`names`].
pub fn list(folder: Option<&str>) -> Result<Listing> {
    let folder = match folder {
        Some("") if cfg!(windows) => return Ok(drives()),
        Some(folder) => names::parse(folder)?,
        None => dirs::home_dir().context("this user has no folder of their own")?,
    };
    let mut entries = Vec::new();
    let mut incomplete = false;
    let found = std::fs::read_dir(&folder).with_context(|| format!("could not open {}", folder.display()))?;
    for entry in found {
        let Ok(entry) = entry else {
            incomplete = true;
            continue;
        };
        if entries.len() == MAX_ENTRIES {
            incomplete = true;
            break;
        }
        // Follows links. What cannot be read is still worth showing.
        let details = std::fs::metadata(entry.path()).or_else(|_| entry.metadata()).ok();
        let name = names::write(&entry.file_name());
        let hidden = is_hidden(&name, &entry);
        entries.push((
            hidden,
            Entry {
                folder: details.as_ref().is_some_and(|details| details.is_dir()),
                size: details.filter(|details| details.is_file()).map_or(0, |details| details.len()),
                name,
            },
        ));
    }
    // Hidden ones are rarely what someone is looking for.
    entries.sort_by_cached_key(|(hidden, entry)| (*hidden, !entry.folder, entry.name.to_lowercase()));
    Ok(Listing {
        parent: parent(&folder),
        path: names::write(folder.as_os_str()),
        separator: MAIN_SEPARATOR_STR.into(),
        entries: entries.into_iter().map(|(_, entry)| entry).collect(),
        incomplete,
    })
}

fn parent(folder: &Path) -> Option<String> {
    match folder.parent() {
        Some(parent) => Some(names::write(parent.as_os_str())),
        None => cfg!(windows).then(String::new),
    }
}

#[cfg(not(windows))]
fn is_hidden(name: &str, _entry: &std::fs::DirEntry) -> bool {
    name.starts_with('.')
}

#[cfg(windows)]
fn is_hidden(name: &str, entry: &std::fs::DirEntry) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;
    let hidden = |details: std::fs::Metadata| details.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0;
    name.starts_with('.') || entry.metadata().is_ok_and(hidden)
}

fn drives() -> Listing {
    // SAFETY: it takes nothing and returns a number.
    #[cfg(windows)]
    let present = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
    #[cfg(not(windows))]
    let present = 0u32;
    let entries = ('A'..='Z')
        .enumerate()
        .filter(|(index, _)| present & (1 << index) != 0)
        .map(|(_, letter)| Entry { name: format!("{letter}:\\"), folder: true, size: 0 })
        .collect();
    Listing { separator: MAIN_SEPARATOR_STR.into(), entries, ..Listing::default() }
}
