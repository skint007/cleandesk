//! Lets a second start with `--show` bring the window to the front that is already open, instead of opening
//! another one. Without that option each start opens its own window, because each can show one computer.

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Result, bail};
use cleandesk_proto::net::Limit;
use cleandesk_proto::{CONTROL_LIMIT, Secret, read_msg, write_msg, write_private};
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::AbortHandle;
use tracing::warn;

use crate::Wake;

/// Local programs answer much faster than this.
const TIMEOUT: Duration = Duration::from_secs(1);

/// How many can talk to us at the same time. Any program on this computer can try.
const MAX_CONNECTIONS: usize = 64;

/// How to reach the window that was opened last. In a file that only this user can read.
#[derive(PartialEq, Serialize, Deserialize)]
struct Address {
    port: u16,
    /// Shows that the other start is by the same user.
    key: Secret,
    /// Shows that it is this window that answers. Another program can have the port once we are gone.
    answer: Secret,
    process: u32,
}

#[derive(Serialize, Deserialize)]
struct Show {
    key: Secret,
    /// What the desktop gave the program that wants this. Without it, some desktops do not let a window come to the
    /// front.
    token: Option<String>,
}

/// Takes requests from later starts until dropped.
pub struct Requests {
    asked: Arc<Mutex<Option<Option<String>>>>,
    file: PathBuf,
    /// `None` if we cannot be reached.
    address: Option<Arc<Address>>,
    task: Option<AbortHandle>,
}

impl Requests {
    /// The desktop's token, if somebody wants to see the window.
    pub fn take(&self) -> Option<Option<String>> {
        lock(&self.asked).take()
    }
}

impl Drop for Requests {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
        // Unless another window was opened after this one.
        if self.address.is_some() && load(&self.file).ok().as_ref() == self.address.as_deref() {
            let _ = std::fs::remove_file(&self.file);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn file(settings: &Path) -> PathBuf {
    settings.with_file_name("viewer-window.json")
}

fn load(file: &Path) -> Result<Address> {
    Ok(serde_json::from_slice(&std::fs::read(file)?)?)
}

/// Returns whether there was a window to show.
pub async fn show_existing(settings: &Path, token: Option<String>) -> bool {
    let attempt = async {
        let address = load(&file(settings))?;
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, address.port)).await?;
        // Windows lets only the program come to the front that the user has just started.
        // SAFETY: takes nothing but a number.
        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(address.process)
        };
        write_msg(&mut stream, &Show { key: address.key, token }).await?;
        let answer: Secret = read_msg(&mut stream, CONTROL_LIMIT).await?;
        anyhow::Ok(answer == address.answer)
    };
    matches!(tokio::time::timeout(TIMEOUT, attempt).await, Ok(Ok(true)))
}

/// Accepts requests from later starts.
pub fn listen(settings: &Path, wake: Wake) -> Requests {
    let mut requests = Requests { asked: Arc::default(), file: file(settings), address: None, task: None };
    if let Err(e) = start(&mut requests, wake) {
        warn!("the window cannot be shown from the tray: {e:#}");
    }
    requests
}

fn start(requests: &mut Requests, wake: Wake) -> Result<()> {
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let address = Arc::new(Address {
        port: listener.local_addr()?.port(),
        key: Secret::generate(),
        answer: Secret::generate(),
        process: std::process::id(),
    });
    let listener = TcpListener::from_std(listener)?;
    write_private(&requests.file, &serde_json::to_vec(&*address)?)?;
    requests.address = Some(address.clone());
    requests.task =
        Some(tokio::spawn(accept(listener, address, requests.asked.clone(), wake)).abort_handle());
    Ok(())
}

async fn accept(
    listener: TcpListener,
    address: Arc<Address>,
    asked: Arc<Mutex<Option<Option<String>>>>,
    wake: Wake,
) {
    let connections = Limit::new(MAX_CONNECTIONS);
    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        };
        let Some(place) = connections.admit(()) else { continue };
        let (address, asked, wake) = (address.clone(), asked.clone(), wake.clone());
        tokio::spawn(tokio::time::timeout(TIMEOUT, async move {
            let _place = place;
            let show: Show = read_msg(&mut stream, CONTROL_LIMIT).await?;
            if show.key != address.key {
                bail!("somebody else");
            }
            *lock(&asked) = Some(show.token);
            wake();
            write_msg(&mut stream, &address.answer).await
        }));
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

        let requests = listen(&settings, Arc::new(|| {}));
        assert_eq!(requests.take(), None);
        // Others that connect and say nothing do not keep it from answering.
        let port = load(&file(&settings)).unwrap().port;
        let mut silent = Vec::new();
        for _ in 0..5 {
            silent.push(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await.unwrap());
        }
        assert!(show_existing(&settings, Some("token".into())).await);
        assert_eq!(requests.take(), Some(Some("token".into())));
        assert_eq!(requests.take(), None);

        // Another program of this computer that does not know the key.
        let save = |address: &Address| {
            std::fs::write(file(&settings), serde_json::to_vec(address).unwrap()).unwrap();
        };
        let wrong = Address { key: Secret::generate(), ..load(&file(&settings)).unwrap() };
        save(&wrong);
        assert!(!show_existing(&settings, None).await);
        assert_eq!(requests.take(), None);
        // The file belongs to another window now.
        drop(requests);
        assert!(file(&settings).exists());

        let requests = listen(&settings, Arc::new(|| {}));
        // Something else that has the port.
        let real = load(&file(&settings)).unwrap();
        save(&Address { answer: Secret::generate(), ..load(&file(&settings)).unwrap() });
        assert!(!show_existing(&settings, None).await);
        save(&real);
        assert!(show_existing(&settings, None).await);
        drop(requests);
        assert!(!file(&settings).exists());
        assert!(!show_existing(&settings, None).await);
    }
}
