//! Keeps the computer and its screen from going to sleep by themselves, through the desktop's Inhibit portal.

use std::collections::HashMap;

use tokio::sync::oneshot;
use tracing::warn;
use zbus::Connection;

/// The computer going to sleep, and the screen turning off. Someone can still put the computer to sleep.
const SUSPEND_AND_IDLE: u32 = 4 | 8;

/// The desktop can show this.
const REASON: &str = "Someone is connected to this computer";

/// The computer stays awake until this is dropped.
pub(super) struct Awake {
    _over: oneshot::Sender<()>,
}

impl Awake {
    /// Does not wait for the desktop, because a session must not depend on whether this works.
    pub fn start() -> Self {
        let (sender, mut over) = oneshot::channel();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = &mut over => {}
                result = inhibit() => match result {
                    Ok(connection) => {
                        let _ = over.await;
                        let _ = connection.close().await;
                    }
                    Err(e) => warn!("this computer may go to sleep during the session: {e}"),
                }
            }
        });
        Self { _over: sender }
    }
}

#[zbus::proxy(
    interface = "org.freedesktop.portal.Inhibit",
    default_service = "org.freedesktop.portal.Desktop",
    default_path = "/org/freedesktop/portal/desktop"
)]
trait Inhibit {
    fn inhibit(
        &self,
        window: &str,
        flags: u32,
        options: HashMap<&str, zbus::Variant<'_>>,
    ) -> zbus::Result<zbus::OwnedObjectPath>;
}

/// Lasts as long as the connection, so it also ends if we crash.
async fn inhibit() -> zbus::Result<Connection> {
    let connection = Connection::session().await?;
    let options = [("reason", REASON.into())].into();
    InhibitProxy::new(&connection).await?.inhibit("", SUSPEND_AND_IDLE, options).await?;
    Ok(connection)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// Whether KDE knows about it within a few seconds.
    async fn becomes(awake: bool) -> bool {
        let connection = Connection::session().await.unwrap();
        let (path, interface) =
            ("/org/kde/Solid/PowerManagement/PolicyAgent", "org.kde.Solid.PowerManagement.PolicyAgent");
        let agent =
            zbus::Proxy::new(&connection, "org.kde.Solid.PowerManagement", path, interface).await.unwrap();
        for _ in 0..100 {
            let all: Vec<(String, String, String, String, u32)> =
                agent.get_property("ActiveInhibitions").await.unwrap();
            let ours = all.iter().find(|(_, _, reason, _, _)| reason == REASON);
            if ours.is_some_and(|(what, ..)| what == "sleep:idle") == awake {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs a KDE desktop"]
    async fn kde_stays_awake() {
        let awake = Awake::start();
        assert!(becomes(true).await);
        drop(awake);
        assert!(becomes(false).await);
        // Over before the desktop could answer.
        drop(Awake::start());
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert!(becomes(false).await);
    }
}
