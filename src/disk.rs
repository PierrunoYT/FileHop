//! Storage-device detection used to pick how many copies run at once and
//! whether large files may bypass the OS file cache.

use std::path::Path;

/// Whether the device holding `path` is a spinning disk. `None` when it can't
/// be determined (network shares, virtual or unusual devices). `path` need not
/// exist; its nearest existing ancestor is examined.
pub fn is_rotational(path: &Path) -> Option<bool> {
    let path = std::path::absolute(path).ok()?;
    let existing = path.ancestors().find(|p| p.exists())?;
    imp::is_rotational(existing)
}

/// Whether `path` is on a network share (UNC path or mapped drive). Only
/// Windows is checked; elsewhere this is always `false`.
#[cfg(windows)]
pub fn is_network(path: &Path) -> bool {
    let Ok(path) = std::path::absolute(path) else {
        return false;
    };
    path.ancestors()
        .find(|p| p.exists())
        .is_some_and(imp::is_network)
}

#[cfg(not(windows))]
pub fn is_network(_path: &Path) -> bool {
    false
}

#[cfg(windows)]
mod imp {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::{mem, ptr};

    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, GetDriveTypeW,
        GetVolumeNameForVolumeMountPointW, GetVolumePathNameW, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        DEVICE_SEEK_PENALTY_DESCRIPTOR, IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery,
        STORAGE_PROPERTY_QUERY, StorageDeviceSeekPenaltyProperty,
    };

    const BUF_LEN: usize = 1024;
    /// GetDriveTypeW's value for network drives (WindowsProgramming, a feature
    /// not otherwise needed).
    const DRIVE_REMOTE: u32 = 4;

    pub fn is_network(path: &Path) -> bool {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut mount = [0u16; BUF_LEN];
        // SAFETY: `wide` is NUL-terminated; `mount` is sized as passed and
        // NUL-terminated by a successful GetVolumePathNameW.
        unsafe {
            GetVolumePathNameW(wide.as_ptr(), mount.as_mut_ptr(), BUF_LEN as u32) != 0
                && GetDriveTypeW(mount.as_ptr()) == DRIVE_REMOTE
        }
    }

    pub fn is_rotational(path: &Path) -> Option<bool> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut mount = [0u16; BUF_LEN];
        let mut volume = [0u16; BUF_LEN];
        // SAFETY: buffers are NUL-terminated or sized as passed.
        unsafe {
            if GetVolumePathNameW(wide.as_ptr(), mount.as_mut_ptr(), BUF_LEN as u32) == 0
                || GetVolumeNameForVolumeMountPointW(
                    mount.as_ptr(),
                    volume.as_mut_ptr(),
                    BUF_LEN as u32,
                ) == 0
            {
                // Network shares have no local volume.
                return None;
            }
        }
        // `\\?\Volume{GUID}\` -> `\\?\Volume{GUID}`: opens the volume device, not its root dir.
        let mut len = volume.iter().position(|&c| c == 0)?;
        if len > 0 && volume[len - 1] == u16::from(b'\\') {
            len -= 1;
        }
        volume[len] = 0;
        let device = &volume[..=len];

        // SAFETY: `device` is NUL-terminated; the handle is closed before returning;
        // the query and descriptor are plain C structs sized as passed.
        unsafe {
            let handle = CreateFileW(
                device.as_ptr(),
                0, // property queries need no access rights, so no elevation
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            );
            if handle == INVALID_HANDLE_VALUE {
                return None;
            }
            let mut query: STORAGE_PROPERTY_QUERY = mem::zeroed();
            query.PropertyId = StorageDeviceSeekPenaltyProperty;
            query.QueryType = PropertyStandardQuery;
            let mut desc: DEVICE_SEEK_PENALTY_DESCRIPTOR = mem::zeroed();
            let mut returned = 0u32;
            let ok = DeviceIoControl(
                handle,
                IOCTL_STORAGE_QUERY_PROPERTY,
                (&raw const query).cast(),
                mem::size_of_val(&query) as u32,
                (&raw mut desc).cast(),
                mem::size_of_val(&desc) as u32,
                &mut returned,
                ptr::null_mut(),
            );
            CloseHandle(handle);
            (ok != 0 && returned as usize >= mem::size_of_val(&desc))
                .then_some(desc.IncursSeekPenalty)
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    pub fn is_rotational(path: &Path) -> Option<bool> {
        let dev = fs::metadata(path).ok()?.dev();
        let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
        let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
        // Partitions keep `queue/` on their parent disk.
        let block = fs::canonicalize(format!("/sys/dev/block/{major}:{minor}")).ok()?;
        let flag = fs::read_to_string(block.join("queue/rotational"))
            .or_else(|e| match block.parent() {
                Some(disk) => fs::read_to_string(disk.join("queue/rotational")),
                None => Err(e),
            })
            .ok()?;
        match flag.trim() {
            "1" => Some(true),
            "0" => Some(false),
            _ => None,
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod imp {
    use std::path::Path;

    pub fn is_rotational(_path: &Path) -> Option<bool> {
        None
    }
}
