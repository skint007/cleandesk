//! Reads and sets the clipboard from a process that runs as the signed-in user.
//!
//! The agent runs as SYSTEM. Windows lets SYSTEM read copied text, but hides that a password manager
//! marked it as secret, so the agent must not read the clipboard itself.

use std::cell::Cell;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use cleandesk_proto::{SESSION_LIMIT, read_msg, write_msg};
use serde::{Deserialize, Serialize};
use tokio::fs::File;
use tokio::sync::mpsc;
use tracing::warn;

use super::clipboard::Period;
use super::{Clipboard, ClipboardBackend, polled_clipboard};
use crate::service::{Process, UserToken};

#[derive(Serialize, Deserialize)]
enum ToHelper {
    /// `None` if the clipboard is not shared.
    Share(Option<Period>),
    Set(String),
}

pub(crate) fn start(backend: ClipboardBackend) {
    tokio::spawn(relay(backend));
}

/// Keeps a helper running until the session drops its side.
async fn relay(backend: ClipboardBackend) {
    loop {
        // Windows can take a while for it.
        let started = tokio::task::spawn_blocking(start_helper).await;
        let result = match started.unwrap_or_else(|e| Err(e.into())) {
            Ok(Some(helper)) => serve(helper, &backend).await,
            // This process already belongs to the user.
            Ok(None) => return polled_clipboard::start(backend),
            Err(e) => Err(e),
        };
        match result {
            Ok(()) => return,
            // Expected while nobody is signed in, and when the user signs out. Text from the viewer waits for the
            // next helper, for example because the viewer is still signing in.
            Err(e) => warn!("the clipboard is not shared for now: {e:#}"),
        }
        if tokio::time::timeout(Duration::from_secs(2), backend.over()).await.is_ok() {
            return;
        }
    }
}

type Helper = (Process, File, File);

/// `None` if we are not SYSTEM, and need no help.
fn start_helper() -> Result<Option<Helper>> {
    let token = match UserToken::signed_in() {
        UserToken::NotAllowed => return Ok(None),
        UserToken::Nobody => bail!("nobody is signed in"),
        UserToken::Token(token) => token,
    };
    let command = format!("\"{}\" clipboard", std::env::current_exe()?.display());
    Process::start_as_user(&token, &command).context("starting the clipboard helper").map(Some)
}

/// Returns `Ok` when the session is over, and an error when the helper is.
async fn serve((_process, mut to_helper, mut from_helper): Helper, backend: &ClipboardBackend) -> Result<()> {
    let (copied_tx, mut copied) = mpsc::channel(1);
    tokio::spawn(async move {
        // Ends when the helper does, which is when `_process` is dropped at the latest.
        while let Ok(copied) = read_msg::<(Period, String)>(&mut from_helper, SESSION_LIMIT).await {
            if copied_tx.send(copied).await.is_err() {
                return;
            }
        }
    });
    // What the helper knows.
    let mut period = None;
    loop {
        tokio::select! {
            biased;
            // First, because the helper only takes text while it shares.
            changed = backend.period_after(period) => {
                let Some(new) = changed else { return Ok(()) };
                period = new;
                tell(&mut to_helper, ToHelper::Share(period)).await?;
            }
            text = backend.received() => match text {
                Some(text) => tell(&mut to_helper, ToHelper::Set(text)).await?,
                None => return Ok(()),
            },
            copied = copied.recv() => {
                // It says when it was copied, because it can have waited on the way.
                let (period, text) = copied.context("the clipboard helper stopped")?;
                backend.copied(period, text);
            }
        }
    }
}

/// Does not wait for a helper that hangs. The error makes the caller replace it.
async fn tell(helper: &mut File, msg: ToHelper) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), write_msg(helper, &msg))
        .await
        .context("the clipboard helper does not respond")?
}

/// The helper process. Talks to the agent over its standard input and output.
pub async fn run() -> Result<()> {
    let (clipboard, backend) = Clipboard::new();
    polled_clipboard::start(backend);
    // The period of the agent that we are in.
    let current = Cell::new(None);
    let send = async {
        let mut output = tokio::io::stdout();
        loop {
            let text = clipboard.copied().await;
            if let Some(period) = current.get() {
                write_msg(&mut output, &(period, text)).await?;
            }
        }
    };
    let receive = async {
        let mut input = tokio::io::stdin();
        loop {
            // Fails when the agent is gone, which ends this process.
            match read_msg(&mut input, SESSION_LIMIT).await? {
                ToHelper::Share(period) => {
                    // Off in any case, because there was a break between two periods.
                    clipboard.share(false);
                    clipboard.share(period.is_some());
                    current.set(period);
                }
                ToHelper::Set(text) => clipboard.set(text),
            }
        }
    };
    tokio::select! {
        result = send => result,
        result = receive => result,
    }
}
