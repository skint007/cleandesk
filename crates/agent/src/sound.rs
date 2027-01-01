//! Sends what the computer plays to the viewers of open sessions, while they want to hear it.

use std::net::IpAddr;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use anyhow::{Error, Result, anyhow, bail};
use cleandesk_audio::{Kind, MAX_IN_FLIGHT, Outgoing, Sample, Send};
use cleandesk_proto::net::{Halves, Place, read_live, spawn_writer};
use cleandesk_proto::{NO_SOUND_IN_CALL, SOUND_LIMIT, Secret, SoundMsg, shortened, write_msg};
use tokio::net::tcp::OwnedReadHalf;
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use tokio::time::sleep;

use crate::desktop::Backend;
use crate::files::Opened;
use crate::{Agent, lock};

/// If there is nothing to hear for this long, nothing is playing.
const PAUSE: Duration = Duration::from_millis(200);
/// How many pieces can wait for one who listens. They only wait if this computer is very busy.
const WAITING: usize = 16;

/// Captures what the computer plays once for all who listen, and only while somebody does.
#[derive(Default)]
pub(crate) struct Sounds(Mutex<Weak<Capture>>);

/// Stays for as long as somebody listens.
struct Capture {
    /// The task has the other one. Once that is gone, there are no more pieces.
    pieces: broadcast::WeakSender<Piece>,
    task: AbortHandle,
}

/// Or the reason why there are no more.
type Piece = Result<Arc<Vec<Sample>>, String>;

impl Drop for Capture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Sounds {
    fn listen(&self, backend: &Backend) -> Result<(Arc<Capture>, broadcast::Receiver<Piece>)> {
        let mut shared = lock(&self.0);
        if let Some(capture) = shared.upgrade()
            && let Some(pieces) = capture.pieces.upgrade()
        {
            return Ok((capture, pieces.subscribe()));
        }
        let mut sound = backend.listen()?;
        let (sender, pieces) = broadcast::channel(WAITING);
        let weak = sender.downgrade();
        let task = tokio::spawn(async move {
            loop {
                let piece = sound.next().await.map(Arc::new).map_err(|e| format!("{e:#}"));
                let is_over = piece.is_err();
                let _ = sender.send(piece);
                if is_over {
                    return;
                }
            }
        });
        let capture = Arc::new(Capture { pieces: weak, task: task.abort_handle() });
        *shared = Arc::downgrade(&capture);
        Ok((capture, pieces))
    }
}

/// `key` is the one of the open session.
pub(crate) async fn serve(
    agent: &Agent,
    key: &Secret,
    (reader, mut writer): Halves,
    place: Place<IpAddr>,
) -> Result<()> {
    let Some(Opened { mut ended, sound, .. }) = agent.files.session(key) else {
        return write_msg(&mut writer, &SoundMsg::Failed("the session is over".into())).await;
    };
    // Only now, because anyone can get that far with a wrong key.
    drop(place);
    let mut call = agent.lines.is_on.subscribe();
    let mut newest = sound.subscribe();
    let mut number = 0;
    sound.send_modify(|newest| {
        *newest += 1;
        number = *newest;
    });

    // Enough for all that can be unconfirmed, with a pause after each, and for the reason at the end.
    let (tx, queue) = mpsc::channel(2 * MAX_IN_FLIGHT + 2);
    spawn_writer(writer, queue, SoundMsg::Ping);
    let result = tokio::select! {
        biased;
        _ = ended.changed() => Ok(()),
        _ = newest.wait_for(|newest| *newest != number) => Ok(()),
        // What the computer plays includes the voice of whoever talks then. So this is for everybody.
        _ = call.wait_for(|is_on| *is_on) => {
            Err(anyhow!(NO_SOUND_IN_CALL))
        }
        result = send(agent, reader, &tx) => result,
    };
    if let Err(e) = result {
        let _ = tx.try_send(SoundMsg::Failed(shortened(format!("{e:#}"))));
    }
    Ok(())
}

/// Until the viewer has heard enough. How much fits through the connection is different for each of them.
async fn send(agent: &Agent, reader: OwnedReadHalf, tx: &mpsc::Sender<SoundMsg>) -> Result<()> {
    let mut confirmed = confirmations(reader);
    let mut outgoing = Outgoing::new(Kind::Music)?;
    let (_capture, mut pieces) = agent.sounds.listen(&agent.backend)?;
    loop {
        // It has room for everything, unless the viewer is gone.
        let send = |send| {
            _ = tx.try_send(match send {
                Send::Packet(packet) => SoundMsg::Packet(packet),
                Send::Quiet => SoundMsg::Quiet,
            });
        };
        tokio::select! {
            piece = pieces.recv() => match piece {
                Ok(piece) => outgoing.add(&piece.map_err(Error::msg)?, send)?,
                // This computer is very busy. What is left out is over by now.
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => bail!("capturing sound stopped"),
            },
            () = sleep(PAUSE), if !outgoing.is_paused() => outgoing.pause(send)?,
            packet = confirmed.recv() => match packet {
                Some(()) => outgoing.confirmed(),
                None => return Ok(()),
            },
            () = tx.closed() => return Ok(()),
        }
    }
}

/// Gets something for each packet that has arrived, until the viewer closes the connection.
fn confirmations(mut reader: OwnedReadHalf) -> mpsc::Receiver<()> {
    let (tx, confirmed) = mpsc::channel(MAX_IN_FLIGHT);
    tokio::spawn(async move {
        while let Ok(msg) = read_live(&mut reader, SOUND_LIMIT).await {
            if tx.is_closed() || (matches!(msg, SoundMsg::Ack) && tx.send(()).await.is_err()) {
                break;
            }
        }
    });
    confirmed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{Answer, OwnKeyboard, OwnPhone};

    #[tokio::test]
    async fn it_is_captured_once_for_all_and_only_while_somebody_listens() {
        let (input, tray) = (mpsc::unbounded_channel().0, mpsc::unbounded_channel().0);
        let (keyboard, phone) = <(OwnKeyboard, OwnPhone)>::default();
        let backend = Backend::TestPattern { people: 2, answer: Answer::No, input, tray, keyboard, phone };
        let sounds = Sounds::default();
        let hears = async |pieces: &mut broadcast::Receiver<Piece>| {
            let piece = async {
                loop {
                    match pieces.recv().await {
                        Err(RecvError::Lagged(_)) => {}
                        other => break other,
                    }
                }
            };
            tokio::time::timeout(Duration::from_secs(20), piece).await.unwrap()
        };
        let (anna, mut annas) = sounds.listen(&backend).unwrap();
        assert!(hears(&mut annas).await.unwrap().is_ok());
        let (ben, mut bens) = sounds.listen(&backend).unwrap();
        assert!(Arc::ptr_eq(&anna, &ben));
        assert!(hears(&mut bens).await.unwrap().is_ok());
        // One stops, and the other goes on.
        drop((anna, annas));
        for _ in 0..20 {
            assert!(hears(&mut bens).await.unwrap().is_ok());
        }
        let task = ben.task.clone();
        drop(ben);
        while hears(&mut bens).await.is_ok() {}
        assert!(task.is_finished());
        // And again.
        let (_cleo, mut cleos) = sounds.listen(&backend).unwrap();
        assert!(hears(&mut cleos).await.unwrap().is_ok());
    }
}
