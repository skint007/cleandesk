//! Wayland desktops through the RemoteDesktop portal: PipeWire for the screen, and D-Bus calls for
//! input. The user approves once and the portal gives us a token to skip the dialog after that.

use std::any::Any;
use std::collections::HashSet;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use ashpd::desktop::remote_desktop::{
    Axis, DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions, SelectedDevices,
};
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType, Stream};
use ashpd::desktop::{PersistMode, Session};
use cleandesk_proto::{InputEvent, MouseButton, Screen, write_private};
use futures_util::StreamExt;
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tracing::{info, warn};
use zbus::names::OwnedUniqueName;

use super::linux_awake::Awake;
use super::linux_lock::LinuxLocker;
use super::linux_outline::EdgeLayers;
use super::linux_overlay::{Layers, Overlay};
use super::marks;
use super::outline::Outline;
use super::tray::Tray;
use super::{
    Answer, Caller, Clipboard, Desktop, Frame, InputLock, Question, ScreenId, Screens, ScreensBackend,
};
use crate::video::frame_channel;

const ASK_TIMEOUT: Duration = Duration::from_secs(30);
/// The portal normally answers within a few milliseconds.
const INJECT_TIMEOUT: Duration = Duration::from_secs(2);
/// A session does not wait longer than this for its notification to show.
const NOTIFY_TIMEOUT: Duration = Duration::from_secs(5);
/// How many notifications can wait at once for the desktop to show them. Usually that takes no time.
const MAX_UNANSWERED: usize = 8;
/// How long we still wait for that after nobody else does, to take the notification away again.
const LATE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How long an approval that needs nobody can still take after the viewer has left.
const FINISH_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn open() -> Result<Desktop> {
    let Approved { remote, screencast, guard, portal_clipboard, granted } = approved().await?;
    let session = guard.0.clone();
    let mut targets: Vec<Target> = granted.streams().iter().map(Target::new).collect();
    if targets.is_empty() {
        bail!("no screen was selected at the computer");
    }
    // The portal does not say which is the main one. Desktops list it first.
    let main = targets[0].id();
    targets.sort_by_key(|target| target.position);
    info!(?targets, "portal granted screens");
    if !granted.devices().contains(DeviceType::KEYBOARD | DeviceType::POINTER) {
        warn!("the desktop did not allow full keyboard and mouse control");
    }

    let (screens, screens_backend) = Screens::new(Some(main));
    screens_backend.report(targets.iter().map(|target| (target.id(), target.screen())).collect());
    let (frame_tx, frames) = frame_channel();
    let positions: Vec<_> = targets.iter().map(|target| (target.id(), target.position)).collect();
    let marks = Box::new({
        let (screens, all) = (screens_backend.clone(), positions.clone());
        move |who: &str| {
            let (screens, all) = (screens.clone(), all.clone());
            marks::start(who.to_owned(), move || {
                Ok(Overlay::new(Layers::open(&all, move || screens.shown())?))
            })
        }
    });
    let outline = Outline::start({
        let (screens, runtime) = (screens_backend.clone(), tokio::runtime::Handle::current());
        move |look| Ok(EdgeLayers::new(Layers::open(&positions, move || screens.shown())?, look, runtime))
    });
    let capture =
        Capture { screencast, session: session.clone(), frames: frame_tx, screens: screens_backend };
    let shown = capture.start(&targets, main).await?;
    let (input, input_rx) = mpsc::channel(256);
    let (clipboard, backend) = Clipboard::new();
    if granted.is_clipboard_enabled()
        && let Some(portal) = portal_clipboard
    {
        tokio::spawn(clipboard::run(portal, guard.0.clone(), backend));
    } else {
        info!("the desktop does not share its clipboard");
    }
    let awake = Awake::start();
    tokio::spawn(async move {
        let _until_the_end = (awake, outline);
        run(&remote, &session, &targets, capture, shown, input_rx).await;
        drop(guard);
    });
    let lock = InputLock::new(LinuxLocker);
    Ok(Desktop { frames, input, clipboard, screens, marks, lock })
}

/// Asks the desktop, with the token from the last time if there is one.
///
/// Each token works once. If the viewer left before we have the next one, and we stopped there, nobody could
/// connect any more until someone approves it at the computer. So this goes on for a moment then. Not for longer,
/// because the desktop shows a dialog if it does not accept the token, and that has to go away.
async fn approved() -> Result<Approved> {
    const LEFT: &str = "the viewer left before the desktop had answered";
    // The next one has to wait for the new token.
    static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let (viewer, mut left) = oneshot::channel::<()>();
    let approval = tokio::spawn(async move {
        let _turn = tokio::select! {
            biased;
            _ = &mut left => bail!(LEFT),
            turn = ONE_AT_A_TIME.lock() => turn,
        };
        let token = tokio::task::spawn_blocking(read_token).await?;
        let more_time = if token.is_some() { FINISH_TIMEOUT } else { Duration::ZERO };
        let too_late = async {
            let _ = left.await;
            if !more_time.is_zero() {
                tokio::time::sleep(more_time).await;
            }
        };
        let approved = tokio::select! {
            // First, because an approval that is already there has used up the old token.
            biased;
            approved = approve(token) => approved?,
            () = too_late => bail!(LEFT),
        };
        // Nothing interrupts this, because the old token is used up. The next one still has to wait.
        if let Some(token) = approved.granted.restore_token().map(str::to_owned) {
            tokio::task::spawn_blocking(move || save_token(&token)).await?;
        }
        Ok(approved)
    });
    let approved = approval.await?;
    drop(viewer);
    approved
}

/// What the desktop has allowed.
struct Approved {
    remote: RemoteDesktop,
    screencast: Screencast,
    guard: PortalSession,
    portal_clipboard: Option<clipboard::Portal>,
    granted: SelectedDevices,
}

/// Asks the desktop for the screens and for control. With a valid token, it does not ask anybody.
async fn approve(token: Option<String>) -> Result<Approved> {
    let remote = RemoteDesktop::new().await.context("the desktop has no RemoteDesktop portal")?;
    let screencast = Screencast::new().await.context("the desktop has no ScreenCast portal")?;
    let guard = PortalSession(Arc::new(remote.create_session(Default::default()).await?));
    let session = guard.0.clone();

    let portal_clipboard = clipboard::request(&session).await;

    remote
        .select_devices(
            &session,
            SelectDevicesOptions::default()
                .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(token.as_deref()),
        )
        .await?;
    screencast
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_sources(SourceType::MONITOR | SourceType::VIRTUAL)
                // Not in the picture, so that the viewer can show its own pointer without a round trip.
                // We only pass on where it is.
                .set_cursor_mode(CursorMode::METADATA)
                .set_multiple(true),
        )
        .await?;
    let granted = remote
        .start(&session, None, Default::default())
        .await?
        .response()
        .context("screen sharing was not approved at the computer")?;

    Ok(Approved { remote, screencast, guard, portal_clipboard, granted })
}

/// Closes the session when dropped. That also removes the portal's dialog if the viewer gives up
/// while it is showing.
struct PortalSession(Arc<Session<RemoteDesktop>>);

impl Drop for PortalSession {
    fn drop(&mut self) {
        let session = self.0.clone();
        tokio::spawn(async move { session.close().await });
    }
}

/// A screen that we may capture and point at.
#[derive(Debug)]
struct Target {
    node: u32,
    position: (i32, i32),
    /// In the desktop's logical pixels, which is what the portal expects for the pointer.
    size: Option<(i32, i32)>,
}

impl Target {
    fn new(stream: &Stream) -> Self {
        Self {
            node: stream.pipe_wire_node_id(),
            position: stream.position().unwrap_or_default(),
            size: stream.size(),
        }
    }

    fn id(&self) -> ScreenId {
        self.node.into()
    }

    fn screen(&self) -> Screen {
        let (width, height) = self.size.unwrap_or_default();
        Screen { width: width.max(0) as u32, height: height.max(0) as u32 }
    }

    fn locate(&self, x: u16, y: u16, frames: &watch::Sender<Option<Arc<Frame>>>) -> Option<(f64, f64)> {
        let (width, height) = match self.size {
            Some((width, height)) => (f64::from(width), f64::from(height)),
            None => {
                let frame = frames.borrow();
                frame.as_ref().map(|frame| (frame.width as f64, frame.height as f64))?
            }
        };
        let scale = |v: u16, size: f64| f64::from(v) / f64::from(u16::MAX) * (size - 1.0);
        Some((scale(x, width), scale(y, height)))
    }
}

/// Everything needed to start capturing a screen.
struct Capture {
    screencast: Screencast,
    session: Arc<Session<RemoteDesktop>>,
    frames: watch::Sender<Option<Arc<Frame>>>,
    screens: ScreensBackend,
}

impl Capture {
    /// Captures this screen until the result is dropped.
    async fn start(&self, targets: &[Target], screen: ScreenId) -> Result<capture::Running> {
        let target =
            targets.iter().find(|target| target.id() == screen).context("there is no such screen")?;
        let fd = self.screencast.open_pipe_wire_remote(&self.session, Default::default()).await?;
        capture::start(fd, target.node, screen, self.frames.clone(), self.screens.clone())
    }
}

/// Injects input and switches screens until the session is dropped or the user stops sharing.
async fn run(
    remote: &RemoteDesktop,
    session: &Session<RemoteDesktop>,
    targets: &[Target],
    capture: Capture,
    mut shown: capture::Running,
    mut input: mpsc::Receiver<InputEvent>,
) {
    let closed = async {
        match session.receive_closed().await {
            Ok(mut signals) => _ = signals.next().await,
            // Without the signal we still notice when the stream ends.
            Err(_) => std::future::pending().await,
        }
    };
    let inject_all = async {
        let mut waiting = None;
        let mut held = HashSet::new();
        loop {
            let Some(mut event) = (match waiting.take() {
                Some(event) => Some(event),
                None => input.recv().await,
            }) else {
                return;
            };
            // Only the last of several queued movements matters.
            while matches!(event, InputEvent::PointerMove { .. }) {
                match input.try_recv() {
                    Ok(next @ InputEvent::PointerMove { .. }) => event = next,
                    Ok(next) => {
                        waiting = Some(next);
                        break;
                    }
                    Err(_) => break,
                }
            }
            // Programs here repeat held keys by themselves.
            match event {
                InputEvent::Key { code, pressed: true } if !held.insert(code) => continue,
                InputEvent::Key { code, pressed: false } => _ = held.remove(&code),
                _ => {}
            }
            let shown = capture.screens.shown();
            let Some(target) = targets.iter().find(|target| Some(target.id()) == shown) else { return };
            let inject = inject(remote, session, target, &capture.frames, event);
            match tokio::time::timeout(INJECT_TIMEOUT, inject).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => warn!("could not inject input: {e:#}"),
                Err(_) => {
                    warn!("the desktop stopped responding to input, ending the session");
                    return;
                }
            }
        }
    };
    let show_selected = async {
        loop {
            let screen = tokio::select! {
                screen = capture.screens.other_than(shown.screen) => screen,
                () = shown.ended() => {
                    let Some(other) = capture.screens.lost(shown.screen) else { return };
                    info!("the screen is gone, showing another one");
                    other
                }
            };
            match capture.start(targets, screen).await {
                // Also ends the capture of the screen before.
                Ok(running) => shown = running,
                Err(e) => return warn!("could not show the other screen: {e:#}"),
            }
        }
    };
    tokio::select! {
        () = closed => info!("screen sharing was stopped from the desktop"),
        () = inject_all => {}
        () = show_selected => {}
    }
}

/// What compositors use for one notch of a mouse wheel.
const NOTCH: f64 = 15.0;

pub(super) fn is_kde() -> bool {
    static KDE: LazyLock<bool> = LazyLock::new(|| {
        std::env::var("XDG_CURRENT_DESKTOP")
            .is_ok_and(|desktops| desktops.split(':').any(|name| name == "KDE"))
    });
    *KDE
}

async fn inject(
    remote: &RemoteDesktop,
    session: &Session<RemoteDesktop>,
    target: &Target,
    frames: &watch::Sender<Option<Arc<Frame>>>,
    event: InputEvent,
) -> Result<()> {
    let state = |pressed| if pressed { KeyState::Pressed } else { KeyState::Released };
    match event {
        InputEvent::PointerMove { x, y } => {
            let Some((x, y)) = target.locate(x, y, frames) else { return Ok(()) };
            remote.notify_pointer_motion_absolute(session, target.node, x, y, Default::default()).await?;
        }
        InputEvent::PointerButton { button, pressed } => {
            // BTN_* from input-event-codes.h
            let code = match button {
                MouseButton::Left => 0x110,
                MouseButton::Right => 0x111,
                MouseButton::Middle => 0x112,
                MouseButton::Back => 0x113,
                MouseButton::Forward => 0x114,
            };
            remote.notify_pointer_button(session, code, state(pressed), Default::default()).await?;
        }
        InputEvent::Scroll { dx, dy } if is_kde() => {
            // KDE takes a notch for a single pixel, and turns the vertical direction of the other request
            // around (`requestPointerAxis` in xdg-desktop-portal-kde, as of 6.8).
            let (dx, dy) = (f64::from(dx) * NOTCH, f64::from(dy) * -NOTCH);
            remote.notify_pointer_axis(session, dx, dy, Default::default()).await?;
        }
        InputEvent::Scroll { dx, dy } if dx.fract() == 0.0 && dy.fract() == 0.0 => {
            for (axis, notches) in [(Axis::Horizontal, dx), (Axis::Vertical, dy)] {
                if notches != 0.0 {
                    remote
                        .notify_pointer_axis_discrete(session, axis, notches as i32, Default::default())
                        .await?;
                }
            }
        }
        InputEvent::Scroll { dx, dy } => {
            let (dx, dy) = (f64::from(dx) * NOTCH, f64::from(dy) * NOTCH);
            remote.notify_pointer_axis(session, dx, dy, Default::default()).await?;
        }
        InputEvent::Key { code, pressed } => {
            remote.notify_keyboard_keycode(session, code.into(), state(pressed), Default::default()).await?;
        }
        InputEvent::ReleaseAll => {}
    }
    Ok(())
}

mod clipboard {
    pub use ashpd::desktop::clipboard::Clipboard as Portal;
    use ashpd::desktop::clipboard::{SelectionOwnerChanged, SetSelectionOptions};
    use cleandesk_proto::{CLIPBOARD_LIMIT, SECRET_CLIPBOARD_TYPE};
    use futures_util::FutureExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::unix::pipe;

    use super::*;
    use crate::desktop::ClipboardBackend;

    /// In order of preference.
    const TEXT_TYPES: [&str; 4] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "STRING"];
    /// The program on the other end may never answer, and neither may the desktop.
    const TRANSFER_TIMEOUT: Duration = Duration::from_secs(2);
    /// Longer, because without this the whole session has no clipboard.
    const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

    /// Has to happen before the session starts. `None` if the desktop does not offer it.
    pub async fn request(session: &Session<RemoteDesktop>) -> Option<Portal> {
        match tokio::time::timeout(OPEN_TIMEOUT, Portal::new()).await {
            Ok(portal) => enable(portal.ok()?, session).await,
            Err(_) => {
                warn!("the desktop does not answer about its clipboard, so this session has none");
                None
            }
        }
    }

    /// An answer that only comes later is no problem. Once the session starts, the desktop says whether it shares its
    /// clipboard.
    pub async fn enable(portal: Portal, session: &Session<RemoteDesktop>) -> Option<Portal> {
        let request = portal.request(session, Default::default());
        match tokio::time::timeout(TRANSFER_TIMEOUT, request).await {
            Ok(Err(_)) => return None,
            Ok(Ok(())) => {}
            Err(_) => warn!("the desktop did not answer yet whether it shares its clipboard"),
        }
        Some(portal)
    }

    /// Runs until the session drops its side.
    pub async fn run(portal: Portal, session: Arc<Session<RemoteDesktop>>, backend: ClipboardBackend) {
        if let Err(e) = share(&portal, &session, backend).await {
            warn!("sharing the clipboard stopped: {e:#}");
        }
    }

    async fn share(
        portal: &Portal,
        session: &Session<RemoteDesktop>,
        backend: ClipboardBackend,
    ) -> Result<()> {
        // The plain signals. The library's own streams make a D-Bus call for each one before handing it
        // over, so they could not tell us right away whether another has arrived, and could wait forever.
        let (mut changes, mut requests) = loop {
            let listen = async {
                let changes = portal.receive_signal("SelectionOwnerChanged").await?;
                zbus::Result::Ok((changes, portal.receive_signal("SelectionTransfer").await?))
            };
            tokio::select! {
                () = backend.over() => return Ok(()),
                streams = tokio::time::timeout(TRANSFER_TIMEOUT, listen) => match streams {
                    Ok(streams) => break streams?,
                    Err(_) => warn!("the desktop does not answer about its clipboard, trying again"),
                }
            }
        };
        // What we offer to other programs.
        let mut offered = String::new();
        loop {
            tokio::select! {
                text = backend.received() => {
                    let Some(text) = text else { return Ok(()) };
                    offered = text;
                    let types = SetSelectionOptions::default().set_mime_types(&TEXT_TYPES);
                    if let Err(e) = limited(portal.set_selection(session, types)).await {
                        warn!("could not set the clipboard: {e:#}");
                    }
                }
                // Another program pastes what we set.
                Some(signal) = requests.next() => {
                    let transfer = signal.body().deserialize::<(zbus::OwnedObjectPath, String, u32)>();
                    let Ok((_session, _kind, serial)) = transfer else { continue };
                    let write = tokio::time::timeout(TRANSFER_TIMEOUT, write(portal, session, serial, &offered));
                    let done = matches!(write.await, Ok(Ok(())));
                    // Fails if the program has given up, which is no reason to stop sharing.
                    if let Err(e) = limited(portal.selection_write_done(session, serial, done)).await {
                        info!("a program did not take the copied text: {e:#}");
                    }
                }
                Some(signal) = changes.next() => {
                    let mut change = parse(&signal)?;
                    // Reading gives us whatever is there by then. If something else was copied in the
                    // meantime, its change has arrived too, and only that says whether it is a secret.
                    let text = loop {
                        let text = match backend.period() {
                            Some(period) => {
                                read_change(portal, session, &change).await.map(|text| (period, text))
                            }
                            None => None,
                        };
                        match changes.next().now_or_never() {
                            Some(Some(newer)) => change = parse(&newer)?,
                            _ => break text,
                        }
                    };
                    if let Some((period, text)) = text {
                        backend.copied(period, text);
                    }
                }
            }
        }
    }

    /// What comes after this has to go on, even if the desktop does not answer.
    async fn limited(call: impl Future<Output = ashpd::Result<()>>) -> Result<()> {
        let answer = tokio::time::timeout(TRANSFER_TIMEOUT, call).await;
        Ok(answer.context("the desktop did not answer")??)
    }

    fn parse(signal: &zbus::Message) -> Result<SelectionOwnerChanged> {
        let (_session, change): (zbus::OwnedObjectPath, _) = signal.body().deserialize()?;
        Ok(change)
    }

    async fn read_change(
        portal: &Portal,
        session: &Session<RemoteDesktop>,
        change: &SelectionOwnerChanged,
    ) -> Option<String> {
        let types = change.mime_types();
        if change.session_is_owner() == Some(true) || types.iter().any(|kind| kind == SECRET_CLIPBOARD_TYPE) {
            return None;
        }
        let kind = TEXT_TYPES.iter().find(|kind| types.iter().any(|t| t == *kind))?;
        match tokio::time::timeout(TRANSFER_TIMEOUT, read(portal, session, kind)).await {
            Ok(Ok(text)) => return text,
            Ok(Err(e)) => warn!("could not read the clipboard: {e:#}"),
            Err(_) => warn!("could not read the clipboard: the program did not answer"),
        }
        None
    }

    async fn write(portal: &Portal, session: &Session<RemoteDesktop>, serial: u32, text: &str) -> Result<()> {
        let fd: OwnedFd = portal.selection_write(session, serial).await?.into();
        pipe::Sender::from_owned_fd(fd)?.write_all(text.as_bytes()).await?;
        Ok(())
    }

    /// `None` if there is nothing to share.
    async fn read(portal: &Portal, session: &Session<RemoteDesktop>, kind: &str) -> Result<Option<String>> {
        let fd: OwnedFd = portal.selection_read(session, kind).await?.into();
        let mut bytes = Vec::new();
        let pipe = pipe::Receiver::from_owned_fd(fd)?;
        pipe.take(CLIPBOARD_LIMIT as u64 + 1).read_to_end(&mut bytes).await?;
        if bytes.len() > CLIPBOARD_LIMIT {
            info!("not sharing the copied text, which is over the limit");
            return Ok(None);
        }
        Ok(String::from_utf8(bytes).ok())
    }
}

/// Where the desktop's approval is kept.
pub fn token_path() -> Option<PathBuf> {
    Some(dirs::data_dir()?.join("cleandesk/portal-token"))
}

fn read_token() -> Option<String> {
    std::fs::read_to_string(token_path()?).ok()
}

/// Has to happen after every approval, because each token works once.
fn save_token(token: &str) {
    if let Some(path) = token_path()
        && let Err(e) = write_private(&path, token.as_bytes())
    {
        warn!("the desktop will ask for approval again next time: {e:#}");
    }
}

mod capture {
    use std::sync::Arc;

    use pipewire as pw;
    use pw::properties::properties;
    use pw::spa;
    use spa::buffer::meta::MetaCursor;
    use spa::param::ParamType;
    use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
    use spa::param::video::{VideoFormat, VideoInfoRaw};
    use spa::pod::{ChoiceValue, Object, Pod, Property, Value, serialize::PodSerializer};
    use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Direction, Fraction, Id, Rectangle, SpaTypes};
    use tokio::sync::oneshot;

    use super::*;

    struct State {
        format: VideoInfoRaw,
        screen: ScreenId,
        frames: watch::Sender<Option<Arc<Frame>>>,
        screens: ScreensBackend,
    }

    /// Stops capturing when dropped.
    pub struct Running {
        pub screen: ScreenId,
        stop: pw::channel::Sender<()>,
        ended: oneshot::Receiver<()>,
    }

    impl Running {
        /// Waits until capture ends by itself, for example because the screen was unplugged.
        pub async fn ended(&mut self) {
            let _ = (&mut self.ended).await;
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.stop.send(());
        }
    }

    /// Streams on its own thread.
    pub fn start(
        fd: OwnedFd,
        node: u32,
        screen: ScreenId,
        frames: watch::Sender<Option<Arc<Frame>>>,
        screens: ScreensBackend,
    ) -> Result<Running> {
        let (stop, stopped) = pw::channel::channel();
        let (ended_tx, ended) = oneshot::channel();
        std::thread::Builder::new().name("capture".into()).spawn(move || {
            let state = State { format: VideoInfoRaw::default(), screen, frames, screens };
            if let Err(e) = run(fd, node, state, stopped) {
                warn!("screen capture failed: {e:#}");
            }
            let _ = ended_tx.send(());
        })?;
        Ok(Running { screen, stop, ended })
    }

    fn run(fd: OwnedFd, node: u32, state: State, stopped: pw::channel::Receiver<()>) -> Result<()> {
        pw::init();
        let mainloop = pw::main_loop::MainLoopRc::new(None)?;
        let context = pw::context::ContextRc::new(&mainloop, None)?;
        let core = context.connect_fd_rc(fd, None)?;
        let _stopped = stopped.attach(mainloop.loop_(), {
            let mainloop = mainloop.clone();
            move |()| mainloop.quit()
        });
        // Switching off a screen removes its node. The stream itself then only pauses, as if there was nothing
        // new to see.
        let registry = core.get_registry_rc()?;
        let _removed = registry
            .add_listener_local()
            .global_remove({
                let mainloop = mainloop.clone();
                move |id| {
                    if id == node {
                        mainloop.quit();
                    }
                }
            })
            .register();

        let stream = pw::stream::StreamBox::new(
            &core,
            "cleandesk",
            properties! {
                *pw::keys::MEDIA_TYPE => "Video",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::MEDIA_ROLE => "Screen",
            },
        )?;
        let _listener = stream
            .add_local_listener_with_user_data(state)
            .state_changed({
                let mainloop = mainloop.clone();
                move |_, _, _, new| match new {
                    pw::stream::StreamState::Error(e) => {
                        warn!("screen stream failed: {e}");
                        mainloop.quit();
                    }
                    pw::stream::StreamState::Unconnected => mainloop.quit(),
                    _ => {}
                }
            })
            .param_changed(|stream, state, id, param| {
                if let Some(param) = param
                    && id == ParamType::Format.as_raw()
                {
                    match state.format.parse(param) {
                        Ok(_) => {
                            info!("capturing {:?}", state.format.size());
                            if let Err(e) = ask_for_pointer(stream) {
                                warn!("the pointer's position will be missing: {e:#}");
                            }
                        }
                        Err(e) => warn!("could not read the video format: {e}"),
                    }
                }
            })
            .process(|stream, state| {
                // Skip to the newest picture. The other buffers go back to the compositor on drop.
                let mut newest = None;
                while let Some(mut buffer) = stream.dequeue_buffer() {
                    if let Some(cursor) = buffer.find_meta::<MetaCursor>() {
                        report_pointer(state, cursor);
                    }
                    // Without a picture, it is only about the pointer.
                    let has_picture = buffer.datas_mut().first().is_some_and(|data| {
                        let chunk = data.chunk();
                        chunk.size() != 0 && !chunk.flags().contains(spa::buffer::ChunkFlags::CORRUPTED)
                    });
                    if has_picture {
                        newest = Some(buffer);
                    }
                }
                let Some(mut buffer) = newest else { return };
                let Some(data) = buffer.datas_mut().first_mut() else { return };
                let chunk = data.chunk();
                let (offset, stride) = (chunk.offset() as usize, chunk.stride().max(0) as usize);
                let size = state.format.size();
                let frame = data.data().and_then(|bytes| bytes.get(offset..)).and_then(|bytes| {
                    Frame::from_rows(bytes, size.width as usize, size.height as usize, stride)
                });
                if let Some(frame) = frame {
                    state.screens.publish(&state.frames, state.screen, frame);
                }
            })
            .register()?;

        // Leaving out a DRM modifier makes the compositor use shared memory, which we can read.
        let format = spa::pod::object!(
            SpaTypes::ObjectParamFormat,
            ParamType::EnumFormat,
            spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
            spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
            spa::pod::property!(
                FormatProperties::VideoFormat,
                Choice,
                Enum,
                Id,
                VideoFormat::BGRx,
                VideoFormat::BGRx,
                VideoFormat::BGRA
            ),
            spa::pod::property!(
                FormatProperties::VideoSize,
                Choice,
                Range,
                Rectangle,
                Rectangle { width: 1920, height: 1080 },
                Rectangle { width: 1, height: 1 },
                Rectangle { width: 16384, height: 16384 }
            ),
            spa::pod::property!(
                FormatProperties::VideoFramerate,
                Choice,
                Range,
                Fraction,
                Fraction { num: 60, denom: 1 },
                Fraction { num: 0, denom: 1 },
                Fraction { num: 60, denom: 1 }
            ),
        );
        let bytes = PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(format))
            .context("building the video format")?
            .0
            .into_inner();
        let mut params = [Pod::from_bytes(&bytes).context("building the video format")?];
        stream.connect(
            Direction::Input,
            Some(node),
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )?;
        mainloop.run();
        Ok(())
    }

    fn report_pointer(state: &State, cursor: &MetaCursor) {
        let (position, size) = (cursor.position(), state.format.size());
        // An invalid one stands for a pointer that is hidden or on another screen.
        let position = cursor.is_valid().then_some((position.x.into(), position.y.into()));
        state.screens.report_pointer(state.screen, position, (size.width.into(), size.height.into()));
    }

    /// Asks for the pointer's position with every buffer.
    fn ask_for_pointer(stream: &pw::stream::Stream) -> Result<()> {
        // With room for a picture of the pointer, because compositors expect that.
        let size = |side: usize| {
            let bytes = size_of::<spa::sys::spa_meta_cursor>() + size_of::<spa::sys::spa_meta_bitmap>();
            (bytes + side * side * 4) as i32
        };
        let meta = Object {
            type_: SpaTypes::ObjectParamMeta.as_raw(),
            id: ParamType::Meta.as_raw(),
            properties: vec![
                Property::new(spa::sys::SPA_PARAM_META_type, Value::Id(Id(spa::sys::SPA_META_Cursor))),
                Property::new(
                    spa::sys::SPA_PARAM_META_size,
                    Value::Choice(ChoiceValue::Int(Choice(
                        ChoiceFlags::empty(),
                        ChoiceEnum::Range { default: size(64), min: size(1), max: size(1024) },
                    ))),
                ),
            ],
        };
        let bytes = PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(meta))
            .context("building the request")?
            .0
            .into_inner();
        stream.update_params(&mut [Pod::from_bytes(&bytes).context("building the request")?])?;
        Ok(())
    }
}

#[zbus::proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications"
)]
trait Notifications {
    #[zbus(no_reply)]
    fn close_notification(&self, id: u32) -> zbus::Result<()>;
    #[zbus(signal)]
    fn action_invoked(&self, id: u32, action: String) -> zbus::Result<()>;
    #[zbus(signal)]
    fn notification_closed(&self, id: u32, reason: u32) -> zbus::Result<()>;
}

/// The way to the program that shows notifications. If that hangs, only so much can wait for it, however often
/// somebody tries to connect.
struct Notifier {
    /// One for all notifications. Made when it is needed, and again when it is broken.
    connection: tokio::sync::Mutex<Option<zbus::Connection>>,
    /// How many more notifications may be without an answer.
    unanswered: Arc<Semaphore>,
    patience: Duration,
}

static NOTIFIER: LazyLock<Notifier> = LazyLock::new(|| Notifier::new(LATE_TIMEOUT));

impl Notifier {
    fn new(patience: Duration) -> Self {
        Self {
            connection: Default::default(),
            unanswered: Arc::new(Semaphore::new(MAX_UNANSWERED)),
            patience,
        }
    }

    /// Uses `open` only if there is no connection that works.
    async fn connection(
        &self,
        open: impl Future<Output = zbus::Result<zbus::Connection>>,
    ) -> Result<zbus::Connection> {
        let mut connection = self.connection.lock().await;
        if let Some(connection) = connection.as_ref().filter(|connection| !connection.is_closed()) {
            return Ok(connection.clone());
        }
        Ok(connection.insert(open.await?).clone())
    }

    /// In a task of its own, because the notification can still appear after the caller was dropped. Then there is
    /// nobody to take the result, and dropping that takes the notification away.
    async fn show(&self, connection: &zbus::Connection, body: &str, actions: &[&str]) -> Result<Notice> {
        // More of them would only appear all at once when it works again.
        let Ok(unanswered) = self.unanswered.clone().try_acquire_owned() else {
            bail!("the desktop has not answered the last {MAX_UNANSWERED} notifications");
        };
        let (connection, body) = (connection.clone(), body.to_owned());
        let actions: Vec<String> = actions.iter().map(|&action| action.to_owned()).collect();
        let patience = self.patience;
        let showing = tokio::spawn(async move {
            let _unanswered = unanswered;
            tokio::time::timeout(patience, notify(connection, &body, &actions)).await?
        });
        showing.await?
    }
}

async fn notify(connection: zbus::Connection, body: &str, actions: &[String]) -> Result<Notice> {
    let proxy = NotificationsProxy::new(&connection).await?;
    // Critical notifications stay on screen and get past "do not disturb".
    let hints = std::collections::HashMap::from([("urgency", zbus::Variant::from(2u8))]);
    // The name, what it replaces, the icon, the title, and how long it stays.
    let (name, icon) = ("CleanDesk", "preferences-desktop-remote-desktop");
    let answer =
        proxy.inner().call_method("Notify", &(name, 0u32, icon, name, body, actions, hints, 0i32)).await?;
    let id = answer.body().deserialize()?;
    let shown_by = answer.header().sender().map(|sender| sender.to_owned().into());
    Ok(Notice { connection, shown_by, id })
}

pub fn show_tray(tray: Tray) {
    tokio::spawn(super::linux_tray::show(tray));
}

pub async fn ask(caller: &Caller) -> Result<Answer> {
    let body = with_origin(&caller.question(), caller.origin());
    let answer = question(&body, &["allow", "Allow", "always", "Always allow", "deny", "Decline"]).await?;
    Ok(match answer.as_deref() {
        Some("allow") => Answer::Once,
        Some("always") => Answer::Always,
        _ => Answer::No,
    })
}

pub(super) async fn confirm(asked: Question) -> Result<bool> {
    let body = with_origin(&asked.text, asked.origin);
    let answer = question(&body, &["yes", asked.yes, "no", asked.no]).await?;
    Ok(answer.as_deref() == Some("yes"))
}

fn with_origin(text: &str, origin: Option<String>) -> String {
    match origin {
        Some(origin) => format!("{}\n{}", escape(text), escape(&origin)),
        None => escape(text),
    }
}

/// Returns the name of the action that was chosen, if any. `actions` has a name and a label for each.
async fn question(body: &str, actions: &[&str]) -> Result<Option<String>> {
    // All of it, because the desktop can also be what does not answer.
    let ask = ask_desktop(&NOTIFIER, zbus::Connection::session(), body, actions);
    tokio::time::timeout(ASK_TIMEOUT, ask).await.unwrap_or(Ok(None))
}

async fn ask_desktop(
    notifier: &Notifier,
    open: impl Future<Output = zbus::Result<zbus::Connection>>,
    body: &str,
    actions: &[&str],
) -> Result<Option<String>> {
    let connection = notifier.connection(open).await?;
    let proxy = NotificationsProxy::new(&connection).await?;
    let mut chosen = proxy.receive_action_invoked().await?;
    let mut closures = proxy.receive_notification_closed().await?;
    // Takes the question away when we are done, or when the viewer gives up and drops us.
    let notice = notifier.show(&connection, body, actions).await.context("could not ask at the computer")?;

    loop {
        tokio::select! {
            biased;
            // First, because a click also closes the question.
            Some(signal) = chosen.next() => {
                if let Ok(args) = signal.args() && notice.is_meant(signal.message(), args.id) {
                    return Ok(Some(args.action.to_string()));
                }
            }
            Some(signal) = closures.next() => {
                if let Ok(args) = signal.args() && notice.is_meant(signal.message(), args.id) {
                    return Ok(None);
                }
            }
            else => return Ok(None),
        }
    }
}

pub async fn announce(caller: &Caller) -> Box<dyn Any + Send> {
    let show = async {
        let connection = NOTIFIER.connection(zbus::Connection::session()).await?;
        NOTIFIER.show(&connection, &escape(&caller.announcement()), &[]).await
    };
    match tokio::time::timeout(NOTIFY_TIMEOUT, show).await {
        Ok(Ok(notice)) => return Box::new(notice),
        Ok(Err(e)) => warn!("could not show who is connected: {e:#}"),
        Err(_) => warn!("could not show who is connected: no answer from the desktop"),
    }
    Box::new(())
}

/// A notification that goes away when this is dropped.
struct Notice {
    connection: zbus::Connection,
    /// The program that has given it the number. Another one, also the same after a restart, counts from the start
    /// again. Without a bus, there is no name.
    shown_by: Option<OwnedUniqueName>,
    id: u32,
}

impl Notice {
    /// Whether a signal with this number is about this notification.
    fn is_meant(&self, signal: &zbus::Message, id: u32) -> bool {
        id == self.id && signal.header().sender() == self.shown_by.as_deref()
    }
}

impl Drop for Notice {
    fn drop(&mut self) {
        let (connection, shown_by, id) = (self.connection.clone(), self.shown_by.take(), self.id);
        let close = async move {
            let mut proxy = NotificationsProxy::builder(&connection);
            if let Some(shown_by) = shown_by {
                proxy = proxy.destination(shown_by);
            }
            proxy.build().await?.close_notification(id).await
        };
        // Only sends it, and even that can take forever if the bus hangs.
        tokio::spawn(tokio::time::timeout(NOTIFY_TIMEOUT, close));
    }
}

/// Notification text may contain markup.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(test)]
#[path = "linux_tests.rs"]
mod tests;
