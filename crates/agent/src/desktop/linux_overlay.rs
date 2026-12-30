//! Shows marks on Wayland desktops that let programs put a layer on top of everything. KDE does.

use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;

use anyhow::{Context, Result};
use rustix::fs::{MemfdFlags, ftruncate, memfd_create};
use tiny_skia::Pixmap;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_output, wl_region, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::{
    self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1,
};

use super::ScreenId;
use super::marks::{Area, Attempts, Place, Surface};

/// The desktop can still be reading one while we already draw the next.
const BUFFERS: usize = 3;

/// The position of a screen, in the desktop's logical pixels.
pub(super) type Position = (i32, i32);

pub(super) struct Overlay<F> {
    queue: EventQueue<State>,
    state: State,
    compositor: wl_compositor::WlCompositor,
    shm: wl_shm::WlShm,
    layers: ZwlrLayerShellV1,
    /// The desktop's numbers for the screens. Unlike positions, they stay when the arrangement changes.
    screens: Vec<(ScreenId, Option<u32>)>,
    /// Which of them to use.
    selected: F,
    window: Option<Window>,
    /// Counts them.
    windows: u32,
    attempts: Attempts,
}

#[derive(Default)]
struct State {
    outputs: Vec<Output>,
    /// The size of the window, in logical pixels, once the desktop has said it.
    size: Option<(u32, u32)>,
    closed: bool,
    /// By their number. Not read by the desktop at the moment.
    free: [bool; BUFFERS],
}

struct Output {
    name: u32,
    output: wl_output::WlOutput,
    position: (i32, i32),
    scale: i32,
}

struct Window {
    place: Place,
    surface: wl_surface::WlSurface,
    layer: ZwlrLayerSurfaceV1,
    memory: File,
    pool: wl_shm_pool::WlShmPool,
    buffers: Vec<wl_buffer::WlBuffer>,
    /// What each buffer does not show yet.
    stale: [Option<Area>; BUFFERS],
    /// What the desktop has not been told about yet, because no buffer was free.
    owed: Option<Area>,
}

impl<F: Fn() -> Option<ScreenId>> Overlay<F> {
    /// `screens` is where they are now, and `selected` says which one to use.
    pub fn open(screens: &[(ScreenId, Position)], selected: F) -> Result<Self> {
        let connection = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<State>(&connection)?;
        let handle = queue.handle();
        let layers = globals.bind(&handle, 1..=4, ()).context("this desktop does not support it")?;
        let compositor = globals.bind(&handle, 4..=6, ())?;
        let shm = globals.bind(&handle, 1..=1, ())?;
        let mut state = State::default();
        for global in globals.contents().clone_list() {
            if global.interface == wl_output::WlOutput::interface().name {
                state.add_output(globals.registry(), global.name, global.version, &handle);
            }
        }
        queue.roundtrip(&mut state)?;
        let number = |position: &Position| {
            state.outputs.iter().find(|output| output.position == *position).map(|output| output.name)
        };
        let screens = screens.iter().map(|(id, position)| (*id, number(position))).collect();
        let (window, windows, attempts) = (None, 0, Attempts::default());
        Ok(Self { queue, state, compositor, shm, layers, screens, selected, window, windows, attempts })
    }

    fn create(&mut self, screen: u32) -> Result<Window> {
        self.queue.roundtrip(&mut self.state)?;
        let output = self.state.outputs.iter().find(|output| output.name == screen);
        let output = output.context("the screen is gone")?;
        let scale = output.scale.max(1);
        let handle = self.queue.handle();
        let surface = self.compositor.create_surface(&handle, ());
        let namespace = "cleandesk".to_owned();
        let layer = self.layers.get_layer_surface(
            &surface,
            Some(&output.output),
            Layer::Overlay,
            namespace,
            &handle,
            (),
        );
        // The whole screen. The size that the portal reports is not always the real one.
        layer.set_size(0, 0);
        layer.set_anchor(Anchor::all());
        // Over panels too.
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        // Clicks go through to what is below.
        let nowhere = self.compositor.create_region(&handle, ());
        surface.set_input_region(Some(&nowhere));
        nowhere.destroy();
        surface.set_buffer_scale(scale);
        surface.commit();
        (self.state.size, self.state.closed, self.state.free) = (None, false, [true; BUFFERS]);
        // The desktop answers right away. Nothing may be shown before that.
        self.queue.roundtrip(&mut self.state)?;
        self.queue.roundtrip(&mut self.state)?;
        let (width, height) = self.state.size.context("the desktop did not answer")?;
        self.windows += 1;
        let place = Place {
            screen: (screen as i32, 0),
            window: self.windows,
            width: width * scale as u32,
            height: height * scale as u32,
            scale: scale as f32,
        };

        let row = place.width as i32 * 4;
        let size = row * place.height as i32;
        let memory = File::from(memfd_create("cleandesk", MemfdFlags::CLOEXEC)?);
        ftruncate(&memory, size as u64 * BUFFERS as u64)?;
        let pool = self.shm.create_pool(memory.as_fd(), size * BUFFERS as i32, &handle, ());
        let buffers = (0..BUFFERS)
            .map(|number| {
                let (width, height) = (place.width as i32, place.height as i32);
                let format = wl_shm::Format::Argb8888;
                pool.create_buffer(number as i32 * size, width, height, row, format, &handle, number)
            })
            .collect();
        Ok(Window { place, surface, layer, memory, pool, buffers, stale: [None; BUFFERS], owed: None })
    }

    fn show(&mut self, canvas: &Pixmap) -> Result<()> {
        self.queue.dispatch_pending(&mut self.state)?;
        let Some(window) = &mut self.window else { return Ok(()) };
        let (Some(changed), Some(number)) = (window.owed, self.state.free.iter().position(|free| *free))
        else {
            return Ok(());
        };
        if let Some(stale) = window.stale[number].take() {
            window.copy(canvas, stale, number)?;
        }
        self.state.free[number] = false;
        window.owed = None;
        window.surface.attach(Some(&window.buffers[number]), 0, 0);
        window.surface.damage_buffer(
            changed.left as i32,
            changed.top as i32,
            changed.width() as i32,
            changed.height() as i32,
        );
        window.surface.commit();
        self.queue.flush()?;
        Ok(())
    }
}

impl Window {
    fn copy(&self, canvas: &Pixmap, area: Area, number: usize) -> Result<()> {
        let row = self.place.width as usize * 4;
        let start = number * row * self.place.height as usize;
        let mut line = Vec::with_capacity(area.width() as usize * 4);
        for y in area.top as usize..area.bottom as usize {
            let from = y * row + area.left as usize * 4;
            let pixels = &canvas.data()[from..from + area.width() as usize * 4];
            line.clear();
            line.extend(pixels.as_chunks::<4>().0.iter().flat_map(|[r, g, b, a]| [*b, *g, *r, *a]));
            self.memory.write_all_at(&line, (start + from) as u64)?;
        }
        Ok(())
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        for buffer in &self.buffers {
            buffer.destroy();
        }
        self.pool.destroy();
        self.layer.destroy();
        self.surface.destroy();
    }
}

impl<F: Fn() -> Option<ScreenId>> Surface for Overlay<F> {
    fn prepare(&mut self) -> Option<Place> {
        let selected = (self.selected)()?;
        let screen = self.screens.iter().find(|(id, _)| *id == selected)?.1?;
        // The size changes with the resolution.
        let differs = |window: &Window| {
            let scale = window.place.scale as u32;
            let size = Some((window.place.width / scale, window.place.height / scale));
            window.place.screen.0 != screen as i32 || self.state.size != size
        };
        if self.state.closed || self.window.as_ref().is_some_and(differs) {
            self.hide();
        }
        if self.window.is_none() && self.attempts.allowed() {
            match self.create(screen) {
                Ok(window) => {
                    self.attempts.worked();
                    self.window = Some(window);
                }
                Err(e) => self.attempts.failed(&format!("{e:#}")),
            }
        }
        self.window.as_ref().map(|window| window.place)
    }

    fn present(&mut self, canvas: &Pixmap, changed: Area) {
        if let Some(window) = &mut self.window {
            for area in window.stale.iter_mut().chain([&mut window.owed]) {
                *area = Some(area.map_or(changed, |area| area.union(changed)));
            }
        }
        self.poll(canvas);
    }

    fn poll(&mut self, canvas: &Pixmap) {
        // Reads what the desktop has sent, without waiting for more.
        if let Some(events) = self.queue.prepare_read() {
            let _ = events.read();
        }
        if let Err(e) = self.show(canvas) {
            self.attempts.failed(&format!("{e:#}"));
            self.window = None;
        }
    }

    fn hide(&mut self) {
        self.window = None;
        self.state.closed = false;
        let _ = self.queue.roundtrip(&mut self.state);
    }
}

impl State {
    fn add_output(
        &mut self,
        registry: &wl_registry::WlRegistry,
        name: u32,
        version: u32,
        handle: &QueueHandle<Self>,
    ) {
        let output = registry.bind(name, version.min(4), handle, name);
        self.outputs.push(Output { name, output, position: (0, 0), scale: 1 });
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        handle: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global { name, interface, version }
                if interface == wl_output::WlOutput::interface().name =>
            {
                state.add_output(registry, name, version, handle);
            }
            wl_registry::Event::GlobalRemove { name } => state.outputs.retain(|output| output.name != name),
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state.outputs.iter_mut().find(|output| output.name == *name) else { return };
        match event {
            wl_output::Event::Geometry { x, y, .. } => output.position = (x, y),
            wl_output::Event::Scale { factor } => output.scale = factor,
            _ => {}
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, width, height } => {
                layer.ack_configure(serial);
                state.size = (width > 0 && height > 0).then_some((width, height));
            }
            zwlr_layer_surface_v1::Event::Closed => state.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, usize> for State {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        number: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            state.free[*number] = true;
        }
    }
}

delegate_noop!(State: wl_compositor::WlCompositor);
delegate_noop!(State: wl_region::WlRegion);
delegate_noop!(State: wl_shm_pool::WlShmPool);
delegate_noop!(State: ZwlrLayerShellV1);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_surface::WlSurface);
