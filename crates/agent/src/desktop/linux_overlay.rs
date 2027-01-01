//! Shows marks on Wayland desktops that let programs put a layer on top of everything. KDE does.
//!
//! [`Layers`] is also what the outline uses.

use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;

use anyhow::{Context, Result};
use rustix::fs::{MemfdFlags, ftruncate, memfd_create};
use tiny_skia::Pixmap;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_output, wl_region, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::{self, ZwlrLayerShellV1};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::{
    self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1,
};

use super::ScreenId;
use super::marks::{Area, Areas, Attempts, Place, Surface};

/// The desktop can still be reading one while we already draw the next.
const BUFFERS: usize = 3;

/// The position of a screen, in the desktop's logical pixels.
pub(super) type Position = (i32, i32);

/// A connection to the desktop that can put layers on the selected screen.
pub(super) struct Layers<F> {
    queue: EventQueue<State>,
    state: State,
    compositor: wl_compositor::WlCompositor,
    shm: wl_shm::WlShm,
    shell: ZwlrLayerShellV1,
    /// The desktop's numbers for the screens. Unlike positions, they stay when the arrangement changes.
    screens: Vec<(ScreenId, Option<u32>)>,
    /// Which of them to use.
    selected: F,
}

/// A layer on top of everything else, which clicks go through.
pub(super) struct Layer {
    pub surface: wl_surface::WlSurface,
    layer: ZwlrLayerSurfaceV1,
    /// In logical pixels.
    pub size: (u32, u32),
}

impl Drop for Layer {
    fn drop(&mut self) {
        self.layer.destroy();
        self.surface.destroy();
    }
}

/// Memory that the desktop can read, for several buffers of the same size.
pub(super) struct Memory {
    file: File,
    pool: wl_shm_pool::WlShmPool,
    pub buffers: Vec<wl_buffer::WlBuffer>,
}

impl Memory {
    /// Where `data` goes is in bytes from the start of the first buffer.
    pub fn write(&self, data: &[u8], position: u64) -> std::io::Result<()> {
        self.file.write_all_at(data, position)
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        for buffer in &self.buffers {
            buffer.destroy();
        }
        self.pool.destroy();
    }
}

pub(super) struct Overlay<F> {
    layers: Layers<F>,
    window: Option<Window>,
    /// Counts them.
    windows: u32,
    attempts: Attempts,
}

#[derive(Default)]
struct State {
    outputs: Vec<Output>,
    /// The sizes of the layers, in logical pixels, once the desktop has said them.
    sizes: Vec<Option<(u32, u32)>>,
    /// The desktop has taken one of them away.
    closed: bool,
    /// The desktop has drawn a layer for which [`Layers::ask_if_drawn`] was called.
    drawn: bool,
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
    layer: Layer,
    memory: Memory,
    /// What each buffer does not show yet.
    stale: [Areas; BUFFERS],
    /// What the desktop has not been told about yet, because no buffer was free.
    owed: Areas,
}

impl<F: Fn() -> Option<ScreenId>> Layers<F> {
    /// `screens` is where they are now, and `selected` says which one to use.
    pub fn open(screens: &[(ScreenId, Position)], selected: F) -> Result<Self> {
        let connection = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<State>(&connection)?;
        let handle = queue.handle();
        let shell = globals.bind(&handle, 1..=4, ()).context("this desktop does not support it")?;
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
        Ok(Self { queue, state, compositor, shm, shell, screens, selected })
    }

    /// The desktop's number for the selected screen.
    pub fn selected(&self) -> Option<u32> {
        let selected = (self.selected)()?;
        self.screens.iter().find(|(id, _)| *id == selected)?.1
    }

    /// Puts layers on a screen. Each has the edges that it is at, and its size, where 0 is all there is between these.
    /// Returns them and the screen's scale. Nothing is visible yet.
    pub fn add(&mut self, screen: u32, wanted: &[(Anchor, (u32, u32))]) -> Result<(Vec<Layer>, i32)> {
        self.roundtrip()?;
        let output = self.state.outputs.iter().find(|output| output.name == screen);
        let output = output.context("the screen is gone")?;
        let scale = output.scale.max(1);
        let handle = self.queue.handle();
        let add = |(number, (anchor, (width, height))): (usize, &(Anchor, (u32, u32)))| {
            let surface = self.compositor.create_surface(&handle, ());
            let namespace = "cleandesk".to_owned();
            let layer = self.shell.get_layer_surface(
                &surface,
                Some(&output.output),
                zwlr_layer_shell_v1::Layer::Overlay,
                namespace,
                &handle,
                number,
            );
            layer.set_size(*width, *height);
            layer.set_anchor(*anchor);
            // Over panels too.
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            // Clicks go through to what is below.
            let nowhere = self.compositor.create_region(&handle, ());
            surface.set_input_region(Some(&nowhere));
            nowhere.destroy();
            surface.set_buffer_scale(scale);
            surface.commit();
            Layer { surface, layer, size: (0, 0) }
        };
        let mut layers: Vec<_> = wanted.iter().enumerate().map(add).collect();
        (self.state.sizes, self.state.closed) = (vec![None; wanted.len()], false);
        // The desktop answers right away. Nothing may be shown before that.
        self.roundtrip()?;
        self.roundtrip()?;
        for (layer, size) in layers.iter_mut().zip(&self.state.sizes) {
            layer.size = size.context("the desktop did not answer")?;
        }
        Ok((layers, scale))
    }

    /// Buffers of this size in pixels, all transparent.
    pub fn memory(&mut self, (width, height): (i32, i32), count: usize) -> Result<Memory> {
        let handle = self.queue.handle();
        let row = width * 4;
        let size = row * height;
        let file = File::from(memfd_create("cleandesk", MemfdFlags::CLOEXEC)?);
        ftruncate(&file, size as u64 * count as u64)?;
        let pool = self.shm.create_pool(file.as_fd(), size * count as i32, &handle, ());
        let buffers = (0..count)
            .map(|number| {
                let format = wl_shm::Format::Argb8888;
                pool.create_buffer(number as i32 * size, width, height, row, format, &handle, number)
            })
            .collect();
        Ok(Memory { file, pool, buffers })
    }

    /// Whether the layers are no longer what the desktop wants, for example after a change of the resolution.
    pub fn outdated(&self, sizes: &[(u32, u32)]) -> bool {
        self.state.closed || !self.state.sizes.iter().copied().eq(sizes.iter().copied().map(Some))
    }

    /// Reads what the desktop has sent, without waiting for more.
    pub fn read(&mut self) -> Result<()> {
        if let Some(events) = self.queue.prepare_read() {
            let _ = events.read();
        }
        self.queue.dispatch_pending(&mut self.state)?;
        Ok(())
    }

    /// The desktop's numbers for all screens there are now, and their scales.
    pub fn all_screens(&self) -> Vec<(u32, i32)> {
        self.state.outputs.iter().map(|output| (output.name, output.scale)).collect()
    }

    /// Whether the desktop has taken a layer away.
    pub fn is_closed(&self) -> bool {
        self.state.closed
    }

    /// Asks the desktop to tell us the next time that it draws this. It does not while something else is on the screen
    /// instead, such as the lock screen or the session of another user.
    pub fn ask_if_drawn(&self, layer: &Layer) -> Result<()> {
        layer.surface.frame(&self.queue.handle(), ());
        layer.surface.commit();
        self.queue.flush()?;
        Ok(())
    }

    /// Whether that has happened since the last call.
    pub fn was_drawn(&mut self) -> bool {
        std::mem::take(&mut self.state.drawn)
    }

    pub fn roundtrip(&mut self) -> Result<()> {
        self.queue.roundtrip(&mut self.state)?;
        Ok(())
    }
}

impl<F: Fn() -> Option<ScreenId>> Overlay<F> {
    pub fn new(layers: Layers<F>) -> Self {
        Self { layers, window: None, windows: 0, attempts: Attempts::default() }
    }

    fn create(&mut self, screen: u32) -> Result<Window> {
        // The whole screen. The size that the portal reports is not always the real one.
        let (mut layers, scale) = self.layers.add(screen, &[(Anchor::all(), (0, 0))])?;
        let layer = layers.remove(0);
        let (width, height) = layer.size;
        self.layers.state.free = [true; BUFFERS];
        self.windows += 1;
        let place = Place {
            screen: (screen as i32, 0),
            window: self.windows,
            width: width * scale as u32,
            height: height * scale as u32,
            scale: scale as f32,
        };
        let memory = self.layers.memory((place.width as i32, place.height as i32), BUFFERS)?;
        Ok(Window { place, layer, memory, stale: Default::default(), owed: Areas::default() })
    }

    fn show(&mut self, canvas: &Pixmap) -> Result<()> {
        self.layers.read()?;
        let Some(window) = &mut self.window else { return Ok(()) };
        let free = &mut self.layers.state.free;
        let Some(number) = free.iter().position(|free| *free).filter(|_| !window.owed.is_empty()) else {
            return Ok(());
        };
        for stale in std::mem::take(&mut window.stale[number]).iter() {
            window.copy(canvas, *stale, number)?;
        }
        free[number] = false;
        let surface = &window.layer.surface;
        surface.attach(Some(&window.memory.buffers[number]), 0, 0);
        for changed in std::mem::take(&mut window.owed).iter() {
            surface.damage_buffer(
                changed.left as i32,
                changed.top as i32,
                changed.width() as i32,
                changed.height() as i32,
            );
        }
        surface.commit();
        self.layers.queue.flush()?;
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
            self.memory.write(&line, (start + from) as u64)?;
        }
        Ok(())
    }
}

impl<F: Fn() -> Option<ScreenId>> Surface for Overlay<F> {
    fn prepare(&mut self) -> Option<Place> {
        let screen = self.layers.selected()?;
        // The size changes with the resolution.
        let differs = |window: &Window| {
            let scale = window.place.scale as u32;
            let size = (window.place.width / scale, window.place.height / scale);
            window.place.screen.0 != screen as i32 || self.layers.outdated(&[size])
        };
        if self.window.as_ref().is_some_and(differs) {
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

    fn present(&mut self, canvas: &Pixmap, changed: &[Area]) {
        if let Some(window) = &mut self.window {
            for areas in window.stale.iter_mut().chain([&mut window.owed]) {
                areas.extend(changed.iter().copied());
            }
        }
        self.poll(canvas);
    }

    fn poll(&mut self, canvas: &Pixmap) {
        if let Err(e) = self.show(canvas) {
            self.attempts.failed(&format!("{e:#}"));
            self.window = None;
        }
    }

    fn hide(&mut self) {
        self.window = None;
        let _ = self.layers.roundtrip();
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

impl Dispatch<ZwlrLayerSurfaceV1, usize> for State {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        number: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, width, height } => {
                layer.ack_configure(serial);
                if let Some(size) = state.sizes.get_mut(*number) {
                    *size = (width > 0 && height > 0).then_some((width, height));
                }
            }
            zwlr_layer_surface_v1::Event::Closed => state.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.drawn |= matches!(event, wl_callback::Event::Done { .. });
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
