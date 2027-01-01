//! What we ask of the desktop for our window: to leave shortcuts such as Alt+Tab to it while it has the focus, and
//! to bring it to the front.

use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle};

/// Gives the shortcuts back when dropped. Has to be dropped before the window is.
pub struct Shortcuts {
    #[cfg(target_os = "linux")]
    wayland: Option<wayland::Inhibit>,
    #[cfg(target_os = "linux")]
    raise: Option<wayland::Raise>,
}

impl Shortcuts {
    pub fn new(window: &(impl HasDisplayHandle + HasWindowHandle)) -> Self {
        #[cfg(target_os = "linux")]
        return Self { wayland: wayland::Inhibit::new(window), raise: wayland::Raise::new(window) };
        #[cfg(not(target_os = "linux"))]
        {
            let _ = window;
            Self {}
        }
    }

    /// Whether this desktop lets us ask. So far only on Wayland.
    pub fn supported(&self) -> bool {
        #[cfg(target_os = "linux")]
        return self.wayland.is_some();
        #[cfg(not(target_os = "linux"))]
        false
    }

    /// Brings our window to the front. Desktops on Wayland only do that with a token, which they give to the
    /// program that the user has just clicked on.
    pub fn raise(&mut self, token: String) {
        #[cfg(target_os = "linux")]
        if let Some(raise) = &self.raise {
            raise.raise(token);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = token;
    }

    /// Whether shortcuts should come to our window from now on.
    pub fn capture(&mut self, on: bool) {
        #[cfg(target_os = "linux")]
        if let Some(wayland) = &mut self.wayland {
            wayland.set(on);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = on;
    }
}

#[cfg(target_os = "linux")]
mod wayland {
    use tracing::warn;
    use wayland_backend::client::{Backend, ObjectId};
    use wayland_client::globals::{GlobalListContents, registry_queue_init};
    use wayland_client::protocol::{wl_registry::WlRegistry, wl_seat::WlSeat, wl_surface::WlSurface};
    use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop};
    use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
        zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1 as Manager,
        zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1 as Inhibitor,
    };
    use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1 as Activation;
    use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};

    /// We need nothing from the events, but they have to go somewhere.
    struct Ignore;

    impl Dispatch<WlRegistry, GlobalListContents> for Ignore {
        fn event(
            _: &mut Self,
            _: &WlRegistry,
            _: <WlRegistry as Proxy>::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }
    delegate_noop!(Ignore: ignore WlSeat);
    delegate_noop!(Ignore: ignore Inhibitor);
    delegate_noop!(Ignore: Manager);
    delegate_noop!(Ignore: Activation);

    pub struct Inhibit {
        connection: Connection,
        queue: EventQueue<Ignore>,
        manager: Manager,
        seat: WlSeat,
        surface: WlSurface,
        active: Option<Inhibitor>,
    }

    /// The window's connection to the desktop, and the window itself. `None` on X11.
    fn share(window: &(impl HasDisplayHandle + HasWindowHandle)) -> Option<(Connection, WlSurface)> {
        let RawDisplayHandle::Wayland(display) = window.display_handle().ok()?.as_raw() else {
            return None;
        };
        let RawWindowHandle::Wayland(handle) = window.window_handle().ok()?.as_raw() else {
            return None;
        };
        // SAFETY: winit has just told us about this connection, which it keeps until its window closes. All that we make from
        // it is in `Shortcuts`, which goes before that, see `App::on_exit`.
        let connection = Connection::from_backend(unsafe {
            Backend::from_foreign_display(display.display.as_ptr().cast())
        });
        // SAFETY: the same goes for the surface, which belongs to the window.
        let id = unsafe { ObjectId::from_ptr(WlSurface::interface(), handle.surface.as_ptr().cast()) };
        let surface = WlSurface::from_id(&connection, id.ok()?).ok()?;
        Some((connection, surface))
    }

    pub struct Raise {
        connection: Connection,
        activation: Activation,
        surface: WlSurface,
    }

    impl Raise {
        /// `None` on X11, and on desktops that do not offer this.
        pub fn new(window: &(impl HasDisplayHandle + HasWindowHandle)) -> Option<Self> {
            let (connection, surface) = share(window)?;
            let (globals, queue) = registry_queue_init::<Ignore>(&connection).ok()?;
            let activation = globals.bind(&queue.handle(), 1..=1, ()).ok()?;
            Some(Self { connection, activation, surface })
        }

        pub fn raise(&self, token: String) {
            // Would end the program.
            if token.contains('\0') {
                return;
            }
            self.activation.activate(token, &self.surface);
            if let Err(e) = self.connection.flush() {
                warn!("could not bring the window to the front: {e}");
            }
        }
    }

    impl Drop for Raise {
        fn drop(&mut self) {
            self.activation.destroy();
        }
    }

    impl Inhibit {
        /// `None` on X11, and on desktops that do not offer this.
        pub fn new(window: &(impl HasDisplayHandle + HasWindowHandle)) -> Option<Self> {
            let (connection, surface) = share(window)?;
            let (globals, queue) = registry_queue_init::<Ignore>(&connection).ok()?;
            let manager = globals.bind(&queue.handle(), 1..=1, ()).ok()?;
            let seat = globals.bind(&queue.handle(), 1..=1, ()).ok()?;
            Some(Self { connection, queue, manager, seat, surface, active: None })
        }

        pub fn set(&mut self, on: bool) {
            if on != self.active.is_some() {
                match self.active.take() {
                    Some(inhibitor) => inhibitor.destroy(),
                    None => {
                        let queue = self.queue.handle();
                        self.active =
                            Some(self.manager.inhibit_shortcuts(&self.surface, &self.seat, &queue, ()));
                    }
                }
                if let Err(e) = self.connection.flush() {
                    warn!("could not ask for the desktop's shortcuts: {e}");
                }
            }
            let _ = self.queue.dispatch_pending(&mut Ignore);
        }
    }

    impl Drop for Inhibit {
        fn drop(&mut self) {
            self.set(false);
        }
    }
}
