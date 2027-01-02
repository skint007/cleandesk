//! The viewer: a directory of computers and a window onto one of them.

pub mod app;
mod bar;
mod call_panel;
mod chat_panel;
mod clipboard;
mod control_panel;
pub mod directory;
mod drawing;
pub mod files;
mod files_panel;
mod icons;
pub mod keyboard;
mod people;
mod pointer;
pub mod session;
mod settings;
mod shortcuts;
pub mod sound;
mod theme;
pub mod updates;
mod versions;
pub mod voice;
mod widgets;
pub mod window;

use std::sync::Arc;

pub use settings::Settings;

/// Called from background tasks when there is something new to show.
pub type Wake = Arc<dyn Fn() + Send + Sync>;
