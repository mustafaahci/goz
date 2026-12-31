//! Follow every change below a folder (`ReadDirectoryChangesW`): how a volume
//! without a USN journal is kept current. The buffers are handed out as bytes;
//! `goz-core` parses them.

use core::ptr::{self, NonNull};
use core::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_NOTIFY_ENUM_DIR, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_FAILED, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
    FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_DIR_NAME,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadDirectoryChangesW,
};
use windows_sys::Win32::System::IO::{
    CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED,
};
use windows_sys::Win32::System::Ioctl::FSCTL_IS_VOLUME_MOUNTED;
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, ResetEvent, WaitForSingleObject,
};

use crate::error::{WinError, last_error};
use crate::util::to_wide_nul;

/// Every change the index holds a trace of. Not last access: reading a folder
/// would then report a change in it.
const FILTER: u32 = FILE_NOTIFY_CHANGE_FILE_NAME
    | FILE_NOTIFY_CHANGE_DIR_NAME
    | FILE_NOTIFY_CHANGE_ATTRIBUTES
    | FILE_NOTIFY_CHANGE_SIZE
    | FILE_NOTIFY_CHANGE_LAST_WRITE
    | FILE_NOTIFY_CHANGE_CREATION;

/// What [`DirWatch::poll`] found.
#[derive(Debug, PartialEq, Eq)]
pub enum WatchRead<'a> {
    /// Nothing changed within the timeout.
    Idle,
    /// `FILE_NOTIFY_INFORMATION` records.
    Changes(&'a [u8]),
    /// Changes were lost: more came between two polls than the buffer holds.
    /// The watch goes on from here.
    Overflow,
}

/// A watch on a folder and all below it. Windows records changes from the
/// moment it is open, also while none are being read, so nothing between two
/// polls is missed unless [`WatchRead::Overflow`] says so.
///
/// It must be opened and polled on one thread: Windows cancels a pending read
/// when the thread that started it ends.
pub struct DirWatch {
    dir: HANDLE,
    event: HANDLE,
    /// Both are written by the kernel while `pending`, so they are owned
    /// through raw pointers and nothing here borrows them in that time.
    overlapped: NonNull<OVERLAPPED>,
    /// Of `u32`, as the records must be DWORD aligned.
    buffer: NonNull<[u32]>,
    pending: bool,
}

impl DirWatch {
    /// Starts watching the folder `root`. `buffer_bytes` is how much Windows
    /// holds between two polls.
    pub fn open(root: &str, buffer_bytes: u32) -> Result<Self, WinError> {
        let wide = to_wide_nul(root);
        // SAFETY: `wide` is a NUL-terminated path; no security attributes and
        // no template handle are supplied.
        let dir = unsafe {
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
        if dir == INVALID_HANDLE_VALUE {
            return Err(last_error("CreateFileW (watch)"));
        }
        // SAFETY: plain FFI; manual reset, not signaled, unnamed.
        let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if event.is_null() {
            let error = last_error("CreateEventW (watch)");
            // SAFETY: `dir` was opened above and has no other owner.
            unsafe { CloseHandle(dir) };
            return Err(error);
        }
        let words = vec![0u32; (buffer_bytes as usize / 4).max(1)].into_boxed_slice();
        let mut watch = Self {
            dir,
            event,
            overlapped: NonNull::from(Box::leak(Box::new(OVERLAPPED::default()))),
            buffer: NonNull::from(Box::leak(words)),
            pending: false,
        };
        // The first read is what makes Windows start recording.
        watch.start_read()?;
        Ok(watch)
    }

    fn start_read(&mut self) -> Result<(), WinError> {
        debug_assert!(!self.pending);
        // SAFETY: no read is pending, so `overlapped` and `buffer` are ours to
        // write. Both stay allocated until a started read has ended: `poll`
        // clears `pending` only then, and `drop` waits for it.
        let ok = unsafe {
            self.overlapped.write(OVERLAPPED {
                hEvent: self.event,
                ..OVERLAPPED::default()
            });
            ResetEvent(self.event);
            ReadDirectoryChangesW(
                self.dir,
                self.buffer.as_ptr().cast(),
                size_of::<u32>() as u32 * self.buffer.len() as u32,
                1, // everything below
                FILTER,
                ptr::null_mut(),
                self.overlapped.as_ptr(),
                None,
            )
        };
        if ok == 0 {
            return Err(last_error("ReadDirectoryChangesW"));
        }
        self.pending = true;
        Ok(())
    }

    /// Waits up to `timeout` for changes. After an error the watch may be
    /// polled again, but what changed in between may be lost.
    pub fn poll(&mut self, timeout: Duration) -> Result<WatchRead<'_>, WinError> {
        if !self.pending
            && let Err(e) = self.start_read()
        {
            return overflow_or(e);
        }
        let ms = timeout.as_millis().min(u128::from(INFINITE - 1)) as u32;
        // SAFETY: `event` is a live handle of ours.
        match unsafe { WaitForSingleObject(self.event, ms) } {
            WAIT_TIMEOUT => return Ok(WatchRead::Idle),
            WAIT_FAILED => return Err(last_error("WaitForSingleObject (watch)")),
            _ => {}
        }
        let mut bytes = 0;
        // SAFETY: the event is signaled, so the read has ended and the call
        // does not wait; `overlapped` is the one it was started with.
        let ok = unsafe { GetOverlappedResult(self.dir, self.overlapped.as_ptr(), &mut bytes, 0) };
        let error = (ok == 0).then(|| last_error("ReadDirectoryChangesW (result)"));
        self.pending = false;
        if let Some(e) = error {
            return overflow_or(e);
        }
        // Success with nothing in it is how a full buffer is reported.
        if bytes == 0 {
            return Ok(WatchRead::Overflow);
        }
        let len = (bytes as usize).min(size_of::<u32>() * self.buffer.len());
        // SAFETY: no read is pending, so the kernel is done with the buffer.
        // It was initialized when allocated and holds at least `len` bytes,
        // and the borrow of `self` keeps the next read from starting while the
        // slice lives.
        let read = unsafe { core::slice::from_raw_parts(self.buffer.as_ptr().cast::<u8>(), len) };
        Ok(WatchRead::Changes(read))
    }
}

impl DirWatch {
    /// Whether the volume is still the one the watch was opened on. A forced
    /// dismount (`chkdsk /f`, a format) ends the watch without a word: the
    /// volume is mounted again at the next access, changes there are reported
    /// to nobody, and [`Self::poll`] says [`WatchRead::Idle`] for ever.
    pub fn check_mounted(&self) -> Result<(), WinError> {
        // An event of its own: the watch's belongs to the pending read.
        // SAFETY: plain FFI; manual reset, not signaled, unnamed.
        let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if event.is_null() {
            return Err(last_error("CreateEventW (mounted)"));
        }
        let mut overlapped = OVERLAPPED {
            hEvent: event,
            ..OVERLAPPED::default()
        };
        let mut bytes = 0;
        // SAFETY: `dir` is a live handle and the call takes no buffers.
        // `overlapped` outlives the request: one left pending is waited for.
        let ok = unsafe {
            let started = DeviceIoControl(
                self.dir,
                FSCTL_IS_VOLUME_MOUNTED,
                ptr::null(),
                0,
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                &mut overlapped,
            );
            if started == 0 && GetLastError() == ERROR_IO_PENDING {
                GetOverlappedResult(self.dir, &overlapped, &mut bytes, 1)
            } else {
                started
            }
        };
        let result = match ok {
            0 => Err(last_error("FSCTL_IS_VOLUME_MOUNTED")),
            _ => Ok(()),
        };
        // SAFETY: `event` was created above and has no other owner.
        unsafe { CloseHandle(event) };
        result
    }
}

/// `ERROR_NOTIFY_ENUM_DIR` is an overflow under another name.
fn overflow_or(error: WinError) -> Result<WatchRead<'static>, WinError> {
    if error.code == ERROR_NOTIFY_ENUM_DIR {
        Ok(WatchRead::Overflow)
    } else {
        Err(error)
    }
}

impl Drop for DirWatch {
    fn drop(&mut self) {
        // SAFETY: the handles are ours and closed once. A pending read is
        // cancelled and waited for before what it writes to is freed; both
        // allocations came from a `Box` leaked in `open`. A cancel that finds
        // nothing means the read has ended, and the wait returns at once.
        unsafe {
            if self.pending {
                let mut bytes = 0;
                CancelIoEx(self.dir, self.overlapped.as_ptr());
                GetOverlappedResult(self.dir, self.overlapped.as_ptr(), &mut bytes, 1);
            }
            CloseHandle(self.dir);
            CloseHandle(self.event);
            drop(Box::from_raw(self.overlapped.as_ptr()));
            drop(Box::from_raw(self.buffer.as_ptr()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::Scratch;
    use std::fs;

    const SOON: Duration = Duration::from_secs(5);
    const NOW: Duration = Duration::ZERO;

    fn open(dir: &Scratch, bytes: u32) -> DirWatch {
        DirWatch::open(dir.0.to_str().unwrap(), bytes).unwrap()
    }

    /// Whether the buffer names `name`, whatever else it says.
    fn names(read: &WatchRead<'_>, name: &str) -> bool {
        let wide: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        matches!(read, WatchRead::Changes(b) if b.windows(wide.len()).any(|w| w == wide))
    }

    #[test]
    fn reports_changes_below_the_folder() {
        let dir = Scratch::new("watch");
        fs::create_dir(dir.0.join("sub")).unwrap();
        let mut watch = open(&dir, 64 * 1024);
        assert_eq!(watch.poll(NOW).unwrap(), WatchRead::Idle);
        fs::write(dir.0.join("sub").join("one.txt"), "x").unwrap();
        assert!(names(&watch.poll(SOON).unwrap(), "sub\\one.txt"));
        // Recorded though nobody is reading.
        fs::write(dir.0.join("two.txt"), "x").unwrap();
        let mut seen = false;
        while !seen {
            let read = watch.poll(SOON).unwrap();
            assert_ne!(read, WatchRead::Idle);
            seen = names(&read, "two.txt");
        }
    }

    #[test]
    fn says_when_changes_were_lost_and_goes_on() {
        let dir = Scratch::new("watch-full");
        let mut watch = open(&dir, 512);
        for i in 0..200 {
            fs::write(dir.0.join(format!("a rather long name {i}")), "").unwrap();
        }
        let mut lost = false;
        loop {
            match watch.poll(Duration::from_millis(200)).unwrap() {
                WatchRead::Idle => break,
                WatchRead::Overflow => lost = true,
                WatchRead::Changes(_) => {}
            }
        }
        assert!(lost);
        fs::write(dir.0.join("after"), "").unwrap();
        assert!(names(&watch.poll(SOON).unwrap(), "after"));
        // Asked with a read pending, which goes on.
        watch.check_mounted().unwrap();
        fs::write(dir.0.join("last"), "").unwrap();
        while !names(&watch.poll(SOON).unwrap(), "last") {}
    }

    #[test]
    fn ends_with_a_read_pending_or_finished() {
        let dir = Scratch::new("watch-drop");
        for i in 0..200 {
            let mut watch = open(&dir, 4096);
            if i % 2 == 0 {
                fs::write(dir.0.join("x"), "x").unwrap();
            }
            if i % 3 == 0 {
                watch.poll(NOW).unwrap();
            }
        }
        // Nothing holds the folder any more.
        fs::remove_dir_all(&dir.0).unwrap();
        fs::create_dir(&dir.0).unwrap();
    }

    #[test]
    fn a_folder_that_is_not_there_is_an_error() {
        let dir = Scratch::new("watch-none");
        assert!(DirWatch::open(dir.0.join("no").to_str().unwrap(), 4096).is_err());
    }
}
