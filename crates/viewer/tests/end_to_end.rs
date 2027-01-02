//! A real server, agent and viewer client talking over loopback. Only the desktop is simulated.

use std::future::ready;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cleandesk_agent::desktop::tray::{Choice, Tray};
use cleandesk_agent::desktop::{Answer, Backend, Button, MOST_PEOPLE, OwnKeyboard, OwnPhone};
use cleandesk_audio::Incoming;
use cleandesk_chat::State;
use cleandesk_proto::net;
use cleandesk_proto::{
    Access, Added, AgentToServer, AgentToViewer, CLIPBOARD_LIMIT, CONTROL_LIMIT, CallRequest, CallState,
    ChatProblem, ChatText, ControlWish, Cursor, DIRECTORY_VERSION, Device, FileMsg, FileRequest, InputEvent,
    Login, LoginReply, Mark, MarkColor, Microphone, MouseButton, NoControl, Purpose, SESSION_VERSION, Secret,
    ServerSetting, ServerSettings, ServerToAgent, ServerToViewer, Shape, SoundMsg, VIDEO_LIMIT,
    ViewerToAgent, ViewerToServer, keys, read_msg, write_msg,
};
use cleandesk_server::Db;
use cleandesk_viewer::directory::{Directory, Event, join};
use cleandesk_viewer::files::{Files, Status};
use cleandesk_viewer::session::{Phase, Session, Standing};
use cleandesk_viewer::sound::Source;
use cleandesk_viewer::voice::Line;
use cleandesk_viewer::{Settings, Wake};
use tokio::net::TcpListener;
use tokio::net::tcp::OwnedReadHalf;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

/// How long to wait for something that has to happen. Only matters if it does not, so it is long enough for a computer
/// that is busy with other things.
const LIMIT: Duration = Duration::from_secs(60);

struct World {
    server: String,
    /// The server's database, opened a second time like the command line does. "guest" may use the computer.
    db: Db,
    admin: Secret,
    guest: Secret,
    agent: AbortHandle,
    input: mpsc::UnboundedReceiver<InputEvent>,
    /// What the person at the computer sees and can do.
    tray: Tray,
    keyboard: OwnKeyboard,
    phone: OwnPhone,
    config: tempfile::TempDir,
}

async fn world(access: Access, answer: Answer) -> World {
    world_for(1, access, answer).await
}

/// Where this many people can be connected to the computer at once.
async fn world_for(people: usize, access: Access, answer: Answer) -> World {
    let config_dir = tempfile::tempdir().unwrap();
    let db_path = config_dir.path().join("server.db");
    let db = Db::open(&db_path).unwrap();
    let code = db.create_code(Purpose::Computer).unwrap().0;
    let admin = db.add_viewer("admin", true).unwrap();
    let guest = db.add_viewer("guest", false).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = listener.local_addr().unwrap().to_string();
    tokio::spawn(cleandesk_server::serve(listener, db, config_dir.path().join("updates")));

    let config = cleandesk_agent::enroll(&server, code, "test pc".into(), access).await.unwrap();
    let db = Db::open(&db_path).unwrap();
    db.share("guest", "test pc", true).unwrap();
    let (input_tx, input) = mpsc::unbounded_channel();
    let (tray_tx, mut trays) = mpsc::unbounded_channel();
    let (keyboard, phone) = (OwnKeyboard::default(), OwnPhone::default());
    let backend = Backend::TestPattern {
        people,
        answer,
        input: input_tx,
        tray: tray_tx,
        keyboard: keyboard.clone(),
        phone: phone.clone(),
    };
    let path = config_dir.path().join("agent.json");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let agent = tokio::spawn(cleandesk_agent::run(config, path, ready(listener), backend)).abort_handle();
    let tray = trays.recv().await.unwrap();
    World { server, db, admin, guest, agent, input, tray, keyboard, phone, config: config_dir }
}

fn wake() -> Wake {
    Arc::new(|| {})
}

fn viewer(world: &World, token: &Secret) -> Directory {
    Directory::connect(Settings::new(world.server.clone(), token.clone()), wake())
}

/// Waits for the event that `pick` accepts.
async fn next<T>(directory: &mut Directory, mut pick: impl FnMut(Event) -> Option<T>) -> T {
    let wait = async {
        loop {
            let event = directory.events.recv().await.expect("directory stopped");
            if let Some(found) = pick(event) {
                return found;
            }
        }
    };
    tokio::time::timeout(LIMIT, wait).await.expect("event did not arrive")
}

async fn device_where(directory: &mut Directory, accept: impl Fn(&Device) -> bool) -> Device {
    next(directory, |event| match event {
        Event::Message(ServerToViewer::Directory(devices)) => devices.into_iter().find(&accept),
        _ => None,
    })
    .await
}

async fn ticket(directory: &mut Directory, device: &Device) -> (String, Secret) {
    directory.send(ViewerToServer::Connect { device: device.id.clone() });
    next(directory, |event| match event {
        Event::Message(ServerToViewer::ConnectReady { address, ticket, .. }) => Some((address, ticket)),
        Event::Message(ServerToViewer::ConnectFailed { reason, .. }) => panic!("{reason}"),
        _ => None,
    })
    .await
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let wait = async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(LIMIT, wait).await.unwrap_or_else(|_| panic!("timed out: {what}"));
}

/// Like [`until`], for something that needs the session to go on. Says what has become of it if that does not come.
async fn until_in(session: &Session, what: &str, mut done: impl FnMut() -> bool) {
    let wait = async {
        while !done() {
            let phase = session.phase();
            assert!(
                !matches!(phase, Phase::Ended(_) | Phase::OtherVersion(_)),
                "waiting for {what}: {phase:?}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    if tokio::time::timeout(LIMIT, wait).await.is_err() {
        panic!("timed out: {what}, {:?} with {} frames", session.phase(), session.frames());
    }
}

async fn ended(session: &Session) -> String {
    until("session end", || matches!(session.phase(), Phase::Ended(_))).await;
    let Phase::Ended(reason) = session.phase() else { unreachable!() };
    reason
}

async fn ends_because(session: &Session, expected: &str) {
    let reason = ended(session).await;
    assert!(reason.contains(expected), "{reason}");
}

async fn take_control(session: &Session) {
    session.control(ControlWish::Take);
    until_in(session, "control", || session.has_control()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn control_an_unattended_computer() {
    let mut world = world(Access::Unattended, Answer::No).await;
    let mut directory = viewer(&world, &world.guest);
    let device = device_where(&mut directory, |d| d.online).await;
    let (address, ticket) = ticket(&mut directory, &device).await;
    let session = Session::open(address, ticket, String::new(), wake());

    // More than the in-flight limit, so acknowledgements must be working.
    until_in(&session, "20 frames", || session.frames() >= 20).await;
    let picture = session.take_picture().unwrap();
    assert_eq!(picture.image.resolution(), [1280, 720]);
    // The middle of the first bar is mostly red, allowing for compression.
    let pixel = &picture.image.as_raw()[(100 * 1280 + 160) * 4..][..3];
    assert!(pixel[0] > 150 && pixel[1] < 60 && pixel[2] < 60, "{pixel:?}");

    let sent = [
        InputEvent::PointerMove { x: 100, y: 200 },
        InputEvent::Key { code: keys::LEFT_CTRL, pressed: true },
    ];
    // Nothing counts before they have control.
    session.input().send(InputEvent::Key { code: keys::A, pressed: true }).unwrap();
    let frames = session.frames();
    until_in(&session, "more frames", || session.frames() > frames + 5).await;
    take_control(&session).await;
    for event in sent {
        session.input().send(event).unwrap();
    }
    for event in sent {
        assert_eq!(world.input.recv().await, Some(event));
    }
    // Disconnecting must not leave Ctrl held down.
    drop(session);
    let released = tokio::time::timeout(LIMIT, world.input.recv()).await.unwrap();
    assert_eq!(released, Some(InputEvent::Key { code: keys::LEFT_CTRL, pressed: false }));
}

#[tokio::test(flavor = "multi_thread")]
async fn asking_first() {
    for answer in [Answer::Once, Answer::No] {
        let world = world(Access::Ask, answer).await;
        let mut directory = viewer(&world, &world.guest);
        let device = device_where(&mut directory, |d| d.online).await;
        let (address, ticket) = ticket(&mut directory, &device).await;
        let session = Session::open(address, ticket, String::new(), wake());
        if answer == Answer::Once {
            until_in(&session, "a frame", || session.frames() > 0).await;
        } else {
            ends_because(&session, "declined").await;
            assert_eq!(session.frames(), 0);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tickets_and_sessions_are_exclusive() {
    let world = world(Access::Unattended, Answer::No).await;
    let mut directory = viewer(&world, &world.guest);
    let device = device_where(&mut directory, |d| d.online).await;
    let (address, used) = ticket(&mut directory, &device).await;
    let first = Session::open(address.clone(), used.clone(), String::new(), wake());
    until_in(&first, "a frame", || first.frames() > 0).await;

    let reused = Session::open(address.clone(), used, String::new(), wake());
    ends_because(&reused, "not valid").await;
    let guessed = Session::open(address, Secret::generate(), String::new(), wake());
    ends_because(&guessed, "not valid").await;

    let mut admins = viewer(&world, &world.admin);
    let (address, fresh) = ticket(&mut admins, &device).await;
    let second = Session::open(address, fresh, String::new(), wake());
    ends_because(&second, "guest is already connected").await;

    // The place is their own. They can have lost the connection, and the computer does not know it yet.
    let (address, fresh) = ticket(&mut directory, &device).await;
    let again = Session::open(address, fresh, String::new(), wake());
    until_in(&again, "a frame", || again.frames() > 0).await;
    ends_because(&first, "connected again").await;
}

/// The number of connections that stay open out of many.
async fn stay_open<T>(connections: Vec<anyhow::Result<(T, net::Halves)>>) -> usize {
    let mut open = 0;
    for mut connection in connections.into_iter().flatten() {
        let next = read_msg::<ServerToViewer>(&mut connection.1.0, VIDEO_LIMIT);
        // They get the directory right away.
        open += usize::from(matches!(tokio::time::timeout(LIMIT, next).await, Ok(Ok(_))));
    }
    open
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_can_use_up_all_connections() {
    let world = world(Access::Unattended, Answer::No).await;
    // One viewer with many connections. Others are not affected.
    let login = Login::Viewer { token: world.guest.clone() };
    let mut connections = Vec::new();
    for _ in 0..40 {
        connections.push(net::ask::<_, LoginReply>(&world.server, DIRECTORY_VERSION, &login).await);
    }
    let mut directory = viewer(&world, &world.admin);
    let device = device_where(&mut directory, |d| d.online).await;
    let open = stay_open(connections).await;
    assert!((1..=16).contains(&open), "{open}");

    // Requests for files without the key of a session.
    let (address, _) = ticket(&mut directory, &device).await;
    let mut waiting = Vec::new();
    for _ in 0..30 {
        let request = FileRequest::List { folder: None };
        let first = ViewerToAgent::Files { key: Secret::generate(), request };
        waiting.push(net::open_another(&address, SESSION_VERSION, &first).await);
    }
    let let_in = waiting.iter().filter(|connection| connection.is_ok()).count();
    assert!(let_in <= 8, "{let_in}");
}

#[tokio::test(flavor = "multi_thread")]
async fn directory_follows_the_computer() {
    let world = world(Access::Ask, Answer::No).await;
    let mut directory = viewer(&world, &world.admin);
    let device = device_where(&mut directory, |d| d.online).await;
    assert_eq!((device.name.as_str(), device.access), ("test pc", Access::Ask));

    let id = device.id.clone();
    directory.send(ViewerToServer::Rename { device: id.clone(), name: "den".into() });
    directory.send(ViewerToServer::SetAccess { device: id.clone(), access: Access::Unattended });
    device_where(&mut directory, |d| d.name == "den" && d.access == Access::Unattended).await;

    world.agent.abort();
    let offline = device_where(&mut directory, |d| !d.online).await;
    assert!(offline.last_seen.is_some());
    directory.send(ViewerToServer::Connect { device: id.clone() });
    let reason = next(&mut directory, |event| match event {
        Event::Message(ServerToViewer::ConnectFailed { reason, .. }) => Some(reason),
        _ => None,
    })
    .await;
    assert!(reason.contains("offline"), "{reason}");

    directory.send(ViewerToServer::Remove { device: id });
    next(&mut directory, |event| match event {
        Event::Message(ServerToViewer::Directory(devices)) => devices.is_empty().then_some(()),
        _ => None,
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn guests_only_reach_what_is_shared_with_them() {
    let world = world(Access::Unattended, Answer::Once).await;
    let mut directory = viewer(&world, &world.guest);
    let device = device_where(&mut directory, |d| d.online).await;

    // While they are connected.
    world.db.share("guest", "test pc", false).unwrap();
    next(&mut directory, |event| match event {
        Event::Message(ServerToViewer::Directory(devices)) => devices.is_empty().then_some(()),
        _ => None,
    })
    .await;
    // They still know its ID.
    directory.send(ViewerToServer::Connect { device: device.id.clone() });
    let reason = next(&mut directory, |event| match event {
        Event::Message(ServerToViewer::ConnectFailed { reason, .. }) => Some(reason),
        Event::Message(ServerToViewer::ConnectReady { .. }) => panic!("introduced anyway"),
        _ => None,
    })
    .await;
    assert!(reason.contains("no longer in the directory"), "{reason}");

    world.db.share("guest", "test pc", true).unwrap();
    device_where(&mut directory, |d| d.id == device.id).await;
    ticket(&mut directory, &device).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn unsharing_stops_a_connection_that_is_being_prepared() {
    let world = world(Access::Ask, Answer::No).await;
    let code = world.db.create_code(Purpose::Computer).unwrap().0;
    let config = cleandesk_agent::enroll(&world.server, code, "slow pc".into(), Access::Ask).await.unwrap();
    world.db.share("guest", "slow pc", true).unwrap();
    // A computer that takes its time to confirm.
    let address = "127.0.0.1:1".into();
    let (os, version) = ("Linux".into(), "1.0.0".into());
    let login = Login::Agent { id: config.id, key: config.key, os, address, locked: false, version };
    let (_, (mut from_server, mut to_server)): (LoginReply, _) =
        net::ask(&world.server, DIRECTORY_VERSION, &login).await.unwrap();

    let mut directory = viewer(&world, &world.guest);
    let device = device_where(&mut directory, |d| d.name == "slow pc" && d.online).await;
    directory.send(ViewerToServer::Connect { device: device.id });
    let offer = loop {
        if let ServerToAgent::Offer { offer, .. } = read_msg(&mut from_server, CONTROL_LIMIT).await.unwrap() {
            break offer;
        }
    };
    world.db.share("guest", "slow pc", false).unwrap();
    write_msg(&mut to_server, &AgentToServer::OfferReady { offer }).await.unwrap();
    let refused = next(&mut directory, |event| match event {
        Event::Message(ServerToViewer::ConnectFailed { reason, .. }) => Some(reason),
        Event::Message(ServerToViewer::ConnectReady { .. }) => panic!("introduced anyway"),
        _ => None,
    })
    .await;
    assert!(refused.contains("no longer in the directory"), "{refused}");
}

/// The side of the server. It ends when the sender is dropped, and the agent hears that we are there until then.
type Connection = (OwnedReadHalf, mpsc::Sender<ServerToAgent>);

/// An agent with a server that says only what the test wants.
struct Puppet {
    /// Each connection of the agent, and the address where it waits for viewers.
    logins: mpsc::UnboundedReceiver<(String, Connection)>,
    agent: AbortHandle,
    _config: tempfile::TempDir,
}

impl Puppet {
    /// Says no to everyone that it has to ask about.
    async fn new() -> Self {
        let config_dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = cleandesk_agent::Config {
            server: listener.local_addr().unwrap().to_string(),
            id: "pc".into(),
            key: Secret::generate(),
            ask_first: false,
            always_allowed: Vec::new(),
        };
        let (logins_tx, logins) = mpsc::unbounded_channel();
        tokio::spawn(net::listen(
            listener,
            DIRECTORY_VERSION,
            move |login, (reader, mut writer): net::Halves, _| {
                let logins = logins_tx.clone();
                async move {
                    let Login::Agent { address, .. } = login else { panic!("not an agent") };
                    write_msg(&mut writer, &LoginReply::Agent).await?;
                    let (tx, queue) = mpsc::channel(16);
                    net::spawn_writer(writer, queue, ServerToAgent::Ping);
                    let _ = logins.send((address, (reader, tx)));
                    Ok(())
                }
            },
        ));
        let backend = Backend::TestPattern {
            people: 1,
            answer: Answer::No,
            input: mpsc::unbounded_channel().0,
            tray: mpsc::unbounded_channel().0,
            keyboard: OwnKeyboard::default(),
            phone: OwnPhone::default(),
        };
        let path = config_dir.path().join("agent.json");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let agent = tokio::spawn(cleandesk_agent::run(config, path, ready(listener), backend)).abort_handle();
        Self { logins, agent, _config: config_dir }
    }
}

impl Drop for Puppet {
    fn drop(&mut self) {
        self.agent.abort();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_to_asking_first_counts_for_who_is_just_connecting() {
    use Access::{Ask, Unattended};

    enum Event {
        Says(Access),
        /// A viewer gets a ticket, and the server had looked up by then that nobody is asked.
        Offer,
        ConnectsAgain,
    }
    use Event::{ConnectsAgain, Offer, Says};

    let cases = [
        ("no change", vec![Says(Unattended), Offer], true),
        ("the offer is first at login", vec![Offer, Says(Unattended)], true),
        ("the change is last", vec![Says(Unattended), Offer, Says(Ask)], false),
        ("the change overtakes the offer", vec![Says(Unattended), Says(Ask), Offer], false),
        ("changed back", vec![Says(Unattended), Offer, Says(Ask), Says(Unattended)], true),
        ("nothing said yet", vec![Offer], false),
        ("connected again, nothing said yet", vec![Says(Unattended), Offer, ConnectsAgain], false),
        ("changed meanwhile", vec![Says(Unattended), Offer, ConnectsAgain, Says(Ask)], false),
        ("not changed meanwhile", vec![Says(Unattended), Offer, ConnectsAgain, Says(Unattended)], true),
    ];
    // All at once, because connecting again takes a second.
    let cases = cases.map(|(name, events, gets_in)| {
        let prepared = tokio::spawn(async move {
            let mut puppet = Puppet::new().await;
            let (address, mut server) = puppet.logins.recv().await.unwrap();
            let ticket = Secret::generate();
            let offer = |offer| ServerToAgent::Offer {
                offer,
                ticket: if offer == 1 { ticket.clone() } else { Secret::generate() },
                person: "guest".into(),
                viewer: "guest".into(),
                access: Unattended,
                takes_over: Added(false),
            };
            for event in events {
                match event {
                    Says(access) => server.1.send(ServerToAgent::Access(access)).await.unwrap(),
                    Offer => server.1.send(offer(1)).await.unwrap(),
                    ConnectsAgain => {
                        drop(server);
                        server = puppet.logins.recv().await.unwrap().1;
                    }
                }
            }
            // Once it confirms another one, it has heard everything before that.
            server.1.send(offer(2)).await.unwrap();
            let confirmed = async {
                loop {
                    let msg = read_msg(&mut server.0, CONTROL_LIMIT).await.unwrap();
                    if matches!(msg, AgentToServer::OfferReady { offer: 2 }) {
                        break;
                    }
                }
            };
            tokio::time::timeout(Duration::from_secs(10), confirmed).await.unwrap();
            (puppet, server, address, ticket)
        });
        (name, prepared, gets_in)
    });
    for (name, prepared, gets_in) in cases {
        let (_puppet, _server, address, ticket) = prepared.await.unwrap();
        let session = Session::open(address, ticket, String::new(), wake());
        if gets_in {
            until(name, || session.phase() == Phase::Active).await;
        } else {
            let reason = ended(&session).await;
            assert!(reason.contains("declined"), "{name}: {reason}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn guests_cannot_change_the_directory() {
    let world = world(Access::Ask, Answer::No).await;
    let mut directory = viewer(&world, &world.guest);
    let device = device_where(&mut directory, |d| d.online).await;
    directory.send(ViewerToServer::SetAccess { device: device.id, access: Access::Unattended });
    next(&mut directory, |event| match event {
        Event::Message(ServerToViewer::Rejected(_)) => Some(()),
        Event::Message(ServerToViewer::Directory(devices)) => {
            assert_eq!(devices[0].access, Access::Ask);
            None
        }
        _ => None,
    })
    .await;

    let mut stranger = viewer(&world, &Secret::generate());
    next(&mut stranger, |event| matches!(event, Event::Refused(_)).then_some(())).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_stays_locked() {
    let world = world(Access::Unattended, Answer::No).await;
    let keyboard = &world.keyboard;
    let mut directory = viewer(&world, &world.guest);
    let device = device_where(&mut directory, |d| d.online).await;
    let (address, first) = ticket(&mut directory, &device).await;
    let session = Session::open(address, first, String::new(), wake());
    let says_locked = |session: &Session| session.lock().is_some_and(|lock| lock.locked);
    until("the first state", || session.lock().is_some()).await;
    assert!(!says_locked(&session) && !keyboard.is_locked());
    session.lock_input(true);
    until("a refusal", || {
        session.take_lock_reason().is_some_and(|why| why.contains("only whoever controls"))
    })
    .await;

    take_control(&session).await;
    session.lock_input(true);
    until("the lock", || says_locked(&session) && keyboard.is_locked()).await;
    session.lock_input(false);
    until("the end of it", || !says_locked(&session) && !keyboard.is_locked()).await;
    // That is what the user wanted.
    assert_eq!(session.take_lock_reason(), None);

    // The viewer is gone, and later someone at the computer ends the session.
    drop(session);
    for is_lost in [true, false] {
        until("nobody", || world.tray.status.borrow().connected.is_empty()).await;
        let (address, next) = ticket(&mut directory, &device).await;
        let session = Session::open(address, next, String::new(), wake());
        until("a session without a lock", || session.lock().is_some_and(|lock| !lock.locked)).await;
        take_control(&session).await;
        session.lock_input(true);
        until("the lock", || says_locked(&session) && keyboard.is_locked()).await;
        if is_lost {
            drop(session);
        } else {
            let number = world.tray.status.borrow().connected[0].session;
            world.tray.choices.send(Choice::Disconnect(number)).unwrap();
        }
        until("the end of the lock", || !keyboard.is_locked()).await;
    }
    until("nobody", || world.tray.status.borrow().connected.is_empty()).await;
    let (address, next) = ticket(&mut directory, &device).await;
    let session = Session::open(address, next, String::new(), wake());

    take_control(&session).await;

    // The viewer can hold Esc, but only the one at the computer counts.
    session.lock_input(true);
    until("the lock again", || says_locked(&session)).await;
    session.input().send(InputEvent::Key { code: keys::ESC, pressed: true }).unwrap();
    tokio::time::sleep(Duration::from_millis(3500)).await;
    assert!(says_locked(&session) && keyboard.is_locked());
    keyboard.press_esc(true);
    until("someone there to unlock it", || !says_locked(&session) && !keyboard.is_locked()).await;
    assert!(session.take_lock_reason().unwrap().contains("someone at the computer"));
    keyboard.press_esc(false);
    // They need time to end the session.
    session.lock_input(true);
    let mut reason = None;
    until("the refusal", || {
        reason = session.take_lock_reason();
        reason.is_some()
    })
    .await;
    assert!(reason.unwrap().contains("just unlocked") && !keyboard.is_locked());

    // Also not in another session.
    drop(session);
    until("nobody", || world.tray.status.borrow().connected.is_empty()).await;
    let (address, next) = ticket(&mut directory, &device).await;
    let session = Session::open(address, next, String::new(), wake());
    take_control(&session).await;
    session.lock_input(true);
    until("the refusal again", || session.take_lock_reason().is_some()).await;
    assert!(!keyboard.is_locked());
}

#[tokio::test(flavor = "multi_thread")]
async fn clipboard_goes_both_ways_only_while_shared() {
    let world = world(Access::Unattended, Answer::No).await;
    let mut directory = viewer(&world, &world.guest);
    let device = device_where(&mut directory, |d| d.online).await;
    let (address, ticket) = ticket(&mut directory, &device).await;
    let session = Session::open(address, ticket, String::new(), wake());
    until_in(&session, "a frame", || session.frames() > 0).await;

    // The simulated computer answers by copying the same text with "remote" and a number in front. The
    // number shows that nothing arrived there while sharing was off.
    session.share_clipboard(true);
    session.send_clipboard("no control".into());
    take_control(&session).await;
    session.send_clipboard("too early".into());
    let frames = session.frames();
    until_in(&session, "more frames", || session.frames() > frames + 10).await;
    assert_eq!(session.take_copied(), None);
    session.share_clipboard(true);
    let long = "ä".repeat(CLIPBOARD_LIMIT / 2 - 10);
    session.send_clipboard(long.clone());
    let mut copied = None;
    until("copied text", || {
        copied = session.take_copied();
        copied.is_some()
    })
    .await;
    assert!(copied == Some(format!("remote 1 {long}")), "unexpected text");

    session.share_clipboard(false);
    session.send_clipboard("private".into());
    let frames = session.frames();
    until_in(&session, "more frames", || session.frames() > frames + 10).await;
    assert_eq!(session.take_copied(), None);
    // Text over the limit is ignored rather than ending the session.
    session.share_clipboard(true);
    session.send_clipboard("x".repeat(CLIPBOARD_LIMIT + 1));
    session.send_clipboard("end".into());
    until("the last text", || session.take_copied() == Some("remote 2 end".into())).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn switching_screens() {
    let mut world = world(Access::Unattended, Answer::No).await;
    let mut directory = viewer(&world, &world.guest);
    let device = device_where(&mut directory, |d| d.online).await;
    let (address, ticket) = ticket(&mut directory, &device).await;
    let session = Session::open(address, ticket, String::new(), wake());
    until("two screens", || session.screens().all.len() == 2).await;
    assert_eq!(session.screens().selected, 0);
    until("the pointer", || session.pointer().is_some()).await;
    until("its shape", || session.cursor() == Cursor::ResizeHorizontal).await;

    take_control(&session).await;
    let held = InputEvent::Key { code: keys::LEFT_SHIFT, pressed: true };
    session.input().send(held).unwrap();
    assert_eq!(world.input.recv().await, Some(held));
    session.select_screen(1);
    let mut size = None;
    until("the other screen", || {
        size = session.take_picture().map(|picture| picture.image.resolution()).or(size);
        size == Some([800, 600])
    })
    .await;
    assert_eq!(session.screens().selected, 1);
    until("the shape on that screen", || session.cursor() == Cursor::Text).await;
    // Keys that were held for the first screen are let go.
    let released = InputEvent::Key { code: keys::LEFT_SHIFT, pressed: false };
    assert_eq!(world.input.recv().await, Some(released));

    // There is no such screen, so the first one counts.
    session.select_screen(7);
    until("the first screen", || session.take_picture().is_some_and(|p| p.image.resolution() == [1280, 720]))
        .await;
    assert_eq!(session.screens().selected, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_messages_arrive_or_are_refused() {
    let world = world(Access::Unattended, Answer::No).await;
    let mut directory = viewer(&world, &world.guest);
    let device = device_where(&mut directory, |d| d.online).await;
    let (address, ticket) = ticket(&mut directory, &device).await;
    let session = Session::open(address, ticket, "Anna".into(), wake());
    until("the session", || session.phase() == Phase::Active).await;
    let states = || session.chat().iter().filter(|m| m.own).map(|m| m.state).collect::<Vec<_>>();
    let answered = || states().iter().all(|state| *state != State::Sent);

    // The simulated person closes the window after the first one, and answers the second.
    for text in ["close", "hello"] {
        session.send_chat(ChatText::from(text.to_owned()));
        until("the answer", answered).await;
    }
    until("what they wrote", || session.chat().received() == 1).await;
    assert_eq!(session.chat().iter().next_back().unwrap().text.as_str(), "remote Anna hello");
    assert_eq!(states(), [State::Shown; 2]);

    // Far more than anybody can type. The rest is not lost in silence, and the session goes on.
    for number in 0..100 {
        session.send_chat(ChatText::from(number.to_string()));
    }
    until("all answers", answered).await;
    let refused = states().iter().filter(|s| **s == State::Failed(ChatProblem::TooFast)).count();
    assert!((60..100).contains(&refused), "{refused}");
    let frames = session.frames();
    until_in(&session, "more frames", || session.frames() > frames + 5).await;
}

/// Waits until every transfer is over and returns how they ended.
async fn finished(files: &Files) -> Vec<Status> {
    until("transfers", || files.view().transfers.iter().all(|transfer| transfer.status.is_over())).await;
    files.view().transfers.into_iter().map(|transfer| transfer.status).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn copying_files() {
    let world = world(Access::Unattended, Answer::No).await;
    let mut directory = viewer(&world, &world.guest);
    let device = device_where(&mut directory, |d| d.online).await;
    let (address, ticket) = ticket(&mut directory, &device).await;
    let session = Session::open(address, ticket, String::new(), wake());
    until("the session", || session.phase() == Phase::Active).await;

    let (here, there) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let there_path = there.path().to_str().unwrap().to_owned();
    let contents: Vec<u8> = (0..3_000_000).map(|i| (i % 251) as u8).collect();
    std::fs::create_dir(there.path().join("photos")).unwrap();
    std::fs::write(there.path().join("photos/a.jpg"), &contents).unwrap();
    let files = session.files(wake(), here.path().to_owned()).unwrap();

    files.open(Some(there_path.clone()));
    until("the listing", || !files.view().loading).await;
    let listing = files.view().listing;
    assert_eq!(listing.entries.len(), 1);
    files.download(listing.path_of("photos"), "photos".into());
    assert_eq!(finished(&files).await, [Status::Done(None)]);
    assert!(std::fs::read(here.path().join("photos/a.jpg")).unwrap() == contents);

    files.clear();
    files.upload(vec![here.path().join("photos/a.jpg")], there_path.clone());
    let status = finished(&files).await.remove(0);
    assert!(matches!(&status, Status::Failed(why) if why.contains("only whoever controls")), "{status:?}");
    assert!(!there.path().join("a.jpg").exists());
    take_control(&session).await;
    files.clear();
    files.upload(vec![here.path().join("photos/a.jpg")], there_path.clone());
    assert_eq!(finished(&files).await, [Status::Done(None)]);
    assert!(std::fs::read(there.path().join("a.jpg")).unwrap() == contents);
    // It appears without a click.
    until("the new file", || files.view().listing.entries.len() == 2).await;

    files.clear();
    files.download(listing.path_of("missing"), "missing".into());
    files.upload(vec![here.path().join("photos")], listing.path_of("missing"));
    for status in finished(&files).await {
        assert!(matches!(&status, Status::Failed(reason) if reason.contains("missing")), "{status:?}");
    }

    // The key is worth nothing after the session.
    drop(session);
    until("the end of the access", || {
        files.open(Some(there_path.clone()));
        std::thread::sleep(Duration::from_millis(50));
        files.view().error.is_some_and(|error| error.contains("session is over"))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sound_needs_an_open_session() {
    let world = world(Access::Unattended, Answer::No).await;
    let mut directory = viewer(&world, &world.guest);
    let device = device_where(&mut directory, |d| d.online).await;
    let (address, ticket) = ticket(&mut directory, &device).await;
    let refused = async |source: &Source| {
        let incoming = Mutex::new(Incoming::new().unwrap());
        let result = tokio::time::timeout(LIMIT, source.receive(&incoming)).await.unwrap();
        assert!(result.unwrap_err().to_string().contains("the session is over"));
        assert_eq!(incoming.lock().unwrap().waiting(), 0);
    };
    let guessed = Source::new(address.clone(), Secret::generate());
    refused(&guessed).await;

    let session = Session::open(address, ticket, String::new(), wake());
    until("the start", || session.phase() == Phase::Active).await;
    refused(&guessed).await;
    let source = session.sound().unwrap();
    let incoming = Arc::new(Mutex::new(Incoming::new().unwrap()));
    let receiving = tokio::spawn({
        let (source, incoming) = (source.clone(), incoming.clone());
        async move { source.receive(&incoming).await.unwrap_err() }
    });
    until("sound", || {
        let mut block = [[0.0; 2]; 480];
        incoming.lock().unwrap().read(&mut block, cleandesk_audio::RATE);
        block.iter().any(|sample| sample[0] > 0.4)
    })
    .await;

    // Someone at the computer ends the session. The sound stops too, and its key is worth nothing any more.
    let number = world.tray.status.borrow().connected[0].session;
    world.tray.choices.send(Choice::Disconnect(number)).unwrap();
    tokio::time::timeout(LIMIT, receiving).await.expect("goes on").unwrap();
    refused(&source).await;
}

fn is_over(session: &Session) -> bool {
    matches!(session.call(), CallState::Off | CallState::Over(_))
}

async fn next_question(phone: &OwnPhone, number: usize) {
    until("the question", || phone.questions() == (true, number)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_microphone_there_needs_a_yes_each_time() {
    let world = world(Access::Unattended, Answer::Always).await;
    let phone = &world.phone;
    let mut directory = viewer(&world, &world.guest);
    let device = device_where(&mut directory, |d| d.online).await;
    let (address, ticket) = ticket(&mut directory, &device).await;
    let session = Session::open(address, ticket, "Anna".into(), wake());
    until("the session", || session.phase() == Phase::Active).await;
    // The other computer closes it if it is not wanted.
    let refused = async |source: &Source| {
        let mut line = Line::open(source).await.unwrap();
        let answer = tokio::time::timeout(LIMIT, line.heard.recv()).await.unwrap();
        assert!(matches!(answer, Some(SoundMsg::Failed(_)) | None), "{answer:?}");
        assert!(!phone.is_recording());
    };
    let microphone = |expected: Microphone| match session.call() {
        CallState::On { microphone, .. } => microphone == expected,
        _ => false,
    };

    // The key of the session is not enough, without a call and while the question is open.
    let session_key = session.sound().unwrap();
    refused(&session_key).await;
    session.start_call();
    let needs_control =
        |state| matches!(state, CallState::Over(why) if why.contains("only whoever controls"));
    until("the refusal", || needs_control(session.call())).await;
    take_control(&session).await;
    session.start_call();
    next_question(phone, 1).await;
    refused(&session_key).await;
    phone.answer(false);
    until("the no", || matches!(session.call(), CallState::Over(_))).await;
    assert!(session.voice().is_none());

    // Whoever clicks on that in the tray can be the viewer. So the same question comes, and then the viewer is asked.
    let number = world.tray.status.borrow().connected[0].session;
    world.tray.choices.send(Choice::Call(number)).unwrap();
    next_question(phone, 2).await;
    phone.answer(true);
    until("the offer", || session.call() == CallState::Offered).await;
    refused(&session_key).await;
    // What the computer plays goes on until both sides talk.
    let incoming = Mutex::new(Incoming::new().unwrap());
    let playing = async || {
        let result = tokio::time::timeout(Duration::from_millis(500), session_key.receive(&incoming)).await;
        result.map_or(String::new(), |result| result.unwrap_err().to_string())
    };
    assert_eq!(playing().await, "");
    session.accept_call();
    until("the call", || microphone(Microphone::Starting)).await;
    assert!(playing().await.contains("during a call"));
    refused(&session_key).await;
    let source = session.voice().unwrap();
    let mut line = Line::open(&source).await.unwrap();
    until("the microphone", || phone.is_recording() && microphone(Microphone::On)).await;
    let heard = async |line: &mut Line| {
        while !matches!(line.heard.recv().await.expect("the call ended"), SoundMsg::Packet(_)) {}
    };
    tokio::time::timeout(LIMIT, heard(&mut line)).await.unwrap();
    // Only one connection gets it.
    let mut another = Line::open(&source).await.unwrap();
    assert!(matches!(another.heard.recv().await, Some(SoundMsg::Failed(_)) | None));

    // Once someone there has turned it off, a click there is not enough to turn it on again.
    phone.press(Button::TurnOff);
    until("silence", || !phone.is_recording() && microphone(Microphone::Muted)).await;
    for (number, answer) in [(3, false), (4, true)] {
        phone.press(Button::TurnOn);
        next_question(phone, number).await;
        assert!(!phone.is_recording());
        phone.answer(answer);
        if answer {
            until("the microphone again", || phone.is_recording()).await;
        } else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert!(!phone.is_recording() && microphone(Microphone::Muted));
        }
    }
    phone.press(Button::HangUp);
    until("the end", || !phone.is_recording() && is_over(&session)).await;
    assert_eq!(playing().await, "");

    // Each call needs another yes, and has a key of its own. A connection for the one before can still be on its way.
    let mut before = source;
    for number in [5, 6] {
        // Does nothing until the other computer has heard of the end of the one before.
        until("the next question", || {
            if is_over(&session) {
                session.start_call();
            }
            phone.questions() == (true, number)
        })
        .await;
        assert!(!phone.is_recording());
        phone.answer(true);
        until("the call", || session.voice().is_some()).await;
        refused(&before).await;
        before = session.voice().unwrap();
        if number == 5 {
            session.end_call();
        }
    }
    let _line = Line::open(&before).await.unwrap();
    until("the microphone", || phone.is_recording()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_viewer_cannot_answer_for_the_other_side() {
    let mut world = world(Access::Unattended, Answer::Always).await;
    let phone = world.phone.clone();
    let mut directory = viewer(&world, &world.guest);
    let device = device_where(&mut directory, |d| d.online).await;
    let (address, first) = ticket(&mut directory, &device).await;
    let session = Session::open(address, first, String::new(), wake());
    until("the lock", || session.lock().is_some()).await;
    take_control(&session).await;
    session.lock_input(true);
    until("the lock", || world.keyboard.is_locked()).await;
    let enter = |pressed| InputEvent::Key { code: keys::ENTER, pressed };
    let click = |pressed| InputEvent::PointerButton { button: MouseButton::Left, pressed };
    session.input().send(enter(true)).unwrap();
    session.input().send(click(true)).unwrap();
    until("the click", || world.input.try_recv() == Ok(click(true))).await;

    session.start_call();
    next_question(&phone, 1).await;
    // Whoever is there can answer, and nothing is held down any more that would.
    assert!(!world.keyboard.is_locked());
    until("the reason", || session.take_lock_reason().is_some_and(|reason| reason.contains("a call"))).await;
    let released = [world.input.try_recv().unwrap(), world.input.try_recv().unwrap()];
    assert!(released.contains(&enter(false)) && released.contains(&click(false)), "{released:?}");
    for _ in 0..20 {
        for event in [enter(true), enter(false), click(true), click(false)] {
            session.input().send(event).unwrap();
        }
        session.lock_input(true);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(phone.questions() == (true, 1) && !phone.is_fooled() && !world.keyboard.is_locked());
    let others: Vec<_> = std::iter::from_fn(|| world.input.try_recv().ok()).collect();
    assert!(others.iter().all(|event| *event == InputEvent::ReleaseAll), "{others:?}");
    // Neither can they be locked during the call, because then nobody there could end it.
    phone.answer(true);
    until("the call", || matches!(session.call(), CallState::On { .. })).await;
    session.lock_input(true);
    until("the refusal", || session.take_lock_reason().is_some()).await;
    assert!(!world.keyboard.is_locked());
    session.input().send(click(true)).unwrap();
    until("the next click", || world.input.try_recv() == Ok(click(true))).await;

    // They are asked only once their keyboard and mouse really work. If that does not happen, there is no call.
    session.end_call();
    let mut asked = 1;
    for gets_free in [true, false] {
        until("no call", || is_over(&session)).await;
        // It takes a moment until the other computer knows that too.
        until("the lock", || {
            session.lock_input(true);
            std::thread::sleep(Duration::from_millis(20));
            world.keyboard.is_locked()
        })
        .await;
        world.keyboard.get_stuck(true);
        session.lock_input(false);
        session.start_call();
        tokio::time::sleep(Duration::from_millis(1000)).await;
        assert!(phone.questions().1 == asked && world.keyboard.is_locked());
        if gets_free {
            world.keyboard.get_stuck(false);
            asked += 1;
            next_question(&phone, asked).await;
            assert!(!world.keyboard.is_locked());
            session.end_call();
        } else {
            let stays_locked = |state| matches!(state, CallState::Over(why) if why.contains("stay locked"));
            until("the reason", || stays_locked(session.call())).await;
            assert_eq!(phone.questions().1, asked);
            world.keyboard.get_stuck(false);
        }
    }
    drop(session);
    until("nobody", || world.tray.status.borrow().connected.is_empty()).await;

    // A viewer that is not ours, and that tries to slip a click in between two questions.
    let (address, second) = ticket(&mut directory, &device).await;
    let open = ViewerToAgent::Open { ticket: second, name: String::new() };
    let (mut reader, mut writer) = net::open(&address, SESSION_VERSION, &open).await.unwrap();
    write_msg(&mut writer, &ViewerToAgent::Control(ControlWish::Take)).await.unwrap();
    let reading = tokio::spawn(async move {
        let mut asked = 0;
        while let Ok(msg) = read_msg::<AgentToViewer>(&mut reader, VIDEO_LIMIT).await {
            match msg {
                AgentToViewer::Call(CallState::Asking) => asked += 1,
                AgentToViewer::Call(CallState::Offered | CallState::On { .. }) => panic!("answered"),
                _ => {}
            }
        }
        asked
    });
    let before = phone.questions().1;
    for round in 0..1000 {
        for msg in [
            ViewerToAgent::Call(CallRequest::Start),
            ViewerToAgent::Input(click(true)),
            ViewerToAgent::Input(click(false)),
            ViewerToAgent::Call(CallRequest::End),
            ViewerToAgent::Ack,
        ] {
            write_msg(&mut writer, &msg).await.unwrap();
        }
        // Many at once, and now and then for a while, and until the question has opened.
        if round % 200 == 0 {
            let (asked, started) = (phone.questions().1, Instant::now());
            let mut clicks = 0;
            while clicks < 60 || phone.questions().1 == asked {
                assert!(started.elapsed() < LIMIT, "no question");
                // Again, because the computer ignores it while there are too many.
                if clicks % 60 == 0 {
                    write_msg(&mut writer, &ViewerToAgent::Call(CallRequest::Start)).await.unwrap();
                }
                for pressed in [true, false] {
                    write_msg(&mut writer, &ViewerToAgent::Input(click(pressed))).await.unwrap();
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                clicks += 1;
            }
        }
    }
    drop(writer);
    let asked = tokio::time::timeout(LIMIT, reading).await.unwrap().unwrap();
    assert!(asked > 20 && phone.questions().1 > before + 3, "{asked} {:?}", phone.questions());
    assert!(!phone.is_fooled() && !phone.is_recording());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_microphone_goes_off_with_the_session() {
    let world = world(Access::Unattended, Answer::No).await;
    let phone = &world.phone;
    let mut directory = viewer(&world, &world.guest);
    let device = device_where(&mut directory, |d| d.online).await;
    for (number, end) in
        ["the viewer is gone", "someone there ends it", "the line is lost"].into_iter().enumerate()
    {
        until("nobody", || world.tray.status.borrow().connected.is_empty()).await;
        let (address, ticket) = ticket(&mut directory, &device).await;
        let session = Session::open(address, ticket, String::new(), wake());
        until("the session", || session.phase() == Phase::Active).await;
        take_control(&session).await;
        session.start_call();
        next_question(phone, number + 1).await;
        phone.answer(true);
        until("the call", || matches!(session.call(), CallState::On { .. })).await;
        let line = Line::open(&session.voice().unwrap()).await.unwrap();
        until("the microphone", || phone.is_recording()).await;
        match number {
            0 => drop(session),
            1 => {
                let session = world.tray.status.borrow().connected[0].session;
                world.tray.choices.send(Choice::Disconnect(session)).unwrap();
            }
            _ => {
                drop(line);
                until("the end of the call", || is_over(&session)).await;
            }
        }
        until(end, || !phone.is_recording()).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn drawing_on_the_screen() {
    let world = world(Access::Unattended, Answer::No).await;
    let mut directory = viewer(&world, &world.guest);
    let device = device_where(&mut directory, |d| d.online).await;
    let (address, ticket) = ticket(&mut directory, &device).await;
    let session = Session::open(address, ticket, "Anna".into(), wake());
    // The color in the middle of the picture, where nothing else moves by.
    let is_ours = || {
        let color = session.everyone().color().rgb();
        session.take_picture().map(|picture| {
            let pixel = &picture.image.as_raw()[(600 * 1280 + 480) * 4..][..3];
            pixel.iter().zip(color).all(|(part, expected)| part.abs_diff(expected) < 40)
        })
    };
    let position = |x: u32, y: u32| ((x * 65535 / 1279) as u16, (y * 65535 / 719) as u16);
    until("a picture", || is_ours() == Some(false)).await;
    session.mark(Mark::Start { shape: Shape::Line, fades: false, at: position(400, 600) });
    session.mark(Mark::Extend(vec![position(560, 600)]));
    until("the line", || is_ours() == Some(true)).await;
    session.mark(Mark::Clear);
    until("no line", || is_ours() == Some(false)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_person_at_the_computer_decides() {
    let world = world(Access::Unattended, Answer::No).await;
    let status = || world.tray.status.borrow().clone();
    let choose = |choice| world.tray.choices.send(choice).unwrap();
    let mut directory = viewer(&world, &world.admin);
    let device = device_where(&mut directory, |d| d.online && !d.locked).await;
    until("the status", || status().online && status().access == Some(Access::Unattended)).await;

    // They see who is connected and can end it.
    let (address, first) = ticket(&mut directory, &device).await;
    let session = Session::open(address, first, "Anna".into(), wake());
    until_in(&session, "a frame", || session.frames() > 0).await;
    let person = status().connected.remove(0);
    assert_eq!((person.name.as_str(), person.viewer.as_str()), ("Anna", "admin"));
    let number = person.session;
    // From a menu that was opened during another session.
    choose(Choice::Disconnect(number + 1));
    choose(Choice::Disconnect(number));
    ends_because(&session, "ended at the computer").await;
    until("nobody", || status().connected.is_empty()).await;

    // It also counts for someone who is just about to connect.
    let (address, waiting) = ticket(&mut directory, &device).await;
    choose(Choice::Access(Access::Ask));
    until("the choice", || status().access == Some(Access::Ask)).await;
    let session = Session::open(address, waiting, String::new(), wake());
    ends_because(&session, "declined").await;

    // An admin cannot take it back.
    device_where(&mut directory, |d| d.locked && d.access == Access::Ask).await;
    let id = device.id.clone();
    directory.send(ViewerToServer::SetAccess { device: id.clone(), access: Access::Unattended });
    let reason = next(&mut directory, |event| match event {
        Event::Message(ServerToViewer::Rejected(reason)) => Some(reason),
        _ => None,
    })
    .await;
    assert!(reason.contains("only they"), "{reason}");
    let (address, second) = ticket(&mut directory, &device).await;
    let session = Session::open(address, second, String::new(), wake());
    ends_because(&session, "declined").await;
    // It is kept on the computer itself.
    let saved = std::fs::read_to_string(world.config.path().join("agent.json")).unwrap();
    assert!(saved.contains("\"ask_first\": true"), "{saved}");

    // They can give it back, and then an admin can change it.
    choose(Choice::Access(Access::Unattended));
    device_where(&mut directory, |d| !d.locked && d.access == Access::Unattended).await;
    until("the confirmation", || !status().locked && status().access == Some(Access::Unattended)).await;
    directory.send(ViewerToServer::SetAccess { device: id, access: Access::Ask });
    device_where(&mut directory, |d| !d.locked && d.access == Access::Ask).await;
    until("the change", || status().access == Some(Access::Ask)).await;

    // It also counts if the computer was enrolled again, and the agent does not know yet.
    let path = world.config.path().join("agent.json");
    let saved = || cleandesk_agent::Config::load(&path).unwrap();
    // First, or the file would still say what was chosen before.
    until("what they gave back to be saved", || !saved().ask_first).await;
    cleandesk_agent::Config { id: "new".into(), ..saved() }.enrol(&path).unwrap();
    choose(Choice::Access(Access::Ask));
    until("the choice in the file", || saved().ask_first).await;
    assert_eq!(saved().id, "new");
}

#[tokio::test(flavor = "multi_thread")]
async fn quitting_ends_the_session_but_asks_first() {
    for answer in [Answer::No, Answer::Once] {
        let mut world = world(Access::Unattended, answer).await;
        let mut directory = viewer(&world, &world.admin);
        let device = device_where(&mut directory, |d| d.online).await;
        let (address, ticket) = ticket(&mut directory, &device).await;
        let session = Session::open(address, ticket, "Anna".into(), wake());
        until_in(&session, "a frame", || session.frames() > 0).await;
        take_control(&session).await;
        session.input().send(InputEvent::Key { code: 30, pressed: true }).unwrap();
        until("the key", || matches!(world.input.try_recv(), Ok(InputEvent::Key { pressed: true, .. })))
            .await;

        world.tray.choices.send(Choice::Quit).unwrap();
        // Nothing that they hold may answer the question.
        until("the release", || matches!(world.input.try_recv(), Ok(InputEvent::Key { pressed: false, .. })))
            .await;
        if answer == Answer::No {
            // Nothing happens. Afterwards nobody has to be asked any more.
            tokio::time::sleep(Duration::from_millis(1000)).await;
            assert!(!world.agent.is_finished() && !world.tray.status.borrow().closing);
            drop(session);
            until("nobody", || world.tray.status.borrow().connected.is_empty()).await;
            world.tray.choices.send(Choice::Quit).unwrap();
        } else {
            ends_because(&session, "ended at the computer").await;
        }
        until("the end", || world.agent.is_finished()).await;
        assert!(world.tray.status.borrow().closing);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_is_connected_cannot_be_let_in_for_good() {
    let world = world(Access::Unattended, Answer::Once).await;
    let status = || world.tray.status.borrow().clone();
    let choose = |choice| world.tray.choices.send(choice).unwrap();
    let mut directory = viewer(&world, &world.guest);
    let device = device_where(&mut directory, |d| d.online).await;
    choose(Choice::Access(Access::Ask));
    device_where(&mut directory, |d| d.locked).await;
    let (address, ticket) = ticket(&mut directory, &device).await;
    let session = Session::open(address, ticket, String::new(), wake());
    until_in(&session, "a frame", || session.frames() > 0).await;

    // As from a menu that was opened before. Ending the session comes after it, so it was handled by then.
    choose(Choice::Access(Access::Unattended));
    choose(Choice::Disconnect(status().connected[0].session));
    ended(&session).await;
    until("nobody", || status().connected.is_empty()).await;
    assert!(status().locked && !status().releasing);

    // Without anybody connected, it works.
    choose(Choice::Access(Access::Unattended));
    until("the confirmation", || !status().locked).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn always_allowing_someone() {
    let mut world = world(Access::Ask, Answer::Always).await;
    let guest_id = world.db.viewer(&world.guest).unwrap().unwrap().id;
    let allowed = |world: &World| world.tray.status.borrow().always_allowed.clone();
    let mut admin = viewer(&world, &world.admin);
    let mut guest = viewer(&world, &world.guest);
    let device = device_where(&mut guest, |d| d.online && !d.always_allowed).await;
    /// Connects, sees something and leaves.
    async fn visit(world: &World, directory: &mut Directory, device: &Device) {
        let (address, ticket) = ticket(directory, device).await;
        // A name that they chose themselves, which must not end up in the list.
        let session = Session::open(address, ticket, "The boss".into(), wake());
        until_in(&session, "a frame", || session.frames() > 0).await;
        drop(session);
        until("nobody", || world.tray.status.borrow().connected.is_empty()).await;
    }
    visit(&world, &mut guest, &device).await;
    assert_eq!(allowed(&world).iter().map(|person| person.name.as_str()).collect::<Vec<_>>(), ["guest"]);
    device_where(&mut guest, |d| d.always_allowed && d.access == Access::Ask).await;
    // It is about that person only.
    let shown = device_where(&mut admin, |d| d.online).await;
    assert!(!shown.always_allowed);

    // From here on, the computer says no to everyone it has to ask about.
    let restart = |world: &mut World, answer| {
        world.agent.abort();
        let path = world.config.path().join("agent.json");
        let config = cleandesk_agent::Config::load(&path).unwrap();
        async move {
            let (tray_tx, mut trays) = mpsc::unbounded_channel();
            let input = mpsc::unbounded_channel().0;
            let (keyboard, phone) = (OwnKeyboard::default(), OwnPhone::default());
            let backend = Backend::TestPattern { people: 1, answer, input, tray: tray_tx, keyboard, phone };
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let agent =
                tokio::spawn(cleandesk_agent::run(config, path, ready(listener), backend)).abort_handle();
            (agent, trays.recv().await.unwrap())
        }
    };
    let restarted = restart(&mut world, Answer::No);
    device_where(&mut guest, |d| !d.online).await;
    (world.agent, world.tray) = restarted.await;
    device_where(&mut guest, |d| d.online).await;
    visit(&world, &mut guest, &device).await;
    // Also if someone there chose to be asked about everyone else.
    world.tray.choices.send(Choice::Access(Access::Ask)).unwrap();
    device_where(&mut guest, |d| d.locked).await;
    visit(&world, &mut guest, &device).await;
    device_where(&mut admin, |d| d.online && d.locked).await;
    let (address, other) = ticket(&mut admin, &device).await;
    ends_because(&Session::open(address, other, "guest".into(), wake()), "declined").await;

    // Only those who can share the computer can take it back from afar, also while it is offline.
    let ask_again = ViewerToServer::AskAgain { device: device.id.clone(), person: guest_id.clone() };
    guest.send(ask_again.clone());
    rejected(&mut guest).await;
    let restarted = restart(&mut world, Answer::No);
    device_where(&mut admin, |d| !d.online).await;
    admin.send(ask_again);
    device_where(&mut guest, |d| !d.online && !d.always_allowed).await;
    (world.agent, world.tray) = restarted.await;
    until("the computer to hear of it", || allowed(&world).is_empty()).await;
    device_where(&mut guest, |d| d.online && !d.always_allowed).await;
    let (address, asked) = ticket(&mut guest, &device).await;
    ends_because(&Session::open(address, asked, String::new(), wake()), "declined").await;
    until("that to be saved", || {
        let saved = cleandesk_agent::Config::load(&world.config.path().join("agent.json")).unwrap();
        saved.ask_first && saved.always_allowed.is_empty()
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn asking_again_is_chosen_in_the_tray() {
    let world = world(Access::Ask, Answer::Always).await;
    let status = || world.tray.status.borrow().clone();
    let mut guest = viewer(&world, &world.guest);
    let device = device_where(&mut guest, |d| d.online).await;
    let (address, first) = ticket(&mut guest, &device).await;
    let session = Session::open(address, first, String::new(), wake());
    until_in(&session, "a frame", || session.frames() > 0).await;
    device_where(&mut guest, |d| d.always_allowed).await;
    // Takes effect the next time, also if they had a ticket already.
    let (address, second) = ticket(&mut guest, &device).await;
    world.tray.choices.send(Choice::AskAgain(status().always_allowed[0].number)).unwrap();
    device_where(&mut guest, |d| !d.always_allowed).await;
    assert!(!matches!(session.phase(), Phase::Ended(_)));
    drop(session);
    until("nobody", || status().connected.is_empty()).await;
    let session = Session::open(address, second, String::new(), wake());
    until_in(&session, "a frame", || session.frames() > 0).await;
    // It was asked, because the answer was "always" again.
    until("the answer", || status().always_allowed.len() == 1).await;

    // Whoever is removed on the server's command line is gone from the menu too.
    device_where(&mut guest, |d| d.always_allowed).await;
    world.db.remove_viewer("guest").unwrap();
    until("the menu", || status().always_allowed.is_empty()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_computer_that_comes_back_hears_first_whom_to_ask_about() {
    let world = world(Access::Ask, Answer::No).await;
    let token = world.db.add_viewer("Anna", false).unwrap();
    let anna_id = world.db.viewer(&token).unwrap().unwrap().id;
    let guest_id = world.db.viewer(&world.guest).unwrap().unwrap().id;
    let code = world.db.create_code(Purpose::Computer).unwrap().0;
    let config = cleandesk_agent::enroll(&world.server, code, "den".into(), Access::Ask).await.unwrap();
    world.db.share("guest", "den", true).unwrap();
    world.db.set_owner(&config.id, Some(&anna_id)).unwrap();
    let connect = async || {
        let (id, key) = (config.id.clone(), config.key.clone());
        let (os, address, version) = ("Linux".into(), "127.0.0.1:1".into(), "1.0.0".into());
        let login = Login::Agent { id, key, os, address, locked: true, version };
        net::ask::<_, LoginReply>(&world.server, DIRECTORY_VERSION, &login).await.unwrap().1
    };
    let (from_server, mut to_server) = connect().await;
    write_msg(&mut to_server, &AgentToServer::AlwaysAllowed(vec![guest_id.clone()])).await.unwrap();
    let mut guest = viewer(&world, &world.guest);
    device_where(&mut guest, |d| d.name == "den" && d.online && d.always_allowed).await;
    drop((from_server, to_server));
    device_where(&mut guest, |d| d.name == "den" && !d.online).await;

    // Its owner may take it back, also where only admins share.
    world.db.change_setting(ServerSetting::MembersShare(false)).unwrap();
    let mut anna = viewer(&world, &token);
    message(&mut anna, |message| match message {
        ServerToViewer::People(people) => {
            assert_eq!(people.iter().map(|person| &person.id).collect::<Vec<_>>(), [&guest_id]);
            Some(())
        }
        _ => None,
    })
    .await;
    anna.send(ViewerToServer::AskAgain { device: config.id.clone(), person: guest_id.clone() });
    device_where(&mut guest, |d| d.name == "den" && !d.always_allowed).await;

    // It has not said anything yet when someone wants to connect.
    let (mut from_server, mut to_server) = connect().await;
    device_where(&mut guest, |d| d.name == "den" && d.online).await;
    guest.send(ViewerToServer::Connect { device: config.id.clone() });
    let mut heard = false;
    loop {
        match read_msg(&mut from_server, CONTROL_LIMIT).await.unwrap() {
            ServerToAgent::AskAgain(people) => heard = people.contains(&guest_id),
            ServerToAgent::Offer { offer, person, .. } => {
                assert!(heard && person == guest_id);
                write_msg(&mut to_server, &AgentToServer::OfferReady { offer }).await.unwrap();
                break;
            }
            _ => {}
        }
    }
    let outcome = async |guest: &mut Directory| {
        message(guest, |message| match message {
            ServerToViewer::ConnectReady { .. } => Some(Ok(())),
            ServerToViewer::ConnectFailed { reason, .. } => Some(Err(reason)),
            _ => None,
        })
        .await
    };
    outcome(&mut guest).await.unwrap();

    // The choice is made there once more, and taken back between the offer and the ticket.
    write_msg(&mut to_server, &AgentToServer::AlwaysAllowed(vec![])).await.unwrap();
    write_msg(&mut to_server, &AgentToServer::AlwaysAllowed(vec![guest_id.clone()])).await.unwrap();
    device_where(&mut guest, |d| d.name == "den" && d.always_allowed).await;
    guest.send(ViewerToServer::Connect { device: config.id.clone() });
    let offer = loop {
        if let ServerToAgent::Offer { offer, .. } = read_msg(&mut from_server, CONTROL_LIMIT).await.unwrap() {
            break offer;
        }
    };
    world.db.ask_again(&config.id, &guest_id).unwrap();
    write_msg(&mut to_server, &AgentToServer::OfferReady { offer }).await.unwrap();
    let reason = outcome(&mut guest).await.unwrap_err();
    assert!(reason.contains("try again"), "{reason}");
}

/// Waits for a message from the server that `pick` accepts.
async fn message<T>(directory: &mut Directory, mut pick: impl FnMut(ServerToViewer) -> Option<T>) -> T {
    next(directory, |event| match event {
        Event::Message(message) => pick(message),
        _ => None,
    })
    .await
}

async fn rejected(directory: &mut Directory) -> String {
    message(directory, |message| match message {
        ServerToViewer::Rejected(reason) => Some(reason),
        _ => None,
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn inviting_someone_and_making_them_an_admin() {
    let world = world(Access::Unattended, Answer::No).await;
    let mut admin = viewer(&world, &world.admin);
    admin.send(ViewerToServer::CreateCode(Purpose::Person));
    let code = message(&mut admin, |message| match message {
        ServerToViewer::Code { purpose: Purpose::Person, code, minutes: 60 } => Some(code),
        _ => None,
    })
    .await;
    let taken = join(&world.server, code.clone(), "Guest".into()).await.unwrap_err().to_string();
    assert!(taken.contains("already someone called"), "{taken}");
    let token = join(&world.server, code.clone(), "Anna".into()).await.unwrap();
    assert!(join(&world.server, code, "Ben".into()).await.unwrap_err().to_string().contains("used"));

    let mut anna = viewer(&world, &token);
    let you = next(&mut anna, |event| match event {
        Event::Connected(you) => Some(you),
        _ => None,
    })
    .await;
    assert!(you.name == "Anna" && !you.admin);
    // Those who are not admins cannot help themselves.
    for request in [
        ViewerToServer::SetAdmin { person: you.id.clone(), admin: true },
        ViewerToServer::CreateCode(Purpose::Person),
        ViewerToServer::RemovePerson { person: you.id.clone() },
        ViewerToServer::ChangeSetting(ServerSetting::OfferUpdates(false)),
    ] {
        anna.send(request);
        assert!(rejected(&mut anna).await.contains("only an admin"));
    }

    // While she is connected.
    let id = you.id;
    admin.send(ViewerToServer::SetAdmin { person: id.clone(), admin: true });
    message(&mut anna, |message| matches!(message, ServerToViewer::You(you) if you.admin).then_some(()))
        .await;
    let info = message(&mut anna, |message| match message {
        ServerToViewer::Server(info) => Some(info),
        _ => None,
    })
    .await;
    assert_eq!((info.address, info.settings), (world.server.clone(), ServerSettings::default()));
    let device = device_where(&mut anna, |d| d.online).await;
    assert_eq!(device.version.as_deref(), Some(env!("CARGO_PKG_VERSION")));

    admin.send(ViewerToServer::SetAdmin { person: id.clone(), admin: false });
    message(&mut anna, |message| {
        matches!(message, ServerToViewer::Directory(devices) if devices.is_empty()).then_some(())
    })
    .await;
    // The viewer forgets everything then, so it is told again what it may still see, even if that is the same.
    world.db.share("Anna", "test pc", true).unwrap();
    device_where(&mut anna, |d| d.online).await;
    admin.send(ViewerToServer::SetAdmin { person: id.clone(), admin: true });
    message(&mut anna, |message| matches!(message, ServerToViewer::You(you) if you.admin).then_some(()))
        .await;
    admin.send(ViewerToServer::SetAdmin { person: id.clone(), admin: false });
    message(&mut anna, |message| matches!(message, ServerToViewer::You(you) if !you.admin).then_some(()))
        .await;
    device_where(&mut anna, |d| d.online).await;
    admin.send(ViewerToServer::RemovePerson { person: id });
    next(&mut anna, |event| matches!(event, Event::Refused(_)).then_some(())).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn owners_share_their_computer() {
    let world = world(Access::Unattended, Answer::No).await;
    let token = world.db.add_viewer("Anna", false).unwrap();
    let anna_id = world.db.viewer(&token).unwrap().unwrap().id;
    let guest_id = world.db.viewer(&world.guest).unwrap().unwrap().id;
    let mut admin = viewer(&world, &world.admin);
    let mut guest = viewer(&world, &world.guest);
    let device = device_where(&mut admin, |d| d.online).await.id;
    device_where(&mut guest, |d| d.online).await;
    let mut anna = viewer(&world, &token);
    let share = |shared| ViewerToServer::Share { device: device.clone(), person: guest_id.clone(), shared };
    anna.send(share(false));
    rejected(&mut anna).await;

    admin.send(ViewerToServer::SetOwner { device: device.clone(), owner: Some(anna_id.clone()) });
    device_where(&mut anna, |d| d.owner.as_ref() == Some(&anna_id)).await;
    anna.send(share(false));
    message(&mut guest, |message| {
        matches!(message, ServerToViewer::Directory(devices) if devices.is_empty()).then_some(())
    })
    .await;
    anna.send(share(true));
    let shared = device_where(&mut guest, |d| d.online).await;
    assert_eq!(shared.owner, None);

    admin.send(ViewerToServer::ChangeSetting(ServerSetting::MembersShare(false)));
    message(&mut anna, |message| matches!(message, ServerToViewer::You(you) if !you.may_share).then_some(()))
        .await;
    anna.send(share(false));
    rejected(&mut anna).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn codes_cannot_be_guessed() {
    let world = world(Access::Ask, Answer::No).await;
    for _ in 0..10 {
        let wrong = join(&world.server, Secret::generate_code(), "Anna".into()).await.unwrap_err();
        assert!(wrong.to_string().contains("wrong, used"), "{wrong}");
    }
    // Not even with the right one, for either purpose.
    let (code, _) = world.db.create_code(Purpose::Person).unwrap();
    let refused = join(&world.server, code, "Anna".into()).await.unwrap_err().to_string();
    assert!(refused.contains("too many"), "{refused}");
    let (code, _) = world.db.create_code(Purpose::Computer).unwrap();
    let refused = cleandesk_agent::enroll(&world.server, code, "pc".into(), Access::Ask).await.unwrap_err();
    assert!(refused.to_string().contains("too many"), "{refused}");
}

#[tokio::test(flavor = "multi_thread")]
async fn joining_a_newer_server_says_so() {
    // The viewer then looks for updates there.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = listener.local_addr().unwrap().to_string();
    tokio::spawn(net::listen(listener, DIRECTORY_VERSION + 1, |_: Login, _, _| async { Ok(()) }));
    let error = join(&server, Secret::generate_code(), "Anna".into()).await.unwrap_err();
    assert!(error.is::<net::VersionMismatch>(), "{error:#}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_computer_with_another_version_says_which_one_is_older() {
    for (theirs, is_older) in [(SESSION_VERSION - 1, true), (SESSION_VERSION + 1, false)] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        tokio::spawn(net::listen(listener, theirs, |_: ViewerToAgent, _, _| async { Ok(()) }));
        let session = Session::open(address, Secret::generate(), "Anna".into(), wake());
        until("the end", || matches!(session.phase(), Phase::OtherVersion(_))).await;
        let Phase::OtherVersion(mismatch) = session.phase() else { unreachable!() };
        assert_eq!((mismatch.ours, mismatch.theirs), (SESSION_VERSION, theirs));
        assert_eq!(mismatch.other_is_older(), is_older);
    }
}

/// Starts a session of the one with this token, who calls themselves like this.
async fn connect(world: &World, token: &Secret, name: &str) -> Session {
    let mut directory = viewer(world, token);
    let device = device_where(&mut directory, |d| d.online).await;
    let (address, ticket) = ticket(&mut directory, &device).await;
    Session::open(address, ticket, name.into(), wake())
}

/// Three people who are connected to the same computer: an admin, a guest, and Cleo.
async fn three(world: &World) -> [Session; 3] {
    let cleo = world.db.add_viewer("cleo", false).unwrap();
    world.db.share("cleo", "test pc", true).unwrap();
    let mut sessions = Vec::new();
    for (token, name) in [(&world.admin, "Admin"), (&world.guest, "Guest"), (&cleo, "Cleo")] {
        let session = connect(world, token, name).await;
        until_in(&session, &format!("a frame for {name}"), || session.frames() > 0).await;
        sessions.push(session);
    }
    for session in &sessions {
        until_in(session, "everyone", || session.everyone().people.len() == 3).await;
    }
    sessions.try_into().ok().unwrap()
}

/// The names of who controls and of those who wait for it.
fn who(session: &Session) -> (Option<String>, Vec<String>) {
    let everyone = session.everyone();
    let name = |number| everyone.people.iter().find(|p| p.number == number).unwrap().name.clone();
    (everyone.controls.map(name), everyone.requests.iter().map(|request| name(request.by)).collect())
}

/// What the person who controls says to the only request.
async fn answer(session: &Session, hand_over: bool) {
    until("a request", || session.everyone().requests.len() == 1).await;
    let request = session.everyone().requests[0].number;
    session.control(ControlWish::Answer { request, hand_over });
}

/// The next event that is not only there to wait for the ones before.
async fn next_input(world: &mut World) -> InputEvent {
    let next = async {
        loop {
            match world.input.recv().await.unwrap() {
                InputEvent::ReleaseAll => {}
                event => return event,
            }
        }
    };
    tokio::time::timeout(LIMIT, next).await.expect("nothing happens there")
}

#[tokio::test(flavor = "multi_thread")]
async fn four_people_at_one_computer() {
    let mut world = world_for(MOST_PEOPLE, Access::Ask, Answer::Once).await;
    let choose = |choice| world.tray.choices.send(choice).unwrap();
    let connected = || -> Vec<_> {
        let people = world.tray.status.borrow().connected.clone();
        people.into_iter().map(|person| (person.name, person.viewer)).collect()
    };
    let is = |people: &[(&str, &str)]| {
        connected() == people.iter().map(|&(name, viewer)| (name.into(), viewer.into())).collect::<Vec<_>>()
    };
    let add = |name: &str| {
        let token = world.db.add_viewer(name, false).unwrap();
        world.db.share(name, "test pc", true).unwrap();
        token
    };
    let [admin, guest, cleo] = three(&world).await;
    // Calls themselves like somebody else. At the computer, they can be told apart.
    let (dora, eve) = (add("dora"), add("eve"));
    let fourth = connect(&world, &dora, "Admin").await;
    until_in(&fourth, "a frame", || fourth.frames() > 0).await;
    until("four", || [&admin, &guest, &cleo, &fourth].iter().all(|s| s.everyone().people.len() == 4)).await;
    assert!(is(&[("Admin", "admin"), ("Guest", "guest"), ("Cleo", "cleo"), ("Admin", "dora")]));
    ends_because(&connect(&world, &eve, "Eve").await, "4 people are connected").await;

    // They work together.
    take_control(&guest).await;
    guest.input().send(InputEvent::Key { code: keys::A, pressed: true }).unwrap();
    fourth.control(ControlWish::Take);
    answer(&guest, true).await;
    until("control", || fourth.has_control()).await;
    cleo.send_chat(ChatText::from("hello".to_owned()));
    for session in [&admin, &guest, &fourth] {
        until("the message", || read(session).contains(&(Some("Cleo".into()), "hello".into()))).await;
    }
    fourth.start_call();
    next_question(&world.phone, 1).await;
    until("no second call", || world.tray.status.borrow().calling).await;
    world.phone.answer(false);
    until("the next one", || !world.tray.status.borrow().calling).await;

    // Somebody who is back before the computer knows that they were gone. Nobody else has to go for that, and what was
    // theirs does not wait for the old session.
    let back = connect(&world, &dora, "Dora").await;
    until_in(&back, "a frame", || back.frames() > 0).await;
    ends_because(&fourth, "connected again").await;
    assert!(is(&[("Admin", "admin"), ("Guest", "guest"), ("Cleo", "cleo"), ("Dora", "dora")]));
    until("free", || back.everyone().controls.is_none()).await;
    take_control(&back).await;

    // Two clicks right after each other.
    let number = |place: usize| world.tray.status.borrow().connected[place].session;
    let (first, third) = (number(0), number(2));
    choose(Choice::Disconnect(first));
    choose(Choice::Disconnect(third));
    for session in [&admin, &cleo] {
        ends_because(session, "ended at the computer").await;
    }
    until("two", || is(&[("Guest", "guest"), ("Dora", "dora")])).await;
    assert!(back.has_control());
    let fifth = connect(&world, &eve, "Eve").await;
    until_in(&fifth, "a frame", || fifth.frames() > 0).await;

    choose(Choice::DisconnectAll);
    for session in [&guest, &back, &fifth] {
        ends_because(session, "ended at the computer").await;
    }
    until("nobody", || is(&[])).await;
    assert_eq!(next_input(&mut world).await, InputEvent::Key { code: keys::A, pressed: true });
    assert_eq!(next_input(&mut world).await, InputEvent::Key { code: keys::A, pressed: false });
}

#[tokio::test(flavor = "multi_thread")]
async fn one_of_several_controls_and_hands_over() {
    let mut world = world_for(3, Access::Unattended, Answer::No).await;
    let [admin, guest, cleo] = three(&world).await;
    let key = |code, pressed| InputEvent::Key { code, pressed };
    let sees = async |control: Option<&str>, requests: &[&str]| {
        for session in [&admin, &guest, &cleo] {
            until("the same for all", || {
                let (controls, waiting) = who(session);
                controls.as_deref() == control && waiting == requests
            })
            .await;
        }
    };
    let everyone = admin.everyone();
    assert_eq!(
        everyone.people.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
        ["Admin", "Guest", "Cleo"]
    );
    // They can call themselves anything, so the names that the server knows are there too.
    assert_eq!(
        everyone.people.iter().map(|p| p.viewer.as_deref()).collect::<Vec<_>>(),
        [Some("admin"), Some("guest"), Some("cleo")]
    );
    assert_eq!((everyone.you, guest.everyone().you), (everyone.people[0].number, everyone.people[1].number));
    let colors: Vec<_> = everyone.people.iter().map(|person| person.color).collect();
    assert_eq!(colors, MarkColor::ALL[..3]);
    sees(None, &[]).await;

    guest.control(ControlWish::Take);
    sees(Some("Guest"), &[]).await;
    guest.input().send(key(keys::A, true)).unwrap();
    assert_eq!(next_input(&mut world).await, key(keys::A, true));
    // The others do nothing, also if their viewers were to try it.
    for session in [&admin, &cleo] {
        session.input().send(key(keys::B, true)).unwrap();
        session.select_screen(1);
        session.share_clipboard(true);
        session.send_clipboard("no".into());
        session.lock_input(true);
        until("the refusal", || session.take_lock_reason().is_some()).await;
    }

    // Not now, and then yes to somebody else.
    cleo.control(ControlWish::Take);
    sees(Some("Guest"), &["Cleo"]).await;
    answer(&guest, false).await;
    until("the no", || cleo.take_no_control() == Some(NoControl::Declined)).await;
    cleo.control(ControlWish::Take);
    until("too soon", || matches!(cleo.take_no_control(), Some(NoControl::TooSoon { .. }))).await;
    admin.control(ControlWish::Take);
    sees(Some("Guest"), &["Admin"]).await;
    assert!(matches!(admin.standing(), Standing::Waits(request) if request.takes_over));
    answer(&guest, true).await;
    sees(Some("Admin"), &[]).await;
    // Whoever hands over is not told why they do not have it any more.
    until("the end", || guest.standing() == Standing::Nothing).await;
    assert!(guest.take_no_control().is_none() && admin.standing() == Standing::Controls);
    guest.input().send(key(keys::A, true)).unwrap();
    admin.input().send(key(keys::ENTER, true)).unwrap();
    assert_eq!(next_input(&mut world).await, key(keys::A, false));
    assert_eq!(next_input(&mut world).await, key(keys::ENTER, true));
    assert!(!world.keyboard.is_locked() && admin.screens().selected == 0 && admin.take_copied().is_none());

    // Whoever waits gets it when the one before leaves, and everybody else goes on.
    guest.control(ControlWish::Take);
    sees(Some("Admin"), &["Guest"]).await;
    drop(admin);
    assert_eq!(next_input(&mut world).await, key(keys::ENTER, false));
    for session in [&guest, &cleo] {
        until("the next one", || who(session) == (Some("Guest".into()), vec![])).await;
        assert_eq!(session.everyone().people.len(), 2);
        let frames = session.frames();
        until_in(session, "more frames", || session.frames() > frames + 5).await;
    }
    // Free again, so nobody has to be asked, and it does not matter that she has asked before.
    guest.control(ControlWish::GiveUp);
    until("nobody", || cleo.everyone().controls.is_none()).await;
    take_control(&cleo).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_to_an_old_request_does_not_count_for_a_new_one() {
    let world = world_for(3, Access::Unattended, Answer::No).await;
    let [admin, guest, cleo] = three(&world).await;
    take_control(&guest).await;
    for asks in [&admin, &cleo] {
        let request = async |session: &Session| {
            until("a request", || session.everyone().requests.len() == 1).await;
            session.everyone().requests[0].number
        };
        asks.control(ControlWish::Take);
        let number = request(&guest).await;
        // Everyone hears it over their own connection, so the guest can know it first.
        until("their own request", || matches!(asks.standing(), Standing::Waits(_))).await;
        // All at the same moment: a no, somebody who cancels and asks again, and control that gets free.
        guest.control(ControlWish::Answer { request: number, hand_over: false });
        guest.control(ControlWish::GiveUp);
        asks.control(ControlWish::GiveUp);
        asks.control(ControlWish::Take);
        // It is never about the first one. They get it, unless it was not free yet when they asked again.
        until("an answer", || asks.standing() != Standing::Unknown).await;
        match asks.take_no_control() {
            None => assert!(matches!(asks.standing(), Standing::Controls)),
            Some(NoControl::TooSoon { .. }) => assert_eq!(asks.standing(), Standing::Nothing),
            Some(other) => panic!("{other:?}"),
        }
        asks.control(ControlWish::GiveUp);
        until("free", || guest.everyone().controls.is_none() && asks.standing() == Standing::Nothing).await;
        take_control(&guest).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_admin_gets_control_without_an_answer() {
    let world = world_for(3, Access::Unattended, Answer::No).await;
    let [admin, guest, cleo] = three(&world).await;
    take_control(&guest).await;
    let started = Instant::now();
    cleo.control(ControlWish::Take);
    until("a request", || guest.everyone().requests.len() == 1).await;
    admin.control(ControlWish::Take);
    until("both", || guest.everyone().requests.len() == 2).await;
    // What the server has said about them. They cannot say it themselves.
    let takes_over: Vec<_> = guest.everyone().requests.iter().map(|request| request.takes_over).collect();
    assert_eq!(takes_over, [false, true]);
    while started.elapsed() < Duration::from_secs(9) {
        assert!(guest.has_control());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    until("the admin", || admin.has_control() && !guest.has_control()).await;
    assert!(started.elapsed() >= Duration::from_secs(10));
    until("the reason", || guest.take_no_control() == Some(NoControl::TakenOver { by: "Admin".into() }))
        .await;
    until("the other reason", || cleo.take_no_control() == Some(NoControl::NoAnswer)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn files_on_their_way_arrive_after_handing_over() {
    let world = world_for(2, Access::Unattended, Answer::No).await;
    let mut directory = viewer(&world, &world.guest);
    let device = device_where(&mut directory, |d| d.online).await;
    let (address, first) = ticket(&mut directory, &device).await;
    // By hand, because sending has to take a while.
    let open = ViewerToAgent::Open { ticket: first, name: "Guest".into() };
    let (mut from_agent, mut to_agent) = net::open(&address, SESSION_VERSION, &open).await.unwrap();
    write_msg(&mut to_agent, &ViewerToAgent::Control(ControlWish::Take)).await.unwrap();
    let (mut key, mut controls) = (None, false);
    while key.is_none() || !controls {
        match read_msg(&mut from_agent, VIDEO_LIMIT).await.unwrap() {
            AgentToViewer::Started { files } => key = Some(files),
            AgentToViewer::Everyone(everyone) => controls = everyone.controls == Some(everyone.you),
            _ => {}
        }
    }
    let there = tempfile::tempdir().unwrap();
    let request = FileRequest::Upload { folder: there.path().to_str().unwrap().into() };
    let upload = ViewerToAgent::Files { key: key.unwrap(), request };
    let (mut reader, mut writer) = net::open_another(&address, SESSION_VERSION, &upload).await.unwrap();
    let file = FileMsg::File { name: "a".into(), modified: None };
    for msg in [FileMsg::Total(8), file, FileMsg::Data(vec![1; 4])] {
        write_msg(&mut writer, &msg).await.unwrap();
    }
    until("the start", || std::fs::read_dir(there.path()).unwrap().count() == 1).await;

    let mut directory = viewer(&world, &world.admin);
    let (address, second) = ticket(&mut directory, &device).await;
    let admin = Session::open(address, second, "Admin".into(), wake());
    admin.control(ControlWish::Take);
    let request = loop {
        if let AgentToViewer::Everyone(everyone) = read_msg(&mut from_agent, VIDEO_LIMIT).await.unwrap()
            && let Some(request) = everyone.requests.first()
        {
            break request.number;
        }
    };
    let yes = ControlWish::Answer { request, hand_over: true };
    write_msg(&mut to_agent, &ViewerToAgent::Control(yes)).await.unwrap();
    until("the admin", || admin.has_control()).await;
    for msg in [FileMsg::Data(vec![2; 4]), FileMsg::End, FileMsg::Done { note: None }] {
        write_msg(&mut writer, &msg).await.unwrap();
    }
    let answer = tokio::time::timeout(LIMIT, read_msg::<FileMsg>(&mut reader, VIDEO_LIMIT)).await.unwrap();
    assert!(matches!(answer, Ok(FileMsg::Done { .. })), "{answer:?}");
    assert_eq!(std::fs::read(there.path().join("a")).unwrap(), [1, 1, 1, 1, 2, 2, 2, 2]);
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_controls_cannot_let_the_next_one_in() {
    let mut world = world_for(2, Access::Ask, Answer::Once).await;
    let mut directory = viewer(&world, &world.guest);
    let device = device_where(&mut directory, |d| d.online).await;
    let (address, first) = ticket(&mut directory, &device).await;
    let guest = Session::open(address, first, "Guest".into(), wake());
    until_in(&guest, "a frame", || guest.frames() > 0).await;
    take_control(&guest).await;
    guest.lock_input(true);
    until("the lock", || world.keyboard.is_locked()).await;
    let enter = |pressed| InputEvent::Key { code: keys::ENTER, pressed };
    guest.input().send(enter(true)).unwrap();
    assert_eq!(next_input(&mut world).await, enter(true));

    // Someone is asked about the next one. Nothing is held down any more by then, and they can answer.
    let mut directory = viewer(&world, &world.admin);
    let (address, second) = ticket(&mut directory, &device).await;
    let admin = Session::open(address, second, "Admin".into(), wake());
    assert_eq!(next_input(&mut world).await, enter(false));
    until("their keyboard", || !world.keyboard.is_locked()).await;
    until("the reason", || guest.take_lock_reason().is_some_and(|why| why.contains("asked something"))).await;
    guest.input().send(enter(true)).unwrap();
    until_in(&admin, "a frame", || admin.frames() > 0).await;
    let mut others = std::iter::from_fn(|| world.input.try_recv().ok());
    assert!(guest.has_control() && others.all(|event| event == InputEvent::ReleaseAll));
    // It goes on once that is answered.
    guest.input().send(enter(true)).unwrap();
    assert_eq!(next_input(&mut world).await, enter(true));
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_gets_in_with_the_yes_to_a_call() {
    let world = world_for(2, Access::Ask, Answer::Once).await;
    let guest = connect(&world, &world.guest, "Guest").await;
    until_in(&guest, "a frame", || guest.frames() > 0).await;
    take_control(&guest).await;
    guest.start_call();
    next_question(&world.phone, 1).await;
    // This one would be answered right away, but it is not there before the first one is gone.
    let admin = connect(&world, &world.admin, "Admin").await;
    until("the question", || admin.phase() == Phase::AwaitingApproval).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(admin.phase() == Phase::AwaitingApproval && world.tray.status.borrow().connected.len() == 1);
    world.phone.answer(false);
    until_in(&admin, "a frame", || admin.frames() > 0).await;
}

/// What others have written, as one sees it: the name of who it was, or nothing for the person at the computer.
fn read(session: &Session) -> Vec<(Option<String>, String)> {
    let chat = session.chat();
    let others = chat.iter().filter(|message| !message.own);
    others.map(|m| (m.by.as_ref().map(|by| by.name.clone()), m.text.as_str().to_owned())).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn everybody_reads_what_the_others_write() {
    let world = world_for(4, Access::Unattended, Answer::No).await;
    let [admin, guest, cleo] = three(&world).await;
    let write = |session: &Session, text: &str| session.send_chat(ChatText::from(text.to_owned()));
    let shown = |session: &Session| session.chat().iter().filter(|m| m.own).all(|m| m.state == State::Shown);
    write(&guest, "hello");
    until("the message and the answer", || read(&admin).len() == 2 && read(&cleo).len() == 2).await;
    let both = [(Some("Guest".into()), "hello".into()), (None, "remote Guest hello".into())];
    assert!(read(&admin) == both && read(&cleo) == both);
    until("the answer", || read(&guest).len() == 1 && shown(&guest)).await;
    assert_eq!(read(&guest), [(None, "remote Guest hello".into())]);
    // Everybody has the color that the others see.
    let by = admin.chat().iter().next().unwrap().by.clone().unwrap();
    assert!(admin.everyone().people.contains(&by) && by.number == guest.everyone().you);
    // What they call themselves, and what the server calls them.
    assert_eq!((by.name.as_str(), by.viewer.as_deref()), ("Guest", Some("guest")));

    // Whoever comes now has missed all of it, also if they were there before.
    drop(cleo);
    until("two", || admin.everyone().people.len() == 2).await;
    let mut directory = viewer(&world, &world.guest);
    let device = device_where(&mut directory, |d| d.online).await;
    let (address, ticket) = ticket(&mut directory, &device).await;
    let back = Session::open(address, ticket, "Cleo".into(), wake());
    until("three", || admin.everyone().people.len() == 3 && back.everyone().people.len() == 3).await;
    write(&admin, "quiet");
    until("the next one", || !read(&back).is_empty() && shown(&admin)).await;
    assert_eq!(read(&back), [(Some("Admin".into()), "quiet".into())]);

    // Somebody who writes far too much does not keep the others from it.
    for _ in 0..100 {
        write(&guest, "quiet");
    }
    write(&back, "quiet");
    until("the answer", || shown(&back)).await;
    let from_guest = || read(&admin).iter().filter(|(by, _)| by.as_deref() == Some("Guest")).count();
    until("some of them", || from_guest() > 20).await;
    assert!(from_guest() < 50);
}

/// Receives sound for as long as the result is there.
fn listen(session: &Session) -> (tokio::task::JoinHandle<String>, Arc<Mutex<Incoming>>) {
    let incoming = Arc::new(Mutex::new(Incoming::new().unwrap()));
    let (source, to) = (session.sound().unwrap(), incoming.clone());
    (tokio::spawn(async move { source.receive(&to).await.unwrap_err().to_string() }), incoming)
}

fn hears(incoming: &Mutex<Incoming>) -> bool {
    let mut block = [[0.0; 2]; 480];
    incoming.lock().unwrap().read(&mut block, cleandesk_audio::RATE);
    block.iter().any(|sample| sample[0] > 0.4)
}

#[tokio::test(flavor = "multi_thread")]
async fn all_can_listen_but_only_one_has_a_call() {
    let world = world_for(3, Access::Unattended, Answer::No).await;
    let phone = &world.phone;
    let [admin, guest, cleo] = three(&world).await;
    let (admins, guests) = (listen(&admin), listen(&guest));
    until("sound for both", || hears(&admins.1)).await;
    until("sound for both", || hears(&guests.1)).await;
    // One stops listening, and for the other it goes on.
    admins.0.abort();
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_millis(300)).await;
        until("more sound", || hears(&guests.1)).await;
    }

    take_control(&guest).await;
    guest.start_call();
    next_question(phone, 1).await;
    let numbers: Vec<_> = admin.everyone().people.iter().map(|person| person.number).collect();
    until("the call for all", || cleo.everyone().call == Some(numbers[1])).await;
    phone.answer(true);
    until("the call", || guest.voice().is_some()).await;
    let _line = Line::open(&guest.voice().unwrap()).await.unwrap();
    until("the microphone", || phone.is_recording()).await;
    // Off for everybody, because the guest's voice would be in it.
    let why = tokio::time::timeout(LIMIT, guests.0).await.unwrap().unwrap();
    assert!(why.contains("during a call"), "{why}");
    let why = tokio::time::timeout(LIMIT, listen(&cleo).0).await.unwrap().unwrap();
    assert!(why.contains("during a call"), "{why}");

    // It goes on without control. Nobody else gets another one, also not from the menu there, or can end this one.
    admin.control(ControlWish::Take);
    answer(&guest, true).await;
    until("the admin", || admin.has_control()).await;
    admin.start_call();
    let is_refused = |state| matches!(state, CallState::Over(why) if why.contains("already"));
    until("the refusal", || is_refused(admin.call())).await;
    for number in [numbers[0], numbers[2]] {
        world.tray.choices.send(Choice::Call(number)).unwrap();
    }
    admin.end_call();
    cleo.end_call();
    assert!(admin.voice().is_none() && cleo.voice().is_none());
    // Whoever leaves does not change it either.
    drop(cleo);
    until("two", || admin.everyone().people.len() == 2).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(phone.questions().1 == 1 && phone.is_recording() && guest.voice().is_some());
    let why = tokio::time::timeout(LIMIT, listen(&admin).0).await.unwrap().unwrap();
    assert!(why.contains("during a call"), "{why}");

    guest.end_call();
    until("the end", || !phone.is_recording() && admin.everyone().call.is_none()).await;
    let admins = listen(&admin);
    until("sound again", || hears(&admins.1)).await;
    // And now somebody else can have one, also if the person there starts it.
    world.tray.choices.send(Choice::Call(numbers[0])).unwrap();
    next_question(phone, 2).await;
    phone.answer(true);
    until("the offer", || admin.call() == CallState::Offered).await;
    assert!(is_over(&guest));
}
