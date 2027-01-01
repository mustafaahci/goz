//! List a folder without refusing a rename above it (`NtQueryDirectoryFile`
//! under an oplock). The buffers are handed out as bytes; `goz-core` parses
//! them.
//!
//! Windows refuses to rename a folder while anything below it is open, however
//! the handle shares, so a plain listing makes renames of every folder above
//! it fail with `ERROR_ACCESS_DENIED`. A handle with a Read-Handle oplock is
//! the exception: the rename waits, the holder is told, and closing the handle
//! lets the rename go on. Measured on NTFS, exFAT and FAT32.
//!
//! See [Oplock semantics](https://learn.microsoft.com/windows/win32/fileio/oplock-semantics).

use core::ptr::{self, NonNull};
use core::time::Duration;
use std::time::Instant;

use windows_sys::Wdk::Storage::FileSystem::{FileDirectoryInformation, NtQueryDirectoryFile};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, GetLastError, HANDLE, INVALID_HANDLE_VALUE, NTSTATUS,
    RtlNtStatusToDosError, STATUS_NO_MORE_FILES, STATUS_NO_SUCH_FILE, STATUS_PENDING,
    STATUS_SUCCESS, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_IO_PRIORITY_HINT_INFO,
    FILE_LIST_DIRECTORY, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FileIoPriorityHintInfo, IoPriorityHintVeryLow, OPEN_EXISTING, SetFileInformationByHandle,
};
use windows_sys::Win32::System::IO::{
    CancelIoEx, DeviceIoControl, GetOverlappedResult, IO_STATUS_BLOCK, OVERLAPPED,
};
use windows_sys::Win32::System::Ioctl::{
    FSCTL_REQUEST_OPLOCK, OPLOCK_LEVEL_CACHE_HANDLE, OPLOCK_LEVEL_CACHE_READ,
    REQUEST_OPLOCK_CURRENT_VERSION, REQUEST_OPLOCK_INPUT_BUFFER, REQUEST_OPLOCK_INPUT_FLAG_ACK,
    REQUEST_OPLOCK_INPUT_FLAG_REQUEST, REQUEST_OPLOCK_OUTPUT_BUFFER,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, ResetEvent, WaitForMultipleObjects, WaitForSingleObject,
};

use crate::error::{WinError, last_error};
use crate::util::path_nul;

/// A few hundred names. A rename waits for one read at most, so a buffer is
/// kept to what a slow disk gives soon.
const BUFFER_BYTES: usize = 32 * 1024;

/// How long a cancelled read, or the oplock of a closed handle, may take to
/// end. Both do at once unless the driver is stuck.
const END_WAIT_MS: u32 = 5_000;

/// What [`DirList::next`] found.
#[derive(Debug, PartialEq, Eq)]
pub enum ListRead<'a> {
    /// `FILE_DIRECTORY_INFORMATION` records, `.` and `..` among them.
    Entries(&'a [u8]),
    /// That was all of them.
    End,
    /// The disk gave nothing within the timeout; the read goes on.
    Idle,
    /// Somebody waits for this handle to close, most likely to rename this
    /// folder or one above it. Drop the listing at once.
    Wanted,
}

/// What the kernel writes to while a request is pending.
struct Shared {
    oplock: OVERLAPPED,
    broken: REQUEST_OPLOCK_OUTPUT_BUFFER,
    read: IO_STATUS_BLOCK,
    /// Of `u64`, as the records must be aligned to 8 bytes.
    buffer: [u64; BUFFER_BYTES / 8],
}

/// A folder being listed.
///
/// It must be used on one thread: Windows cancels a pending request when the
/// thread that started it ends.
pub struct DirList {
    dir: HANDLE,
    /// Signaled when the oplock breaks, and when a read ends.
    broke: HANDLE,
    read: HANDLE,
    /// Owned through a raw pointer: nothing here borrows a part of it while
    /// the request that writes to it is pending.
    shared: NonNull<Shared>,
    guarded: bool,
    reading: bool,
    /// Somebody waits for the handle to close.
    wanted: bool,
}

impl DirList {
    /// Opens the folder `path`. An error also when the oplock is not granted:
    /// listing it would then block renames as any other listing does.
    pub fn open(path: &[u16]) -> Result<Self, WinError> {
        let wide = path_nul(path).ok_or(WinError {
            code: windows_sys::Win32::Foundation::ERROR_INVALID_NAME,
            context: "CreateFileW (list)",
        })?;
        let shared = Box::new(Shared {
            oplock: OVERLAPPED::default(),
            broken: REQUEST_OPLOCK_OUTPUT_BUFFER::default(),
            read: IO_STATUS_BLOCK::default(),
            buffer: [0; BUFFER_BYTES / 8],
        });
        // SAFETY: plain FFI; manual reset, not signaled, unnamed.
        let event = || unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        let mut list = Self {
            dir: INVALID_HANDLE_VALUE,
            broke: event(),
            read: event(),
            shared: NonNull::from(Box::leak(shared)),
            guarded: false,
            reading: false,
            wanted: false,
        };
        if list.broke.is_null() || list.read.is_null() {
            return Err(last_error("CreateEventW (list)"));
        }
        // Between the open and the oplock a rename is still refused. That is
        // a few microseconds, and `FILE_FLAG_OPEN_REQUIRING_OPLOCK` does not
        // change it on exFAT or FAT32: nothing else goes there.
        // SAFETY: `wide` is a NUL-terminated path; no security attributes and
        // no template handle are supplied.
        list.dir = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        if list.dir == INVALID_HANDLE_VALUE {
            return Err(last_error("CreateFileW (list)"));
        }
        list.guard(REQUEST_OPLOCK_INPUT_FLAG_REQUEST)?;
        Ok(list)
    }

    /// Has the disk do everything else first. A request a filesystem ignores
    /// is none that fails: the folder is then read as any other.
    pub fn low_priority(&self) {
        /// The call wants 8-byte alignment, more than the type's own.
        #[repr(C, align(8))]
        struct Aligned {
            hint: FILE_IO_PRIORITY_HINT_INFO,
        }
        let info = Aligned {
            hint: FILE_IO_PRIORITY_HINT_INFO {
                PriorityHint: IoPriorityHintVeryLow,
            },
        };
        // SAFETY: `dir` is a live handle, `hint` is readable for its size.
        unsafe {
            SetFileInformationByHandle(
                self.dir,
                FileIoPriorityHintInfo,
                (&raw const info.hint).cast(),
                size_of_val(&info.hint) as u32,
            );
        }
    }

    /// Requests the oplock, or with the `ACK` flag answers its break by asking
    /// to keep it.
    fn guard(&mut self, flags: u32) -> Result<(), WinError> {
        debug_assert!(!self.guarded);
        let input = REQUEST_OPLOCK_INPUT_BUFFER {
            StructureVersion: REQUEST_OPLOCK_CURRENT_VERSION as u16,
            StructureLength: size_of::<REQUEST_OPLOCK_INPUT_BUFFER>() as u16,
            RequestedOplockLevel: OPLOCK_LEVEL_CACHE_READ | OPLOCK_LEVEL_CACHE_HANDLE,
            Flags: flags,
        };
        let shared = self.shared.as_ptr();
        // SAFETY: no oplock request is pending, so `oplock` and `broken` are
        // ours to write. They stay allocated until one that is has ended:
        // `next` clears `guarded` only then, and `drop` waits for it. `input`
        // is copied before the call returns.
        unsafe {
            (*shared).oplock = OVERLAPPED {
                hEvent: self.broke,
                ..OVERLAPPED::default()
            };
            ResetEvent(self.broke);
            let ok = DeviceIoControl(
                self.dir,
                FSCTL_REQUEST_OPLOCK,
                (&raw const input).cast(),
                size_of_val(&input) as u32,
                (&raw mut (*shared).broken).cast(),
                size_of::<REQUEST_OPLOCK_OUTPUT_BUFFER>() as u32,
                ptr::null_mut(),
                &raw mut (*shared).oplock,
            );
            // Granted is what a pending request means: it ends with a break.
            if ok != 0 || GetLastError() != ERROR_IO_PENDING {
                return Err(last_error("FSCTL_REQUEST_OPLOCK"));
            }
        }
        self.guarded = true;
        Ok(())
    }

    /// Takes note of a break; `false` when the handle is to be closed.
    ///
    /// Something created or deleted in the folder also breaks the oplock. That
    /// takes the right to cache what was read as well, waits for nobody, and
    /// the oplock can be had again. With a rename waiting it cannot.
    fn stays_open(&mut self) -> bool {
        self.guarded = false;
        let shared = self.shared.as_ptr();
        let mut bytes = 0;
        // SAFETY: the event is signaled, so the request has ended: the call
        // does not wait, and the kernel is done with `broken`.
        let kept = unsafe {
            GetOverlappedResult(self.dir, &raw const (*shared).oplock, &mut bytes, 0) != 0
                && (*shared).broken.NewOplockLevel & OPLOCK_LEVEL_CACHE_READ != 0
        };
        self.wanted = kept || self.guard(REQUEST_OPLOCK_INPUT_FLAG_ACK).is_err();
        !self.wanted
    }

    /// The next names, waiting up to `timeout` for the disk. After an error
    /// what was read so far is not the whole folder.
    pub fn next(&mut self, timeout: Duration) -> Result<ListRead<'_>, WinError> {
        let end = Instant::now() + timeout;
        let shared = self.shared.as_ptr();
        loop {
            // SAFETY: `broke` is a live handle of ours.
            if unsafe { WaitForSingleObject(self.broke, 0) } == WAIT_OBJECT_0 && !self.stays_open()
            {
                return Ok(ListRead::Wanted);
            }
            if !self.reading {
                // SAFETY: no read is pending, so `read` and `buffer` are ours
                // to write, and both outlive the request as in `guard`.
                let status = unsafe {
                    ResetEvent(self.read);
                    NtQueryDirectoryFile(
                        self.dir,
                        self.read,
                        None,
                        ptr::null(),
                        &raw mut (*shared).read,
                        (&raw mut (*shared).buffer).cast(),
                        BUFFER_BYTES as u32,
                        FileDirectoryInformation,
                        false,
                        ptr::null(),
                        false,
                    )
                };
                if status != STATUS_PENDING {
                    return self.finished(status);
                }
                self.reading = true;
            }
            let ms = end.saturating_duration_since(Instant::now()).as_millis();
            let events = [self.broke, self.read];
            // SAFETY: two live handles of ours.
            let woke = unsafe {
                WaitForMultipleObjects(
                    2,
                    events.as_ptr(),
                    0,
                    ms.min(u128::from(u32::MAX - 1)) as u32,
                )
            };
            match woke {
                WAIT_OBJECT_0 => {}
                WAIT_TIMEOUT => return Ok(ListRead::Idle),
                WAIT_FAILED => return Err(last_error("WaitForMultipleObjects (list)")),
                _ => {
                    self.reading = false;
                    // SAFETY: the event is signaled: the read has ended.
                    let status = unsafe { (*shared).read.Anonymous.Status };
                    return self.finished(status);
                }
            }
        }
    }

    /// What a read that ended with `status` gave.
    fn finished(&self, status: NTSTATUS) -> Result<ListRead<'_>, WinError> {
        match status {
            STATUS_SUCCESS => {}
            // The second is said of a root folder that holds nothing.
            STATUS_NO_MORE_FILES | STATUS_NO_SUCH_FILE => return Ok(ListRead::End),
            _ => {
                return Err(WinError {
                    // SAFETY: plain FFI, a table lookup.
                    code: unsafe { RtlNtStatusToDosError(status) },
                    context: "NtQueryDirectoryFile",
                });
            }
        }
        let shared = self.shared.as_ptr();
        // SAFETY: no read is pending, so the kernel is done with both. The
        // buffer was initialized when allocated and holds at least `len`
        // bytes, and the borrow of `self` keeps the next read from starting
        // while the slice lives.
        Ok(ListRead::Entries(unsafe {
            let len = (*shared).read.Information.min(BUFFER_BYTES);
            core::slice::from_raw_parts((&raw const (*shared).buffer).cast(), len)
        }))
    }
}

impl DirList {
    /// Closes the folder; `true` when somebody waited for that.
    ///
    /// A rename that waited looks again once this handle is closed. FAT
    /// refuses it if as many are open below the folder as before, so let it
    /// through before opening the next.
    pub fn close(mut self) -> bool {
        self.shut()
    }

    fn shut(&mut self) -> bool {
        // SAFETY: the handles are ours, and gone from `self` once closed; an
        // event the kernel still has to signal is kept alive by the request.
        // `shared` is only read once the oplock request has ended.
        unsafe {
            let ended = |event| WaitForSingleObject(event, END_WAIT_MS) == WAIT_OBJECT_0;
            let shared = self.shared.as_ptr();
            if self.reading {
                CancelIoEx(self.dir, (&raw const (*shared).read).cast());
                self.reading = !ended(self.read);
            }
            // Closing ends the oplock. Cancelled first, it would leave the
            // handle open without one for a moment, and a rename refused.
            if self.dir != INVALID_HANDLE_VALUE {
                CloseHandle(self.dir);
                self.dir = INVALID_HANDLE_VALUE;
            }
            if self.guarded {
                self.guarded = !ended(self.broke);
                self.wanted |= !self.guarded
                    && (*shared).oplock.Internal == STATUS_SUCCESS as usize
                    && (*shared).broken.NewOplockLevel & OPLOCK_LEVEL_CACHE_READ != 0;
            }
        }
        self.wanted
    }
}

impl Drop for DirList {
    fn drop(&mut self) {
        self.shut();
        // SAFETY: the events are ours and closed once. `shared` came from a
        // `Box` leaked in `open`, and is freed only once no request is
        // pending: with a driver that does not end one, it stays leaked.
        unsafe {
            for event in [self.broke, self.read] {
                if !event.is_null() {
                    CloseHandle(event);
                }
            }
            if !self.guarded && !self.reading {
                drop(Box::from_raw(self.shared.as_ptr()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::Scratch;
    use std::fs;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::thread;

    const SOON: Duration = Duration::from_secs(5);

    /// `top\sub` with more files than one buffer holds.
    fn tree(tag: &str) -> Scratch {
        let dir = Scratch::new(tag);
        let sub = dir.0.join("top").join("sub");
        fs::create_dir_all(&sub).unwrap();
        for i in 0..1000 {
            fs::write(sub.join(format!("a rather long file name {i:05}")), "").unwrap();
        }
        dir
    }

    fn open(path: &Path) -> Result<DirList, WinError> {
        DirList::open(&path.as_os_str().encode_wide().collect::<Vec<_>>())
    }

    /// How many records are left, or `None` when somebody waits.
    fn rest(list: &mut DirList) -> Option<usize> {
        let mut count = 0;
        loop {
            match list.next(SOON).unwrap() {
                ListRead::Entries(mut buf) => loop {
                    count += 1;
                    let next = u32::from_le_bytes(buf[..4].try_into().unwrap());
                    if next == 0 {
                        break;
                    }
                    buf = &buf[next as usize..];
                },
                ListRead::End => return Some(count),
                ListRead::Wanted => return None,
                ListRead::Idle => panic!("a local disk took {SOON:?}"),
            }
        }
    }

    #[test]
    fn lists_everything_and_lets_go() {
        let dir = tree("list");
        assert_eq!(
            rest(&mut open(&dir.0.join("top").join("sub")).unwrap()),
            Some(1002)
        );
        assert_eq!(rest(&mut open(&dir.0).unwrap()), Some(3));
        assert!(open(&dir.0.join("none")).is_err());
        // At any point of a listing, with the oplock pending or not.
        for reads in 0..50 {
            let mut list = open(&dir.0.join("top").join("sub")).unwrap();
            if reads % 2 == 0 {
                list.low_priority();
            }
            for _ in 0..reads % 5 {
                list.next(Duration::ZERO).unwrap();
            }
            drop(list);
            fs::rename(dir.0.join("top"), dir.0.join("top2")).unwrap();
            fs::rename(dir.0.join("top2"), dir.0.join("top")).unwrap();
        }
    }

    #[test]
    fn a_rename_above_waits_until_the_folder_is_closed() {
        let dir = tree("list-rename");
        let (top, moved) = (dir.0.join("top"), dir.0.join("moved"));
        // The reason for all of this.
        let plain = fs::read_dir(top.join("sub")).unwrap();
        assert!(fs::rename(&top, &moved).is_err());
        drop(plain);

        for created in [false, true] {
            let mut list = open(&top.join("sub")).unwrap();
            assert!(matches!(list.next(SOON).unwrap(), ListRead::Entries(_)));
            if created {
                fs::write(top.join("sub").join("new"), "").unwrap();
            }
            let rename = {
                let (from, to) = (top.clone(), moved.clone());
                thread::spawn(move || fs::rename(from, to))
            };
            thread::sleep(Duration::from_millis(200));
            assert!(!rename.is_finished(), "it waits, and is not refused");
            // An unanswered break of another kind hides it at first.
            while !matches!(list.next(SOON).unwrap(), ListRead::Wanted) {}
            assert!(list.close());
            rename.join().unwrap().unwrap();
            fs::rename(&moved, &top).unwrap();
        }
    }

    /// A rename that comes when all has been read is noticed by the close.
    #[test]
    fn closing_says_whether_somebody_waited() {
        let dir = tree("list-close");
        let (top, moved) = (dir.0.join("top"), dir.0.join("moved"));
        let mut list = open(&top.join("sub")).unwrap();
        rest(&mut list).unwrap();
        assert!(!list.close());

        let mut list = open(&top.join("sub")).unwrap();
        rest(&mut list).unwrap();
        let rename = thread::spawn(move || fs::rename(top, moved));
        thread::sleep(Duration::from_millis(200));
        assert!(list.close());
        rename.join().unwrap().unwrap();
    }

    /// Files that come and go in the folder do not stop its listing.
    #[test]
    fn a_busy_folder_is_listed_to_the_end() {
        let dir = tree("list-busy");
        let sub = dir.0.join("top").join("sub");
        let mut list = open(&sub).unwrap();
        let mut reads = 0;
        loop {
            let (new, newer) = (sub.join("new"), sub.join("newer"));
            fs::write(&new, "x").unwrap();
            fs::rename(&new, &newer).unwrap();
            fs::remove_file(&newer).unwrap();
            match list.next(SOON).unwrap() {
                ListRead::Entries(_) => reads += 1,
                ListRead::End => break,
                other => panic!("{other:?} after {reads} reads"),
            }
        }
        assert!(reads > 1);
        assert!(list.guarded, "and it is still protected");
    }
}
