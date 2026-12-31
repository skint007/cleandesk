use std::time::Instant;

use anyhow::{Result, bail};
use tokio::runtime::Handle;
use winit::raw_window_handle::HasWindowHandle;

pub(crate) struct Corner;

impl Corner {
    pub fn new(_: &Handle) -> Result<Self> {
        bail!("this system is not supported yet")
    }

    pub fn hold(&self, _: &impl HasWindowHandle) -> Option<Instant> {
        None
    }
}
