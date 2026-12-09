//! Native Windows ISO / disk-image mounting (`virtdisk.dll`) with shell `"mount"` verb fallback (#1649).
//!
//! Blocking: always call off the UI thread.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Storage::FileSystem::GetLogicalDrives;
use windows::core::{GUID, PCWSTR};

use crate::wide::wide;

const VIRTUAL_STORAGE_TYPE_DEVICE_ISO: u32 = 1;
const VIRTUAL_STORAGE_TYPE_VENDOR_MICROSOFT: GUID = GUID::from_u128(0xec984aec_a0f9_47e9_901f_71415a66345b);
const VIRTUAL_DISK_ACCESS_READ: u32 = 0x000d_0000;
const OPEN_VIRTUAL_DISK_FLAG_NONE: u32 = 0;
const ATTACH_VIRTUAL_DISK_FLAG_READ_ONLY: u32 = 0x0000_0001;
const ATTACH_VIRTUAL_DISK_FLAG_PERMANENT_LIFETIME: u32 = 0x0000_0004;

#[repr(C)]
struct VirtualStorageType {
    device_id: u32,
    vendor_id: GUID,
}

#[link(name = "virtdisk")]
unsafe extern "system" {
    fn OpenVirtualDisk(
        virtual_storage_type: *const VirtualStorageType,
        path: PCWSTR,
        virtual_disk_access_mask: u32,
        flags: u32,
        parameters: *const c_void,
        handle: *mut HANDLE,
    ) -> u32;

    fn AttachVirtualDisk(
        virtual_disk_handle: HANDLE,
        security_descriptor: *const c_void,
        flags: u32,
        provider_specific_flags: u32,
        parameters: *const c_void,
        overlapped: *const c_void,
    ) -> u32;
}

struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is an owned handle returned by `OpenVirtualDisk`.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Returns the first drive root (`E:\`) present in `after` that was not present in `before`. Pure.
pub fn newly_mounted_drive(before: u32, after: u32) -> Option<PathBuf> {
    let added = after & !before;
    if added == 0 {
        return None;
    }
    let idx = added.trailing_zeros();
    if idx >= 26 {
        return None;
    }
    let letter = (b'A' + idx as u8) as char;
    Some(PathBuf::from(format!("{letter}:\\")))
}

/// Returns `true` when double-clicking `path` should mount it as a virtual drive rather than
/// opening an external app: `.iso` files whose default Windows handler is `Windows.IsoFile`
/// (`mount` verb) or has no competing `open` handler (#1649).
pub fn mounts_on_open(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("iso"))
        && (crate::fileactions::has_verb(path, "mount") || !crate::fileactions::has_verb(path, "open"))
}

/// Mounts an `.iso` (natively via `virtdisk.dll`, falling back to the shell `"mount"` verb)
/// and returns the newly assigned drive root (e.g. `E:\`) when Windows assigns one (#1649).
pub fn mount(path: &Path) -> anyhow::Result<Option<PathBuf>> {
    // SAFETY: `GetLogicalDrives` has no preconditions and returns a bitmask of drive letters.
    let before = unsafe { GetLogicalDrives() };
    let is_iso = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("iso"));
    if is_iso && mount_iso_native(path).is_ok() {
        return Ok(wait_for_new_drive(before, Duration::from_millis(1500)));
    }
    if crate::fileactions::has_verb(path, "mount") {
        let p = path.to_path_buf();
        let res = crate::sta::call(Duration::from_secs(15), move || {
            crate::ctxmenu::invoke_verb(windows::Win32::Foundation::HWND::default(), &crate::ctxmenu::ShellTarget::One(p), "mount", (0, 0))
        })
        .ok_or_else(|| anyhow::anyhow!("mount timed out"))?;
        res?;
        return Ok(wait_for_new_drive(before, Duration::from_millis(1500)));
    }
    if is_iso {
        mount_iso_native(path)?;
        return Ok(wait_for_new_drive(before, Duration::from_millis(1500)));
    }
    anyhow::bail!("no mount handler for {}", path.display())
}

fn mount_iso_native(path: &Path) -> anyhow::Result<()> {
    let vst = VirtualStorageType {
        device_id: VIRTUAL_STORAGE_TYPE_DEVICE_ISO,
        vendor_id: VIRTUAL_STORAGE_TYPE_VENDOR_MICROSOFT,
    };
    let path_w = wide(path);
    let mut raw = HANDLE::default();
    // SAFETY: `vst` is valid for the call, `path_w` is NUL-terminated, and `raw` receives an owned handle on success (0).
    let open_err = unsafe {
        OpenVirtualDisk(
            &vst,
            PCWSTR(path_w.as_ptr()),
            VIRTUAL_DISK_ACCESS_READ,
            OPEN_VIRTUAL_DISK_FLAG_NONE,
            std::ptr::null(),
            &mut raw,
        )
    };
    if open_err != 0 {
        anyhow::bail!("OpenVirtualDisk failed: {}", std::io::Error::from_raw_os_error(open_err as i32));
    }
    let handle = HandleGuard(raw);
    let flags = ATTACH_VIRTUAL_DISK_FLAG_READ_ONLY | ATTACH_VIRTUAL_DISK_FLAG_PERMANENT_LIFETIME;
    // SAFETY: `handle.0` is an open virtual disk handle from `OpenVirtualDisk`.
    let attach_err = unsafe { AttachVirtualDisk(handle.0, std::ptr::null(), flags, 0, std::ptr::null(), std::ptr::null()) };
    if attach_err != 0 {
        anyhow::bail!("AttachVirtualDisk failed: {}", std::io::Error::from_raw_os_error(attach_err as i32));
    }
    Ok(())
}

fn wait_for_new_drive(before: u32, timeout: Duration) -> Option<PathBuf> {
    let deadline = Instant::now() + timeout;
    loop {
        // SAFETY: `GetLogicalDrives` has no preconditions.
        let now = unsafe { GetLogicalDrives() };
        if let Some(root) = newly_mounted_drive(before, now) {
            return Some(root);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newly_mounted_drive_picks_added_bit() {
        // C: (bit 2) and D: (bit 3) -> E: (bit 4) added
        let before = (1 << 2) | (1 << 3);
        let after = before | (1 << 4);
        assert_eq!(newly_mounted_drive(before, after), Some(PathBuf::from("E:\\")));
        assert_eq!(newly_mounted_drive(before, before), None);
        // Unmounted drive removed, none added
        assert_eq!(newly_mounted_drive(after, before), None);
    }
}
