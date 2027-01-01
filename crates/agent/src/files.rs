//! Lets the viewer of an open session browse, fetch and leave files.

use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use anyhow::anyhow;
use cleandesk_proto::net::{Limit, Place};
use cleandesk_proto::{FileRequest, Secret};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::watch;
use tracing::info;

use crate::control::Right;
use crate::lock;
use crate::shared::SharedDesktop;

/// How many requests each session can have at the same time. Viewers have at most two transfers, and look at a folder
/// meanwhile. On Windows, each request is a process.
const AT_ONCE: usize = 16;

/// The keys of the open sessions.
pub(crate) struct Files {
    keys: Mutex<Vec<Access>>,
    requests: Limit<u64>,
}

impl Default for Files {
    fn default() -> Self {
        Self { keys: Mutex::default(), requests: Limit::new(AT_ONCE) }
    }
}

struct Access {
    key: Secret,
    /// The number of the session.
    number: u64,
    ended: watch::Receiver<()>,
    /// Counts the connections for sound. Only the newest one gets any.
    sound: Arc<watch::Sender<u64>>,
}

/// An open session, for the other connections that belong to it.
pub(crate) struct Opened {
    pub number: u64,
    /// Changes when the session ends.
    pub ended: watch::Receiver<()>,
    pub sound: Arc<watch::Sender<u64>>,
}

/// Allows access with this key until dropped, which also stops what is still being sent.
pub(crate) struct Allowed<'a> {
    files: &'a Files,
    key: Secret,
    _ended: watch::Sender<()>,
}

impl Files {
    /// For the session with this number.
    pub fn allow(&self, number: u64) -> (Secret, Allowed<'_>) {
        let key = Secret::generate();
        let (ended_tx, ended) = watch::channel(());
        let sound = Arc::default();
        lock(&self.keys).push(Access { key: key.clone(), number, ended, sound });
        (key.clone(), Allowed { files: self, key, _ended: ended_tx })
    }

    /// The session that this key belongs to. `None` if there is none.
    pub fn session(&self, key: &Secret) -> Option<Opened> {
        let all = lock(&self.keys);
        let Access { number, ended, sound, .. } = all.iter().find(|access| access.key == *key)?;
        Some(Opened { number: *number, ended: ended.clone(), sound: sound.clone() })
    }

    pub async fn serve(
        &self,
        key: &Secret,
        request: FileRequest,
        mut input: OwnedReadHalf,
        mut output: OwnedWriteHalf,
        place: Place<IpAddr>,
        desktop: &SharedDesktop,
    ) {
        let Some(Opened { number, mut ended, .. }) = self.session(key) else {
            return cleandesk_files::refuse(&anyhow!("the session is over"), &mut input, &mut output).await;
        };
        // Only now, because anyone can get that far with a wrong key.
        drop(place);
        let Some(_request) = self.requests.admit(number) else {
            let reason = anyhow!("you have too many requests for files at once; wait until some are done");
            return cleandesk_files::refuse(&reason, &mut input, &mut output).await;
        };
        // Only at the start. What is on its way goes on if somebody else gets control.
        if let FileRequest::Upload { .. } = request
            && let Err(reason) = desktop.may(number, Right::SendFiles)
        {
            return cleandesk_files::refuse(&anyhow!(reason), &mut input, &mut output).await;
        }
        match &request {
            FileRequest::List { .. } => {}
            FileRequest::Download { path } => info!("sending {path}"),
            FileRequest::Upload { folder } => info!("receiving files in {folder}"),
        }
        #[cfg(windows)]
        if let Some(result) = helper::serve(&request, &mut input, &mut output, &mut ended).await {
            if let Err(e) = result {
                cleandesk_files::refuse(&e, &mut input, &mut output).await;
            }
            return;
        }
        tokio::select! {
            () = cleandesk_files::serve(request, &mut input, &mut output) => {}
            _ = ended.changed() => {}
        }
    }
}

impl Drop for Allowed<'_> {
    fn drop(&mut self) {
        lock(&self.files.keys).retain(|access| access.key != self.key);
    }
}

/// The agent runs as SYSTEM, which may touch everything and owns what it creates. So a process that runs
/// as the signed-in user handles the files. There is one for each request.
#[cfg(windows)]
pub mod helper {
    use std::time::Duration;

    use anyhow::{Context, Result, anyhow, bail};
    use cleandesk_proto::{CONTROL_LIMIT, FileRequest, read_msg, write_msg};
    use tokio::fs::File;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, copy};
    use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
    use tokio::sync::watch;

    use crate::service::{Process, UserToken};

    /// Longer than a sleeping disk or a busy network drive needs.
    const STALLED: Duration = Duration::from_secs(60);

    type Helper = (Process, File, File);

    /// `None` if this process already belongs to the user and needs no help.
    pub async fn serve(
        request: &FileRequest,
        input: &mut OwnedReadHalf,
        output: &mut OwnedWriteHalf,
        ended: &mut watch::Receiver<()>,
    ) -> Option<Result<()>> {
        // Windows can take a while for it. If the session ends meanwhile, `relay` notices that.
        let started = tokio::task::spawn_blocking(start).await;
        Some(match started.unwrap_or_else(|e| Some(Err(e.into())))? {
            Ok(helper) => relay(helper, request, input, output, ended).await,
            Err(e) => Err(e),
        })
    }

    fn start() -> Option<Result<Helper>> {
        let token = match UserToken::signed_in() {
            UserToken::NotAllowed => return None,
            UserToken::Nobody => return Some(Err(anyhow!("nobody is signed in at the computer"))),
            UserToken::Token(token) => token,
        };
        let command = std::env::current_exe().map(|path| format!("\"{}\" files", path.display()));
        let helper = command.and_then(|command| Process::start_as_user(&token, &command));
        Some(helper.context("could not start the helper for files"))
    }

    async fn relay(
        (_process, mut to_helper, mut from_helper): Helper,
        request: &FileRequest,
        input: &mut OwnedReadHalf,
        output: &mut OwnedWriteHalf,
        ended: &mut watch::Receiver<()>,
    ) -> Result<()> {
        write_msg(&mut to_helper, request).await?;
        let answers = async {
            let _ = copy(&mut from_helper, output).await;
        };
        tokio::pin!(answers);
        let result = tokio::select! {
            () = &mut answers => return Ok(()),
            result = forward(input, &mut to_helper) => result,
            _ = ended.changed() => Ok(()),
        };
        // Closing its input tells the helper that this is over, and it gets some time to delete a file that is
        // not complete. Not more, because it may be stuck on a drive that does not respond. Then it does not
        // read its input either, and even closing that would wait.
        let finish = async {
            let _ = to_helper.shutdown().await;
            drop(to_helper);
            answers.await;
        };
        let _ = tokio::time::timeout(Duration::from_secs(5), finish).await;
        result
    }

    /// Passes on what the viewer sends until it closes the connection. Gives up on a helper that takes nothing
    /// any more, because until it does, there is no way to notice that the viewer has cancelled.
    async fn forward(input: &mut OwnedReadHalf, to_helper: &mut File) -> Result<()> {
        let mut data = vec![0; 64 * 1024];
        loop {
            let length = input.read(&mut data).await.unwrap_or(0);
            if length == 0 {
                return Ok(());
            }
            let write = async {
                to_helper.write_all(&data[..length]).await?;
                to_helper.flush().await
            };
            match tokio::time::timeout(STALLED, write).await {
                Ok(Ok(())) => {}
                // The helper is gone. If it had something to say, it has already done so.
                Ok(Err(_)) => return Ok(()),
                Err(_) => bail!("the drive does not respond"),
            }
        }
    }

    /// The helper process. Talks to the agent over its standard input and output.
    pub async fn run() -> Result<()> {
        let (mut input, mut output) = (tokio::io::stdin(), tokio::io::stdout());
        let request = read_msg(&mut input, CONTROL_LIMIT).await?;
        cleandesk_files::serve(request, &mut input, &mut output).await;
        // Reading standard input cannot be interrupted, and would keep the process alive.
        std::process::exit(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_only_takes_its_own_key_with_it() {
        let files = Files::default();
        let (anna, allowed) = files.allow(1);
        let (ben, _allowed) = files.allow(2);
        let (annas, bens) = (files.session(&anna).unwrap().ended, files.session(&ben).unwrap().ended);
        drop(allowed);
        assert!(files.session(&anna).is_none() && annas.has_changed().is_err());
        assert!(files.session(&ben).is_some() && bens.has_changed().is_ok());
        // Whoever has many requests only uses up their own.
        let all: Vec<_> = (0..100).map_while(|_| files.requests.admit(1)).collect();
        assert!(all.len() == AT_ONCE && files.requests.admit(2).is_some());
    }
}
