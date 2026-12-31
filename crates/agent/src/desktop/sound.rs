//! What the computer plays. Each platform has a `capture` for that, in a module that [`super`] selects as
//! `native_sound`.

use anyhow::{Context, Result, anyhow};
use cleandesk_audio::Sample;
use tokio::sync::{mpsc, oneshot};
use tracing::info;

/// How many pieces can wait. They are only waiting if this computer is very busy.
const WAITING: usize = 16;

/// Captures until dropped.
pub struct Sound {
    pieces: mpsc::Receiver<Vec<Sample>>,
    result: oneshot::Receiver<Result<()>>,
}

/// Where a `capture` puts what it hears.
#[derive(Clone)]
pub struct Samples(mpsc::Sender<Vec<Sample>>);

impl Samples {
    /// Never waits. Returns `false` once nobody listens any more, and then capturing has to end.
    pub fn send(&self, piece: Vec<Sample>) -> bool {
        !matches!(self.0.try_send(piece), Err(mpsc::error::TrySendError::Closed(_)))
    }

    /// Whether anybody still listens. Has to be looked at often, because nothing may be captured after that.
    pub fn wanted(&self) -> bool {
        !self.0.is_closed()
    }
}

impl Sound {
    /// Runs `capture` on a thread of its own. It fails with a reason that the viewer is told.
    pub fn start(capture: impl FnOnce(&Samples) -> Result<()> + Send + 'static) -> Result<Self> {
        let (pieces_tx, pieces) = mpsc::channel(WAITING);
        let (result_tx, result) = oneshot::channel();
        std::thread::Builder::new().name("sound".into()).spawn(move || {
            info!("capturing sound");
            let samples = Samples(pieces_tx);
            let result = capture(&samples);
            info!("no longer capturing sound: {result:?}");
            let _ = result_tx.send(result);
        })?;
        Ok(Self { pieces, result })
    }

    /// Waits for the next piece. Safe to cancel. Fails with the reason why there are no more.
    pub async fn next(&mut self) -> Result<Vec<Sample>> {
        tokio::select! {
            biased;
            Some(piece) = self.pieces.recv() => Ok(piece),
            // Not only when there can be no more pieces, because the system may keep a stream for a while.
            result = &mut self.result => {
                result.context("capturing sound stopped")??;
                Err(anyhow!("capturing sound stopped"))
            }
        }
    }
}
