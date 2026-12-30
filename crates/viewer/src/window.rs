//! Lets a second start with `--show` bring the window to the front that is already open, instead of opening
//! another one. Without that option each start opens its own window, because each can show one computer.

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use cleandesk_proto::{CONTROL_LIMIT, Secret, read_msg, write_msg, write_private};
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tracing::warn;

use crate::Wake;

/// Local programs answer much faster than this.
const TIMEOUT: Duration = Duration::from_secs(1);

/// How to reach the window that was opened last. In a file that only this user can read.
#[derive(Serialize, Deserialize)]
struct Address {
    port: u16,
    key: Secret,
}

#[derive(Serialize, Deserialize)]
struct Show {
    key: Secret,
    /// What the desktop gave the program that wants this. Without it, some desktops do not let a window come to the
    /// front.
    token: Option<String>,
}

/// Asked for by another start since the last look.
#[derive(Clone, Default)]
pub struct Requests(Arc<Mutex<Option<Option<String>>>>);

impl Requests {
    /// The desktop's token, if somebody wants to see the window.
    pub fn take(&self) -> Option<Option<String>> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take()
    }

    fn put(&self, token: Option<String>) {
        *self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(token);
    }
}

fn file(settings: &Path) -> PathBuf {
    settings.with_file_name("viewer-window.json")
}

/// Returns whether there was a window to show.
pub async fn show_existing(settings: &Path, token: Option<String>) -> bool {
    let attempt = async {
        let address: Address = serde_json::from_slice(&std::fs::read(file(settings))?)?;
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, address.port)).await?;
        write_msg(&mut stream, &Show { key: address.key, token }).await?;
        // Something else can have this port by now.
        let shown: bool = read_msg(&mut stream, CONTROL_LIMIT).await?;
        anyhow::Ok(shown)
    };
    matches!(tokio::time::timeout(TIMEOUT, attempt).await, Ok(Ok(true)))
}

/// Accepts requests from later starts for as long as the program runs.
pub fn listen(settings: PathBuf, wake: Wake) -> Requests {
    let requests = Requests::default();
    tokio::spawn({
        let requests = requests.clone();
        async move {
            if let Err(e) = accept(&settings, &requests, &wake).await {
                warn!("the window cannot be shown from the tray: {e:#}");
            }
        }
    });
    requests
}

async fn accept(settings: &Path, requests: &Requests, wake: &Wake) -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let key = Secret::generate();
    let address = Address { port: listener.local_addr()?.port(), key: key.clone() };
    write_private(&file(settings), &serde_json::to_vec(&address)?)?;
    loop {
        let (mut stream, _) = listener.accept().await.context("nothing can reach us any more")?;
        let handle = async {
            let show: Show = read_msg(&mut stream, CONTROL_LIMIT).await?;
            if show.key != key {
                bail!("somebody else");
            }
            requests.put(show.token);
            wake();
            write_msg(&mut stream, &true).await
        };
        let _ = tokio::time::timeout(TIMEOUT, handle).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_second_start_shows_the_window_that_is_open() {
        let folder = tempfile::tempdir().unwrap();
        let settings = folder.path().join("viewer.json");
        assert!(!show_existing(&settings, None).await);

        let requests = listen(settings.clone(), Arc::new(|| {}));
        while !file(&settings).exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(requests.take(), None);
        assert!(show_existing(&settings, Some("token".into())).await);
        assert_eq!(requests.take(), Some(Some("token".into())));
        assert_eq!(requests.take(), None);

        // Another program of this computer that does not know the key.
        let known: Address = serde_json::from_slice(&std::fs::read(file(&settings)).unwrap()).unwrap();
        let wrong = Address { key: Secret::generate(), ..known };
        std::fs::write(file(&settings), serde_json::to_vec(&wrong).unwrap()).unwrap();
        assert!(!show_existing(&settings, None).await);
        assert_eq!(requests.take(), None);
    }
}
