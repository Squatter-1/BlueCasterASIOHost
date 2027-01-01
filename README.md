# BlueCaster ASIO Host — Bit-Transparent Direct PCM Capture

## Project Goal

Integrate a native **64-bit Steinberg ASIO 2.3 Host** directly into `bluecaster-core` to capture a **bit-transparent PCM stream** from audio sources (DAWs, Hi-Fi audio players, virtual ASIO routers, and pro-audio interfaces), bypassing the Windows audio mixer (WASAPI), software resamplers, parametric EQ, crossfeed, matrix mixers, and digital volume scaling.

Compatible drivers are discovered and filtered through a verified whitelist manifest (`asio_drivers.json`) using deterministic identifiers (`CLSID`, `InprocServer32` DLL filename, and `HKLM\SOFTWARE\ASIO` subkey names). This prevents one-way player output shims and disconnected DAW hardware controller stubs from appearing in the UI.

---

## ASIO Host Architectural Contract

### 1. Sample Rate Orchestration (Bluetooth Codec Master Clock)
* **Master Clock:** The active Bluetooth codec (LDAC, LHDC V5, aptX Adaptive, aptX HD, AAC, SBC, etc.) dictates the target sample rate (`desired_rate`).
* **Slave Source:** When opening an ASIO driver, the host queries `IASIO::canSampleRate(desired_rate)`, sets `IASIO::setSampleRate(desired_rate)`, and reads back the actual hardware/driver rate via `IASIO::getSampleRate(&mut actual_rate)`.
* **Strict Bit-Transparent Gate (Zero Resampling):**
  * If the ASIO driver is locked by another host (such as a DAW) at a different sample rate (`actual_rate != desired_rate`) or is temporarily unavailable, **BlueCaster refuses to open the driver** and **never invokes a software resampler**.
  * **Connection-Preserving Standby:** The Bluetooth link to the headphones remains active (streaming silence at the codec rate), the selected ASIO driver stays saved in the profile, and a native warning banner appears beneath the output source dropdown indicating the required sample rate.
  * **Automatic Recovery:** Once the audio source or ASIO driver sample rate is switched to match the Bluetooth codec rate, the background supervisor (`DeviceSource::reopen`) automatically opens the driver, clears the warning banner, and begins 1:1 bit-transparent PCM streaming.

### 2. Buffering & Packetizer Pacing Contract
* **Zero-Allocation RT Callback (`bufferSwitch`):** No heap allocations occur inside the ASIO driver interrupt thread; raw samples (`Int16LSB`, `Int24LSB`, `Int32LSB`, `Float32LSB`, `Float64LSB`) are decoded directly into a lock-free SPSC ring buffer as interleaved `f32`.
* **Prefill Cushion & Fixed 10 ms Chunking:**
  * Target prefill (`target_prefill`): **60 ms** (`rate * 60 / 1000` frames) to absorb ASIO callback jitter.
  * Encoder feed cadence (`chunk_frames`): **strictly fixed 10 ms blocks** (`rate / 100` frames), preventing Bluetooth HCI queue saturation caused by small burst packets.
  * Latency drift cap (`high_water`): **180 ms** (`target_prefill * 3`), trimming stale backlog frames back to `target_prefill`.
  * Silence (`sink.silence`) is injected **only** before the initial `target_prefill` threshold is reached and is never interleaved into an active audio stream.

### 3. Full DSP Bypass (`bypass_dsp = true`)
When `SourceRequest::AsioHost` is active, `PipelineConfig` disables all intermediate processing stages:
* Software mute and volume scaling (`mute = None`);
* Parametric equalizer (`media_eq = None`);
* Crossfeed (`crossfeed = None`);
* Channel swap (`swap = None`);
* Channel mapping and matrix mixing (`map = None`, `mix = None`).

### 4. Trusted ASIO Driver Verification (`asio_drivers.json`)
A driver is listed in the capture source dropdown only when:
1. It is registered under `HKLM\SOFTWARE\ASIO\<DriverKey>` with a valid `CLSID`.
2. Its `HKCR\CLSID\{CLSID}\InprocServer32` server exists and the target `.dll` file is present on disk.
3. It supports input capture channels (`is_input = 1`) and matches an entry in `asio_drivers.json` by exact `CLSID`, `.dll` filename, or registry key name (an optional external `asio_drivers.json` placed next to the executable overrides the embedded manifest at runtime).

---

## Modified Layers & Files

### New Files
* `crates/platform/win-sys/src/asio.rs` — Windows registry scanner (`HKLM\SOFTWARE\ASIO`), COM STA thread (`COINIT_APARTMENTTHREADED`), Steinberg `IASIO` vtable FFI wrapper, zero-allocation ring buffer sample decoder, and sample rate negotiation.
* `crates/audio/audio-capture/src/asio_host.rs` — Safe (`#![forbid(unsafe_code)]`) capture backend for `audio-capture` implementing the 60 ms prefill cushion, fixed 10 ms chunking, and `EndReason::DeviceInvalidated` signaling.
* `crates/audio/audio-capture/asio_drivers.json` — Embedded whitelist manifest of verified 64-bit ASIO drivers supporting the ASIO Host input capture contract.

### Modified Source Files
* `crates/platform/win-sys/src/lib.rs` — Exports `pub mod asio` along with `AsioDriverInfo`, `AsioHostSession`, `enumerate_asio_drivers`, and `set_target_sample_rate`.
* `crates/audio/audio-capture/src/lib.rs` — Adds `Source::AsioHost`, sets `opens_here = true` (in-process execution in `bluecaster-core`), adds `Backend::AsioHost`, and filters discovered drivers through `asio_drivers.json`.
* `crates/audio/audio-capture/src/request.rs` — Adds `SourceRequest::AsioHost { driver_key, driver_name }`, `SourceInfo` serialization (`kind = "asio"`), and `Display` formatting.
* `crates/audio/audio-capture/src/path.rs` — Handles `SourceRequest::AsioHost` in `capture_source`.
* `crates/app/ui-model/src/view/devices.rs` — Populates verified ASIO drivers in the capture source dropdown (`asio:<key_name>`), persists selections in the profile, and renders `format_warning` when the driver is unavailable or locked at a mismatched sample rate.
* `crates/app/ui-model/src/view/stream.rs` — Displays the active ASIO driver title (`<Driver Name> (ASIO)`) on the live stream card.
* `crates/app/core/src/profiles.rs` — Maps the `"asio"` profile capture mode to `SourceRequest::AsioHost`.
* `crates/app/core/src/broadcast_volume.rs` — Excludes `SourceRequest::AsioHost` from Windows endpoint volume binding.
* `crates/app/core/src/volume_sync.rs` — Disables Windows system volume synchronization (`EndpointChoice::for_stream`) for `SourceRequest::AsioHost`.
* `crates/app/core/src/surround_rear.rs` — Handles `SourceRequest::AsioHost` in surround rear channel routing.
* `crates/app/core/src/voice.rs` — Handles `SourceRequest::AsioHost` in `uplink_source`.
* `crates/app/core/src/stream.rs` — Manages the ASIO capture lifecycle, enforces `bypass_dsp = true`, publishes the codec sample rate (`publish_asio`), and keeps the Bluetooth session alive in `DeviceSource` standby mode when the ASIO driver is busy or locked at a mismatched sample rate.

### Modified Dependency Manifests (`Cargo.toml`)
* `crates/audio/audio-capture/Cargo.toml` — Adds `serde_json.workspace = true` to `[dependencies]` for parsing `asio_drivers.json`.
* `crates/app/ui-model/Cargo.toml` — Adds `audio-capture.workspace = true` to `[dependencies]` so the UI model can enumerate verified ASIO drivers.
