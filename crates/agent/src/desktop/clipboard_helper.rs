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
    loop {
        match serve(&mut backend).await {
            Ok(()) => return,
            // Expected while nobody is signed in, and when the user signs out.
            Err(e) => warn!("the clipboard is not shared for now: {e:#}"),
        }
        let retry = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(retry);
        loop {
            tokio::select! {
                () = &mut retry => break,
                text = backend.set.recv() => if text.is_none() { return },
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
async fn serve(backend: &mut ClipboardBackend) -> Result<()> {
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
    write_msg(&mut to_helper, &ToHelper::Watch(watch)).await?;
    loop {
        tokio::select! {
            text = backend.set.recv() => match text {
                Some(text) => write_msg(&mut to_helper, &ToHelper::Set(text)).await?,
                None => return Ok(()),
            },
            changed = backend.watch.changed() => {
                if changed.is_err() {
                    return Ok(());
                }
                let watch = *backend.watch.borrow_and_update();
                write_msg(&mut to_helper, &ToHelper::Watch(watch)).await?;
            }
            text = copied.recv() => {
                let text = text.context("the clipboard helper stopped")?;
                if backend.copied.send(text).await.is_err() {
                    return Ok(());
                }
            }
        }
    }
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
