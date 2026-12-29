use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use cleandesk_proto::{FileMsg, Secret, read_msg};
use tokio::fs::File;
use tokio::io::{AsyncRead, AsyncWriteExt};

use crate::{Progress, TRANSFER_LIMIT};

#[derive(Debug)]
pub struct Received {
    /// The files and folders that were sent, without what is inside them.
    pub saved: Vec<PathBuf>,
    /// What the other side left out.
    pub note: Option<String>,
}

/// Saves what the other side sends in `folder`. If this fails or is dropped, files that are complete stay.
pub async fn receive(
    folder: PathBuf,
    input: &mut (impl AsyncRead + Unpin),
    mut on_progress: impl FnMut(Progress),
) -> Result<Received> {
    if !folder.is_absolute() || !folder.is_dir() {
        bail!("there is no folder {}", folder.display());
    }
    let mut saved = Vec::new();
    let mut progress = Progress::default();
    let mut file: Option<Incoming> = None;
    // The folders that we are in, from the outside in.
    let mut inside: Vec<PathBuf> = Vec::new();
    loop {
        let msg = read_msg(input, TRANSFER_LIMIT).await?;
        let current = inside.last().unwrap_or(&folder);
        match msg {
            FileMsg::Total(total) => progress.total = total,
            FileMsg::Folder { name } if file.is_none() => {
                let path = create_folder(current, &safe_name(&name, cfg!(windows)))?;
                if inside.is_empty() {
                    saved.push(path.clone());
                }
                inside.push(path);
            }
            FileMsg::File { name, modified } if file.is_none() => {
                file = Some(Incoming::create(current, &name, modified).await?);
            }
            FileMsg::Data(data) => {
                file.as_mut().context("contents without a file")?.write(&data).await?;
                progress.done += data.len() as u64;
            }
            FileMsg::End => match file.take() {
                Some(file) => {
                    let path = file.finish(current).await?;
                    if inside.is_empty() {
                        saved.push(path);
                    }
                }
                None => _ = inside.pop().context("the end of nothing")?,
            },
            FileMsg::Done { note } if file.is_none() && inside.is_empty() => {
                return Ok(Received { saved, note });
            }
            FileMsg::Failed(reason) => bail!(reason),
            _ => bail!("the other side sent files in the wrong order"),
        }
        on_progress(progress);
    }
}

/// A file that is not complete yet. Has a temporary name, and is deleted if it stays that way.
struct Incoming {
    // Closed before the file is deleted.
    file: File,
    temporary: Temporary,
    name: String,
    modified: Option<i64>,
}

struct Temporary(PathBuf);

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Incoming {
    async fn create(folder: &Path, name: &str, modified: Option<i64>) -> Result<Self> {
        let path = folder.join(format!(".cleandesk-{}.part", Secret::generate().expose()));
        let file = File::create_new(&path)
            .await
            .with_context(|| format!("could not save anything in {}", folder.display()))?;
        Ok(Self { file, temporary: Temporary(path), name: safe_name(name, cfg!(windows)), modified })
    }

    async fn write(&mut self, data: &[u8]) -> Result<()> {
        self.file.write_all(data).await.with_context(|| format!("could not save {}", self.name))
    }

    async fn finish(mut self, folder: &Path) -> Result<PathBuf> {
        // Errors of earlier writes show up here.
        self.file.flush().await.with_context(|| format!("could not save {}", self.name))?;
        let file = self.file.into_std().await;
        if let Some(modified) = self.modified.and_then(|seconds| u64::try_from(seconds).ok())
            && let Some(modified) = UNIX_EPOCH.checked_add(Duration::from_secs(modified))
        {
            // Not worth failing for.
            let _ = file.set_modified(modified);
        }
        drop(file);
        // Takes the name first, so that nothing else can get it before the file is moved there.
        let path = with_free_name(folder, &self.name, |path| {
            std::fs::OpenOptions::new().write(true).create_new(true).open(path).map(drop)
        })?;
        if let Err(e) = std::fs::rename(&self.temporary.0, &path) {
            let _ = std::fs::remove_file(&path);
            return Err(e).with_context(|| format!("could not save {}", path.display()));
        }
        Ok(path)
    }
}

fn create_folder(parent: &Path, name: &str) -> Result<PathBuf> {
    with_free_name(parent, name, |path| std::fs::create_dir(path))
}

/// Tries `create` with "name", "name (1)" and so on until there is nothing of that name.
fn with_free_name(
    folder: &Path,
    name: &str,
    create: impl Fn(&Path) -> std::io::Result<()>,
) -> Result<PathBuf> {
    for number in 0..10_000 {
        let path = folder.join(numbered(name, number, cfg!(windows)));
        match create(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            // What Windows says if there is a folder of that name.
            Err(_) if std::fs::symlink_metadata(&path).is_ok() => {}
            Err(e) => return Err(e).with_context(|| format!("could not save {}", path.display())),
        }
    }
    bail!("there are too many files called {name} in {}", folder.display())
}

/// The name with a number, unless that is 0. Shortened if this system does not allow names that long, which
/// can also happen without a number: a name that Windows allows can be too long elsewhere.
fn numbered(name: &str, number: usize, windows: bool) -> String {
    const MAX_LENGTH: usize = 255;
    let length = |text: &str| if windows { text.encode_utf16().count() } else { text.len() };
    let (stem, extension) = match name.rsplit_once('.') {
        // Otherwise it is just a dot in a sentence.
        Some((stem, extension)) if !stem.is_empty() && extension.len() <= 16 => {
            (stem, format!(".{extension}"))
        }
        _ => (name, String::new()),
    };
    let end = if number == 0 { extension } else { format!(" ({number}){extension}") };
    let mut stem = stem.to_owned();
    while length(&stem) + length(&end) > MAX_LENGTH {
        stem.pop();
    }
    stem + &end
}

/// Turns a name from another computer into one that is valid here and stays inside its folder.
fn safe_name(name: &str, windows: bool) -> String {
    let forbidden = |c: char| {
        matches!(c, '/' | '\0')
            || (windows && (c.is_control() || matches!(c, '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')))
    };
    let mut name: String = name.chars().map(|c| if forbidden(c) { '_' } else { c }).collect();
    if windows {
        // Windows removes these itself, and "CON.txt" is the console in any folder.
        name.truncate(name.trim_end_matches(['.', ' ']).len());
        let stem = name.split('.').next().unwrap_or_default().trim_end().to_uppercase();
        let numbered = |prefix| {
            stem.strip_prefix(prefix).is_some_and(|rest: &str| {
                let mut rest = rest.chars();
                matches!((rest.next(), rest.next()), (Some('0'..='9' | '¹' | '²' | '³'), None))
            })
        };
        if matches!(&*stem, "CON" | "PRN" | "AUX" | "NUL") || numbered("COM") || numbered("LPT") {
            name.insert(0, '_');
        }
    }
    match &*name {
        "" | "." | ".." => "_".into(),
        _ => name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_names_are_shortened() {
        assert_eq!(numbered("a.tar.gz", 0, false), "a.tar.gz");
        assert_eq!(numbered("a.txt", 2, false), "a (2).txt");
        assert_eq!(numbered(".profile", 1, false), ".profile (1)");
        let long = format!("{}.txt", "x".repeat(251));
        assert_eq!(numbered(&long, 0, false), long);
        assert_eq!(numbered(&long, 1, false), format!("{} (1).txt", "x".repeat(247)));
        // Three bytes each, but one unit on Windows.
        let wide = "語".repeat(200);
        assert_eq!(numbered(&wide, 0, true), wide);
        assert_eq!(numbered(&wide, 0, false), "語".repeat(85));
        assert_eq!(numbered(&format!("a.{long}"), 1, false).len(), 255);
    }

    #[test]
    fn names_stay_inside_their_folder() {
        for (name, unix, windows) in [
            ("photo.jpg", "photo.jpg", "photo.jpg"),
            ("..", "_", "_"),
            ("", "_", "_"),
            ("../../etc/passwd", ".._.._etc_passwd", ".._.._etc_passwd"),
            ("C:\\x", "C:\\x", "C__x"),
            ("a:b?", "a:b?", "a_b_"),
            ("notes. .", "notes. .", "notes"),
            ("con.tar.gz", "con.tar.gz", "_con.tar.gz"),
            ("COM1", "COM1", "_COM1"),
            ("COM10", "COM10", "COM10"),
            ("...", "...", "_"),
        ] {
            assert_eq!(safe_name(name, false), unix);
            assert_eq!(safe_name(name, true), windows);
        }
    }
}
