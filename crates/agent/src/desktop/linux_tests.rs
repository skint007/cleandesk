//! Talks to a desktop that only exists here, over a connection without a bus.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU32, Ordering};

use tokio::io::AsyncReadExt;
use tokio::net::unix::pipe;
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

/// Gives every notification a number of its own, starting with 7.
struct FakeNotifications {
    calls: mpsc::UnboundedSender<Notified>,
    answers: Arc<Semaphore>,
    last: AtomicU32,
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
        let id = self.last.fetch_add(1, Ordering::Relaxed) + 1;
        self.calls.send(Notified::Asked(actions)).unwrap();
        self.answers.acquire().await.unwrap().forget();
        id
    }

    fn close_notification(&self, id: u32) {
        self.calls.send(Notified::Closed(id)).unwrap();
    }
}

/// What the program for notifications was asked for, and how often it may still answer.
struct FakeDesktop {
    calls: mpsc::UnboundedReceiver<Notified>,
    answers: Arc<Semaphore>,
    connection: zbus::Connection,
}

async fn notifications(answers: usize) -> (zbus::Connection, FakeDesktop) {
    let (calls_tx, calls) = mpsc::unbounded_channel();
    let answers = Arc::new(Semaphore::new(answers));
    let fake = FakeNotifications { calls: calls_tx, answers: answers.clone(), last: 6.into() };
    let (ours, connection) = connect(|builder| builder.serve_at(NOTIFICATIONS, fake)).await;
    (ours, FakeDesktop { calls, answers, connection })
}

impl FakeDesktop {
    /// Somebody clicks on a button.
    async fn click(&self, id: u32, action: &str) {
        let interface = "org.freedesktop.Notifications";
        let signal = (id, action);
        self.connection
            .emit_signal(None::<BusName<'_>>, NOTIFICATIONS, interface, "ActionInvoked", &signal)
            .await
            .unwrap();
    }
}

const NOTIFICATIONS: &str = "/org/freedesktop/Notifications";

async fn ask_on(notifier: &Notifier, connection: &zbus::Connection) -> Result<Option<String>> {
    ask_desktop(notifier, async { Ok(connection.clone()) }, "Allow?", &["allow", "Allow"]).await
}

fn asked() -> Notified {
    Notified::Asked(vec!["allow".into(), "Allow".into()])
}

#[tokio::test]
async fn questions_are_answered_and_go_away() {
    let (ours, mut desktop) = notifications(2).await;
    let notifier = Arc::new(Notifier::new(WAIT));
    let mut asking = Vec::new();
    for _ in 0..2 {
        let (notifier, ours) = (notifier.clone(), ours.clone());
        asking.push(tokio::spawn(async move { ask_on(&notifier, &ours).await }));
        assert_eq!(next(&mut desktop.calls).await, asked());
    }
    // The first one is about another notification, and the others each about one of the questions.
    desktop.click(6, "other").await;
    desktop.click(8, "second").await;
    assert_eq!(asking.pop().unwrap().await.unwrap().unwrap().as_deref(), Some("second"));
    assert_eq!(next(&mut desktop.calls).await, Notified::Closed(8));
    desktop.click(7, "first").await;
    assert_eq!(asking.pop().unwrap().await.unwrap().unwrap().as_deref(), Some("first"));
    assert_eq!(next(&mut desktop.calls).await, Notified::Closed(7));
}

#[tokio::test]
async fn a_notification_that_appears_too_late_goes_away() {
    let (ours, mut desktop) = notifications(0).await;
    let notifier = Arc::new(Notifier::new(WAIT));
    let asking = tokio::spawn({
        let (notifier, ours) = (notifier.clone(), ours.clone());
        async move { ask_on(&notifier, &ours).await }
    });
    assert_eq!(next(&mut desktop.calls).await, asked());
    asking.abort();
    assert!(asking.await.unwrap_err().is_cancelled());
    desktop.answers.add_permits(1);
    assert_eq!(next(&mut desktop.calls).await, Notified::Closed(7));
    // The same if we do not want to wait any longer.
    let showing = notifier.show(&ours, "Connected", &[]);
    assert!(tokio::time::timeout(Duration::from_millis(200), showing).await.is_err());
    assert_eq!(next(&mut desktop.calls).await, Notified::Asked(vec![]));
    desktop.answers.add_permits(1);
    assert_eq!(next(&mut desktop.calls).await, Notified::Closed(8));
}

/// The program that shows notifications hangs, and somebody tries to connect again and again.
#[tokio::test]
async fn attempts_do_not_pile_up() {
    let (ours, mut desktop) = notifications(0).await;
    let notifier = Notifier::new(WAIT);
    let opened = AtomicU32::new(0);
    for _ in 0..100 {
        let open = async {
            opened.fetch_add(1, Ordering::Relaxed);
            Ok(ours.clone())
        };
        let asking = ask_desktop(&notifier, open, "Allow?", &["allow", "Allow"]);
        let _ = tokio::time::timeout(Duration::from_millis(20), asking).await;
    }
    assert_eq!(opened.into_inner(), 1);
    for _ in 0..MAX_UNANSWERED {
        assert_eq!(next(&mut desktop.calls).await, asked());
    }
    assert!(desktop.calls.try_recv().is_err(), "more than that were sent");

    // All of them go away once it works again, and the next question is asked.
    desktop.answers.add_permits(MAX_UNANSWERED + 1);
    let mut closed = HashSet::new();
    for _ in 0..MAX_UNANSWERED {
        let Notified::Closed(id) = next(&mut desktop.calls).await else { panic!("asked again") };
        closed.insert(id);
    }
    assert_eq!(closed.len(), MAX_UNANSWERED);
    let showing = notifier.show(&ours, "Connected", &[]);
    drop(tokio::time::timeout(WAIT, showing).await.unwrap().unwrap());
    assert_eq!(next(&mut desktop.calls).await, Notified::Asked(vec![]));
}

/// Some answers never come, although the desktop works again.
#[tokio::test]
async fn late_answers_are_not_waited_for_forever() {
    let (ours, _desktop) = notifications(0).await;
    let notifier = Notifier::new(Duration::from_millis(300));
    for _ in 0..MAX_UNANSWERED {
        let showing = notifier.show(&ours, "Connected", &[]);
        assert!(tokio::time::timeout(Duration::from_millis(1), showing).await.is_err());
    }
    assert!(notifier.show(&ours, "Connected", &[]).await.is_err());
    let all = tokio::time::timeout(WAIT, notifier.unanswered.acquire_many(MAX_UNANSWERED as u32)).await;
    drop(all.expect("they still wait").unwrap());
}

#[tokio::test]
async fn a_broken_connection_is_made_again() {
    let notifier = Notifier::new(WAIT);
    let fails = async { Err(zbus::Error::Failure("no bus".into())) };
    assert!(notifier.connection(fails).await.is_err());
    // One that takes forever does not keep the next one from trying.
    let hangs = notifier.connection(std::future::pending());
    assert!(tokio::time::timeout(Duration::from_millis(50), hangs).await.is_err());

    let (first, desktop) = notifications(0).await;
    let asking = tokio::time::timeout(WAIT, ask_on(&notifier, &first));
    let ends = async { desktop.connection.close().await.unwrap() };
    // A question that is open when the bus goes away is not answered.
    let (asked, ()) = tokio::join!(asking, ends);
    assert!(!matches!(asked.unwrap(), Ok(Some(_))));
    tokio::time::timeout(WAIT, first.closed()).await.unwrap();

    let (second, mut desktop) = notifications(1).await;
    let connection = notifier.connection(async { Ok(second.clone()) }).await.unwrap();
    drop(notifier.show(&connection, "Connected", &[]).await.unwrap());
    assert_eq!(next(&mut desktop.calls).await, Notified::Asked(vec![]));
    assert_eq!(next(&mut desktop.calls).await, Notified::Closed(7));
}

/// After a restart, the program that shows notifications uses the same numbers again.
#[tokio::test]
async fn a_number_counts_only_from_the_program_that_gave_it() {
    let (connection, _desktop) = notifications(0).await;
    let signal = |sender: &str| {
        let signal = zbus::Message::signal(NOTIFICATIONS, "org.freedesktop.Notifications", "ActionInvoked");
        signal.sender(sender).build(&(7u32, "allow")).unwrap()
    };
    let shown_by = Some(OwnedUniqueName::try_from(":1.5").unwrap());
    let notice = Notice { connection, shown_by, id: 7 };
    assert!(notice.is_meant(&signal(":1.5"), 7));
    assert!(!notice.is_meant(&signal(":1.5"), 8));
    assert!(!notice.is_meant(&signal(":1.6"), 7));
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
