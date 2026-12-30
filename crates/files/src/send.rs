use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result, anyhow, bail};
use cleandesk_proto::{FileMsg, write_msg};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncWrite};

use crate::{CHUNK, MAX_DEPTH, Progress};

/// Sends files and folders with everything in them. What cannot be read is left out and mentioned in the
/// note at the end, unless there is nothing else.
pub async fn send(
    items: Vec<PathBuf>,
    output: &mut (impl AsyncWrite + Unpin),
    mut on_progress: impl FnMut(Progress),
) -> Result<()> {
    // Going through a large folder takes a while. Stops when nobody is waiting for it any more.
    let waiting = Arc::new(());
    let plan = tokio::task::spawn_blocking({
        let waiting = Arc::downgrade(&waiting);
        move || Plan::new(&items, waiting)
    });
    let Plan { steps, total, mut skipped, .. } = plan.await??;
    drop(waiting);

    let mut progress = Progress { done: 0, total };
    write_msg(output, &FileMsg::Total(total)).await?;
    on_progress(progress);
    for step in steps {
        let path = match step {
            Step::Enter(name) => {
                write_msg(output, &FileMsg::Folder { name }).await?;
                continue;
            }
            Step::Leave => {
                write_msg(output, &FileMsg::End).await?;
                continue;
            }
            Step::File(path) => path,
        };
        let mut file = match open(&path).await {
            Ok((file, details)) => {
                let modified = details.modified().ok().and_then(|at| at.duration_since(UNIX_EPOCH).ok());
                let modified = modified.map(|since| since.as_secs() as i64);
                write_msg(output, &FileMsg::File { name: name_of(&path), modified }).await?;
                // A log that keeps growing would never end otherwise.
                file.take(details.len())
            }
            Err(e) => {
                skipped.add(&path, &e);
                continue;
            }
        };
        loop {
            let mut data = Vec::with_capacity(CHUNK);
            // Fills the whole chunk if there is enough left.
            (&mut file)
                .take(CHUNK as u64)
                .read_to_end(&mut data)
                .await
                .with_context(|| format!("could not read {}", path.display()))?;
            if data.is_empty() {
                break;
            }
            progress.done += data.len() as u64;
            write_msg(output, &FileMsg::Data(data)).await?;
            on_progress(progress);
        }
        write_msg(output, &FileMsg::End).await?;
    }
    write_msg(output, &FileMsg::Done { note: skipped.note() }).await
}

async fn open(path: &Path) -> Result<(File, Metadata)> {
    let file = File::open(path).await?;
    let details = file.metadata().await?;
    Ok((file, details))
}

fn name_of(path: &Path) -> String {
    match path.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        // A whole drive.
        None => "Files".into(),
    }
}

enum Step {
    Enter(String),
    File(PathBuf),
    Leave,
}

struct Plan {
    steps: Vec<Step>,
    total: u64,
    skipped: Skipped,
    waiting: Weak<()>,
}

impl Plan {
    fn new(items: &[PathBuf], waiting: Weak<()>) -> Result<Self> {
        let mut plan = Self { steps: Vec::new(), total: 0, skipped: Skipped::default(), waiting };
        for item in items {
            if let Err(e) = plan.add(item, 0) {
                plan.skipped.add(item, &e);
            }
            if plan.waiting.strong_count() == 0 {
                bail!("cancelled");
            }
        }
        if plan.steps.is_empty() {
            bail!(plan.skipped.note().unwrap_or_else(|| "there is nothing to send".into()));
        }
        Ok(plan)
    }

    /// `depth` is 0 for what was chosen, and goes up with every folder around it.
    fn add(&mut self, path: &Path, depth: usize) -> Result<()> {
        let chosen = depth == 0;
        if depth > MAX_DEPTH {
            bail!("it is inside too many folders");
        }
        let details = std::fs::metadata(path)?;
        if details.is_file() {
            // Now rather than later, so that a single file that cannot be read is an error.
            if chosen {
                std::fs::File::open(path)?;
            }
            self.total += details.len();
            self.steps.push(Step::File(path.to_owned()));
        } else if details.is_dir() {
            // A link can lead back to where it is, which would never end.
            if !chosen && std::fs::symlink_metadata(path)?.is_symlink() {
                bail!("it is a link to a folder");
            }
            // All of them first, so that the folder is closed before we look into those inside it. Programs can only
            // have a few hundred open.
            let mut inside = Vec::new();
            for entry in std::fs::read_dir(path)? {
                if self.waiting.strong_count() == 0 {
                    break;
                }
                match entry {
                    Ok(entry) => inside.push(entry.path()),
                    Err(e) => self.skipped.add(path, &anyhow!("could not read all of it: {e}")),
                }
            }
            self.steps.push(Step::Enter(name_of(path)));
            for path in inside {
                if self.waiting.strong_count() == 0 {
                    break;
                }
                if let Err(e) = self.add(&path, depth + 1) {
                    self.skipped.add(&path, &e);
                }
            }
            self.steps.push(Step::Leave);
        } else {
            // Opening a pipe would wait for someone to write to it.
            bail!("it is not a normal file");
        }
        Ok(())
    }
}

/// What was left out.
#[derive(Default)]
struct Skipped {
    count: usize,
    first: Option<String>,
}

impl Skipped {
    fn add(&mut self, path: &Path, reason: &anyhow::Error) {
        self.count += 1;
        self.first.get_or_insert_with(|| format!("{}: {reason:#}", path.display()));
    }

    fn note(self) -> Option<String> {
        let first = self.first?;
        Some(match self.count {
            1 => format!("could not send {first}"),
            count => format!("could not send {count} items, for example {first}"),
        })
    }
}
