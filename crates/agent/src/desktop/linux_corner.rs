//! Keeps the window of a call where everyone sees it, on X11. The window is one that the desktop does not manage, so
//! nobody can minimize it, and it is on every virtual desktop. We only have to put it in the right place. KDE and GNOME
//! have X11 for other programs.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::runtime::Handle;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt as _, MapState, StackMode, Window,
};
use x11rb::rust_connection::RustConnection;

use crate::lock;

/// From the edges of the screen.
const MARGIN: i32 = 16;
/// How often to ask whether the screen is locked.
const LOOK: Duration = Duration::from_millis(400);
/// How long the desktop can take to answer that.
const PATIENCE: Duration = Duration::from_secs(2);

pub(crate) struct Corner {
    connection: RustConnection,
    root: Window,
    /// `None` if nobody knows. Then it counts as locked.
    is_locked: Arc<Mutex<Option<bool>>>,
}

impl Corner {
    /// Fails if the desktop does not let programs decide where their windows are.
    pub fn new(runtime: &Handle) -> Result<Self> {
        let (connection, screen) =
            x11rb::connect(None).ok().context("it needs XWayland, which does not run there")?;
        let root = connection.setup().roots[screen].root;
        let is_locked = Arc::new(Mutex::new(None));
        runtime.spawn(follow_lock(is_locked.clone()));
        Ok(Self { connection, root, is_locked })
    }

    /// Puts the window where it has to be, above all others. Returns whether someone can see it. To be called again and
    /// again.
    pub fn hold(&self, window: &impl HasWindowHandle) -> bool {
        let Ok(handle) = window.window_handle() else { return false };
        let RawWindowHandle::Xlib(handle) = handle.as_raw() else { return false };
        self.place(handle.window as Window).unwrap_or(false) && *lock(&self.is_locked) == Some(false)
    }

    fn place(&self, window: Window) -> Result<bool> {
        let connection = &self.connection;
        let monitors = connection.randr_get_monitors(self.root, true)?.reply()?.monitors;
        let main = monitors.iter().find(|monitor| monitor.primary).or(monitors.first());
        let main = main.context("there is no screen")?;
        let (mut right, mut bottom) =
            (i32::from(main.x) + i32::from(main.width), i32::from(main.y) + i32::from(main.height));
        // Not over the panel.
        if let Some([x, y, width, height]) = self.work_area() {
            (right, bottom) = (right.min(x + width), bottom.min(y + height));
        }
        let size = connection.get_geometry(window)?.reply()?;
        let place = ConfigureWindowAux::new()
            .x(right - i32::from(size.width) - MARGIN)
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

/// Notes whether the screen is locked. The desktop hides all windows then.
async fn follow_lock(is_locked: Arc<Mutex<Option<bool>>>) {
    let buses = tokio::join!(zbus::Connection::session(), zbus::Connection::system());
    let (session, system) = (buses.0.ok(), buses.1.ok());
    loop {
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
                    let place = "/org/freedesktop/login1/session/auto";
                    let (service, interface) = ("org.freedesktop.login1", "org.freedesktop.login1.Session");
                    let session = zbus::Proxy::new(system.as_ref()?, service, place, interface).await.ok()?;
                    session.get_property::<bool>("LockedHint").await.ok()
                },
            )
        };
        let answers = tokio::time::timeout(PATIENCE, answers).await.unwrap_or_default();
        // Not every desktop knows all of them. One that says yes is enough.
        let known: Vec<_> = <[_; 3]>::from(answers).into_iter().flatten().collect();
        *lock(&is_locked) = (!known.is_empty()).then(|| known.contains(&true));
        tokio::time::sleep(LOOK).await;
    }
}

async fn ask_saver(session: &zbus::Connection, name: &str, path: &str) -> Option<bool> {
    let answer = session.call_method(Some(name), path, Some(name), "GetActive", &()).await.ok()?;
    answer.body().deserialize().ok()
}
