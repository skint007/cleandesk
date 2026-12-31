#![cfg_attr(windows, windows_subsystem = "windows")]

use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;
use cleandesk_viewer::app::{App, agent_problem};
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
    // Someone who opens CleanDesk wants this computer to be reachable too, if it is set up for that.
    let agent = std::thread::spawn(cleandesk_service::start);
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
            if let Ok(Err(e)) = agent.join() {
                let dialog =
                    rfd::MessageDialog::new().set_title("CleanDesk").set_level(rfd::MessageLevel::Warning);
                dialog.set_description(agent_problem(&e)).show();
            }
            return Ok(());
        }
    }

    let options = NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id("cleandesk")
            .with_inner_size([960.0, 640.0])
            .with_min_inner_size([680.0, 420.0]),
        ..Default::default()
    };
    let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
    let grab = Grab::default();
    let app = eframe::create_native(
        "CleanDesk",
        options,
        Box::new({
            let grab = grab.clone();
            move |cc| Ok(Box::new(App::new(cc, settings, grab, agent)))
        }),
        &event_loop,
    );
    event_loop.run_app(&mut WithKeyboard::new(app, grab))?;
    Ok(())
}
