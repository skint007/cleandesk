use std::any::Any;

use anyhow::{Result, bail};

use super::{Answer, Desktop, Question};

pub async fn open() -> Result<Desktop> {
    bail!("controlling this operating system is not supported yet")
}

pub fn show_tray(_tray: super::tray::Tray) {}

pub async fn ask(_question: String, _origin: Option<String>) -> Result<Answer> {
    bail!("controlling this operating system is not supported yet")
}

pub(super) async fn confirm(_question: Question) -> Result<bool> {
    bail!("controlling this operating system is not supported yet")
}

pub async fn announce(_text: String) -> Box<dyn Any + Send> {
    Box::new(())
}
