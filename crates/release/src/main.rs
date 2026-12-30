//! For whoever publishes updates. See `packaging/release.sh`, which uses this.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use cleandesk_update::{File, PUBLISHER, Release, Signed, sha256};
use minisign::{KeyAlgorithm, KeyPair, PublicKey, SecretKeyBox};

/// Signs new versions of CleanDesk, so that computers accept them as updates.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create the key that signs updates, and print the public key for `crates/update/publisher.pub`.
    ///
    /// Whoever has this file can take over every computer that updates itself. Without it, no update will be
    /// accepted any more. So keep it private, and keep a copy somewhere safe
    NewKey { file: PathBuf },
    /// Sign the programs in a folder, and write the file `latest` there. Their names have to be like
    /// `cleandesk-agent_windows-x86_64.exe`
    Sign {
        #[arg(long)]
        key: PathBuf,
        folder: PathBuf,
    },
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::NewKey { file } => println!("{}", new_key(&file)?),
        Command::Sign { key, folder } => {
            let release = sign(&key, &folder, PUBLISHER)?;
            println!("CleanDesk {}", release.version);
            for file in release.files {
                println!("  {} for {}, {} bytes", file.program, file.platform, file.size);
            }
        }
    }
    Ok(())
}

fn new_key(file: &Path) -> Result<String> {
    ensure!(!file.exists(), "{} exists already", file.display());
    let keys = KeyPair::generate_unencrypted_keypair(KeyAlgorithm::Ed25519)?;
    let secret = keys.sk.to_box(Some("CleanDesk updates: secret key"))?.into_string();
    cleandesk_proto::write_private(file, secret.as_bytes())?;
    Ok(keys.pk.to_base64())
}

fn sign(key: &Path, folder: &Path, publisher: &str) -> Result<Release> {
    let key = std::fs::read_to_string(key).with_context(|| format!("reading {}", key.display()))?;
    let key = SecretKeyBox::from_string(&key)?.into_unencrypted_secret_key()?;
    let public = PublicKey::from_secret_key(&key)?.to_base64();
    ensure!(public == publisher.trim(), "the programs are built to accept another key than this one");

    let version = cleandesk_update::current();
    let mut files = Vec::new();
    for entry in std::fs::read_dir(folder)? {
        let path = entry?.path();
        let name = path.file_name().unwrap_or_default().to_str().context("a file has a strange name")?;
        if name == "latest" {
            continue;
        }
        let (program, platform) = name
            .strip_suffix(".exe")
            .unwrap_or(name)
            .split_once('_')
            .with_context(|| format!("{name} is not called PROGRAM_PLATFORM"))?;
        // It would accept no more updates after this one.
        let contents = std::fs::read(&path)?;
        let key = publisher.trim().as_bytes();
        ensure!(
            contents.windows(key.len()).any(|part| part == key),
            "{name} was built to accept updates from someone else"
        );
        files.push(File {
            program: program.into(),
            platform: platform.into(),
            name: name.into(),
            size: path.metadata()?.len(),
            sha256: sha256(&path)?,
        });
    }
    ensure!(!files.is_empty(), "there is nothing in {}", folder.display());
    files.sort_by(|a, b| a.name.cmp(&b.name));

    let release = serde_json::to_string(&Release { version, files })?;
    let comment = "CleanDesk updates";
    let signature =
        minisign::sign(None, &key, release.as_bytes(), Some(comment), Some(comment))?.into_string();
    let latest = serde_json::to_vec(&Signed { release, signature })?;
    // As a computer would, so that a mistake shows here.
    let release = Release::open(&latest, publisher)?;
    std::fs::write(folder.join("latest"), latest)?;
    Ok(release)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_what_computers_accept() {
        let dir = tempfile::tempdir().unwrap();
        let (key, folder) = (dir.path().join("key"), dir.path().join("release"));
        let public = new_key(&key).unwrap();
        assert!(new_key(&key).is_err());
        std::fs::create_dir(&folder).unwrap();
        assert!(sign(&key, &folder, &public).is_err());
        let program = folder.join("cleandesk-agent_windows-x86_64.exe");
        std::fs::write(&program, "program").unwrap();
        assert!(sign(&key, &folder, &public).unwrap_err().to_string().contains("someone else"));
        std::fs::write(&program, format!("program{public}")).unwrap();
        // Again, because the first time has left a file there.
        for _ in 0..2 {
            let release = sign(&key, &folder, &public).unwrap();
            let [file] = &release.files[..] else { panic!("{release:?}") };
            assert_eq!((&*file.program, &*file.platform), ("cleandesk-agent", "windows-x86_64"));
            assert_eq!(file.size, 7 + public.len() as u64);
        }
        assert!(sign(&key, &folder, PUBLISHER).is_err());
    }
}
