use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Context, Result};
use serde::{Serialize, de::DeserializeOwned};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::mpsc;

use crate::{PEER_TIMEOUT, PING_INTERVAL, read_msg, write_msg};

/// Unfinished logins allowed from one address.
const MAX_HANDSHAKES: usize = 8;

/// This computer's Tailscale address, or `None` if Tailscale is not up.
///
/// The address range alone proves nothing: internet providers and hotels use it too.
pub fn tailnet_ip() -> Option<IpAddr> {
    let interfaces = if_addrs::get_if_addrs().ok()?;
    interfaces
        .iter()
        .filter(|interface| is_tailscale_interface(&interface.name))
        .map(|interface| interface.ip())
        .filter(|ip| is_tailnet(*ip))
        .min_by_key(IpAddr::is_ipv6)
}

fn is_tailscale_interface(name: &str) -> bool {
    if cfg!(target_os = "macos") {
        // macOS does not let programs name their tunnels.
        name.starts_with("utun")
    } else {
        name.to_lowercase().starts_with("tailscale")
    }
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

/// Limits how many connections one address can hold open without having logged in, so that it cannot
/// use up the sockets that others need.
#[derive(Clone, Default)]
pub struct Handshakes(Arc<Mutex<HashMap<IpAddr, usize>>>);

impl Handshakes {
    /// `None` if this address has too many already. Drop the result once the peer has logged in.
    pub fn admit(&self, ip: IpAddr) -> Option<Handshake> {
        let mut pending = self.lock();
        let count = pending.entry(ip).or_default();
        if *count >= MAX_HANDSHAKES {
            return None;
        }
        *count += 1;
        Some(Handshake { all: self.clone(), ip })
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<IpAddr, usize>> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

pub struct Handshake {
    all: Handshakes,
    ip: IpAddr,
}

impl Drop for Handshake {
    fn drop(&mut self) {
        let mut pending = self.all.lock();
        if let Some(count) = pending.get_mut(&self.ip) {
            *count -= 1;
            if *count == 0 {
                pending.remove(&self.ip);
            }
        }
    }
}

/// Sends everything from `queue`, plus regular pings so the peer knows we are alive. Closes the
/// connection when all senders are gone, a write fails or the peer stops accepting data.
pub fn spawn_writer<T: Serialize + Send + Sync + 'static>(
    mut stream: OwnedWriteHalf,
    mut queue: mpsc::Receiver<T>,
    ping: T,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(PING_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let queued = tokio::select! {
                msg = queue.recv() => match msg {
                    Some(msg) => Some(msg),
                    None => break,
                },
                _ = interval.tick() => None,
            };
            let write = write_msg(&mut stream, queued.as_ref().unwrap_or(&ping));
            if !matches!(tokio::time::timeout(PEER_TIMEOUT, write).await, Ok(Ok(()))) {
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
    fn handshakes_are_limited_per_address() {
        let (all, ip) = (Handshakes::default(), "100.64.0.1".parse().unwrap());
        let mut pending: Vec<_> = (0..MAX_HANDSHAKES).map(|_| all.admit(ip).unwrap()).collect();
        assert!(all.admit(ip).is_none());
        assert!(all.admit("100.64.0.2".parse().unwrap()).is_some());
        pending.pop();
        assert!(all.admit(ip).is_some());
        drop(pending);
        assert!(all.lock().is_empty());
    }

    #[test]
    fn default_port() {
        assert_eq!(server_address(" box "), "box:7420");
        assert_eq!(server_address("box:9000"), "box:9000");
    }
}
