//! Volume discovery and owned volume handles.
//!
//! `enumerate_volumes` classifies every volume on the machine; the daemon
//! keeps the fixed ones whose filesystem it can index. `open_volume` turns a volume
//! GUID path into a `\\.\`-style device handle usable with the journal/MFT
//! FSCTLs.

use core::ptr;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_MORE_DATA, ERROR_NO_MORE_FILES, GENERIC_READ, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ, FILE_SHARE_WRITE, FindFirstVolumeW,
    FindNextVolumeW, FindVolumeClose, GetDiskFreeSpaceExW, GetDriveTypeW, GetVolumeInformationW,
    GetVolumePathNamesForVolumeNameW, OPEN_EXISTING,
};

use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    DEVICE_SEEK_PENALTY_DESCRIPTOR, IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery,
    STORAGE_PROPERTY_QUERY, StorageDeviceSeekPenaltyProperty,
};

use crate::error::{WinError, last_error};
use crate::util::{from_wide_nul, to_wide_nul};

/// `GetDriveType` return value for a fixed disk (winbase.h `DRIVE_FIXED`).
/// Defined locally so we needn't pull in `Win32_System_WindowsProgramming`.
const DRIVE_FIXED: u32 = 3;
const DRIVE_REMOVABLE: u32 = 2;

/// One classified volume.
#[derive(Debug, Clone, Default)]
pub struct VolumeInfo {
    /// `\\?\Volume{GUID}\` with the trailing backslash, exactly as returned.
    pub guid_path: String,
    /// Mount points, e.g. `["C:\\"]`; may be empty (letterless volume).
    pub mounts: Vec<String>,
    /// `GetDriveType == DRIVE_FIXED`.
    pub is_fixed: bool,
    /// `GetDriveType == DRIVE_REMOVABLE`: a stick, or a card reader, which has
    /// one volume for whatever card is in it, or for none.
    pub is_removable: bool,
    /// The filesystem's name as Windows gives it (`NTFS`, `exFAT`, `FAT32`);
    /// empty when the volume could not be read, or has none.
    pub filesystem: String,
    /// The serial number a format gives; 0 when it could not be read.
    pub serial: u32,
    pub label: String,
}

impl VolumeInfo {
    /// Whether it has an MFT and can have a USN journal.
    pub fn is_ntfs(&self) -> bool {
        self.filesystem == "NTFS"
    }
}

/// Enumerates every volume via `FindFirstVolumeW`/`FindNextVolumeW`,
/// classifying each. Ordering is not guaranteed by the OS.
pub fn enumerate_volumes() -> Result<Vec<VolumeInfo>, WinError> {
    let mut buf = [0u16; 260];
    // SAFETY: `buf` provides 260 wide slots; we pass that as the capacity.
    let find = unsafe { FindFirstVolumeW(buf.as_mut_ptr(), buf.len() as u32) };
    if find == INVALID_HANDLE_VALUE {
        return Err(last_error("FindFirstVolumeW"));
    }

    let mut volumes = Vec::new();
    let mut error: Option<WinError> = None;
    loop {
        // `buf` currently holds a NUL-terminated volume GUID path.
        volumes.push(classify_volume(&buf));

        // SAFETY: `find` is a live volume-search handle; `buf` is writable for
        // its capacity.
        if unsafe { FindNextVolumeW(find, buf.as_mut_ptr(), buf.len() as u32) } == 0 {
            // SAFETY: GetLastError has no preconditions; captured before any
            // other call can clobber it.
            let code = unsafe { GetLastError() };
            if code != ERROR_NO_MORE_FILES {
                error = Some(WinError {
                    code,
                    context: "FindNextVolumeW",
                });
            }
            break;
        }
    }

    // SAFETY: `find` is a live search handle owned here; closed exactly once.
    unsafe { FindVolumeClose(find) };

    match error {
        Some(e) => Err(e),
        None => Ok(volumes),
    }
}

/// Classifies a single volume from its NUL-terminated GUID path buffer. All
/// probing calls are best-effort: what fails reads as `false` or empty.
fn classify_volume(guid_wide: &[u16]) -> VolumeInfo {
    let guid_path = from_wide_nul(guid_wide);
    let guid_ptr = guid_wide.as_ptr();

    // SAFETY: `guid_ptr` points to the NUL-terminated volume GUID path.
    let drive_type = unsafe { GetDriveTypeW(guid_ptr) };

    let (filesystem, serial, label) = filesystem_of(guid_wide).unwrap_or_default();

    let mounts = query_mount_points(guid_ptr);

    VolumeInfo {
        guid_path,
        mounts,
        is_fixed: drive_type == DRIVE_FIXED,
        is_removable: drive_type == DRIVE_REMOVABLE,
        filesystem,
        serial,
        label,
    }
}

/// The filesystem's name, serial number and label of the volume whose
/// NUL-terminated GUID path is `guid_wide`.
fn filesystem_of(guid_wide: &[u16]) -> Result<(String, u32, String), WinError> {
    let (mut fs_name, mut label, mut serial) = ([0u16; 32], [0u16; 64], 0);
    // SAFETY: the path is NUL-terminated; both buffers hold as many wide
    // chars as is said; the other out params are null (not wanted).
    let ok = unsafe {
        GetVolumeInformationW(
            guid_wide.as_ptr(),
            label.as_mut_ptr(),
            label.len() as u32,
            &mut serial,
            ptr::null_mut(),
            ptr::null_mut(),
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    };
    if ok == 0 {
        return Err(last_error("GetVolumeInformationW"));
    }
    Ok((from_wide_nul(&fs_name), serial, from_wide_nul(&label)))
}

/// The serial number of the volume `guid_path` names now.
pub fn volume_serial(guid_path: &str) -> Result<u32, WinError> {
    filesystem_of(&to_wide_nul(guid_path)).map(|(_, serial, _)| serial)
}

/// Resolves a volume's mount points (drive letters + mounted folders). The API
/// returns a double-NUL-terminated `MULTI_SZ`; on any failure we return empty.
fn query_mount_points(guid_ptr: *const u16) -> Vec<String> {
    let mut buf = vec![0u16; 260];
    let mut needed: u32 = 0;
    // SAFETY: `guid_ptr` is NUL-terminated; `buf` is writable for its length;
    // `needed` is a live out param.
    let ok = unsafe {
        GetVolumePathNamesForVolumeNameW(guid_ptr, buf.as_mut_ptr(), buf.len() as u32, &mut needed)
    };
    if ok == 0 {
        // SAFETY: GetLastError has no preconditions.
        if unsafe { GetLastError() } != ERROR_MORE_DATA {
            return Vec::new();
        }
        buf = vec![0u16; needed as usize];
        // SAFETY: as above, with the buffer grown to the required size.
        let ok = unsafe {
            GetVolumePathNamesForVolumeNameW(
                guid_ptr,
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut needed,
            )
        };
        if ok == 0 {
            return Vec::new();
        }
    }
    split_multi_sz(&buf)
}

/// Splits a `MULTI_SZ` (NUL-separated strings, terminated by an empty string).
fn split_multi_sz(buf: &[u16]) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0usize;
    for (i, &c) in buf.iter().enumerate() {
        if c == 0 {
            if i == start {
                break; // empty string terminates the list
            }
            out.push(String::from_utf16_lossy(&buf[start..i]));
            start = i + 1;
        }
    }
    out
}

/// An owned volume handle; `CloseHandle` on drop.
pub struct VolumeHandle(HANDLE);

impl VolumeHandle {
    /// The underlying Win32 `HANDLE` as an integer (diagnostics / FFI).
    pub fn raw(&self) -> isize {
        self.0 as isize
    }

    /// The raw `HANDLE`, for this crate's own FSCTL calls.
    pub(crate) fn as_handle(&self) -> HANDLE {
        self.0
    }
}

impl Drop for VolumeHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` came from a successful CreateFileW and is owned by
        // this value; it is closed exactly once, here.
        unsafe { CloseHandle(self.0) };
    }
}

// SAFETY: a Win32 HANDLE is a process-wide value with no thread affinity, so a
// VolumeHandle can be moved to another thread (e.g. the daemon's journal-tail
// thread). It is intentionally not `Sync`: concurrent synchronous
// DeviceIoControl on one handle is not supported.
unsafe impl Send for VolumeHandle {}

#[cfg(test)]
impl VolumeHandle {
    /// Takes over `file` as an `OpenFileById` volume hint.
    pub(crate) fn from_file(file: std::fs::File) -> Self {
        use std::os::windows::io::IntoRawHandle;
        VolumeHandle(file.into_raw_handle() as HANDLE)
    }
}

/// Opens a volume for FSCTL use from its GUID path (as returned by
/// [`enumerate_volumes`]). The trailing backslash is stripped first: opening
/// `\\?\Volume{GUID}\` yields the root directory, not the volume device.
///
/// `ERROR_ACCESS_DENIED` surfaces as a [`WinError`] so the daemon can map it to
/// a "run elevated" message.
pub fn open_volume(guid_path: &str) -> Result<VolumeHandle, WinError> {
    let trimmed = guid_path.strip_suffix('\\').unwrap_or(guid_path);
    let wide = to_wide_nul(trimmed);
    // SAFETY: `wide` is a NUL-terminated path; no security attributes and no
    // template handle are supplied.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(last_error("CreateFileW (open_volume)"));
    }
    Ok(VolumeHandle(handle))
}

/// Whether the disk a volume is on moves a head to read; `None` when it does
/// not say, as many USB ones do not.
pub fn volume_seeks(guid_path: &str) -> Option<bool> {
    let wide = to_wide_nul(guid_path.strip_suffix('\\').unwrap_or(guid_path));
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceSeekPenaltyProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    const LEN: usize = size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>();
    // As bytes: the answer is a `bool` only if the driver keeps to 0 and 1.
    let (mut answer, mut got) = ([0u8; LEN], 0);
    // SAFETY: `wide` is a NUL-terminated path, opened without the right to
    // read and closed by `VolumeHandle`; `query` and `answer` are readable
    // and writable for the sizes given, and outlive the synchronous call.
    let ok = unsafe {
        let handle = CreateFileW(
            wide.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            ptr::null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let volume = VolumeHandle(handle);
        DeviceIoControl(
            volume.0,
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&raw const query).cast(),
            size_of_val(&query) as u32,
            answer.as_mut_ptr().cast(),
            LEN as u32,
            &mut got,
            ptr::null_mut(),
        )
    };
    let at = core::mem::offset_of!(DEVICE_SEEK_PENALTY_DESCRIPTOR, IncursSeekPenalty);
    (ok != 0 && got as usize > at).then(|| answer[at] != 0)
}

/// Total size of the volume in bytes (`GetDiskFreeSpaceExW` on its GUID path,
/// which works for letterless volumes too). Used to size the USN journal in
/// proportion to the volume.
pub fn volume_total_bytes(guid_path: &str) -> Result<u64, WinError> {
    let wide = to_wide_nul(guid_path);
    let mut total: u64 = 0;
    // SAFETY: `wide` is a NUL-terminated root path; the two unused out-params
    // are null, which the API permits, and `total` outlives the call.
    let ok =
        unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), ptr::null_mut(), &mut total, ptr::null_mut()) };
    if ok == 0 {
        return Err(last_error("GetDiskFreeSpaceExW"));
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::{enumerate_volumes, split_multi_sz, volume_seeks};

    #[test]
    fn enumerate_volumes_succeeds() {
        let volumes = enumerate_volumes().expect("enumerate_volumes should succeed");
        for v in &volumes {
            assert!(!v.guid_path.is_empty());
            assert!(!(v.is_fixed && v.is_removable));
        }
        // The system's own is NTFS, and Windows gives every one a serial.
        let system = volumes
            .iter()
            .find(|v| v.mounts.iter().any(|m| m == "C:\\"));
        assert!(system.is_none_or(|v| v.is_fixed && v.serial != 0));
        for v in &volumes {
            volume_seeks(&v.guid_path);
        }
        assert_eq!(volume_seeks(r"\\?\Volume{no such volume}\"), None);
    }

    #[test]
    fn split_multi_sz_parses_double_null_list() {
        // "C:\\\0X:\\\0\0"
        let wide: Vec<u16> = "C:\\\u{0}X:\\\u{0}\u{0}".encode_utf16().collect();
        assert_eq!(
            split_multi_sz(&wide),
            vec!["C:\\".to_string(), "X:\\".to_string()]
        );
    }
}
