//! Keeps the window of a call where everyone sees it, on X11. The window is one that the desktop does not manage, so
//! nobody can minimize it, and it is on every virtual desktop. We only have to put it in the right place. KDE and GNOME
//! have X11 for other programs.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::runtime::Handle;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt as _, MapState, StackMode, Window,
};
use x11rb::rust_connection::RustConnection;
use zbus::{OwnedVariant, fdo};

use crate::lock;

/// From the lower edge of the screen, and at least from the left one.
const MARGIN: i32 = 16;
/// How often to ask whether the desktop hides all windows.
const LOOK: Duration = Duration::from_millis(300);
/// How long the desktop can take to answer that.
const PATIENCE: Duration = Duration::from_secs(2);

pub(crate) struct Corner {
    connection: RustConnection,
    root: Window,
    /// When we last asked the desktop and it did not hide all windows. `None` if it does by now, or if nobody knows.
    shown: Arc<Mutex<Option<Instant>>>,
}

impl Corner {
    /// Fails if the desktop does not let programs decide where their windows are.
    pub fn new(runtime: &Handle) -> Result<Self> {
        let (connection, screen) =
            x11rb::connect(None).ok().context("it needs XWayland, which does not run there")?;
        let root = connection.setup().roots[screen].root;
        let shown = Arc::new(Mutex::new(None));
        runtime.spawn(follow(shown.clone()));
        Ok(Self { connection, root, shown })
    }

    /// Puts the window where it has to be, above all others. Returns when someone could last see it, if they still can. To
    /// be called again and again.
    pub fn hold(&self, window: &impl HasWindowHandle) -> Option<Instant> {
        let RawWindowHandle::Xlib(handle) = window.window_handle().ok()?.as_raw() else { return None };
        let is_placed = self.place(handle.window as Window).unwrap_or(false);
        lock(&self.shown).filter(|_| is_placed)
    }

    fn place(&self, window: Window) -> Result<bool> {
        let connection = &self.connection;
        let monitors = connection.randr_get_monitors(self.root, true)?.reply()?.monitors;
        let main = monitors.iter().find(|monitor| monitor.primary).or(monitors.first());
        let main = main.context("there is no screen")?;
        let mut left = i32::from(main.x);
        let (mut right, mut bottom) =
            (left + i32::from(main.width), i32::from(main.y) + i32::from(main.height));
        // Not over the panel.
        if let Some([x, y, width, height]) = self.work_area() {
            (left, right, bottom) = (left.max(x), right.min(x + width), bottom.min(y + height));
        }
        let size = connection.get_geometry(window)?.reply()?;
        let width = i32::from(size.width);
        // KDE shows the note that names everybody in the corner itself, and the menu of our icon opens there. We cannot say
        // where, and would be above both. They are about as wide as this window, also if everything is larger.
        let corner = width * 5 / 4;
        let place = ConfigureWindowAux::new()
            .x((right - corner - width).max(left + MARGIN))
            .y(bottom - i32::from(size.height) - MARGIN)
            .stack_mode(StackMode::ABOVE);
        connection.configure_window(window, &place)?;
        let state = connection.get_window_attributes(window)?.reply()?.map_state;
        Ok(state == MapState::VIEWABLE)
    }

    /// Where no panels are, if the desktop says so.
    fn work_area(&self) -> Option<[i32; 4]> {
        let name = self.connection.intern_atom(true, b"_NET_WORKAREA").ok()?.reply().ok()?.atom;
        let area = self.connection.get_property(false, self.root, name, AtomEnum::CARDINAL, 0, 4).ok()?;
        let values: Vec<_> = area.reply().ok()?.value32()?.map(|value| value as i32).collect();
        <[i32; 4]>::try_from(values).ok().filter(|[_, _, width, height]| *width > 0 && *height > 0)
    }
}

/// Notes when the desktop did not hide all windows, as it does while the screen is locked or belongs to somebody else.
async fn follow(shown: Arc<Mutex<Option<Instant>>>) {
    let buses = tokio::join!(zbus::Connection::session(), zbus::Connection::system());
    let (session, system) = (buses.0.ok(), buses.1.ok());
    let mut had_logind = false;
    loop {
        // Not when it answers, because it can change while we wait for that.
        let asked = Instant::now();
        let answers = async {
            tokio::join!(
                async {
                    let (name, path) = ("org.freedesktop.ScreenSaver", "/org/freedesktop/ScreenSaver");
                    ask_saver(session.as_ref()?, name, path).await
                },
                async {
                    let (name, path) = ("org.gnome.ScreenSaver", "/org/gnome/ScreenSaver");
                    ask_saver(session.as_ref()?, name, path).await
                },
                async {
                    let logind = ask_logind(system.as_ref()?).await;
                    had_logind |= logind.is_some();
                    // One that was there and is gone does not say any more that the screen is ours.
                    logind.or(had_logind.then_some(true))
                },
            )
        };
        let answers = tokio::time::timeout(PATIENCE, answers).await.unwrap_or_default();
        // Not every desktop knows all of them. One that says yes is enough.
        let known: Vec<_> = <[_; 3]>::from(answers).into_iter().flatten().collect();
        *lock(&shown) = (!known.is_empty() && !known.contains(&true)).then_some(asked);
        tokio::time::sleep(LOOK).await;
    }
}

async fn ask_saver(session: &zbus::Connection, name: &str, path: &str) -> Option<bool> {
    let answer = session.call_method(Some(name), path, Some(name), "GetActive", &()).await.ok()?;
    answer.body().deserialize().ok()
}

/// Whether our login session is locked, or not the one on the screen, as after switching to another user or terminal.
/// `None` if this system has no logind. If there is one that does not say it, that counts as yes.
async fn ask_logind(system: &zbus::Connection) -> Option<bool> {
    const NAME: &str = "org.freedesktop.login1";
    // Of this program, or if it belongs to none, as a service of the user, the one with their desktop.
    let path = "/org/freedesktop/login1/session/auto";
    let properties = Some("org.freedesktop.DBus.Properties");
    let interface = "org.freedesktop.login1.Session";
    let answer = system.call_method(Some(NAME), path, properties, "GetAll", &interface).await;
    // It is not installed, or cannot run here.
    if let Err(zbus::Error::FDO(error)) = &answer
        && matches!(**error, fdo::Error::ServiceUnknown(_) | fdo::Error::SpawnChildExited(_))
    {
        return None;
    }
    let says = || -> Option<(bool, bool)> {
        let body = answer.ok()?.body();
        let mut said: HashMap<String, OwnedVariant> = body.deserialize().ok()?;
        let mut get = |name| said.remove(name).and_then(|value| bool::try_from(value).ok());
        // Not every logind knows whether it is locked.
        Some((get("Active")?, get("LockedHint").unwrap_or(false)))
    };
    Some(says().is_none_or(|(is_active, is_locked)| !is_active || is_locked))
}
