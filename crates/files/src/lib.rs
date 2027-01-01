//! Lists folders, and sends and receives files over a connection. Both sides of a session use this.
//!
//! Nothing that already exists is ever changed: whatever arrives under a name that is taken gets
//! another one, like "photo (1).jpg".

mod list;
mod names;
mod receive;
mod send;

use std::time::Duration;

use anyhow::Result;
use cleandesk_proto::{FileMsg, FileRequest, read_msg, write_msg};
use tokio::io::{AsyncRead, AsyncWrite};

pub use list::{MAX_ENTRIES, list};
pub use names::readable;
pub use receive::{Received, receive};
pub use send::send;

/// How much of a file goes into one message.
const CHUNK: usize = 256 * 1024;
/// Longest name of a file or folder that is accepted from the other side, in bytes. Windows allows up to 765.
pub const MAX_NAME: usize = 1024;
/// How deep folders can be inside each other. Each one needs some of the stack while its contents are looked at.
const MAX_DEPTH: usize = 200;
/// Largest message while sending files.
const TRANSFER_LIMIT: usize = CHUNK + 64 * 1024;

/// In bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Progress {
    pub done: u64,
    /// An estimate, because files can change in the meantime.
    pub total: u64,
}

impl Progress {
    /// From 0 to 1.
    pub fn fraction(self) -> f32 {
        (self.done as f64 / self.total.max(1) as f64).min(1.0) as f32
    }
}

/// Answers a request on the computer that has the files.
pub async fn serve(
    request: FileRequest,
    input: &mut (impl AsyncRead + Unpin),
    output: &mut (impl AsyncWrite + Unpin),
) {
    match answer(request, input, output).await {
        Ok(()) => drain(input).await,
        Err(e) => refuse(&e, input, output).await,
    }
}

/// Answers with an error.
pub async fn refuse(
    reason: &anyhow::Error,
    input: &mut (impl AsyncRead + Unpin),
    output: &mut (impl AsyncWrite + Unpin),
) {
    let _ = write_msg(output, &FileMsg::Failed(format!("{reason:#}"))).await;
    drain(input).await;
}

/// Reads until the other side has our answer and closes the connection. Closing one that has unread data
/// resets it, and the answer could get lost.
async fn drain(input: &mut (impl AsyncRead + Unpin)) {
    let mut nowhere = tokio::io::sink();
    let _ = tokio::time::timeout(Duration::from_secs(5), tokio::io::copy(input, &mut nowhere)).await;
}

/// Does something that may have to wait for a disk on a thread where that holds up nothing else. It goes on if the
/// caller is dropped, and the result is dropped then.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work).await?
}

async fn answer(
    request: FileRequest,
    input: &mut (impl AsyncRead + Unpin),
    output: &mut (impl AsyncWrite + Unpin),
) -> Result<()> {
    match request {
        FileRequest::List { folder } => {
            let listing = blocking(move || list(folder.as_deref())).await?;
            write_msg(output, &FileMsg::Listing(listing)).await
        }
        FileRequest::Download { path } => {
            tokio::select! {
                result = send(vec![names::parse(&path)?], output, |_| ()) => result,
                // The other side says nothing during a download, so this means that it is gone.
                _ = read_msg::<FileMsg>(input, TRANSFER_LIMIT) => Ok(()),
            }
        }
        FileRequest::Upload { folder } => {
            let received = receive(names::parse(&folder)?, input, |_| ()).await?;
            write_msg(output, &FileMsg::Done { note: received.note }).await
        }
    }
}

#[cfg(test)]
mod tests;
