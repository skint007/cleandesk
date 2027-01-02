use std::collections::HashMap;
use std::hash::Hash;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Serialize, de::DeserializeOwned};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::{CONTROL_LIMIT, Hello, PEER_TIMEOUT, PING_INTERVAL, UPDATES_VERSION, read_msg, write_msg};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// How long the other side has for everything up to and including the first message.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Connections allowed from one address that have not shown yet that they may be there.
const MAX_HANDSHAKES: usize = 8;

/// This computer's Tailscale address, or `None` if Tailscale is not up.
///
/// The address range alone proves nothing: internet providers and hotels use it too.
pub fn tailnet_ip() -> Option<IpAddr> {
    let interfaces = if_addrs::get_if_addrs().ok()?;
    let addresses: Vec<_> = interfaces.iter().map(|interface| (&*interface.name, interface.ip())).collect();
    tailscale_address(&addresses, cfg!(target_os = "macos"))
}

/// Whether an `ip:port` belongs to this computer.
pub fn is_this_computer(address: &str) -> bool {
    let Ok(address) = address.parse::<SocketAddr>() else { return false };
    // Every computer has the loopback addresses.
    !address.ip().is_loopback()
        && if_addrs::get_if_addrs()
            .is_ok_and(|interfaces| interfaces.iter().any(|interface| interface.ip() == address.ip()))
}

/// Picks it from the names and addresses of all interfaces.
fn tailscale_address(addresses: &[(&str, IpAddr)], macos: bool) -> Option<IpAddr> {
    let is_tailscale = |name: &str| {
        if macos {
            // macOS does not let programs name their tunnels, and other VPNs use the same IPv4 addresses. Only
            // Tailscale has these IPv6 addresses.
            name.starts_with("utun")
                && addresses.iter().any(|(other, ip)| *other == name && ip.is_ipv6() && is_tailnet(*ip))
        } else {
            name.to_lowercase().starts_with("tailscale")
        }
    };
    addresses
        .iter()
        .filter(|(name, ip)| is_tailnet(*ip) && is_tailscale(name))
        .map(|(_, ip)| *ip)
        .min_by_key(IpAddr::is_ipv6)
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

/// Where others reach a program of this computer that listens there. `None` if Tailscale would have to be up for that.
pub fn reachable(mut address: SocketAddr) -> Option<SocketAddr> {
    if address.ip().is_unspecified() {
        address.set_ip(tailnet_ip()?);
    }
    Some(address)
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

/// The two directions of a connection.
pub type Halves = (OwnedReadHalf, OwnedWriteHalf);

/// The other side speaks another version, so trying again does not help.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VersionMismatch {
    pub ours: u16,
    pub theirs: u16,
}

impl VersionMismatch {
    /// Otherwise it is newer.
    pub fn other_is_older(&self) -> bool {
        self.theirs < self.ours
    }

    fn find(ours: u16, hello: &Hello) -> Option<Self> {
        (hello.version != ours).then_some(Self { ours, theirs: hello.version })
    }
}

impl std::fmt::Display for VersionMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { ours, theirs } = self;
        let age = if self.other_is_older() { "an older" } else { "a newer" };
        write!(f, "the other side has {age} version of CleanDesk (protocol {theirs}, and {ours} here)")
    }
}

impl std::error::Error for VersionMismatch {}

/// Connects to a peer that uses [`listen`], and sends it `first` if it speaks the same version. Fails with
/// [`VersionMismatch`] if it does not.
pub async fn open<T: Serialize>(address: &str, version: u16, first: &T) -> Result<Halves> {
    in_time(HANDSHAKE_TIMEOUT, address, greet(connect(address).await?, version, first)).await
}

/// Like [`open`], and also waits for the answer.
pub async fn ask<T: Serialize, A: DeserializeOwned>(
    address: &str,
    version: u16,
    first: &T,
) -> Result<(A, Halves)> {
    let stream = connect(address).await?;
    let exchange = async {
        let (mut reader, writer) = greet(stream, version, first).await?;
        Ok((read_msg(&mut reader, CONTROL_LIMIT).await?, (reader, writer)))
    };
    in_time(HANDSHAKE_TIMEOUT, address, exchange).await
}

/// Like [`open`], for another connection to a peer whose version is known to be right. Does not wait for it
/// before sending `first`, which is noticeable on a slow link.
pub async fn open_another<T: Serialize>(address: &str, version: u16, first: &T) -> Result<Halves> {
    in_time(HANDSHAKE_TIMEOUT, address, greet_again(connect(address).await?, version, first)).await
}

/// Connects to a server to ask it for updates, whatever version it speaks otherwise. See [`crate::UpdateRequest`].
pub async fn open_updates(address: &str) -> Result<Halves> {
    let stream = connect(address).await?;
    let exchange = async {
        let (mut reader, mut writer) = stream.into_split();
        write_msg(&mut writer, &Hello { version: UPDATES_VERSION }).await?;
        let _: Hello = read_msg(&mut reader, CONTROL_LIMIT).await?;
        Ok((reader, writer))
    };
    in_time(HANDSHAKE_TIMEOUT, address, exchange).await
}

async fn connect(address: &str) -> Result<TcpStream> {
    let stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(address))
        .await
        .with_context(|| format!("no answer from {address}"))?
        .with_context(|| format!("could not connect to {address}"))?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

async fn in_time<T>(limit: Duration, address: &str, exchange: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(limit, exchange).await.with_context(|| format!("no answer from {address}"))?
}

async fn greet<T: Serialize>(stream: TcpStream, version: u16, first: &T) -> Result<Halves> {
    let (mut reader, mut writer) = stream.into_split();
    write_msg(&mut writer, &Hello { version }).await?;
    check_version(&mut reader, version).await?;
    write_msg(&mut writer, first).await?;
    Ok((reader, writer))
}

async fn greet_again<T: Serialize>(stream: TcpStream, version: u16, first: &T) -> Result<Halves> {
    let (mut reader, mut writer) = stream.into_split();
    write_msg(&mut writer, &Hello { version }).await?;
    write_msg(&mut writer, first).await?;
    check_version(&mut reader, version).await?;
    Ok((reader, writer))
}

async fn check_version(reader: &mut OwnedReadHalf, ours: u16) -> Result<()> {
    let hello: Hello = read_msg(reader, CONTROL_LIMIT).await?;
    if let Some(mismatch) = VersionMismatch::find(ours, &hello) {
        bail!(mismatch);
    }
    Ok(())
}

/// Accepts connections until dropped, and calls `handle` with the first message of each one whose peer
/// speaks the same version. Each connection has its own task, which ends the connection when it is done.
///
/// `handle` also gets the connection's place among the few that one address may have. It has to drop that as
/// soon as the peer has shown that it may be there, and not before.
pub async fn listen<T, F>(
    listener: TcpListener,
    version: u16,
    handle: impl Fn(T, Halves, Place<IpAddr>) -> F + Clone + Send + Sync + 'static,
) -> std::convert::Infallible
where
    T: DeserializeOwned + Send,
    F: Future<Output = Result<()>> + Send,
{
    let handle = move |first: First<T>, halves, place| {
        let handle = handle.clone();
        async move {
            match first {
                First::Message(first) => handle(first, halves, place).await,
                First::Updates => bail!("this side has no updates"),
            }
        }
    };
    listen_for_updates_too(listener, version, handle).await
}

/// What a connection is for.
#[derive(Debug)]
pub enum First<T> {
    /// The first message of a peer that speaks the same version.
    Message(T),
    /// The peer wants updates, see [`open_updates`]. Its request has not been read yet.
    Updates,
}

/// Like [`listen`], but peers can also ask for updates, whatever version they speak otherwise.
pub async fn listen_for_updates_too<T, F>(
    listener: TcpListener,
    version: u16,
    handle: impl Fn(First<T>, Halves, Place<IpAddr>) -> F + Clone + Send + Sync + 'static,
) -> std::convert::Infallible
where
    T: DeserializeOwned + Send,
    F: Future<Output = Result<()>> + Send,
{
    let handshakes = Limit::new(MAX_HANDSHAKES);
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                // Usually too many open files. Give connections a chance to close.
                warn!("accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let Some(handshake) = handshakes.admit(peer.ip()) else { continue };
        let handle = handle.clone();
        tokio::spawn(async move {
            let connection = async {
                let (first, halves) = receive(stream, version, HANDSHAKE_TIMEOUT).await?;
                handle(first, halves, handshake).await
            };
            if let Err(e) = connection.await {
                info!(%peer, "connection ended: {e:#}");
            }
        });
    }
}

async fn receive<T: DeserializeOwned>(
    stream: TcpStream,
    version: u16,
    limit: Duration,
) -> Result<(First<T>, Halves)> {
    stream.set_nodelay(true)?;
    let (mut reader, mut writer) = stream.into_split();
    let first = tokio::time::timeout(limit, async {
        write_msg(&mut writer, &Hello { version }).await?;
        let hello: Hello = read_msg(&mut reader, CONTROL_LIMIT).await?;
        if hello.version == UPDATES_VERSION {
            return Ok(First::Updates);
        }
        if let Some(mismatch) = VersionMismatch::find(version, &hello) {
            bail!(mismatch);
        }
        Ok(First::Message(read_msg(&mut reader, CONTROL_LIMIT).await?))
    })
    .await
    .context("no first message within the time limit")??;
    Ok((first, (reader, writer)))
}

/// Limits how many of something each one can have at the same time, for example connections of one address, so
/// that it cannot use up what others need.
pub struct Limit<K: Hash + Eq> {
    max: usize,
    counts: Arc<Mutex<HashMap<K, usize>>>,
}

impl<K: Hash + Eq + Clone> Limit<K> {
    pub fn new(max: usize) -> Self {
        Self { max, counts: Arc::default() }
    }

    /// `None` if this one has too many already. It counts until the result is dropped.
    pub fn admit(&self, who: K) -> Option<Place<K>> {
        let mut counts = lock(&self.counts);
        let count = counts.entry(who.clone()).or_default();
        if *count >= self.max {
            return None;
        }
        *count += 1;
        Some(Place { counts: self.counts.clone(), who })
    }
}

/// A place in a [`Limit`].
pub struct Place<K: Hash + Eq> {
    counts: Arc<Mutex<HashMap<K, usize>>>,
    who: K,
}

impl<K: Hash + Eq> Place<K> {
    pub fn who(&self) -> &K {
        &self.who
    }
}

impl<K: Hash + Eq> Drop for Place<K> {
    fn drop(&mut self) {
        let mut counts = lock(&self.counts);
        if let Some(count) = counts.get_mut(&self.who) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.who);
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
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
    fn knows_itself() {
        for other in ["127.0.0.1:7421", "[::1]:7421", "192.0.2.1:7421", "nonsense"] {
            assert!(!is_this_computer(other), "{other}");
        }
        // Computers without a network have none of these.
        for interface in if_addrs::get_if_addrs().unwrap().iter().filter(|interface| !interface.is_loopback())
        {
            assert!(is_this_computer(&SocketAddr::new(interface.ip(), 7421).to_string()));
        }
    }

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
    fn everyone_has_a_limit() {
        let all = Limit::new(2);
        let first = all.admit("a").unwrap();
        let _second = all.admit("a").unwrap();
        assert!(all.admit("a").is_none());
        let other = all.admit("b");
        assert!(other.is_some());
        drop((first, other));
        assert!(all.admit("a").is_some());
        assert_eq!(lock(&all.counts).len(), 1);
    }

    #[test]
    fn finds_the_address_of_tailscale() {
        let ip = |text: &str| text.parse::<IpAddr>().unwrap();
        let (ours, theirs) = (ip("100.64.0.1"), ip("100.70.0.1"));
        let v6 = ip("fd7a:115c:a1e0::1");
        let linux = [("eth0", theirs), ("tailscale0", v6), ("tailscale0", ours)];
        assert_eq!(tailscale_address(&linux, false), Some(ours));
        assert_eq!(tailscale_address(&linux[..1], false), None);
        // Another VPN with the same kind of address.
        let mac = [("utun3", theirs), ("utun4", ours), ("utun4", v6)];
        assert_eq!(tailscale_address(&mac, true), Some(ours));
        assert_eq!(tailscale_address(&mac[..1], true), None);
    }

    /// A peer that sends its version, and then whatever it gets back to the test.
    async fn peer(version: u16) -> (String, tokio::sync::mpsc::UnboundedReceiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(listen(listener, version, move |first: String, (_, mut writer), _place| {
            let tx = tx.clone();
            async move {
                write_msg(&mut writer, &format!("{first} back")).await?;
                Ok(tx.send(first)?)
            }
        }));
        (address, rx)
    }

    #[tokio::test]
    async fn handshake() {
        let (address, mut received) = peer(3).await;
        let first = "hi".to_owned();
        let (answer, _halves): (String, _) = ask(&address, 3, &first).await.unwrap();
        assert_eq!(answer, "hi back");
        open(&address, 3, &first).await.unwrap();
        open_another(&address, 3, &first).await.unwrap();
        for _ in 0..3 {
            assert_eq!(received.recv().await.unwrap(), "hi");
        }
    }

    #[tokio::test]
    async fn strangers_only_get_a_few_connections() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        // "friend" is let in, and all others are kept waiting.
        tokio::spawn(listen(listener, 3, |first: String, (_, mut writer), place| async move {
            if first == "friend" {
                drop(place);
            }
            write_msg(&mut writer, &first).await?;
            std::future::pending().await
        }));
        let come = |name: &str| {
            let (address, name) = (address.clone(), name.to_owned());
            async move { ask::<_, String>(&address, 3, &name).await }
        };
        let mut open = Vec::new();
        for _ in 0..2 * MAX_HANDSHAKES {
            open.push(come("friend").await.unwrap());
        }
        for _ in 0..MAX_HANDSHAKES {
            open.push(come("stranger").await.unwrap());
        }
        assert!(come("stranger").await.is_err());
    }

    #[tokio::test]
    async fn another_version_is_refused_before_anything_is_said() {
        let (address, mut received) = peer(4).await;
        let e = open(&address, 3, &"secret".to_owned()).await.unwrap_err();
        let mismatch = *e.downcast_ref::<VersionMismatch>().unwrap();
        assert_eq!(mismatch, VersionMismatch { ours: 3, theirs: 4 });
        assert!(!mismatch.other_is_older() && e.to_string().contains("a newer version"), "{e}");
        // The peer did not take it for a message either.
        assert!(received.try_recv().is_err());
    }

    #[tokio::test]
    async fn updates_are_there_for_every_version() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        tokio::spawn(listen_for_updates_too(
            listener,
            3,
            |first: First<String>, (_, mut writer), _| async move {
                write_msg(&mut writer, &matches!(first, First::Updates)).await
            },
        ));
        let (mut reader, _writer) = open_updates(&address).await.unwrap();
        assert!(read_msg::<bool>(&mut reader, CONTROL_LIMIT).await.unwrap());
        let (updates, _): (bool, _) = ask(&address, 3, &String::new()).await.unwrap();
        assert!(!updates);
        assert!(open(&address, 4, &String::new()).await.unwrap_err().is::<VersionMismatch>());

        // Others just close the connection.
        let (address, _received) = peer(3).await;
        let (mut reader, _writer) = open_updates(&address).await.unwrap();
        assert!(read_msg::<bool>(&mut reader, CONTROL_LIMIT).await.is_err());
    }

    #[tokio::test]
    async fn silence_ends_the_handshake_on_both_sides() {
        let limit = Duration::from_millis(50);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let first = String::new();
        // The listener never answers, although the system accepts the connection.
        let silent = in_time(limit, &address, greet(connect(&address).await.unwrap(), 3, &first)).await;
        assert!(silent.unwrap_err().to_string().contains("no answer"));
        let again = in_time(limit, &address, greet_again(connect(&address).await.unwrap(), 3, &first)).await;
        assert!(again.unwrap_err().to_string().contains("no answer"));

        // And the other way round.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let _quiet = connect(&listener.local_addr().unwrap().to_string()).await.unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let received = receive::<String>(stream, 3, limit).await;
        assert!(received.unwrap_err().to_string().contains("no first message"));
    }

    #[test]
    fn default_port() {
        assert_eq!(server_address(" box "), "box:7420");
        assert_eq!(server_address("box:9000"), "box:9000");
    }
}
