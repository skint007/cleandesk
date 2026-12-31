use anyhow::{Result, bail};

use super::sound::Samples;

pub fn capture(_: &Samples) -> Result<()> {
    bail!("this system is not supported yet")
}
