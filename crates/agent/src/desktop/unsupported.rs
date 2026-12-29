use std::any::Any;

use anyhow::{Result, bail};

use super::Desktop;

pub async fn open() -> Result<Desktop> {
    bail!("controlling this operating system is not supported yet")
}

pub async fn ask(_viewer: &str) -> Result<bool> {
    bail!("controlling this operating system is not supported yet")
}

pub async fn announce(_viewer: &str) -> Box<dyn Any + Send> {
    Box::new(())
}
