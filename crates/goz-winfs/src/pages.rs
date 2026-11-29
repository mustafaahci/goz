//! Whole pages straight from the memory manager, for gozd's large blocks.
//!
//! A block from `VirtualAlloc` commits exactly the pages it covers (rounded
//! up to 4 KiB) and returns every one of them on release, where a
//! general-purpose allocator keeps slack around each large block. The
//! caller tracks sizes; these calls only map and unmap.

use core::ffi::c_void;

use windows_sys::Win32::System::Memory::{VirtualAlloc, VirtualFree};

// winnt.h. Defined locally, matching this crate's convention of not pulling
// constant-only symbols from windows-sys.
const MEM_COMMIT: u32 = 0x0000_1000;
const MEM_RESERVE: u32 = 0x0000_2000;
const MEM_DECOMMIT: u32 = 0x0000_4000;
const MEM_RELEASE: u32 = 0x0000_8000;
const PAGE_READWRITE: u32 = 0x04;

/// The page size every commit and decommit is rounded to.
pub const PAGE_BYTES: usize = 4096;

/// The alignment every block from [`map_pages`] has: Windows places each
/// reservation on its allocation granularity, 64 KiB.
pub const PAGES_ALIGN: usize = 64 * 1024;

/// Reserves and commits `bytes` (rounded up to whole pages) of zeroed,
/// read-write memory. Null when the memory manager refuses.
pub fn map_pages(bytes: usize) -> *mut u8 {
    // SAFETY: a fresh reservation at an address of the system's choosing;
    // nothing existing is touched.
    unsafe {
        VirtualAlloc(
            core::ptr::null(),
            bytes,
            MEM_RESERVE | MEM_COMMIT,
            PAGE_READWRITE,
        ) as *mut u8
    }
}

/// Releases a whole block from [`map_pages`].
///
/// # Safety
/// `ptr` must be a pointer [`map_pages`] returned that has not been released,
/// and nothing may use the block afterwards.
pub unsafe fn unmap_pages(ptr: *mut u8) {
    // SAFETY: the caller passes the base of a live reservation; size 0 with
    // MEM_RELEASE frees all of it.
    unsafe { VirtualFree(ptr as *mut c_void, 0, MEM_RELEASE) };
}

/// Returns the pages of a block from [`map_pages`] past its first `keep`
/// bytes to the system, keeping its address range. A no-op when no whole
/// page lies past `keep`.
///
/// # Safety
/// `ptr` must be a live block from [`map_pages`] at least `len` bytes long,
/// and nothing may use its bytes past `keep` afterwards.
pub unsafe fn decommit_tail(ptr: *mut u8, keep: usize, len: usize) {
    let from = keep.next_multiple_of(PAGE_BYTES);
    let to = len.next_multiple_of(PAGE_BYTES);
    if from >= to {
        return;
    }
    // SAFETY: [from, to) lies inside the caller's live block, on page bounds.
    unsafe { VirtualFree(ptr.add(from) as *mut c_void, to - from, MEM_DECOMMIT) };
}
