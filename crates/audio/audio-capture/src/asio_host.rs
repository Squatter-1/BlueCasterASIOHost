//! Direct PCM input capture from an installed 64-bit Steinberg ASIO driver.

use crate::{CaptureError, Format, Shared, Sink};
use std::sync::Arc;

/// Updates the target sample rate requested by the active Bluetooth codec.
pub fn set_target_sample_rate(_sample_rate: u32) {}

/// Active ASIO input capture session ready to stream into a [`Sink`].
pub struct Opened {
    pub format: Format,
}

impl Opened {
    /// Opens the registered 64-bit ASIO driver identified by `driver_key`.
    pub fn open(
        _driver_key: &str,
        _driver_name: &str,
        _preferred_rate: u32,
    ) -> Result<Self, CaptureError> {
        Err(CaptureError::windows(
            "asio_host::open",
            -1,
            "ASIO host backend not yet initialized".into(),
        ))
    }

    /// Reads PCM frames from the ASIO driver and forwards them to `sink`.
    pub fn run(self, _sink: Box<dyn Sink>, _shared: Arc<Shared>) {}
}
