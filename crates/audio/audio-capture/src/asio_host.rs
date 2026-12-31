//! Direct PCM input capture from an installed 64-bit Steinberg ASIO 2.3 driver.

use crate::{CaptureError, EndReason, Format, SampleFormat, Shared, Sink};
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// Publishes the active Bluetooth codec sample rate so the running ASIO host
/// can request a sample rate switch when supported by the driver.
pub fn set_target_sample_rate(sample_rate: u32) {
    #[cfg(windows)]
    win_sys::asio::set_target_sample_rate(sample_rate);
    #[cfg(not(windows))]
    let _ = sample_rate;
}

/// Active ASIO input capture session ready to stream into a [`Sink`].
pub struct Opened {
    /// Negotiated audio format reported to the BlueCaster pipeline.
    pub format: Format,
    driver_name: String,
    #[cfg(windows)]
    session: win_sys::asio::AsioHostSession,
}

impl Opened {
    /// Opens the registered 64-bit ASIO driver identified by `driver_key`,
    /// negotiates `preferred_rate`, and prepares input capture buffers.
    pub fn open(
        driver_key: &str,
        driver_name: &str,
        preferred_rate: u32,
    ) -> Result<Self, CaptureError> {
        #[cfg(windows)]
        {
            let session = win_sys::asio::AsioHostSession::open(driver_key, preferred_rate)
                .map_err(|(code, msg)| CaptureError::windows("asio_host::open", code, msg))?;

            let format = Format {
                sample_rate: session.sample_rate(),
                channels: session.channels(),
                sample_format: SampleFormat::F32,
            };

            tracing::info!(
                "audio source: ASIO host opened '{}' ({} Hz, {} ch, F32)",
                driver_name,
                format.sample_rate,
                format.channels
            );

            Ok(Self {
                format,
                driver_name: driver_name.to_string(),
                session,
            })
        }

        #[cfg(not(windows))]
        {
            let _ = (driver_key, driver_name, preferred_rate);
            Err(CaptureError::windows(
                "asio_host::open",
                -1,
                "ASIO host is only supported on Windows".into(),
            ))
        }
    }

    /// Reads interleaved `f32` PCM frames from the ASIO driver and forwards
    /// them to `sink` until stopped or invalidated by a sample rate / buffer reset.
    pub(crate) fn run(self, mut sink: Box<dyn Sink>, shared: Arc<Shared>) {
        #[cfg(windows)]
        {
            let _mmcss = crate::register_mmcss();
            let fmt = self.format;
            let rate = fmt.sample_rate.max(8_000);
            let frame_bytes = fmt.bytes_per_frame();
            // Process in ~10 ms chunks to match BlueCaster's packetizer cadence.
            let chunk_frames = (rate as usize / 100).max(64);
            let mut buf = vec![0u8; chunk_frames * frame_bytes];

            while !shared.stop.load(Ordering::Acquire) {
                if self.session.is_invalidated() {
                    tracing::info!(
                        "audio source: ASIO driver '{}' invalidated (sample rate or reset), reopening",
                        self.driver_name
                    );
                    shared.end(EndReason::DeviceInvalidated);
                    return;
                }

                let frames = self.session.read_bytes(&mut buf, 10);
                if frames > 0 {
                    let byte_len = frames * frame_bytes;
                    sink.audio(&buf[..byte_len], frames, fmt);
                    shared.frames.fetch_add(frames as u64, Ordering::Relaxed);
                } else {
                    // Keep the Bluetooth link fed with silence while the ASIO producer is idle.
                    sink.silence(chunk_frames, fmt);
                    shared.silence_frames.fetch_add(chunk_frames as u64, Ordering::Relaxed);
                    shared.filled_frames.fetch_add(chunk_frames as u64, Ordering::Relaxed);
                }
            }

            tracing::info!("audio source: ASIO driver '{}' stopped", self.driver_name);
        }

        #[cfg(not(windows))]
        {
            let _ = (&self.format, &self.driver_name, &mut sink, &shared);
        }
    }
}
