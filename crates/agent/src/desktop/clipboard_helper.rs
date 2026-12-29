//! Reads and sets the clipboard from a process that runs as the signed-in user.
//!
//! The agent runs as SYSTEM. Windows lets SYSTEM read copied text, but hides that a password manager
//! marked it as secret, so the agent must not read the clipboard itself.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use cleandesk_proto::{SESSION_LIMIT, read_msg, write_msg};
use serde::{Deserialize, Serialize};
use tokio::fs::File;
use tokio::sync::mpsc;
use tracing::warn;

use super::{Clipboard, ClipboardBackend, polled_clipboard};
use crate::service::{Process, UserToken};

#[derive(Serialize, Deserialize)]
enum ToHelper {
    Watch(bool),
    Set(String),
}

pub(crate) fn start(backend: ClipboardBackend) {
    match UserToken::signed_in() {
        // Not SYSTEM, so this process already belongs to the user.
        UserToken::NotAllowed => polled_clipboard::start(backend),
        _ => _ = tokio::spawn(relay(backend)),
    }
}

/// Keeps a helper running until the session drops its side.
async fn relay(mut backend: ClipboardBackend) {
    // Text that no helper has taken yet, for example because the viewer is still signing in.
    let mut waiting = None;
    loop {
        match serve(&mut backend, &mut waiting).await {
            Ok(()) => return,
            // Expected while nobody is signed in, and when the user signs out.
            Err(e) => warn!("the clipboard is not shared for now: {e:#}"),
        }
        let retry = tokio::time::sleep(Duration::from_secs(2));
        tokio::pin!(retry);
        loop {
            tokio::select! {
                () = &mut retry => break,
                text = backend.set.recv() => match text {
                    Some(text) => waiting = Some(text),
                    None => return,
                },
                Ok(()) = backend.watch.changed() => {
                    if !*backend.watch.borrow() {
                        waiting = None;
                    }
                }
            }
        }
    }
}

fn start_helper() -> Result<(Process, File, File)> {
    let UserToken::Token(token) = UserToken::signed_in() else { bail!("nobody is signed in") };
    let command = format!("\"{}\" clipboard", std::env::current_exe()?.display());
    Process::start_as_user(&token, &command).context("starting the clipboard helper")
}

/// Returns `Ok` when the session is over, and an error when the helper is.
async fn serve(backend: &mut ClipboardBackend, waiting: &mut Option<String>) -> Result<()> {
    let (_process, mut to_helper, mut from_helper) = start_helper()?;

    let (copied_tx, mut copied) = mpsc::channel(1);
    tokio::spawn(async move {
        // Ends when the helper does, which is when `_process` is dropped at the latest.
        while let Ok(text) = read_msg::<String>(&mut from_helper, SESSION_LIMIT).await {
            if copied_tx.send(text).await.is_err() {
                return;
            }
        }
    });
    let watch = *backend.watch.borrow_and_update();
    tell(&mut to_helper, ToHelper::Watch(watch)).await?;
    // Sharing may have been turned off since this text arrived.
    if let Some(text) = waiting.take().filter(|_| watch) {
        tell(&mut to_helper, ToHelper::Set(text)).await?;
    }
    loop {
        tokio::select! {
            biased;
            // First, because it decides what happens to text that arrives together with it.
            changed = backend.watch.changed() => {
                if changed.is_err() {
                    return Ok(());
                }
                let watch = *backend.watch.borrow_and_update();
                tell(&mut to_helper, ToHelper::Watch(watch)).await?;
            }
            text = backend.set.recv() => match text {
                Some(text) => tell(&mut to_helper, ToHelper::Set(text)).await?,
                None => return Ok(()),
            },
            text = copied.recv() => {
                let text = text.context("the clipboard helper stopped")?;
                if backend.copied.send(text).await.is_err() {
                    return Ok(());
                }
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
    let (mut clipboard, backend) = Clipboard::new();
    polled_clipboard::start(backend);
    tokio::spawn(async move {
        let mut output = tokio::io::stdout();
        while let Some(text) = clipboard.copied.recv().await {
            if write_msg(&mut output, &text).await.is_err() {
                return;
            }
        }
    });
    let mut input = tokio::io::stdin();
    loop {
        // Fails when the agent is gone, which ends this process.
        match read_msg(&mut input, SESSION_LIMIT).await? {
            ToHelper::Watch(watch) => _ = clipboard.watch.send_replace(watch),
            ToHelper::Set(text) => _ = clipboard.set.send(text).await,
        }
    }
}
