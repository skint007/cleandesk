//! Hands out newer versions of the programs. Anyone who can reach the server may have them, also computers that
//! are not in the directory any more. What makes them trustworthy is their signature, see `cleandesk_update`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use cleandesk_proto::net::Halves;
use cleandesk_proto::{CONTROL_LIMIT, PEER_TIMEOUT, UpdateRequest, read_msg, write_msg};
use cleandesk_update::{Release, Signed};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::info;

/// Answers the one request that such a connection is for. `folder` has the files as
/// `packaging/release.sh` puts them there.
pub async fn serve(folder: &Path, (mut reader, mut writer): Halves) -> Result<()> {
    let request = tokio::time::timeout(PEER_TIMEOUT, read_msg(&mut reader, CONTROL_LIMIT))
        .await
        .context("no request within the time limit")??;
    match request {
        UpdateRequest::Latest => {
            let latest = latest(folder).await?;
            write(&mut writer, &latest).await
        }
        UpdateRequest::File(name) => {
            let Some(path) = published(folder, &name).await? else {
                return write(&mut writer, &None::<u64>).await;
            };
            let mut file = tokio::fs::File::open(&path)
                .await
                .with_context(|| format!("could not open {}", path.display()))?;
            let size = file.metadata().await?.len();
            info!(name, "sending an update");
            write(&mut writer, &Some(size)).await?;
            let mut buffer = vec![0; 256 * 1024];
            loop {
                let read = file.read(&mut buffer).await?;
                if read == 0 {
                    return Ok(());
                }
                tokio::time::timeout(PEER_TIMEOUT, writer.write_all(&buffer[..read]))
                    .await
                    .context("the other side stopped responding")??;
            }
        }
    }
}

async fn write<T: serde::Serialize>(writer: &mut tokio::net::tcp::OwnedWriteHalf, answer: &T) -> Result<()> {
    tokio::time::timeout(PEER_TIMEOUT, write_msg(writer, answer))
        .await
        .context("the other side stopped responding")?
}

/// Empty if nothing was published yet.
async fn latest(folder: &Path) -> Result<Vec<u8>> {
    match tokio::fs::read(folder.join("latest")).await {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        read => read.with_context(|| format!("could not read the updates in {}", folder.display())),
    }
}

/// Only files that belong to the latest release, so that a request cannot name any other file here.
async fn published(folder: &Path, name: &str) -> Result<Option<PathBuf>> {
    let latest = latest(folder).await?;
    if latest.is_empty() {
        return Ok(None);
    }
    let signed: Signed = serde_json::from_slice(&latest).context("the file `latest` is damaged")?;
    let release: Release = serde_json::from_str(&signed.release).context("the file `latest` is damaged")?;
    let known = release.files.iter().any(|file| file.name == name);
    Ok(known.then(|| folder.join(release.version.to_string()).join(name)))
}
