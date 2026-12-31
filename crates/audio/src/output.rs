use anyhow::{Context, Result};
use cpal::DeviceId;
use cpal::traits::{DeviceTrait, HostTrait};

/// What the system plays sound on.
///
/// Elsewhere, a stream follows when the system changes to another output. On Windows we have to look ourselves, see
/// [`Self::is_replaced`]. cpal can follow there too, but once a device has gone away while it does, it may not be able to
/// open the default one any more until the program ends (<https://github.com/RustAudio/cpal/issues/1402>). That does not
/// happen with a device that is opened by its ID.
pub struct Output {
    pub device: cpal::Device,
    /// Only on Windows.
    id: Option<DeviceId>,
}

impl Output {
    pub fn find() -> Result<Self> {
        const NONE: &str = "no sound output was found";
        let host = cpal::default_host();
        let device = host.default_output_device().context(NONE)?;
        if !cfg!(windows) {
            return Ok(Self { device, id: None });
        }
        let id = device.id().context(NONE)?;
        Ok(Self { device: host.device_by_id(&id).context(NONE)?, id: Some(id) })
    }

    /// Whether the system uses another output by now, and this one has to be found again.
    pub fn is_replaced(&self) -> bool {
        let Some(id) = &self.id else { return false };
        let now = cpal::default_host().default_output_device().and_then(|device| device.id().ok());
        // If there is none any more, the stream fails by itself.
        now.is_some_and(|now| now != *id)
    }
}
