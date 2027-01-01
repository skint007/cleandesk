#![cfg_attr(windows, windows_subsystem = "windows")]

use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;
use cleandesk_viewer::app::App;
use cleandesk_viewer::keyboard::{Grab, WithKeyboard};
use cleandesk_viewer::{Settings, updates, window};
use eframe::{NativeOptions, UserEvent, egui};
use winit::event_loop::EventLoop;

/// Shows the computers on your CleanDesk server and connects to them.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Settings file [default: cleandesk/viewer.json in the user configuration directory]
    #[arg(long, env = "CLEANDESK_VIEWER_CONFIG")]
    config: Option<PathBuf>,
    /// Bring the window to the front that is already open, if there is one
    #[arg(long)]
    show: bool,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt().with_max_level(tracing::Level::WARN).init();
    let cli = Cli::parse();
    updates::enable();
    let before = updates::Window::before();
    // Someone who opens CleanDesk wants this computer to be reachable too, if it is set up for that. But an update
    // must not bring back an agent that they have quit.
    let updated = before.is_some();
    let mut agent = std::thread::spawn(move || if updated { Ok(false) } else { cleandesk_service::start() });
    let settings = match cli.config {
        Some(path) => path,
        None => Settings::default_path()?,
    };

    // The UI owns the main thread and starts background tasks on this runtime.
    let runtime = tokio::runtime::Runtime::new()?;
    let _guard = runtime.enter();
    if cli.show {
        let token = std::env::var("XDG_ACTIVATION_TOKEN").ok().filter(|token| !token.is_empty());
        if runtime.block_on(window::show_existing(&settings, token)) {
            // It would end together with us.
            match agent.join() {
                // Only a window of our own can say that.
                Ok(Err(e)) => agent = std::thread::spawn(|| Err(e)),
                _ => return Ok(()),
            }
        }
    }

    let mut viewport = egui::ViewportBuilder::default()
        .with_app_id("cleandesk")
        .with_inner_size([960.0, 640.0])
        .with_min_inner_size([680.0, 420.0]);
    if let Some(before) = &before {
        viewport = viewport.with_active(before.focused).with_maximized(before.maximized);
        if let Some(size) = before.size {
            viewport = viewport.with_inner_size(size);
        }
        if let Some(position) = before.position {
            viewport = viewport.with_position(position);
        }
    }
    let options = NativeOptions { viewport, ..Default::default() };
    let grab = Grab::default();
    let mut event_loop = EventLoop::<UserEvent>::with_user_event();
    #[cfg(windows)]
    let typed = cleandesk_chat::alt_numbers::Typed::default();
    #[cfg(windows)]
    cleandesk_viewer::keyboard::hear_alt_numbers(&mut event_loop, grab.clone(), typed.clone());
    let event_loop = event_loop.build()?;
    let app = eframe::create_native(
        "CleanDesk",
        options,
        Box::new({
            let grab = grab.clone();
            move |cc| {
                #[cfg(windows)]
                typed.install(&cc.egui_ctx);
                Ok(Box::new(App::new(cc, settings, grab, agent, before)))
            }
        }),
        &event_loop,
    );
    event_loop.run_app(&mut WithKeyboard::new(app, grab))?;
    updates::start_again()
}
