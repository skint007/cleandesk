//! Shows the outline on Wayland desktops that let programs put a layer on top of everything. KDE does.
//!
//! No protocol keeps a layer out of the captured picture, but KDE's own scripts can. On other desktops, the viewer
//! sees the outline too.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use cleandesk_proto::{Outline as Look, write_private};
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tracing::warn;
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::Anchor;
use zbus::Connection;

use super::ScreenId;
use super::linux_overlay::{Layer, Layers, Memory};
use super::marks::Attempts;
use super::native::is_kde;
use super::outline::Edges;

/// KDE answers within a few milliseconds.
const HIDE_TIME: Duration = Duration::from_secs(2);

pub(super) struct EdgeLayers<F> {
    layers: Layers<F>,
    look: Look,
    runtime: Handle,
    shown: Option<Shown>,
    attempts: Attempts,
}

struct Shown {
    screen: u32,
    sizes: Vec<(u32, u32)>,
    _edges: Vec<(Layer, Memory)>,
}

impl<F: Fn() -> Option<ScreenId>> EdgeLayers<F> {
    pub fn new(layers: Layers<F>, look: Look, runtime: Handle) -> Self {
        Self { layers, look, runtime, shown: None, attempts: Attempts::default() }
    }

    /// One layer for each edge. A single one for the whole screen would take a lot of memory, and the desktop would
    /// have to blend all of it into every picture.
    fn create(&mut self, screen: u32) -> Result<Shown> {
        let thickness = self.look.thickness;
        let edges = [
            (Anchor::Top | Anchor::Left | Anchor::Right, (0, thickness)),
            (Anchor::Bottom | Anchor::Left | Anchor::Right, (0, thickness)),
            (Anchor::Left | Anchor::Top | Anchor::Bottom, (thickness, 0)),
            (Anchor::Right | Anchor::Top | Anchor::Bottom, (thickness, 0)),
        ];
        let (layers, scale) = self.layers.add(screen, &edges)?;
        let sizes = layers.iter().map(|layer| layer.size).collect();
        let mut edges = Vec::new();
        for layer in layers {
            let (width, height) = layer.size;
            let size = (width as i32 * scale, height as i32 * scale);
            let memory = self.layers.memory(size, 2)?;
            // Transparent at first. KDE has to know the window before it can hide it, and the viewer would see it
            // until then.
            layer.surface.attach(Some(&memory.buffers[0]), 0, 0);
            layer.surface.commit();
            edges.push((layer, memory, size));
        }
        self.layers.roundtrip()?;
        if is_kde() {
            let hidden = self.runtime.block_on(hide(edges.len(), thickness));
            if let Err(e) = hidden {
                warn!("the viewer sees the outline around the screen as well: {e:#}");
            }
        }
        let [r, g, b] = self.look.color;
        for (layer, memory, (width, height)) in &edges {
            let pixels = [b, g, r, 255].repeat(*width as usize * *height as usize);
            // The second buffer.
            memory.write(&pixels, pixels.len() as u64)?;
            layer.surface.attach(Some(&memory.buffers[1]), 0, 0);
            layer.surface.damage_buffer(0, 0, *width, *height);
            layer.surface.commit();
        }
        self.layers.roundtrip()?;
        let edges = edges.into_iter().map(|(layer, memory, _)| (layer, memory)).collect();
        Ok(Shown { screen, sizes, _edges: edges })
    }
}

impl<F: Fn() -> Option<ScreenId>> Edges for EdgeLayers<F> {
    fn update(&mut self) {
        let _ = self.layers.read();
        let screen = self.layers.selected();
        let wrong = |shown: &Shown| Some(shown.screen) != screen || self.layers.outdated(&shown.sizes);
        if self.shown.as_ref().is_some_and(wrong) {
            self.shown = None;
            let _ = self.layers.roundtrip();
        }
        if self.shown.is_none()
            && self.attempts.allowed()
            && let Some(screen) = screen
        {
            match self.create(screen) {
                Ok(shown) => {
                    self.attempts.worked();
                    self.shown = Some(shown);
                }
                Err(e) => self.attempts.failed(&format!("{e:#}")),
            }
        }
    }
}

#[zbus::proxy(
    interface = "org.kde.kwin.Scripting",
    default_service = "org.kde.KWin",
    default_path = "/Scripting"
)]
trait Scripting {
    #[zbus(name = "loadScript")]
    fn load_script(&self, path: &str, name: &str) -> zbus::Result<i32>;
    #[zbus(name = "unloadScript")]
    fn unload_script(&self, name: &str) -> zbus::Result<bool>;
}

/// What the script calls when it is done.
struct Done(mpsc::Sender<String>);

#[zbus::interface(name = "dev.skint007.cleandesk.Outline")]
impl Done {
    fn hidden(&self, count: String) {
        let _ = self.0.try_send(count);
    }
}

/// Keeps our thin windows, of which there are `count`, out of everything that KDE captures. The script runs once and
/// is gone again afterwards. What it sets belongs to these windows, so nothing about it lasts.
async fn hide(count: usize, thickness: u32) -> Result<()> {
    let (done_tx, mut done) = mpsc::channel(1);
    let connection = Connection::session().await?;
    connection.object_server().at("/", Done(done_tx)).await?;
    let address = connection.unique_name().context("no name on the bus")?;
    let scripting = ScriptingProxy::new(&connection).await?;
    let name = format!("cleandesk-outline-{}", std::process::id());
    let path = dirs::runtime_dir().context("no runtime directory")?.join(format!("{name}.js"));
    write_private(&path, script(std::process::id(), thickness, address).as_bytes())?;
    let work = async {
        let id = scripting.load_script(&path.to_string_lossy(), &name).await?;
        let script = format!("/Scripting/Script{id}");
        connection.call_method(Some("org.kde.KWin"), script, Some("org.kde.kwin.Script"), "run", &()).await?;
        done.recv().await.context("the script did not run")
    };
    let hidden = tokio::time::timeout(HIDE_TIME, work).await;
    let _ = std::fs::remove_file(&path);
    let _ = tokio::time::timeout(HIDE_TIME, scripting.unload_script(&name)).await;
    let hidden = hidden.context("no answer from KDE")??;
    ensure!(hidden == count.to_string(), "this version of KDE cannot hide it");
    Ok(())
}

fn script(pid: u32, thickness: u32, address: &str) -> String {
    format!(
        r#"let hidden = 0;
for (const window of workspace.windowList()) {{
    // Not the one with the marks, which covers the whole screen. The viewer has to see that.
    if (window.pid === {pid} && Math.min(window.width, window.height) <= {thickness}
        && "excludeFromCapture" in window) {{
        window.excludeFromCapture = true;
        hidden += window.excludeFromCapture ? 1 : 0;
    }}
}}
callDBus("{address}", "/", "dev.skint007.cleandesk.Outline", "Hidden", String(hidden));
"#
    )
}
