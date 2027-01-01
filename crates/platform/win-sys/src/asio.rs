//! Win32 registry enumeration and COM STA host implementation for 64-bit
//! Steinberg ASIO 2.3 drivers.

use std::ffi::{c_char, c_void, CStr, OsString};
use std::os::windows::ffi::OsStringExt;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use windows::core::{GUID, HRESULT, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Com::{
    CLSIDFromString, CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CLASSES_ROOT,
    HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MsgWaitForMultipleObjects, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    QS_ALLINPUT,
};

/// Registry branch where 64-bit ASIO drivers register their CLSID and description.
const ASIO_REGISTRY_ROOT: &str = "SOFTWARE\\ASIO\0";
/// Registry value name holding the driver's COM class identifier.
const VALUE_CLSID: &str = "CLSID";
/// Registry value name holding the driver's human-readable UI title.
const VALUE_DESCRIPTION: &str = "Description";

/// ASIO success code (`ASE_OK`).
const ASE_OK: i32 = 0;
/// `asioMessage` selector: query whether a selector is supported.
const K_ASIO_SELECTOR_SUPPORTED: i32 = 1;
/// `asioMessage` selector: host reports supported protocol version (2).
const K_ASIO_ENGINE_VERSION: i32 = 2;
/// `asioMessage` selector: driver requests a full buffer reset/reopen.
const K_ASIO_RESET_REQUEST: i32 = 3;
/// `asioMessage` selector: driver supports `bufferSwitchTimeInfo`.
const K_ASIO_SUPPORTS_TIME_INFO: i32 = 7;

/// Metadata describing a registered 64-bit ASIO driver discovered under
/// `HKLM\SOFTWARE\ASIO`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsioDriverInfo {
    /// Registry subkey name under `HKLM\SOFTWARE\ASIO` (stable profile identifier,
    /// e.g. `"ASIOBlue"`).
    pub key_name: String,
    /// Human-readable driver title from the `"Description"` registry value
    /// (falls back to [`Self::key_name`] when absent or empty).
    pub display_name: String,
    /// COM class identifier string (e.g. `"{01234567-89AB-CDEF-0123-456789ABCDEF}"`).
    pub clsid: String,
    /// Lowercase DLL filename extracted from `HKCR\CLSID\{clsid}\InprocServer32`.
    pub dll_name: String,
}

/// Enumerates all registered 64-bit ASIO drivers whose COM server DLL exists on disk.
pub fn enumerate_asio_drivers() -> Vec<AsioDriverInfo> {
    let mut drivers = Vec::new();
    let subkey: Vec<u16> = ASIO_REGISTRY_ROOT.encode_utf16().collect();
    let mut asio_root = HKEY::default();

    let status = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_READ | KEY_WOW64_64KEY,
            &mut asio_root,
        )
    };
    if status != ERROR_SUCCESS {
        return drivers;
    }

    let mut index = 0u32;
    loop {
        let mut name_buf = [0u16; 256];
        let mut name_len = name_buf.len() as u32;
        let enum_status = unsafe {
            RegEnumKeyExW(
                asio_root,
                index,
                Some(PWSTR(name_buf.as_mut_ptr())),
                &mut name_len,
                None,
                None,
                None,
                None,
            )
        };
        if enum_status == ERROR_NO_MORE_ITEMS {
            break;
        }
        index += 1;
        if enum_status != ERROR_SUCCESS || name_len == 0 {
            continue;
        }

        let key_name = OsString::from_wide(&name_buf[..name_len as usize])
            .to_string_lossy()
            .into_owned();

        let mut driver_key_path: Vec<u16> = key_name.encode_utf16().collect();
        driver_key_path.push(0);

        let mut driver_hkey = HKEY::default();
        if unsafe {
            RegOpenKeyExW(
                asio_root,
                PCWSTR(driver_key_path.as_ptr()),
                Some(0),
                KEY_READ | KEY_WOW64_64KEY,
                &mut driver_hkey,
            )
        } != ERROR_SUCCESS
        {
            continue;
        }

        let clsid = read_reg_sz(driver_hkey, VALUE_CLSID).unwrap_or_default();
        let description = read_reg_sz(driver_hkey, VALUE_DESCRIPTION).unwrap_or_default();
        unsafe {
            let _ = RegCloseKey(driver_hkey);
        }

        if clsid.is_empty() {
            continue;
        }

        let inproc_path: Vec<u16> = format!("CLSID\\{}\\InprocServer32\0", clsid)
            .encode_utf16()
            .collect();
        let mut clsid_hkey = HKEY::default();
        let com_exists = unsafe {
            RegOpenKeyExW(
                HKEY_CLASSES_ROOT,
                PCWSTR(inproc_path.as_ptr()),
                Some(0),
                KEY_READ | KEY_WOW64_64KEY,
                &mut clsid_hkey,
            )
        } == ERROR_SUCCESS;

        if com_exists {
            let dll_path = read_reg_sz(clsid_hkey, "").unwrap_or_default();
            unsafe {
                let _ = RegCloseKey(clsid_hkey);
            }
            let path = Path::new(dll_path.trim().trim_matches('"'));
            if !dll_path.is_empty() && !path.exists() {
                continue;
            }
            let dll_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_lowercase();
            let display_name = if description.trim().is_empty() {
                key_name.clone()
            } else {
                description.trim().to_string()
            };
            drivers.push(AsioDriverInfo {
                key_name,
                display_name,
                clsid,
                dll_name,
            });
        }
    }

    unsafe {
        let _ = RegCloseKey(asio_root);
    }

    drivers.sort_by(|a, b| a.display_name.to_lowercase().cmp(&b.display_name.to_lowercase()));
    drivers
}

fn read_reg_sz(hkey: HKEY, value_name: &str) -> Option<String> {
    let mut val_w: Vec<u16> = value_name.encode_utf16().collect();
    val_w.push(0);

    let mut val_type = REG_VALUE_TYPE::default();
    let mut byte_len = 0u32;

    if unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(val_w.as_ptr()),
            None,
            Some(&mut val_type),
            None,
            Some(&mut byte_len),
        )
    } != ERROR_SUCCESS
        || val_type != REG_SZ
        || byte_len < 2
    {
        return None;
    }

    let mut buf = vec![0u16; (byte_len as usize + 1) / 2];
    if unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(val_w.as_ptr()),
            None,
            Some(&mut val_type),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut byte_len),
        )
    } != ERROR_SUCCESS
    {
        return None;
    }

    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(OsString::from_wide(&buf[..end]).to_string_lossy().into_owned())
}

#[repr(C)]
struct IAsioObj {
    vtable: *const IAsioVtbl,
}

#[repr(C)]
struct IAsioVtbl {
    query_interface: unsafe extern "system" fn(*mut IAsioObj, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut IAsioObj) -> u32,
    release: unsafe extern "system" fn(*mut IAsioObj) -> u32,
    init: unsafe extern "system" fn(*mut IAsioObj, *mut c_void) -> i32,
    get_driver_name: unsafe extern "system" fn(*mut IAsioObj, *mut c_char),
    get_driver_version: unsafe extern "system" fn(*mut IAsioObj) -> i32,
    get_error_message: unsafe extern "system" fn(*mut IAsioObj, *mut c_char),
    start: unsafe extern "system" fn(*mut IAsioObj) -> i32,
    stop: unsafe extern "system" fn(*mut IAsioObj) -> i32,
    get_channels: unsafe extern "system" fn(*mut IAsioObj, *mut i32, *mut i32) -> i32,
    get_latencies: unsafe extern "system" fn(*mut IAsioObj, *mut i32, *mut i32) -> i32,
    get_buffer_size: unsafe extern "system" fn(*mut IAsioObj, *mut i32, *mut i32, *mut i32, *mut i32) -> i32,
    can_sample_rate: unsafe extern "system" fn(*mut IAsioObj, f64) -> i32,
    get_sample_rate: unsafe extern "system" fn(*mut IAsioObj, *mut f64) -> i32,
    set_sample_rate: unsafe extern "system" fn(*mut IAsioObj, f64) -> i32,
    get_clock_sources: unsafe extern "system" fn(*mut IAsioObj, *mut c_void, *mut i32) -> i32,
    set_clock_source: unsafe extern "system" fn(*mut IAsioObj, i32) -> i32,
    get_sample_position: unsafe extern "system" fn(*mut IAsioObj, *mut i64, *mut i64) -> i32,
    get_channel_info: unsafe extern "system" fn(*mut IAsioObj, *mut AsioChannelInfo) -> i32,
    create_buffers: unsafe extern "system" fn(*mut IAsioObj, *mut AsioBufferInfo, i32, i32, *const AsioCallbacks) -> i32,
    dispose_buffers: unsafe extern "system" fn(*mut IAsioObj) -> i32,
    control_panel: unsafe extern "system" fn(*mut IAsioObj) -> i32,
    future: unsafe extern "system" fn(*mut IAsioObj, i32, *mut c_void) -> i32,
    output_ready: unsafe extern "system" fn(*mut IAsioObj) -> i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AsioBufferInfo {
    is_input: i32,
    channel_num: i32,
    buffers: [*mut c_void; 2],
}

#[repr(C)]
struct AsioChannelInfo {
    channel: i32,
    is_input: i32,
    is_active: i32,
    channel_group: i32,
    sample_type: i32,
    name: [c_char; 32],
}

#[repr(C)]
struct AsioCallbacks {
    buffer_switch: unsafe extern "C" fn(i32, i32),
    sample_rate_did_change: unsafe extern "C" fn(f64),
    asio_message: unsafe extern "C" fn(i32, i32, *mut c_void, *mut f64) -> i32,
    buffer_switch_time_info: unsafe extern "C" fn(*mut c_void, i32, i32) -> *mut c_void,
}

/// Global target sample rate requested by the active Bluetooth codec.
static TARGET_CODEC_RATE: AtomicU32 = AtomicU32::new(0);

/// Publishes the active Bluetooth codec sample rate so the running ASIO host
/// can request a sample rate switch when supported by the driver.
pub fn set_target_sample_rate(rate: u32) {
    TARGET_CODEC_RATE.store(rate, Ordering::Release);
}

/// Active callback context pointer used by C callbacks from the ASIO driver.
static ACTIVE_CTX: AtomicU64 = AtomicU64::new(0);

struct CallbackContext {
    channels: usize,
    buffer_frames: usize,
    sample_types: Vec<i32>,
    buffer_infos: Vec<AsioBufferInfo>,
    ring: Vec<f32>,
    ring_frames: usize,
    write_pos: AtomicU64,
    read_pos: AtomicU64,
    invalidated: AtomicBool,
    data_event: HANDLE,
}

unsafe impl Send for CallbackContext {}
unsafe impl Sync for CallbackContext {}

impl CallbackContext {
    fn available_frames(&self) -> usize {
        let w = self.write_pos.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Relaxed);
        w.saturating_sub(r) as usize
    }

    fn trim_to_frames(&self, keep_frames: usize) {
        let w = self.write_pos.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Relaxed);
        let avail = w.saturating_sub(r) as usize;
        if avail > keep_frames {
            let drop_frames = (avail - keep_frames) as u64;
            self.read_pos.store(r + drop_frames, Ordering::Release);
        }
    }

    fn pop_interleaved(&self, dst: &mut [f32]) -> usize {
        let req_frames = dst.len() / self.channels;
        if req_frames == 0 {
            return 0;
        }
        let r = self.read_pos.load(Ordering::Relaxed);
        let w = self.write_pos.load(Ordering::Acquire);
        let avail = w.saturating_sub(r) as usize;
        let to_read = req_frames.min(avail);
        for f in 0..to_read {
            let slot = ((r as usize + f) % self.ring_frames) * self.channels;
            let d_off = f * self.channels;
            for c in 0..self.channels {
                dst[d_off + c] = self.ring[slot + c];
            }
        }
        self.read_pos.store(r + to_read as u64, Ordering::Release);
        to_read
    }
}

unsafe extern "C" fn on_buffer_switch(double_buffer_index: i32, _direct_process: i32) {
    let ptr = ACTIVE_CTX.load(Ordering::Acquire) as *const CallbackContext;
    if ptr.is_null() {
        return;
    }
    let ctx = unsafe { &*ptr };
    let idx = if double_buffer_index == 0 { 0 } else { 1 };
    let frames = ctx.buffer_frames;
    let ch_count = ctx.channels;

    let w = ctx.write_pos.load(Ordering::Relaxed);
    let r = ctx.read_pos.load(Ordering::Acquire);
    let used = w.saturating_sub(r) as usize;
    let free = ctx.ring_frames.saturating_sub(used);
    let to_write = frames.min(free);
    if to_write == 0 {
        return;
    }

    let ring_ptr = ctx.ring.as_ptr() as *mut f32;
    let ring_slice = unsafe { std::slice::from_raw_parts_mut(ring_ptr, ctx.ring_frames * ch_count) };
    let start_frame = w as usize % ctx.ring_frames;

    for (ch, info) in ctx.buffer_infos.iter().enumerate() {
        let buf_ptr = info.buffers[idx];
        if buf_ptr.is_null() {
            continue;
        }
        let stype = ctx.sample_types.get(ch).copied().unwrap_or(18);
        unsafe {
            decode_channel_ring(
                buf_ptr,
                stype,
                to_write,
                ch,
                ch_count,
                start_frame,
                ctx.ring_frames,
                ring_slice,
            );
        }
    }

    ctx.write_pos.store(w + to_write as u64, Ordering::Release);
    unsafe {
        let _ = SetEvent(ctx.data_event);
    }
}

unsafe extern "C" fn on_buffer_switch_time_info(
    params: *mut c_void,
    double_buffer_index: i32,
    direct_process: i32,
) -> *mut c_void {
    unsafe {
        on_buffer_switch(double_buffer_index, direct_process);
    }
    params
}

unsafe extern "C" fn on_sample_rate_did_change(_rate: f64) {
    let ptr = ACTIVE_CTX.load(Ordering::Acquire) as *const CallbackContext;
    if !ptr.is_null() {
        unsafe {
            (*ptr).invalidated.store(true, Ordering::Release);
            let _ = SetEvent((*ptr).data_event);
        }
    }
}

unsafe extern "C" fn on_asio_message(
    selector: i32,
    value: i32,
    _message: *mut c_void,
    _opt: *mut f64,
) -> i32 {
    match selector {
        K_ASIO_SELECTOR_SUPPORTED => match value {
            K_ASIO_ENGINE_VERSION | K_ASIO_RESET_REQUEST | K_ASIO_SUPPORTS_TIME_INFO => 1,
            _ => 0,
        },
        K_ASIO_ENGINE_VERSION => 2,
        K_ASIO_RESET_REQUEST => {
            let ptr = ACTIVE_CTX.load(Ordering::Acquire) as *const CallbackContext;
            if !ptr.is_null() {
                unsafe {
                    (*ptr).invalidated.store(true, Ordering::Release);
                    let _ = SetEvent((*ptr).data_event);
                }
            }
            1
        }
        K_ASIO_SUPPORTS_TIME_INFO => 1,
        _ => 0,
    }
}

/// Decodes one ASIO channel buffer directly into the interleaved `f32` ring buffer.
#[allow(clippy::too_many_arguments)]
unsafe fn decode_channel_ring(
    src: *const c_void,
    sample_type: i32,
    frames: usize,
    ch: usize,
    stride: usize,
    start_frame: usize,
    ring_frames: usize,
    dst: &mut [f32],
) {
    match sample_type {
        // ASIOSTInt16LSB = 16
        16 => {
            let p = src as *const i16;
            for f in 0..frames {
                let slot = ((start_frame + f) % ring_frames) * stride + ch;
                dst[slot] = unsafe { *p.add(f) } as f32 / 32768.0;
            }
        }
        // ASIOSTInt24LSB = 17
        17 => {
            let p = src as *const u8;
            for f in 0..frames {
                let b0 = unsafe { *p.add(f * 3) } as i32;
                let b1 = unsafe { *p.add(f * 3 + 1) } as i32;
                let b2 = unsafe { *p.add(f * 3 + 2) } as i8 as i32;
                let v = (b2 << 16) | (b1 << 8) | b0;
                let slot = ((start_frame + f) % ring_frames) * stride + ch;
                dst[slot] = v as f32 / 8_388_608.0;
            }
        }
        // ASIOSTInt32LSB = 18
        18 => {
            let p = src as *const i32;
            for f in 0..frames {
                let slot = ((start_frame + f) % ring_frames) * stride + ch;
                dst[slot] = (unsafe { *p.add(f) } as f64 / 2_147_483_648.0) as f32;
            }
        }
        // ASIOSTFloat32LSB = 19
        19 => {
            let p = src as *const f32;
            for f in 0..frames {
                let slot = ((start_frame + f) % ring_frames) * stride + ch;
                dst[slot] = unsafe { *p.add(f) };
            }
        }
        // ASIOSTFloat64LSB = 20
        20 => {
            let p = src as *const f64;
            for f in 0..frames {
                let slot = ((start_frame + f) % ring_frames) * stride + ch;
                dst[slot] = unsafe { *p.add(f) } as f32;
            }
        }
        _ => {}
    }
}

/// Active 64-bit ASIO COM STA host session.
pub struct AsioHostSession {
    sample_rate: u32,
    channels: u16,
    ctx: Arc<CallbackContext>,
    stop_event: HANDLE,
    thread: Option<JoinHandle<()>>,
}

unsafe impl Send for AsioHostSession {}

impl AsioHostSession {
    /// Opens the ASIO driver identified by `driver_key`, negotiates `preferred_rate`,
    /// allocates input capture buffers, and starts streaming.
    pub fn open(driver_key: &str, preferred_rate: u32) -> Result<Self, (i32, String)> {
        let info = enumerate_asio_drivers()
            .into_iter()
            .find(|d| d.key_name == driver_key)
            .ok_or_else(|| (-1, format!("ASIO driver '{driver_key}' is not registered")))?;

        let stop_event = unsafe { CreateEventW(None, true, false, None) }
            .map_err(|e| (e.code().0, format!("CreateEventW stop: {e}")))?;
        let data_event = unsafe { CreateEventW(None, false, false, None) }
            .map_err(|e| {
                unsafe {
                    let _ = CloseHandle(stop_event);
                }
                (e.code().0, format!("CreateEventW data: {e}"))
            })?;

        let (init_tx, init_rx) = mpsc::channel::<Result<(u32, u16, Arc<CallbackContext>), (i32, String)>>();
        let clsid_str = info.clsid.clone();
        let stop_raw = stop_event.0 as usize;
        let data_raw = data_event.0 as usize;

        let thread = thread::Builder::new()
            .name("asio-com-sta".into())
            .spawn(move || {
                run_sta_thread(
                    clsid_str,
                    preferred_rate,
                    HANDLE(stop_raw as *mut c_void),
                    HANDLE(data_raw as *mut c_void),
                    init_tx,
                );
            })
            .map_err(|e| {
                unsafe {
                    let _ = CloseHandle(stop_event);
                    let _ = CloseHandle(data_event);
                }
                (-1, format!("spawn asio-com-sta: {e}"))
            })?;

        match init_rx.recv() {
            Ok(Ok((sample_rate, channels, ctx))) => Ok(Self {
                sample_rate,
                channels,
                ctx,
                stop_event,
                thread: Some(thread),
            }),
            Ok(Err(err)) => {
                unsafe {
                    let _ = SetEvent(stop_event);
                }
                let _ = thread.join();
                unsafe {
                    let _ = CloseHandle(stop_event);
                    let _ = CloseHandle(data_event);
                }
                Err(err)
            }
            Err(_) => {
                unsafe {
                    let _ = CloseHandle(stop_event);
                    let _ = CloseHandle(data_event);
                }
                Err((-1, "ASIO STA thread terminated unexpectedly during init".into()))
            }
        }
    }

    /// Negotiated sample rate in Hz.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Active input channel count (1 for mono, 2 for stereo).
    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// Returns `true` if the driver requested a reset or sample rate change.
    pub fn is_invalidated(&self) -> bool {
        self.ctx.invalidated.load(Ordering::Acquire)
    }

    /// Number of interleaved audio frames currently buffered in the ring.
    pub fn available_frames(&self) -> usize {
        self.ctx.available_frames()
    }

    /// Discards oldest buffered frames if backlog exceeds `keep_frames`.
    pub fn trim_to_frames(&self, keep_frames: usize) {
        self.ctx.trim_to_frames(keep_frames);
    }

    /// Waits up to `timeout_ms` for new frames from the ASIO callback thread.
    pub fn wait_for_data(&self, timeout_ms: u32) -> bool {
        unsafe { WaitForSingleObject(self.ctx.data_event, timeout_ms) == WAIT_OBJECT_0 }
    }

    /// Reads exact `dst.len() / channels` interleaved `f32` frames from the ring buffer.
    pub fn read_frames(&self, dst: &mut [f32]) -> usize {
        self.ctx.pop_interleaved(dst)
    }

    /// Reads interleaved `f32` frames directly into byte slice `dst` without extra copies.
    pub fn read_bytes(&self, dst: &mut [u8]) -> usize {
        let frame_bytes = self.channels as usize * std::mem::size_of::<f32>();
        if frame_bytes == 0 || dst.len() < frame_bytes {
            return 0;
        }
        let max_frames = dst.len() / frame_bytes;
        let f32_slice = unsafe {
            std::slice::from_raw_parts_mut(dst.as_mut_ptr() as *mut f32, max_frames * self.channels as usize)
        };
        self.read_frames(f32_slice)
    }
}

impl Drop for AsioHostSession {
    fn drop(&mut self) {
        unsafe {
            let _ = SetEvent(self.stop_event);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        unsafe {
            let _ = CloseHandle(self.stop_event);
            let _ = CloseHandle(self.ctx.data_event);
        }
    }
}

fn run_sta_thread(
    clsid_str: String,
    preferred_rate: u32,
    stop_event: HANDLE,
    data_event: HANDLE,
    init_tx: mpsc::Sender<Result<(u32, u16, Arc<CallbackContext>), (i32, String)>>,
) {
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    if hr.is_err() {
        let _ = init_tx.send(Err((hr.0, format!("CoInitializeEx failed: 0x{:08x}", hr.0))));
        return;
    }

    let clsid_w: Vec<u16> = format!("{clsid_str}\0").encode_utf16().collect();
    let clsid = match unsafe { CLSIDFromString(PCWSTR(clsid_w.as_ptr())) } {
        Ok(g) => g,
        Err(e) => {
            let _ = init_tx.send(Err((e.code().0, format!("CLSIDFromString: {e}"))));
            unsafe { CoUninitialize() };
            return;
        }
    };

    let unk: windows::core::IUnknown = match unsafe { CoCreateInstance(&clsid, None, CLSCTX_INPROC_SERVER) } {
        Ok(u) => u,
        Err(e) => {
            let _ = init_tx.send(Err((e.code().0, format!("CoCreateInstance failed: {e}"))));
            unsafe { CoUninitialize() };
            return;
        }
    };

    let mut asio_ptr: *mut IAsioObj = ptr::null_mut();
    let hr_qi = unsafe {
        windows::core::Interface::query(&unk, &clsid, &mut asio_ptr as *mut *mut IAsioObj as *mut *mut c_void)
    };
    drop(unk);
    if hr_qi.is_err() || asio_ptr.is_null() {
        let _ = init_tx.send(Err((hr_qi.0, format!("QueryInterface(IASIO) failed: 0x{:08x}", hr_qi.0))));
        unsafe { CoUninitialize() };
        return;
    }

    let vtbl = unsafe { &*(*asio_ptr).vtable };

    if unsafe { (vtbl.init)(asio_ptr, ptr::null_mut()) } == 0 {
        let mut err_buf = [0 as c_char; 128];
        unsafe { (vtbl.get_error_message)(asio_ptr, err_buf.as_mut_ptr()) };
        let msg = unsafe { CStr::from_ptr(err_buf.as_ptr()) }.to_string_lossy().into_owned();
        unsafe {
            (vtbl.release)(asio_ptr);
            CoUninitialize();
        }
        let _ = init_tx.send(Err((-1, format!("IASIO::init failed: {msg}"))));
        return;
    }

    let target = TARGET_CODEC_RATE.load(Ordering::Acquire);
    let desired_rate = if target >= 8000 { target } else { preferred_rate };
    if desired_rate >= 8000 && unsafe { (vtbl.can_sample_rate)(asio_ptr, desired_rate as f64) } == ASE_OK {
        let _ = unsafe { (vtbl.set_sample_rate)(asio_ptr, desired_rate as f64) };
    }

    let mut actual_rate_f64 = 0.0f64;
    if unsafe { (vtbl.get_sample_rate)(asio_ptr, &mut actual_rate_f64) } != ASE_OK || actual_rate_f64 <= 0.0 {
        actual_rate_f64 = desired_rate.max(48_000) as f64;
    }
    let actual_rate = actual_rate_f64.round() as u32;

    // Bit-Transparent Gate: never allow sample rate mismatch with the Bluetooth codec.
    // If another host (e.g. a DAW) locked the ASIO driver at a different rate, refuse
    // opening so the stream stays connected on silence with a UI warning instead of resampling.
    if desired_rate >= 8000 && actual_rate != desired_rate {
        unsafe {
            (vtbl.release)(asio_ptr);
            CoUninitialize();
        }
        let _ = init_tx.send(Err((
            -1,
            format!("ASIO driver locked at {actual_rate} Hz (codec requires {desired_rate} Hz)"),
        )));
        return;
    }

    let mut in_channels = 0i32;
    let mut out_channels = 0i32;
    if unsafe { (vtbl.get_channels)(asio_ptr, &mut in_channels, &mut out_channels) } != ASE_OK || in_channels <= 0 {
        unsafe {
            (vtbl.release)(asio_ptr);
            CoUninitialize();
        }
        let _ = init_tx.send(Err((-1, format!("ASIO driver reports {in_channels} input channels"))));
        return;
    }

    let mut min_size = 0i32;
    let mut max_size = 0i32;
    let mut pref_size = 0i32;
    let mut granularity = 0i32;
    if unsafe { (vtbl.get_buffer_size)(asio_ptr, &mut min_size, &mut max_size, &mut pref_size, &mut granularity) } != ASE_OK
        || pref_size <= 0
    {
        unsafe {
            (vtbl.release)(asio_ptr);
            CoUninitialize();
        }
        let _ = init_tx.send(Err((-1, "IASIO::getBufferSize failed".into())));
        return;
    }

    let use_channels = (in_channels as usize).min(2);
    let mut sample_types = Vec::with_capacity(use_channels);
    let mut buffer_infos = Vec::with_capacity(use_channels);

    for ch in 0..use_channels {
        let mut ch_info = AsioChannelInfo {
            channel: ch as i32,
            is_input: 1,
            is_active: 0,
            channel_group: 0,
            sample_type: 18,
            name: [0; 32],
        };
        if unsafe { (vtbl.get_channel_info)(asio_ptr, &mut ch_info) } == ASE_OK {
            sample_types.push(ch_info.sample_type);
        } else {
            sample_types.push(18);
        }
        buffer_infos.push(AsioBufferInfo {
            is_input: 1,
            channel_num: ch as i32,
            buffers: [ptr::null_mut(), ptr::null_mut()],
        });
    }

    let ring_frames = ((actual_rate as usize) / 2).max(pref_size as usize * 16);
    let ctx = Arc::new(CallbackContext {
        channels: use_channels,
        buffer_frames: pref_size as usize,
        sample_types,
        buffer_infos,
        ring: vec![0.0f32; ring_frames * use_channels],
        ring_frames,
        write_pos: AtomicU64::new(0),
        read_pos: AtomicU64::new(0),
        invalidated: AtomicBool::new(false),
        data_event,
    });

    let callbacks = Box::new(AsioCallbacks {
        buffer_switch: on_buffer_switch,
        sample_rate_did_change: on_sample_rate_did_change,
        asio_message: on_asio_message,
        buffer_switch_time_info: on_buffer_switch_time_info,
    });

    ACTIVE_CTX.store(Arc::as_ptr(&ctx) as u64, Ordering::Release);

    let buf_ptr = ctx.buffer_infos.as_ptr() as *mut AsioBufferInfo;
    let create_res = unsafe {
        (vtbl.create_buffers)(
            asio_ptr,
            buf_ptr,
            use_channels as i32,
            pref_size,
            &*callbacks,
        )
    };
    if create_res != ASE_OK {
    let ctx_raw = Arc::as_ptr(&ctx) as u64;
    let _ = ACTIVE_CTX.compare_exchange(ctx_raw, 0, Ordering::AcqRel, Ordering::Acquire);
        unsafe {
            (vtbl.release)(asio_ptr);
            CoUninitialize();
        }
        let _ = init_tx.send(Err((create_res, format!("IASIO::createBuffers failed: {create_res}"))));
        return;
    }

    if unsafe { (vtbl.start)(asio_ptr) } != ASE_OK {
        ACTIVE_CTX.store(0, Ordering::Release);
        unsafe {
            (vtbl.dispose_buffers)(asio_ptr);
            (vtbl.release)(asio_ptr);
            CoUninitialize();
        }
        let _ = init_tx.send(Err((-1, "IASIO::start failed".into())));
        return;
    }

    let _ = init_tx.send(Ok((actual_rate, use_channels as u16, ctx.clone())));

    // Clear any initial rate-change echo emitted right after IASIO::start().
    std::thread::sleep(std::time::Duration::from_millis(80));
    ctx.invalidated.store(false, Ordering::Release);

    let handles = [stop_event];
    loop {
        let new_target = TARGET_CODEC_RATE.load(Ordering::Acquire);
        if new_target >= 8000 && new_target != actual_rate {
            if unsafe { (vtbl.can_sample_rate)(asio_ptr, new_target as f64) } == ASE_OK {
                let _ = unsafe { (vtbl.set_sample_rate)(asio_ptr, new_target as f64) };
                ctx.invalidated.store(true, Ordering::Release);
                unsafe {
                    let _ = SetEvent(data_event);
                }
            }
        }

        let wait = unsafe { MsgWaitForMultipleObjects(Some(&handles), false, 20, QS_ALLINPUT) };
        if wait == WAIT_OBJECT_0 {
            break;
        }
        let mut msg = MSG::default();
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    ACTIVE_CTX.store(0, Ordering::Release);
    unsafe {
        let _ = (vtbl.stop)(asio_ptr);
        let _ = (vtbl.dispose_buffers)(asio_ptr);
        let _ = (vtbl.release)(asio_ptr);
        CoUninitialize();
    }
}
