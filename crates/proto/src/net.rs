use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

use anyhow::{Context, Result};
use serde::{Serialize, de::DeserializeOwned};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::mpsc;

use crate::{PEER_TIMEOUT, PING_INTERVAL, read_msg, write_msg};

/// This computer's Tailscale address, or `None` if Tailscale is not up.
///
/// Works by asking the OS which source address it would use to reach Tailscale's own service
/// address. Nothing is sent.
pub fn tailnet_ip() -> Option<IpAddr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(100, 100, 100, 100), 53)).ok()?;
    let ip = socket.local_addr().ok()?.ip();
    is_tailnet(ip).then_some(ip)
}

/// Whether traffic to this address stays on the tailnet or on this computer.
pub fn is_private(ip: IpAddr) -> bool {
    ip.is_loopback() || is_tailnet(ip)
}

fn is_tailnet(ip: IpAddr) -> bool {
    match ip {
        // 100.64.0.0/10
        IpAddr::V4(ip) => ip.octets()[0] == 100 && ip.octets()[1] & 0xc0 == 64,
        // fd7a:115c:a1e0::/48
        IpAddr::V6(ip) => ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

/// The address to listen on: the one given, or this computer's Tailscale address.
pub fn listen_address(bind: Option<IpAddr>, port: u16) -> Result<SocketAddr> {
    let ip = bind.or_else(tailnet_ip).context(
        "Tailscale does not seem to be running. Start it, or pass --bind with an address to listen on",
    )?;
    Ok(SocketAddr::new(ip, port))
}

/// Adds the default server port to `host` if it has none.
pub fn server_address(host: &str) -> String {
    let host = host.trim();
    if host.rsplit_once(':').is_some_and(|(_, port)| port.parse::<u16>().is_ok()) {
        host.to_owned()
    } else {
        format!("{host}:{}", crate::SERVER_PORT)
    }
}

pub async fn connect(address: &str) -> Result<TcpStream> {
    let timeout = std::time::Duration::from_secs(8);
    let stream = tokio::time::timeout(timeout, TcpStream::connect(address))
        .await
        .with_context(|| format!("no answer from {address}"))?
        .with_context(|| format!("could not connect to {address}"))?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

/// Sends everything from `queue`, plus regular pings so the peer knows we are alive. Closes the
/// connection when all senders are gone or a write fails.
pub fn spawn_writer<T: Serialize + Send + Sync + 'static>(
    mut stream: OwnedWriteHalf,
    mut queue: mpsc::Receiver<T>,
    ping: T,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(PING_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let result = tokio::select! {
                msg = queue.recv() => match msg {
                    Some(msg) => write_msg(&mut stream, &msg).await,
                    None => break,
                },
                _ = interval.tick() => write_msg(&mut stream, &ping).await,
            };
            if result.is_err() {
                break;
            }
        }
    });
}

/// Reads the next message, failing if the peer has gone silent. Like [`read_msg`], not cancel safe.
pub async fn read_live<T: DeserializeOwned>(stream: &mut OwnedReadHalf, limit: usize) -> Result<T> {
    tokio::time::timeout(PEER_TIMEOUT, read_msg(stream, limit))
        .await
        .context("the other side stopped responding")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_ranges() {
        for ip in ["100.64.0.1", "100.127.255.254", "127.0.0.1", "::1", "fd7a:115c:a1e0::5"] {
            assert!(is_private(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["100.63.0.1", "100.128.0.1", "10.0.0.1", "0.0.0.0", "8.8.8.8", "::"] {
            assert!(!is_private(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn default_port() {
        assert_eq!(server_address(" box "), "box:7420");
        assert_eq!(server_address("box:9000"), "box:9000");
    }
}
