use std::fs::File;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use cleandesk_proto::{FileMsg, Secret, read_msg, shortened};
use tokio::io::AsyncRead;
use tokio::runtime::Handle;

use crate::{MAX_DEPTH, MAX_NAME, Progress, TRANSFER_LIMIT, blocking};

const MAX_ITEMS: usize = 1_000_000;
/// Left free, because systems do not work well with a full disk.
const RESERVE: u64 = 100 * MB;
/// What a file or folder takes up at least, on most systems.
const ITEM_SIZE: u64 = 4096;
const MB: u64 = 1024 * 1024;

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
    on_progress: impl FnMut(Progress),
) -> Result<Received> {
    receive_with(Arc::new(available), folder, input, on_progress).await
}

/// `look` is [`available`], except in tests.
pub(crate) async fn receive_with(
    look: Look,
    folder: PathBuf,
    input: &mut (impl AsyncRead + Unpin),
    on_progress: impl FnMut(Progress),
) -> Result<Received> {
    let mut file = None;
    let result = receive_into(look, folder, input, on_progress, &mut file).await;
    // Waits until it is deleted, because the process may end right after this.
    if let Some(file) = file {
        let _ = file.discard().await;
    }
    result
}

/// `file` is the one that is not complete yet.
async fn receive_into(
    look: Look,
    folder: PathBuf,
    input: &mut (impl AsyncRead + Unpin),
    mut on_progress: impl FnMut(Progress),
    file: &mut Option<Held>,
) -> Result<Received> {
    let check = blocking({
        let folder = folder.clone();
        move || {
            if !folder.is_absolute() || !folder.is_dir() {
                bail!("there is no folder {}", folder.display());
            }
            Ok(())
        }
    });
    check.await?;
    let mut space = Space::new(look, folder.clone());
    let mut saved = Vec::new();
    let mut progress = Progress::default();
    // The folders that we are in, from the outside in.
    let mut inside: Vec<PathBuf> = Vec::new();
    let mut items = 0;
    let mut limit = most(0);
    loop {
        let msg = read_msg(input, TRANSFER_LIMIT).await?;
        let current = || inside.last().unwrap_or(&folder).clone();
        match msg {
            // Only at the start, so that it cannot be raised later.
            FileMsg::Total(total) if progress == Progress::default() && items == 0 => {
                progress.total = total;
                limit = most(total);
            }
            FileMsg::Folder { name } if file.is_none() => {
                count(&mut items, &name)?;
                if inside.len() > MAX_DEPTH {
                    bail!("there are more than {MAX_DEPTH} folders inside each other");
                }
                let (parent, name) = (current(), safe_name(&name, cfg!(windows)));
                let path = blocking(move || create_folder(&parent, &name)).await?;
                if inside.is_empty() {
                    saved.push(path.clone());
                }
                inside.push(path);
            }
            FileMsg::File { name, modified } if file.is_none() => {
                count(&mut items, &name)?;
                *file = Some(Held::create(current(), name, modified).await?);
            }
            FileMsg::Data(data) => {
                let written = progress.done + size(items);
                progress.done += data.len() as u64;
                if progress.done > limit {
                    bail!("the other side sent much more than it had announced");
                }
                space.check(written, progress.done.max(progress.total).saturating_add(size(items))).await?;
                let open = file.take().context("contents without a file")?;
                *file = Some(open.write(data).await?);
            }
            FileMsg::End => match file.take() {
                Some(file) => {
                    let path = file.finish().await?;
                    if inside.is_empty() {
                        saved.push(path);
                    }
                }
                None => _ = inside.pop().context("the end of nothing")?,
            },
            FileMsg::Done { note } if file.is_none() && inside.is_empty() => {
                return Ok(Received { saved, note: note.map(shortened) });
            }
            FileMsg::Failed(reason) => bail!(shortened(reason)),
            _ => bail!("the other side sent files in the wrong order"),
        }
        let needed = progress.done.max(progress.total).saturating_add(size(items));
        space.check(progress.done + size(items), needed).await?;
        on_progress(progress);
    }
}

/// What these take up, apart from their contents.
fn size(items: usize) -> u64 {
    items as u64 * ITEM_SIZE
}

/// Says how much can still be written in a folder, see [`available`].
pub(crate) type Look = Arc<dyn Fn(&Path, bool) -> Option<u64> + Send + Sync>;

/// Whether there is room for a transfer. Other transfers and programs write too, and nobody tells us, so it looks again
/// and again. More often if there is not much to spare.
struct Space {
    look: Look,
    folder: PathBuf,
    /// How much the transfer may take up in all, which is what it has written and what is free. As it was at the last look,
    /// and at the last one that was exact.
    last: u64,
    exact: u64,
    /// How much has to be written before the next look, and before the next exact one.
    next: u64,
    next_exact: u64,
}

impl Space {
    fn new(look: Look, folder: PathBuf) -> Self {
        Self { look, folder, last: u64::MAX, exact: u64::MAX, next: 0, next_exact: 0 }
    }

    /// `written` is how much of this transfer is there, and `needed` how much there will be at the end, as far as we know.
    /// Fails if that does not fit any more.
    async fn check(&mut self, written: u64, needed: u64) -> Result<()> {
        /// More than that is hardly there without [`available`] knowing of it.
        const LATE: u64 = 16 * 1024 * MB;
        let spare = |space: &Self| space.last.min(space.exact).checked_sub(needed);
        if written < self.next && spare(self).is_some() {
            return Ok(());
        }
        self.look(written, false).await?;
        // Takes longer, so not as often. But there can be more room again, so nothing fails without it.
        if spare(self).is_none_or(|spare| spare < LATE && written >= self.next_exact) {
            self.look(written, true).await?;
            self.next_exact = written + (spare(self).unwrap_or(0) / 8).clamp(16 * MB, 64 * MB);
        }
        if spare(self).is_none() && written > 0 {
            // Another transfer can have noticed it at the same time. If not both of them wait equally long, one gives up
            // first, and the other one has room again.
            tokio::time::sleep(Duration::from_millis(RandomState::new().build_hasher().finish() % 1000))
                .await;
            self.look(written, true).await?;
        }
        let Some(spare) = spare(self) else {
            bail!("there is not enough space in {}", self.folder.display());
        };
        // So several transfers together do not use up what is left before one of them notices.
        self.next = written + (spare / 8).clamp(4 * MB, 64 * MB);
        Ok(())
    }

    async fn look(&mut self, written: u64, exact: bool) -> Result<()> {
        let (look, folder) = (self.look.clone(), self.folder.clone());
        // If a network folder does not say it this time, what it said before still counts.
        if let Some(free) = blocking(move || Ok(look(&folder, exact))).await? {
            self.last = written.saturating_add(free.saturating_sub(RESERVE));
            if exact || self.exact == u64::MAX {
                self.exact = self.last;
            }
        }
        Ok(())
    }
}

/// How much can still be written there. `None` if the system does not say. Btrfs only counts what was written in the last 30
/// seconds if this has to be `exact`, which makes it save everything first.
fn available(folder: &Path, exact: bool) -> Option<u64> {
    #[cfg(target_os = "linux")]
    const BTRFS: rustix::fs::FsWord = 0x9123_683E;
    #[cfg(target_os = "linux")]
    if exact && rustix::fs::statfs(folder).is_ok_and(|system| system.f_type == BTRFS) {
        use rustix::fs::{Mode, OFlags};
        // Not possible if we may only write there.
        if let Ok(folder) = rustix::fs::open(folder, OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty()) {
            let _ = rustix::fs::syncfs(folder);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = exact;
    #[cfg(unix)]
    {
        let space = rustix::fs::statvfs(folder).ok()?;
        // Some network folders answer, but with zeros.
        (space.f_blocks != 0).then(|| space.f_bavail.saturating_mul(space.f_frsize))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let folder: Vec<u16> = folder.as_os_str().encode_wide().chain([0]).collect();
        let (mut free, mut size) = (0, 0);
        // SAFETY: the path ends with a zero, and there is room for the two numbers that we ask for.
        let known = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
                folder.as_ptr(),
                &mut free,
                &mut size,
                std::ptr::null_mut(),
            )
        };
        (known != 0 && size != 0).then_some(free)
    }
}

/// Files can grow while they are being sent, so the total is not exact. But it must not be possible to fill the
/// disk with a small file.
fn most(announced: u64) -> u64 {
    announced.saturating_add(announced / 4).saturating_add(64 * 1024 * 1024)
}

fn count(items: &mut usize, name: &str) -> Result<()> {
    *items += 1;
    if *items > MAX_ITEMS {
        bail!("there are more than {MAX_ITEMS} files and folders");
    }
    // No system allows names that are anywhere near as long.
    if name.len() > MAX_NAME {
        bail!("the other side sent a name of {} bytes", name.len());
    }
    Ok(())
}

/// A file that is not complete yet. Has a temporary name, and is deleted if it stays that way. Only for threads that
/// may wait for the disk.
struct Incoming {
    // Closed before the file is deleted, which Windows needs.
    file: File,
    temporary: Temporary,
    folder: PathBuf,
    name: String,
    modified: Option<i64>,
}

struct Temporary {
    path: PathBuf,
    /// Still leads there after someone has renamed the folder, which Windows does not allow meanwhile.
    #[cfg(unix)]
    folder: Option<std::os::fd::OwnedFd>,
}

impl Temporary {
    fn create(folder: &Path) -> std::io::Result<(File, Self)> {
        let path = folder.join(format!(".cleandesk-{}.part", Secret::generate().expose()));
        // Not possible if we may only write there.
        #[cfg(unix)]
        let folder = {
            use rustix::fs::{Mode, OFlags};
            rustix::fs::open(folder, OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty()).ok()
        };
        let file = File::create_new(&path)?;
        let temporary = Self {
            path,
            #[cfg(unix)]
            folder,
        };
        Ok((file, temporary))
    }

    fn remove(&self) -> std::io::Result<()> {
        #[cfg(unix)]
        if let (Some(folder), Some(name)) = (&self.folder, self.path.file_name()) {
            return Ok(rustix::fs::unlinkat(folder, name, rustix::fs::AtFlags::empty())?);
        }
        std::fs::remove_file(&self.path)
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        insist(|| self.remove());
    }
}

/// Keeps trying to delete a file for two seconds, because on Windows, another program such as a virus scanner can be
/// in the way.
fn insist(remove: impl Fn() -> std::io::Result<()>) {
    for _ in 0..20 {
        match remove() {
            Err(e) if e.kind() != ErrorKind::NotFound => std::thread::sleep(Duration::from_millis(100)),
            _ => return,
        }
    }
}

impl Incoming {
    fn create(folder: PathBuf, name: &str, modified: Option<i64>) -> Result<Self> {
        let (file, temporary) = Temporary::create(&folder)
            .with_context(|| format!("could not save anything in {}", folder.display()))?;
        let name = safe_name(name, cfg!(windows));
        Ok(Self { file, temporary, folder, name, modified })
    }

    fn write(&mut self, data: &[u8]) -> Result<()> {
        self.file.write_all(data).with_context(|| format!("could not save {}", self.name))
    }

    fn finish(self) -> Result<PathBuf> {
        let Self { file, temporary, folder, name, modified } = self;
        if let Some(modified) = modified.and_then(|seconds| u64::try_from(seconds).ok())
            && let Some(modified) = UNIX_EPOCH.checked_add(Duration::from_secs(modified))
        {
            // Not worth failing for.
            let _ = file.set_modified(modified);
        }
        drop(file);
        with_free_name(&folder, &name, |path| rename_new(&temporary.path, path))
            // Some network folders cannot do that, and Windows not with very long paths.
            .or_else(|_| rename_in_steps(&temporary.path, &folder, &name))
    }
}

/// The file between two steps. Each step takes it to another thread and brings it back, so that whoever has it when
/// the transfer is cancelled also deletes it, and only after the step is over.
struct Held(Option<Incoming>);

impl Held {
    async fn create(folder: PathBuf, name: String, modified: Option<i64>) -> Result<Self> {
        blocking(move || Ok(Self(Some(Incoming::create(folder, &name, modified)?)))).await
    }

    async fn write(self, data: Vec<u8>) -> Result<Self> {
        self.step(move |mut file| {
            file.write(&data)?;
            Ok(Self(Some(file)))
        })
        .await
    }

    async fn finish(self) -> Result<PathBuf> {
        self.step(Incoming::finish).await
    }

    async fn discard(self) -> Result<()> {
        self.step(|file| {
            drop(file);
            Ok(())
        })
        .await
    }

    async fn step<T: Send + 'static>(
        mut self,
        step: impl FnOnce(Incoming) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let file = self.0.take().context("the file is gone")?;
        blocking(move || step(file)).await
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        // Without a runtime, or if that is about to end, the file is deleted right here.
        if let Some(file) = self.0.take()
            && let Ok(runtime) = Handle::try_current()
        {
            runtime.spawn_blocking(move || drop(file));
        }
    }
}

/// Fails if there is something at `to`.
fn rename_new(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        Ok(renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)?)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
        let wide = |path: &Path| path.as_os_str().encode_wide().chain([0]).collect::<Vec<u16>>();
        // SAFETY: both paths end with a zero.
        match unsafe { MoveFileExW(wide(from).as_ptr(), wide(to).as_ptr(), 0) } {
            0 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        }
    }
}

/// Takes a free name with an empty file first, so that nothing else can get it before the file is moved there.
fn rename_in_steps(from: &Path, folder: &Path, name: &str) -> Result<PathBuf> {
    let path = with_free_name(folder, name, |path| File::create_new(path).map(drop))?;
    if let Err(e) = std::fs::rename(from, &path) {
        // Unless someone else has put something there.
        if std::fs::symlink_metadata(&path).is_ok_and(|found| found.is_file() && found.len() == 0) {
            insist(|| std::fs::remove_file(&path));
        }
        return Err(e).with_context(|| format!("could not save {}", path.display()));
    }
    Ok(path)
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
    let mut left = MAX_LENGTH.saturating_sub(length(&end));
    let fitting = stem.chars().take_while(|c| {
        let needed = if windows { c.len_utf16() } else { c.len_utf8() };
        let fits = needed <= left;
        left = left.saturating_sub(needed);
        fits
    });
    fitting.chain(end.chars()).collect()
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
    fn the_announced_size_is_almost_a_limit() {
        assert!(most(0) >= 1024 * 1024);
        assert!(most(1 << 40) < 2 << 40);
        assert_eq!(most(u64::MAX), u64::MAX);
    }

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
    fn renaming_replaces_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        for name in ["part", "a", "taken"] {
            std::fs::write(path(name), name).unwrap();
        }
        std::fs::create_dir(path("folder")).unwrap();
        assert!(rename_new(&path("part"), &path("taken")).is_err());
        assert!(rename_new(&path("part"), &path("folder")).is_err());
        rename_new(&path("part"), &path("new")).unwrap();
        assert_eq!(std::fs::read(path("new")).unwrap(), b"part");

        // The other way, for where that does not work.
        assert_eq!(rename_in_steps(&path("new"), dir.path(), "taken").unwrap(), path("taken (1)"));
        assert_eq!(rename_in_steps(&path("a"), dir.path(), "folder").unwrap(), path("folder (1)"));
        assert_eq!(std::fs::read(path("taken (1)")).unwrap(), b"part");
        assert!(rename_in_steps(&path("missing"), dir.path(), "empty").is_err());
        let mut names: Vec<_> =
            std::fs::read_dir(dir.path()).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        names.sort();
        assert_eq!(names, ["folder", "folder (1)", "taken", "taken (1)"]);
    }

    /// Something is in the way at first.
    #[test]
    fn deleting_is_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("part");
        std::fs::write(&path, "x").unwrap();
        #[cfg(unix)]
        let allow = {
            use std::os::unix::fs::PermissionsExt;
            let allow = |mode| {
                std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(mode)).unwrap();
            };
            allow(0o500);
            move || allow(0o700)
        };
        #[cfg(windows)]
        let allow = {
            use std::os::windows::fs::OpenOptionsExt;
            let open = File::options().read(true).share_mode(0).open(&path).unwrap();
            move || drop(open)
        };
        std::thread::scope(|scope| {
            let removing = scope.spawn(|| insist(|| std::fs::remove_file(&path)));
            std::thread::sleep(Duration::from_millis(300));
            allow();
            removing.join().unwrap();
        });
        assert!(!path.exists());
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
