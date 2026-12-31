use anyhow::{Context, Result};
use cpal::DeviceId;
use cpal::traits::{DeviceTrait, HostTrait};

/// What the system plays sound on.
///
/// Elsewhere, a stream follows when the system changes to another output. On Windows we have to look ourselves, see
/// [`Self::is_replaced`]. cpal can follow there too, but once a device has gone away while it does, it may not be able to
/// open the default one any more until the program ends (<https://github.com/RustAudio/cpal/issues/1402>). That does not
/// happen with a device that is opened by its ID.
pub struct Output(Device);

/// The microphone that the system uses. On a Mac, a stream does not follow to another one either.
pub(crate) struct Input(Device);

struct Device {
    device: cpal::Device,
    default: fn(&cpal::Host) -> Option<cpal::Device>,
    /// Only where we have to look ourselves.
    id: Option<DeviceId>,
}

impl Output {
    pub fn find() -> Result<Self> {
        let device = Device::find(HostTrait::default_output_device, cfg!(windows));
        Ok(Self(device.context("no sound output was found")?))
    }

    pub fn device(&self) -> &cpal::Device {
        &self.0.device
    }

    /// Whether the system uses another output by now, and this one has to be found again.
    pub fn is_replaced(&self) -> bool {
        self.0.is_replaced()
    }
}

impl Input {
    pub fn find() -> Result<Self> {
        let device = Device::find(HostTrait::default_input_device, cfg!(any(windows, target_os = "macos")));
        Ok(Self(device.context(crate::recording::NONE)?))
    }

    pub fn device(&self) -> &cpal::Device {
        &self.0.device
    }

    /// The same as for an [`Output`].
    pub fn is_replaced(&self) -> bool {
        self.0.is_replaced()
    }
}

impl Device {
    fn find(default: fn(&cpal::Host) -> Option<cpal::Device>, by_id: bool) -> Option<Self> {
        let host = cpal::default_host();
        let device = default(&host)?;
        if !by_id {
            return Some(Self { device, default, id: None });
        }
        let id = device.id().ok()?;
        Some(Self { device: host.device_by_id(&id)?, default, id: Some(id) })
    }

    fn is_replaced(&self) -> bool {
        let Some(id) = &self.id else { return false };
        let now = (self.default)(&cpal::default_host()).and_then(|device| device.id().ok());
        // If there is none any more, the stream fails by itself.
        now.is_some_and(|now| now != *id)
    }
}
