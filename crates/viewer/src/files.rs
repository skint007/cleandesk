//! Browses the other computer's files, and copies them in both directions. Each request has its own
//! connection, so that a large file does not hold up the picture.

use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use cleandesk_files::{MAX_ENTRIES, MAX_NAME, Progress, Received, readable, receive, send};
use cleandesk_proto::net::{self, Halves};
use cleandesk_proto::{
    CONTROL_LIMIT, FileMsg, FileRequest, Listing, SESSION_VERSION, Secret, VIDEO_LIMIT, ViewerToAgent,
    read_msg, shortened,
};
use tokio::sync::Semaphore;
use tokio::task::AbortHandle;

use crate::Wake;

/// The rest wait for their turn.
const TRANSFERS_AT_ONCE: usize = 2;
const STUCK: Duration = Duration::from_secs(3);

/// Access to the files of one session. Cancels everything when dropped.
pub struct Files(Arc<Inner>);

struct Inner {
    address: String,
    key: Secret,
    wake: Wake,
    downloads: PathBuf,
    turns: Semaphore,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The folder that is shown.
    listing: Arc<Listing>,
    /// Counts requests for a folder. Only the answer to the last one matters.
    visits: u64,
    loading: Option<Loading>,
    error: Option<String>,
    transfers: Vec<Transfer>,
    next_id: u64,
    choosing: Option<AbortHandle>,
}

struct Loading {
    since: Instant,
    task: AbortHandle,
}

#[derive(Debug, Clone)]
pub struct Transfer {
    pub id: u64,
    pub name: String,
    pub upload: bool,
    pub status: Status,
    task: Option<AbortHandle>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Waiting,
    Running(Progress),
    /// With something the user should know.
    Done(Option<String>),
    Failed(String),
}

impl Status {
    pub fn is_over(&self) -> bool {
        matches!(self, Self::Done(_) | Self::Failed(_))
    }
}

/// What the panel shows.
pub struct View {
    pub listing: Arc<Listing>,
    pub loading: bool,
    /// Loading takes so long that something must be in the way.
    pub stuck: bool,
    pub error: Option<String>,
    pub transfers: Vec<Transfer>,
    pub choosing: bool,
}

impl Files {
    pub(crate) fn new(address: String, key: Secret, wake: Wake, downloads: PathBuf) -> Self {
        let turns = Semaphore::new(TRANSFERS_AT_ONCE);
        Self(Arc::new(Inner { address, key, wake, downloads, turns, state: Mutex::default() }))
    }

    pub fn view(&self) -> View {
        let state = self.0.lock();
        View {
            listing: state.listing.clone(),
            loading: state.loading.is_some(),
            stuck: state.loading.as_ref().is_some_and(|loading| loading.since.elapsed() > STUCK),
            error: state.error.clone(),
            transfers: state.transfers.clone(),
            choosing: state.choosing.is_some(),
        }
    }

    /// How many transfers are not over, and what part of them is done.
    pub fn copying(&self) -> Option<(usize, f32)> {
        let state = self.0.lock();
        let running: Vec<_> = state.transfers.iter().filter(|transfer| !transfer.status.is_over()).collect();
        let total = running.iter().fold(Progress::default(), |sum, transfer| match transfer.status {
            Status::Running(progress) => {
                Progress { done: sum.done + progress.done, total: sum.total + progress.total }
            }
            _ => sum,
        });
        (!running.is_empty()).then(|| (running.len(), total.fraction()))
    }

    /// Shows a folder, or the user's own one.
    pub fn open(&self, folder: Option<String>) {
        self.0.open(folder);
    }

    /// Copies a file or folder to the downloads folder here.
    pub fn download(&self, path: String, name: String) {
        let inner = self.0.clone();
        self.0.transfer(readable(&name).into_owned(), false, move |id| async move {
            inner.download(id, path).await
        });
    }

    /// Copies files and folders to a folder on the other computer.
    pub fn upload(&self, items: Vec<PathBuf>, folder: String) {
        self.0.upload(items, folder);
    }

    /// Lets the user choose what to copy to `folder`.
    pub fn choose(&self, choice: impl Future<Output = Vec<PathBuf>> + Send + 'static, folder: String) {
        let mut state = self.0.lock();
        let inner = self.0.clone();
        let task = tokio::spawn(async move {
            let items = choice.await;
            inner.lock().choosing = None;
            if !items.is_empty() {
                inner.upload(items, folder);
            }
            (inner.wake)();
        });
        if let Some(previous) = state.choosing.replace(task.abort_handle()) {
            previous.abort();
        }
    }

    pub fn cancel(&self, id: u64) {
        let mut state = self.0.lock();
        if let Some(index) = state.transfers.iter().position(|transfer| transfer.id == id) {
            state.transfers.remove(index).abort();
        }
    }

    /// Forgets the transfers that are over.
    pub fn clear(&self) {
        self.0.lock().transfers.retain(|transfer| !transfer.status.is_over());
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.transfers.drain(..).for_each(|transfer| transfer.abort());
        let loading = state.loading.take().map(|loading| loading.task);
        for task in [loading, state.choosing.take()].into_iter().flatten() {
            task.abort();
        }
    }
}

impl Transfer {
    fn abort(&self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn open(self: &Arc<Self>, folder: Option<String>) {
        let mut state = self.lock();
        state.visits += 1;
        let (inner, visit) = (self.clone(), state.visits);
        let task = tokio::spawn(async move {
            let result = inner.list(folder).await;
            let mut state = inner.lock();
            if state.visits != visit {
                return;
            }
            state.loading = None;
            match result {
                Ok(listing) => (state.listing, state.error) = (Arc::new(listing), None),
                Err(e) => state.error = Some(format!("{e:#}")),
            }
            drop(state);
            (inner.wake)();
        });
        let loading = Loading { since: Instant::now(), task: task.abort_handle() };
        if let Some(previous) = state.loading.replace(loading) {
            previous.task.abort();
        }
    }

    fn upload(self: &Arc<Self>, items: Vec<PathBuf>, folder: String) {
        let name = match &items[..] {
            [item] => item.file_name().unwrap_or(item.as_os_str()).to_string_lossy().into_owned(),
            items => format!("{} files", items.len()),
        };
        let inner = self.clone();
        self.transfer(name, true, move |id| async move {
            let note = inner.send(id, items, folder.clone()).await;
            // Show what arrived, unless the user has gone to another folder or is about to.
            let still_there = {
                let state = inner.lock();
                state.loading.is_none() && state.listing.path == folder
            };
            if still_there {
                inner.open(Some(folder));
            }
            note
        });
    }

    fn transfer<F>(self: &Arc<Self>, name: String, upload: bool, run: impl FnOnce(u64) -> F)
    where
        F: Future<Output = Result<Option<String>>> + Send + 'static,
    {
        let mut state = self.lock();
        let id = state.next_id;
        state.next_id += 1;
        let (inner, run) = (self.clone(), run(id));
        let task = tokio::spawn(async move {
            let _turn = inner.turns.acquire().await;
            let status = match run.await {
                Ok(note) => Status::Done(note),
                Err(e) => Status::Failed(format!("{e:#}")),
            };
            inner.set_status(id, status);
        });
        let task = Some(task.abort_handle());
        state.transfers.push(Transfer { id, name, upload, status: Status::Waiting, task });
    }

    fn set_status(&self, id: u64, status: Status) {
        if let Some(transfer) = self.lock().transfers.iter_mut().find(|transfer| transfer.id == id) {
            transfer.status = status;
        }
        (self.wake)();
    }

    async fn list(&self, folder: Option<String>) -> Result<Listing> {
        let (mut input, _output) = self.request(FileRequest::List { folder }).await?;
        match read_msg(&mut input, VIDEO_LIMIT).await? {
            FileMsg::Listing(listing) if is_reasonable(&listing) => Ok(listing),
            FileMsg::Failed(reason) => bail!(shortened(reason)),
            _ => bail!("the computer sent something other than a list of files"),
        }
    }

    async fn download(&self, id: u64, path: String) -> Result<Option<String>> {
        tokio::fs::create_dir_all(&self.downloads)
            .await
            .with_context(|| format!("could not create {}", self.downloads.display()))?;
        let (mut input, _output) = self.request(FileRequest::Download { path }).await?;
        let on_progress = |progress| self.set_status(id, Status::Running(progress));
        let Received { note, .. } = receive(self.downloads.clone(), &mut input, on_progress).await?;
        Ok(note)
    }

    async fn send(&self, id: u64, items: Vec<PathBuf>, folder: String) -> Result<Option<String>> {
        let (mut input, mut output) = self.request(FileRequest::Upload { folder }).await?;
        let on_progress = |progress| self.set_status(id, Status::Running(progress));
        // It also answers early, if it cannot save them.
        let answer = async {
            match read_msg(&mut input, CONTROL_LIMIT).await? {
                FileMsg::Done { note } => Ok(note.map(shortened)),
                FileMsg::Failed(reason) => bail!(shortened(reason)),
                _ => bail!("the computer did not confirm that it has the files"),
            }
        };
        tokio::pin!(answer);
        tokio::select! {
            biased;
            answer = &mut answer => answer,
            sent = send(items, &mut output, on_progress) => match sent {
                Ok(()) => answer.await,
                // If the connection is gone, the other side may have said why.
                Err(e) => match tokio::time::timeout(Duration::from_millis(200), answer).await {
                    Ok(Err(reason)) if e.is::<std::io::Error>() => Err(reason),
                    _ => Err(e),
                },
            }
        }
    }

    async fn request(&self, request: FileRequest) -> Result<Halves> {
        let first = ViewerToAgent::Files { key: self.key.clone(), request };
        net::open_another(&self.address, SESSION_VERSION, &first).await
    }
}

/// Whether it can be shown. An agent that is no longer our friend could send millions of characters.
fn is_reasonable(listing: &Listing) -> bool {
    // The longest path on any system, which is that of Windows, in bytes.
    const MAX_PATH: usize = 3 * 32 * 1024;
    listing.entries.len() <= MAX_ENTRIES
        && listing.entries.iter().all(|entry| entry.name.len() <= MAX_NAME)
        && listing.path.len() <= MAX_PATH
        && listing.parent.as_ref().is_none_or(|parent| parent.len() <= MAX_PATH)
        && listing.separator.len() <= 4
}

#[cfg(test)]
mod tests {
    use cleandesk_proto::Entry;

    use super::*;

    #[test]
    fn listings_have_limits() {
        let entry = |length: usize| Entry { name: "x".repeat(length), folder: false, size: 0 };
        let listing =
            |entries| Listing { path: "/home".into(), separator: "/".into(), entries, ..Listing::default() };
        assert!(is_reasonable(&listing(vec![entry(255); MAX_ENTRIES])));
        assert!(!is_reasonable(&listing(vec![entry(1); MAX_ENTRIES + 1])));
        assert!(!is_reasonable(&listing(vec![entry(1), entry(1 << 20)])));
        assert!(!is_reasonable(&Listing { path: "x".repeat(1 << 20), ..listing(vec![]) }));
        assert!(!is_reasonable(&Listing { parent: Some("x".repeat(1 << 20)), ..listing(vec![]) }));
    }
}
