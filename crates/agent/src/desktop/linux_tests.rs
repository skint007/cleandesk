//! Talks to a desktop that only exists here, over a connection without a bus.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;

use tokio::io::AsyncReadExt;
use tokio::net::unix::pipe;
use tokio::sync::Semaphore;
use zbus::names::BusName;
use zbus::{OwnedObjectPath, OwnedVariant};

use super::*;

const WAIT: Duration = Duration::from_secs(10);

/// Returns our end and the desktop's.
async fn connect(
    serve: impl FnOnce(zbus::connection::Builder<'static>) -> zbus::connection::Builder<'static>,
) -> (zbus::Connection, zbus::Connection) {
    let (ours, desktops) = UnixStream::pair().unwrap();
    let server = zbus::connection::Builder::unix_stream(desktops).server(zbus::Guid::generate()).p2p();
    let client = zbus::connection::Builder::unix_stream(ours).p2p();
    let (ours, desktop) = tokio::try_join!(client.build(), serve(server).build()).unwrap();
    // The library for portals needs to have one.
    #[allow(deprecated)]
    ours.set_unique_name(":1.1").unwrap();
    (ours, desktop)
}

/// The next thing that the desktop was asked for.
async fn next<T>(calls: &mut mpsc::UnboundedReceiver<T>) -> T {
    tokio::time::timeout(WAIT, calls.recv()).await.expect("nothing happened").unwrap()
}

#[derive(Debug, PartialEq)]
enum Notified {
    Asked(Vec<String>),
    Closed(u32),
}

struct FakeNotifications {
    calls: mpsc::UnboundedSender<Notified>,
    answers: Arc<Semaphore>,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl FakeNotifications {
    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        _app_name: String,
        _replaces_id: u32,
        _app_icon: String,
        _summary: String,
        _body: String,
        actions: Vec<String>,
        _hints: HashMap<String, OwnedVariant>,
        _expire_timeout: i32,
    ) -> u32 {
        self.calls.send(Notified::Asked(actions)).unwrap();
        self.answers.acquire().await.unwrap().forget();
        7
    }

    fn close_notification(&self, id: u32) {
        self.calls.send(Notified::Closed(id)).unwrap();
    }
}

async fn notifications(
    answers: usize,
) -> (zbus::Connection, zbus::Connection, mpsc::UnboundedReceiver<Notified>, Arc<Semaphore>) {
    let (calls_tx, calls) = mpsc::unbounded_channel();
    let answers = Arc::new(Semaphore::new(answers));
    let fake = FakeNotifications { calls: calls_tx, answers: answers.clone() };
    let (ours, desktop) = connect(|builder| builder.serve_at("/org/freedesktop/Notifications", fake)).await;
    (ours, desktop, calls, answers)
}

#[tokio::test]
async fn a_question_is_answered_and_goes_away() {
    let (ours, desktop, mut calls, _answers) = notifications(1).await;
    let asking = tokio::spawn(async move { ask_desktop(&ours, "Allow?", &["allow", "Allow"]).await });
    assert_eq!(next(&mut calls).await, Notified::Asked(vec!["allow".into(), "Allow".into()]));
    // The first one is about another notification.
    for (id, action) in [(6, "other"), (7, "allow")] {
        desktop
            .emit_signal(
                None::<BusName<'_>>,
                "/org/freedesktop/Notifications",
                "org.freedesktop.Notifications",
                "ActionInvoked",
                &(id as u32, action),
            )
            .await
            .unwrap();
    }
    assert_eq!(asking.await.unwrap().unwrap().as_deref(), Some("allow"));
    assert_eq!(next(&mut calls).await, Notified::Closed(7));
}

#[tokio::test]
async fn a_notification_that_appears_too_late_goes_away() {
    let (ours, _desktop, mut calls, answers) = notifications(0).await;
    let asking = tokio::spawn({
        let ours = ours.clone();
        async move { ask_desktop(&ours, "Allow?", &[]).await }
    });
    assert_eq!(next(&mut calls).await, Notified::Asked(vec![]));
    asking.abort();
    assert!(asking.await.unwrap_err().is_cancelled());
    answers.add_permits(1);
    assert_eq!(next(&mut calls).await, Notified::Closed(7));
    // The same if we do not want to wait any longer.
    let showing = Notice::show(&ours, "Connected", &[]);
    assert!(tokio::time::timeout(Duration::from_millis(200), showing).await.is_err());
    assert_eq!(next(&mut calls).await, Notified::Asked(vec![]));
    answers.add_permits(1);
    assert_eq!(next(&mut calls).await, Notified::Closed(7));
}

const PORTAL: &str = "/org/freedesktop/portal/desktop";

struct FakeRemoteDesktop;

#[zbus::interface(name = "org.freedesktop.portal.RemoteDesktop")]
impl FakeRemoteDesktop {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        2
    }

    async fn create_session(
        &self,
        options: HashMap<String, OwnedVariant>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> OwnedObjectPath {
        let path = |kind: &str, option: &str| {
            let token = options[option].downcast_ref::<&str>().unwrap();
            format!("{PORTAL}/{kind}/1_1/{token}")
        };
        let request = path("request", "handle_token");
        let session = zbus::Variant::from(path("session", "session_handle_token"));
        let response = (0u32, HashMap::from([("session_handle", session)]));
        connection
            .emit_signal(
                None::<BusName<'_>>,
                &*request,
                "org.freedesktop.portal.Request",
                "Response",
                &response,
            )
            .await
            .unwrap();
        request.try_into().unwrap()
    }
}

#[derive(Debug, PartialEq)]
enum Clipped {
    Set,
    Write(u32),
    Done(u32, bool),
}

/// Never answers the request for it, the first time that the clipboard is set, and the first time that it hears that
/// text was written.
struct FakeClipboard {
    calls: mpsc::UnboundedSender<Clipped>,
    written: mpsc::UnboundedSender<pipe::Receiver>,
    set_before: std::sync::atomic::AtomicBool,
}

#[zbus::interface(name = "org.freedesktop.portal.Clipboard")]
impl FakeClipboard {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }

    async fn request_clipboard(&self, _session: OwnedObjectPath, _options: HashMap<String, OwnedVariant>) {
        std::future::pending::<()>().await;
    }

    async fn set_selection(&self, _session: OwnedObjectPath, _options: HashMap<String, OwnedVariant>) {
        self.calls.send(Clipped::Set).unwrap();
        if !self.set_before.swap(true, std::sync::atomic::Ordering::Relaxed) {
            std::future::pending::<()>().await;
        }
    }

    fn selection_write(&self, _session: OwnedObjectPath, serial: u32) -> zbus::OwnedFd {
        let (sender, receiver) = pipe::pipe().unwrap();
        self.calls.send(Clipped::Write(serial)).unwrap();
        self.written.send(receiver).unwrap();
        let sender: OwnedFd = sender.into_nonblocking_fd().unwrap();
        sender.into()
    }

    async fn selection_write_done(&self, _session: OwnedObjectPath, serial: u32, success: bool) {
        self.calls.send(Clipped::Done(serial, success)).unwrap();
        if serial == 1 {
            std::future::pending::<()>().await;
        }
    }
}

#[tokio::test]
async fn a_desktop_that_does_not_answer_does_not_stop_the_clipboard() {
    let (calls_tx, mut calls) = mpsc::unbounded_channel();
    let (written_tx, mut written) = mpsc::unbounded_channel();
    let fake = FakeClipboard { calls: calls_tx, written: written_tx, set_before: false.into() };
    let (ours, desktop) =
        connect(|builder| builder.serve_at(PORTAL, FakeRemoteDesktop).serve_at(PORTAL, fake)).await;
    let remote = RemoteDesktop::with_connection(ours.clone()).await.unwrap();
    let session = Arc::new(remote.create_session(Default::default()).await.unwrap());
    let portal = clipboard::Portal::with_connection(ours).await.unwrap();
    let portal = clipboard::enable(portal, &session).await.expect("it gave up");
    let (clipboard, backend) = Clipboard::new();
    let sharing = tokio::spawn(clipboard::run(portal, session, backend));

    clipboard.share(true);
    clipboard.set("one".into());
    assert_eq!(next(&mut calls).await, Clipped::Set);
    clipboard.set("two".into());
    assert_eq!(next(&mut calls).await, Clipped::Set);
    for serial in [1u32, 2] {
        desktop
            .emit_signal(
                None::<BusName<'_>>,
                PORTAL,
                "org.freedesktop.portal.Clipboard",
                "SelectionTransfer",
                &(zbus::ObjectPath::try_from("/session").unwrap(), "text/plain", serial),
            )
            .await
            .unwrap();
        assert_eq!(next(&mut calls).await, Clipped::Write(serial));
        let mut text = String::new();
        next(&mut written).await.read_to_string(&mut text).await.unwrap();
        assert_eq!(text, "two");
        assert_eq!(next(&mut calls).await, Clipped::Done(serial, true));
    }
    drop(clipboard);
    tokio::time::timeout(WAIT, sharing).await.expect("it goes on without a session").unwrap();
}
