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
            const AUDCLNT_E_DEVICE_IN_USE: i32 = 0x8889_000A_u32 as i32;
            let session = win_sys::asio::AsioHostSession::open(driver_key, preferred_rate).map_err(

                |(code, msg)| {
                    let effective = if code == -1 { AUDCLNT_E_DEVICE_IN_USE } else { code };
                    CaptureError::windows("asio_host::open", effective, msg)
                },
            )?;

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

    /// Reads interleaved `f32` PCM frames from the ASIO driver in fixed 10 ms chunks
    /// and forwards them to `sink` until stopped or invalidated.
    pub(crate) fn run(self, mut sink: Box<dyn Sink>, shared: Arc<Shared>) {
        #[cfg(windows)]
        {
            let _mmcss = crate::register_mmcss();
            let fmt = self.format;
            let rate = fmt.sample_rate.max(8_000) as usize;
            let frame_bytes = fmt.bytes_per_frame();

            // Match BlueCaster's fixed 10 ms packetizer cadence, 60 ms prefill cushion,
            // and 180 ms high-water lag cap (proven stress-tested bridge parameters).
            let chunk_frames = (rate / 100).max(64);
            let target_prefill = (rate * 60 / 1000).max(chunk_frames * 4);
            let high_water = target_prefill * 3;
            let mut buf = vec![0u8; chunk_frames * frame_bytes];
            let mut prefilled = false;

            while !shared.stop.load(Ordering::Acquire) {
                if self.session.is_invalidated() {
                    tracing::info!(
                        "audio source: ASIO driver '{}' invalidated (sample rate or reset), reopening",
                        self.driver_name
                    );
                    shared.end(EndReason::DeviceInvalidated);
                    return;
                }

                let mut avail_frames = self.session.available_frames();
                if avail_frames > high_water {
                    self.session.trim_to_frames(target_prefill);
                    avail_frames = self.session.available_frames();
                }

                if !prefilled {
                    if avail_frames >= target_prefill {
                        prefilled = true;
                    } else if !self.session.wait_for_data(10) {
                        // Keep the Bluetooth link open with silence while the ASIO producer is idle.
                        sink.silence(chunk_frames, fmt);
                        shared.silence_frames.fetch_add(chunk_frames as u64, Ordering::Relaxed);
                        shared.filled_frames.fetch_add(chunk_frames as u64, Ordering::Relaxed);
                        continue;
                    }
                }

                if prefilled {
                    let mut drained = false;
                    while self.session.available_frames() >= chunk_frames {
                        if shared.stop.load(Ordering::Acquire) {
                            break;
                        }
                        let read = self.session.read_bytes(&mut buf);
                        if read == chunk_frames {
                            sink.audio(&buf, chunk_frames, fmt);
                            shared.frames.fetch_add(chunk_frames as u64, Ordering::Relaxed);
                            drained = true;
                        } else {
                            break;
                        }
                    }

                    if !drained {
                        // Wait for the next ASIO callback block without injecting silence into active audio.
                        let _ = self.session.wait_for_data(10);
                    }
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
