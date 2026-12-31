//! Registry enumeration for installed 64-bit Steinberg ASIO drivers.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;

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
}

/// Enumerates all valid 64-bit ASIO drivers registered on the system.
///
/// Only entries whose `CLSID` resolves to an existing `InprocServer32` registration
/// under `HKEY_CLASSES_ROOT` are returned, filtering out stale uninstall leftovers.
#[cfg(windows)]
pub fn enumerate_asio_drivers() -> Vec<AsioDriverInfo> {
    use win_sys::windows::core::{PCWSTR, PWSTR};
    use win_sys::windows::Win32::Foundation::{ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
    use win_sys::windows::Win32::System::Registry::{
        RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, HKEY, HKEY_CLASSES_ROOT, HKEY_LOCAL_MACHINE,
        KEY_READ, KEY_WOW64_64KEY,
    };

    /// Registry branch where 64-bit ASIO drivers register their CLSID and description.
    const ASIO_REGISTRY_ROOT: &str = "SOFTWARE\\ASIO\0";
    /// Value name holding the driver's COM class ID.
    const VALUE_CLSID: &str = "CLSID";
    /// Value name holding the driver's UI display title.
    const VALUE_DESCRIPTION: &str = "Description";

    let mut drivers = Vec::new();
    let subkey: Vec<u16> = ASIO_REGISTRY_ROOT.encode_utf16().collect();
    let mut asio_root = HKEY::default();

    let status = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            0,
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
                PWSTR(name_buf.as_mut_ptr()),
                &mut name_len,
                None,
                PWSTR::null(),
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
                0,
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

        // Verify that the COM in-process server actually exists in HKCR\CLSID.
        let inproc_path: Vec<u16> = format!("CLSID\\{}\\InprocServer32\0", clsid)
            .encode_utf16()
            .collect();
        let mut clsid_hkey = HKEY::default();
        let com_exists = unsafe {
            RegOpenKeyExW(
                HKEY_CLASSES_ROOT,
                PCWSTR(inproc_path.as_ptr()),
                0,
                KEY_READ | KEY_WOW64_64KEY,
                &mut clsid_hkey,
            )
        } == ERROR_SUCCESS;

        if com_exists {
            unsafe {
                let _ = RegCloseKey(clsid_hkey);
            }
            let display_name = if description.trim().is_empty() {
                key_name.clone()
            } else {
                description.trim().to_string()
            };
            drivers.push(AsioDriverInfo {
                key_name,
                display_name,
                clsid,
            });
        }
    }

    unsafe {
        let _ = RegCloseKey(asio_root);
    }

    drivers.sort_by(|a, b| a.display_name.to_lowercase().cmp(&b.display_name.to_lowercase()));
    drivers
}

#[cfg(windows)]
fn read_reg_sz(
    hkey: win_sys::windows::Win32::System::Registry::HKEY,
    value_name: &str,
) -> Option<String> {
    use win_sys::windows::core::PCWSTR;
    use win_sys::windows::Win32::Foundation::ERROR_SUCCESS;
    use win_sys::windows::Win32::System::Registry::{RegQueryValueExW, REG_SZ, REG_VALUE_TYPE};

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

#[cfg(not(windows))]
pub fn enumerate_asio_drivers() -> Vec<AsioDriverInfo> {
    Vec::new()
}
