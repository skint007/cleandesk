//! Gets newer versions of the programs from the server.
//!
//! The server only stores them. What counts is the signature of whoever publishes them, whose key is not on the
//! server, so a server that was broken into can hold updates back but not hand out programs of its own.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use cleandesk_proto::{CONTROL_LIMIT, PEER_TIMEOUT, UpdateRequest, net, read_msg, write_msg};
use minisign_verify::{PublicKey, Signature};
pub use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Who may publish updates. Built in, so whoever builds the programs themselves can use a key of their own.
pub const PUBLISHER: &str = match option_env!("CLEANDESK_PUBLISHER") {
    Some(key) => key,
    None => include_str!("../publisher.pub"),
};

/// What the programs on this kind of computer are called in a [`Release`].
pub fn platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// The version of this program. All programs of a release have the same one.
pub fn current() -> Version {
    env!("CARGO_PKG_VERSION").parse().expect("Cargo checks it")
}

/// For a whole download, also over a slow connection.
pub const TOTAL_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// The server's file `latest`.
#[derive(Serialize, Deserialize)]
pub struct Signed {
    /// A [`Release`] as JSON, exactly as it was signed.
    pub release: String,
    /// By minisign.
    pub signature: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    pub version: Version,
    pub files: Vec<File>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct File {
    /// Such as `cleandesk-agent`.
    pub program: String,
    /// See [`platform`].
    pub platform: String,
    /// On the server.
    pub name: String,
    pub size: u64,
    /// In hexadecimal.
    pub sha256: String,
}

impl Release {
    /// Reads the file `latest` if it was signed with this key.
    pub fn open(latest: &[u8], publisher: &str) -> Result<Self> {
        let signed: Signed = serde_json::from_slice(latest).context("the server's update is damaged")?;
        let key = PublicKey::from_base64(publisher.trim()).context("the built-in key is damaged")?;
        let signature = Signature::decode(&signed.signature).context("the signature is damaged")?;
        key.verify(signed.release.as_bytes(), &signature, false)
            .context("the update is not from the publisher")?;
        serde_json::from_str(&signed.release).context("the update is in a format from the future")
    }

    /// The program for this kind of computer.
    pub fn program(&self, name: &str) -> Option<&File> {
        self.files.iter().find(|file| file.program == name && file.platform == platform())
    }
}

/// Where to get updates.
#[derive(Clone)]
pub struct Source {
    /// Name or address, with a port.
    pub server: String,
    pub publisher: String,
}

impl Source {
    pub fn new(server: String) -> Self {
        Self { server, publisher: PUBLISHER.into() }
    }

    /// The version that the server has, whether or not it is newer. `None` if it has none.
    pub async fn latest(&self) -> Result<Option<Release>> {
        let (mut reader, mut writer) = net::open_updates(&self.server).await?;
        let latest: Vec<u8> = in_time(async {
            write_msg(&mut writer, &UpdateRequest::Latest).await?;
            read_msg(&mut reader, CONTROL_LIMIT).await
        })
        .await
        // Those from before there were updates just close the connection.
        .context("the server has no updates")?;
        if latest.is_empty() { Ok(None) } else { Release::open(&latest, &self.publisher).map(Some) }
    }

    /// Saves a file of the latest release, which can be run afterwards. Leaves nothing behind if it fails.
    pub async fn download(&self, file: &File, to: &Path) -> Result<()> {
        // Not what someone else might have put there, and not through a link.
        match std::fs::remove_file(to) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("removing {}", to.display()));
            }
            _ => {}
        }
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o755);
        let mut saved = options.open(to).await.with_context(|| format!("writing {}", to.display()))?;
        // Each part has its own time limit, but a server could send one byte at a time.
        let result = tokio::time::timeout(TOTAL_TIMEOUT, self.receive(file, &mut saved)).await;
        let result = result.unwrap_or_else(|_| Err(anyhow::anyhow!("the download took too long")));
        drop(saved);
        if result.is_err() {
            let _ = std::fs::remove_file(to);
        }
        result
    }

    async fn receive(&self, file: &File, saved: &mut tokio::fs::File) -> Result<()> {
        let (mut reader, mut writer) = net::open_updates(&self.server).await?;
        let size: Option<u64> = in_time(async {
            write_msg(&mut writer, &UpdateRequest::File(file.name.clone())).await?;
            read_msg(&mut reader, CONTROL_LIMIT).await
        })
        .await?;
        ensure!(size == Some(file.size), "the server does not have {} as it was published", file.name);
        let mut hash = Sha256::new();
        let mut left = file.size;
        let mut buffer = vec![0; 256 * 1024];
        while left > 0 {
            let most = buffer.len().min(usize::try_from(left).unwrap_or(usize::MAX));
            let read = in_time(async { Ok(reader.read(&mut buffer[..most]).await?) }).await?;
            ensure!(read > 0, "the server closed the connection before the end of {}", file.name);
            hash.update(&buffer[..read]);
            saved.write_all(&buffer[..read]).await?;
            left -= read as u64;
        }
        ensure!(hex(&hash.finalize()) == file.sha256, "{} is not what was published", file.name);
        saved.sync_all().await?;
        Ok(())
    }
}

async fn in_time<T>(exchange: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(PEER_TIMEOUT, exchange).await.context("the server stopped responding")?
}

pub fn sha256(file: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    let mut opened = std::fs::File::open(file).with_context(|| format!("reading {}", file.display()))?;
    let mut buffer = vec![0; 256 * 1024];
    loop {
        match std::io::Read::read(&mut opened, &mut buffer)? {
            0 => return Ok(hex(&hash.finalize())),
            read => hash.update(&buffer[..read]),
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Makes sure that a downloaded program runs on this computer, by asking it for its version.
pub async fn try_out(program: &Path, name: &str, version: &Version) -> Result<()> {
    let said = ask_version(program).await?;
    if said != format!("{name} {version}") {
        bail!("the new program does not run on this computer: {said}");
    }
    Ok(())
}

/// What the program says to `--version`. Fails if it does not run.
pub async fn ask_version(program: &Path) -> Result<String> {
    let mut command = tokio::process::Command::new(program);
    command.arg("--version").stdin(Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let output = tokio::time::timeout(Duration::from_secs(30), command.output())
        .await
        .context("the new program does not answer")?
        .context("the new program does not run on this computer")?;
    let said = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !output.status.success() {
        bail!("the new program does not run on this computer: {} {said}", output.status);
    }
    Ok(said)
}

/// Puts a new file or folder in the place of another one, which is kept as `old`. That one may be a running
/// program. Except on Windows, there is always one of the two in that place, even if the power fails.
pub fn swap(current: &Path, new: &Path, old: &Path) -> Result<()> {
    if !current.exists() {
        // From an earlier try that could not even be undone.
        return std::fs::rename(new, current)
            .with_context(|| format!("putting {} in place", current.display()));
    }
    remove(old).with_context(|| format!("removing {}", old.display()))?;
    #[cfg(unix)]
    if exchange(current, new, old).is_ok() {
        return Ok(());
    }
    // Not every file system can do that.
    std::fs::rename(current, old).with_context(|| format!("moving {} away", current.display()))?;
    if let Err(e) = std::fs::rename(new, current) {
        // Unless someone else has put something there in the meantime. This would replace it.
        if !current.exists() {
            std::fs::rename(old, current).with_context(|| format!("putting {} back", current.display()))?;
        }
        return Err(e).with_context(|| format!("replacing {}", current.display()));
    }
    Ok(())
}

/// If it fails, everything is as before.
#[cfg(unix)]
fn exchange(current: &Path, new: &Path, old: &Path) -> std::io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};

    if !current.is_dir() {
        std::fs::hard_link(current, old)?;
        return std::fs::rename(new, current).inspect_err(|_| _ = std::fs::remove_file(old));
    }
    let exchange = || renameat_with(CWD, current, CWD, new, RenameFlags::EXCHANGE);
    exchange()?;
    std::fs::rename(new, old).inspect_err(|_| _ = exchange())
}

/// Like [`swap`], for a program that can stay open for days. What was there before gets a name that is free, and is
/// removed by [`clean_up`] once nobody uses it any more.
pub fn retire(current: &Path, new: &Path) -> Result<()> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    swap(current, new, &beside(current, &format!("{RETIRED}{now}")))?;
    clean_up(current);
    Ok(())
}

const RETIRED: &str = "retired-";

/// Removes what [`retire`] has left of this program, and old downloads that were interrupted.
pub fn clean_up(program: &Path) {
    let start = |what| {
        let name = beside(program, what).file_name().unwrap_or_default().to_string_lossy().into_owned();
        name.strip_suffix(".exe").map(str::to_owned).unwrap_or(name)
    };
    let (retired, new) = (start(RETIRED), start("new-"));
    let Some(entries) = program.parent().and_then(|folder| std::fs::read_dir(folder).ok()) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let age = || entry.metadata().ok()?.modified().ok()?.elapsed().ok();
        // Another window can be downloading right now.
        let interrupted = || age().is_some_and(|age| age > Duration::from_secs(24 * 60 * 60));
        if name.starts_with(&retired) || name.starts_with(&new) && interrupted() {
            // Fails on Windows while it is open.
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Whether we could replace this program or app.
pub fn may_change(program: &Path) -> bool {
    // Not called a program, because virus scanners look at those first.
    let probe = program.with_file_name(format!(".cleandesk-{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&probe);
    let created = std::fs::OpenOptions::new().write(true).create_new(true).open(&probe).is_ok();
    created && std::fs::remove_file(&probe).is_ok()
}

/// Removes a file or folder if it is there.
pub fn remove(path: &Path) -> std::io::Result<()> {
    let removed = match std::fs::symlink_metadata(path) {
        Ok(found) if found.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) => Err(e),
    };
    match removed {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// A name for another version of this program, next to it. Hidden, except on Windows, where a program needs its
/// extension.
pub fn beside(program: &Path, what: &str) -> PathBuf {
    let name = program.file_name().unwrap_or_default().to_string_lossy();
    program.with_file_name(match name.strip_suffix(".exe") {
        Some(name) => format!("{name}.{what}.exe"),
        None => format!(".{name}.{what}"),
    })
}

#[cfg(test)]
mod tests {
    use minisign::KeyPair;

    use super::*;

    fn sign(keys: &KeyPair, release: &str) -> Vec<u8> {
        let signature = minisign::sign(None, &keys.sk, release.as_bytes(), None, None).unwrap().into_string();
        serde_json::to_vec(&Signed { release: release.into(), signature }).unwrap()
    }

    fn keys() -> KeyPair {
        KeyPair::generate_unencrypted_keypair(minisign::KeyAlgorithm::Ed25519).unwrap()
    }

    #[test]
    fn only_the_publisher_counts() {
        let (publisher, other) = (keys(), keys());
        let key = publisher.pk.to_base64();
        let text = r#"{"version":"1.2.3","files":[],"added later":1}"#;
        let release = Release::open(&sign(&publisher, text), &key).unwrap();
        assert_eq!(release, Release { version: Version::new(1, 2, 3), files: vec![] });

        let e = Release::open(&sign(&other, text), &key).unwrap_err();
        assert!(e.to_string().contains("not from the publisher"), "{e}");
        let mut changed: Signed = serde_json::from_slice(&sign(&publisher, text)).unwrap();
        changed.release = changed.release.replace("1.2.3", "9.2.3");
        assert!(Release::open(&serde_json::to_vec(&changed).unwrap(), &key).is_err());
        assert!(Release::open(b"", &key).is_err());
    }

    #[test]
    fn the_built_in_key_is_a_key() {
        PublicKey::from_base64(PUBLISHER.trim()).unwrap();
    }

    #[test]
    fn swapping() {
        let dir = tempfile::tempdir().unwrap();
        let [current, new, old] = ["current", "new", "old"].map(|name| dir.path().join(name));
        let read = |path: &Path| std::fs::read_to_string(path).unwrap();
        std::fs::write(&current, "1").unwrap();
        std::fs::write(&new, "2").unwrap();
        std::fs::write(&old, "0").unwrap();
        swap(&current, &new, &old).unwrap();
        assert_eq!((read(&current), read(&old)), ("2".into(), "1".into()));
        assert!(!new.exists());
        // Nothing to replace it with.
        assert!(swap(&current, &new, &old).is_err());
        assert_eq!(read(&current), "2");
        assert!(!old.exists());

        // An empty place is just filled.
        std::fs::rename(&current, &new).unwrap();
        swap(&current, &new, &old).unwrap();
        assert_eq!(read(&current), "2");
        assert!(!old.exists());

        // The same with folders, such as the apps of a Mac.
        for (path, contents) in [(&current, "1"), (&new, "2"), (&old, "0")] {
            remove(path).unwrap();
            std::fs::create_dir(path).unwrap();
            std::fs::write(path.join("file"), contents).unwrap();
        }
        swap(&current, &new, &old).unwrap();
        assert_eq!((read(&current.join("file")), read(&old.join("file"))), ("2".into(), "1".into()));
        assert!(!new.exists());
        assert!(swap(&current, &new, &old).is_err());
        assert_eq!(read(&current.join("file")), "2");
    }

    #[test]
    fn retiring() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["viewer.exe", "viewer"] {
            let (current, new) = (dir.path().join(name), dir.path().join("new"));
            std::fs::write(&current, "1").unwrap();
            std::fs::write(&new, "2").unwrap();
            let left = beside(&current, "retired-1");
            std::fs::write(&left, "0").unwrap();
            assert!(may_change(&current));
            retire(&current, &new).unwrap();
            assert_eq!(std::fs::read_to_string(&current).unwrap(), "2");
            assert!(!left.exists());
            std::fs::remove_file(&current).unwrap();
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn names_beside() {
        assert_eq!(beside(Path::new("/a/b.exe"), "old"), Path::new("/a/b.old.exe"));
        assert_eq!(beside(Path::new("/a/b"), "old"), Path::new("/a/.b.old"));
    }
}
