use std::any::Any;

use anyhow::{Result, bail};

use super::{Answer, Caller, Desktop};

pub async fn open(_caller: &Caller) -> Result<Desktop> {
    bail!("controlling this operating system is not supported yet")
}

pub fn show_tray(_tray: super::tray::Tray) {}

pub async fn ask(_caller: &Caller) -> Result<Answer> {
    bail!("controlling this operating system is not supported yet")
}

pub async fn confirm_quit(_text: &str) -> Result<bool> {
    bail!("controlling this operating system is not supported yet")
}

pub async fn announce(_caller: &Caller) -> Box<dyn Any + Send> {
    Box::new(())
}
