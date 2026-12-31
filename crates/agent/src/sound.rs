//! Sends what the computer plays to the viewer of an open session, while they want to hear it.

use std::net::IpAddr;
use std::time::Duration;

use anyhow::{Result, anyhow};
use cleandesk_audio::{Kind, MAX_IN_FLIGHT, Outgoing, Send};
use cleandesk_proto::net::{Halves, Place, read_live, spawn_writer};
use cleandesk_proto::{SOUND_LIMIT, Secret, SoundMsg, shortened, write_msg};
use tokio::net::tcp::OwnedReadHalf;
use tokio::sync::{Mutex, mpsc, watch};
use tokio::time::sleep;

use crate::Agent;
use crate::desktop::Backend;

/// If there is nothing to hear for this long, nothing is playing.
const PAUSE: Duration = Duration::from_millis(200);

/// Only one connection at a time gets sound: the newest.
#[derive(Default)]
pub(crate) struct Turns {
    newest: watch::Sender<u64>,
    current: Mutex<()>,
}

/// `key` is the one of the open session.
pub(crate) async fn serve(
    agent: &Agent,
    key: &Secret,
    (reader, mut writer): Halves,
    place: Place<IpAddr>,
) -> Result<()> {
    let Some(mut ended) = agent.files.session(key) else {
        return write_msg(&mut writer, &SoundMsg::Failed("the session is over".into())).await;
    };
    // Only now, because anyone can get that far with a wrong key.
    drop(place);
    let mut call = agent.lines.is_on.subscribe();
    let mut newest = agent.sound.newest.subscribe();
    let mut number = 0;
    agent.sound.newest.send_modify(|newest| {
        *newest += 1;
        number = *newest;
    });

    // Enough for all that can be unconfirmed, with a pause after each, and for the reason at the end.
    let (tx, queue) = mpsc::channel(2 * MAX_IN_FLIGHT + 2);
    spawn_writer(writer, queue, SoundMsg::Ping);
    let work = async {
        let _turn = agent.sound.current.lock().await;
        send(&agent.backend, reader, &tx).await
    };
    let result = tokio::select! {
        biased;
        _ = ended.changed() => Ok(()),
        _ = newest.wait_for(|newest| *newest != number) => Ok(()),
        // What the computer plays includes the voice of the viewer then.
        _ = call.wait_for(|is_on| *is_on) => {
            Err(anyhow!("it is off during a call, because you would hear yourself"))
        }
        result = work => result,
    };
    if let Err(e) = result {
        let _ = tx.try_send(SoundMsg::Failed(shortened(format!("{e:#}"))));
    }
    Ok(())
}

/// Until the viewer has heard enough.
async fn send(backend: &Backend, reader: OwnedReadHalf, tx: &mpsc::Sender<SoundMsg>) -> Result<()> {
    let mut confirmed = confirmations(reader);
    let mut outgoing = Outgoing::new(Kind::Music)?;
    let mut sound = backend.listen()?;
    loop {
        // It has room for everything, unless the viewer is gone.
        let send = |send| {
            _ = tx.try_send(match send {
                Send::Packet(packet) => SoundMsg::Packet(packet),
                Send::Quiet => SoundMsg::Quiet,
            });
        };
        tokio::select! {
            piece = sound.next() => outgoing.add(&piece?, send)?,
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
