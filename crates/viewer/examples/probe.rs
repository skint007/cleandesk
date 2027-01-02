//! Connects without a window, for testing agents, and saves one picture as a PPM file. With X and Y
//! (fractions of the screen, such as 0.5 0.25) it also types a line and clicks there.
//!
//!     cargo run --example probe -- SERVER TOKEN COMPUTER OUT.ppm [X Y]

use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use cleandesk_proto::{InputEvent, MouseButton, Secret, ServerToViewer, ViewerToServer, keys};
use cleandesk_viewer::Settings;
use cleandesk_viewer::directory::{Directory, Event};
use cleandesk_viewer::session::{Phase, Session};

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [server, token, name, out, position @ ..] = args.as_slice() else {
        bail!("usage: probe SERVER TOKEN COMPUTER OUT.ppm [X Y]");
    };
    let fraction = |arg: &str| -> Result<u16> { Ok((arg.parse::<f64>()? * 65535.0).round() as u16) };
    let target = match position {
        [] => None,
        [x, y] => Some(InputEvent::PointerMove { x: fraction(x)?, y: fraction(y)? }),
        _ => bail!("give both X and Y, or neither"),
    };
    let settings = Settings::new(server.clone(), Secret::from(token.clone()));
    let mut directory = Directory::connect(settings, Arc::new(|| {}));
    let mut asked = false;
    let session = loop {
        match directory.events.recv().await.context("directory stopped")? {
            Event::Message(ServerToViewer::Directory(devices)) => {
                let device = devices.into_iter().find(|d| d.name == *name && d.online);
                if let Some(device) = device.filter(|_| !asked) {
                    asked = true;
                    directory.send(ViewerToServer::Connect { device: device.id });
                }
            }
            Event::Message(ServerToViewer::ConnectReady { address, ticket, .. }) => {
                break Session::open(address, ticket, String::new(), Arc::new(|| {}));
            }
            Event::Message(ServerToViewer::ConnectFailed { reason, .. }) => bail!(reason),
            Event::Refused(reason) | Event::Disconnected(reason) => bail!(reason),
            _ => {}
        }
    };

    let mut phase = Phase::Connecting;
    while session.frames() == 0 {
        if session.phase() != phase {
            phase = session.phase();
            println!("{phase:?}");
        }
        if let Phase::Ended(reason) = &phase {
            bail!("{reason}");
        }
        if let Phase::OtherVersion(mismatch) = phase {
            bail!(mismatch);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let send = |event| session.input().send(event).context("session ended");
    let click = || {
        send(InputEvent::PointerButton { button: MouseButton::Left, pressed: true })?;
        send(InputEvent::PointerButton { button: MouseButton::Left, pressed: false })
    };
    let (started, before) = (Instant::now(), session.frames());
    if let Some(target) = target {
        send(InputEvent::PointerMove { x: 32768, y: 32768 })?;
        click()?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        for code in [keys::H, keys::E, keys::L, keys::L, keys::O, keys::ENTER] {
            for pressed in [true, false] {
                send(InputEvent::Key { code, pressed })?;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        send(target)?;
        click()?;
    }
    let mut picture = None;
    while started.elapsed() < Duration::from_secs(3) {
        picture = session.take_picture().or(picture);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    println!("{} frames in 3s", session.frames() - before);

    let picture = picture.context("no picture")?;
    let mut file = std::io::BufWriter::new(std::fs::File::create(out)?);
    let [width, height] = picture.image.resolution();
    writeln!(file, "P6 {width} {height} 255")?;
    for pixel in picture.image.as_raw().chunks(4) {
        file.write_all(&pixel[..3])?;
    }
    println!("{width}x{height} saved to {out}");
    Ok(())
}
