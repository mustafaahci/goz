//! gozd's allocator: mimalloc for small blocks, whole pages from the memory
//! manager for every block of [`LARGE`] bytes or more.
//!
//! The index is a few dozen columns and arenas, from tens of KB on a small
//! volume to 100 MB on a large one, and they live as long as the volume. In
//! mimalloc they cost far more than their size: each large block kept about
//! 1 MB of committed slack, and the medium ones (the small volumes' columns,
//! the tails' read buffers) kept whole mimalloc segments committed around
//! them long after startup's transients in those segments were freed. On a
//! 4.8M-entry index (measured 2026-11-29) the daemon held 585 MB private at
//! idle for 471 MB of live blocks; with every block of 64 KB or more on
//! pages of its own it holds 494 MB. A block from `VirtualAlloc` commits only
//! the pages it covers and returns all of them when it is freed. Small
//! blocks stay with mimalloc, whose thread caches the query path needs (see
//! the workspace Cargo.toml note).
//!
//! Which side a block lives on follows from its layout alone (size at least
//! [`LARGE`], alignment at most what a reservation guarantees), so `dealloc`
//! and `realloc` find it from the layout the caller passes back, with no
//! bookkeeping. A block allocated and freed over and over at this size pays
//! a map and a zero-fill each time, so a hot path reuses its buffers instead
//! (the server's result pages do).

use std::alloc::{GlobalAlloc, Layout};

use mimalloc::MiMalloc;

/// Blocks of this many bytes or more are whole pages of their own.
pub(crate) const LARGE: usize = 64 * 1024;

pub(crate) struct GozdAlloc;

/// Whether a block of `size` bytes and `align` alignment is on the pages
/// side. Every call that takes a layout decides with this, so a block is
/// always freed by the side that allocated it.
#[inline]
fn paged(size: usize, align: usize) -> bool {
    size >= LARGE && align <= goz_winfs::PAGES_ALIGN
}

// SAFETY: every block comes from exactly one side, chosen by `paged` from its
// layout, and goes back to that side: mimalloc's blocks through mimalloc, the
// pages' through `unmap_pages`. `realloc` keeps that rule by moving a block
// whose new size changes its side.
unsafe impl GlobalAlloc for GozdAlloc {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if paged(layout.size(), layout.align()) {
            goz_winfs::map_pages(layout.size())
        } else {
            // SAFETY: forwarded with the caller's layout.
            unsafe { MiMalloc.alloc(layout) }
        }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if paged(layout.size(), layout.align()) {
            // Fresh pages arrive zeroed.
            goz_winfs::map_pages(layout.size())
        } else {
            // SAFETY: forwarded with the caller's layout.
            unsafe { MiMalloc.alloc_zeroed(layout) }
        }
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if paged(layout.size(), layout.align()) {
            // SAFETY: a block of this layout came from `map_pages`.
            unsafe { goz_winfs::unmap_pages(ptr) }
        } else {
            // SAFETY: a block of this layout came from mimalloc.
            unsafe { MiMalloc.dealloc(ptr, layout) }
        }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let align = layout.align();
        let was = paged(layout.size(), align);
        let will = paged(new_size, align);
        if !was && !will {
            // SAFETY: a mimalloc block staying with mimalloc.
            return unsafe { MiMalloc.realloc(ptr, layout, new_size) };
        }
        if was && will && new_size <= layout.size() {
            // Shrinking pages: hand the tail back and keep the block where it
            // is; the release in `dealloc` frees the whole reservation.
            // SAFETY: a live block from `map_pages` of `layout.size()` bytes,
            // of which the caller keeps the first `new_size`.
            unsafe { goz_winfs::decommit_tail(ptr, new_size, layout.size()) };
            return ptr;
        }
        // Growing pages, or crossing sides: move the block.
        // SAFETY: `realloc`'s contract makes `new_size` with `align` a valid
        // layout.
        let new_layout = unsafe { Layout::from_size_align_unchecked(new_size, align) };
        // SAFETY: a nonzero size (at least one side is `LARGE`).
        let new = unsafe { self.alloc(new_layout) };
        if !new.is_null() {
            // SAFETY: both blocks are live and distinct, and each holds at
            // least the bytes copied.
            unsafe {
                std::ptr::copy_nonoverlapping(ptr, new, layout.size().min(new_size));
                self.dealloc(ptr, layout);
            }
        }
        new
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill(p: *mut u8, n: usize) {
        for i in (0..n).step_by(997) {
            // SAFETY: `i < n`, inside a live block of at least `n` bytes.
            unsafe { *p.add(i) = (i % 251) as u8 };
        }
    }

    fn check(p: *const u8, n: usize) {
        for i in (0..n).step_by(997) {
            // SAFETY: as in `fill`.
            assert_eq!(unsafe { *p.add(i) }, (i % 251) as u8, "byte {i}");
        }
    }

    /// A block keeps its bytes through every kind of move: growing and
    /// shrinking on each side and crossing between them both ways.
    #[test]
    fn realloc_keeps_the_bytes_on_every_path() {
        let a = GozdAlloc;
        let sizes = [
            1000,
            LARGE - 1,
            LARGE,
            3 * LARGE + 5,
            LARGE + 1,
            200,
            5 * LARGE,
            64,
        ];
        let layout = Layout::from_size_align(sizes[0], 8).unwrap();
        // SAFETY: a nonzero layout.
        let mut p = unsafe { a.alloc(layout) };
        let mut layout = layout;
        fill(p, layout.size());
        for &next in &sizes[1..] {
            // SAFETY: `p` is live with `layout`; `next` is nonzero.
            p = unsafe { a.realloc(p, layout, next) };
            assert!(!p.is_null());
            check(p, layout.size().min(next));
            layout = Layout::from_size_align(next, 8).unwrap();
            fill(p, next);
        }
        // SAFETY: `p` is live with `layout`.
        unsafe { a.dealloc(p, layout) };
    }

    #[test]
    fn large_zeroed_blocks_are_zero_and_aligned() {
        let a = GozdAlloc;
        let layout = Layout::from_size_align(2 * LARGE + 3, 4096).unwrap();
        // SAFETY: a nonzero layout.
        let p = unsafe { a.alloc_zeroed(layout) };
        assert!(!p.is_null());
        assert_eq!(p as usize % 4096, 0);
        // SAFETY: `p` is a live block of `layout.size()` bytes.
        let bytes = unsafe { std::slice::from_raw_parts(p, layout.size()) };
        assert!(bytes.iter().all(|&b| b == 0));
        // SAFETY: `p` is live with `layout`.
        unsafe { a.dealloc(p, layout) };
    }

    /// An alignment past what a reservation guarantees stays with mimalloc,
    /// on every call, so its free finds it there.
    #[test]
    fn over_aligned_large_blocks_stay_with_mimalloc() {
        assert!(!paged(4 * LARGE, 2 * goz_winfs::PAGES_ALIGN));
        let a = GozdAlloc;
        let layout = Layout::from_size_align(4 * LARGE, 2 * goz_winfs::PAGES_ALIGN).unwrap();
        // SAFETY: a nonzero layout.
        let p = unsafe { a.alloc(layout) };
        assert!(!p.is_null());
        assert_eq!(p as usize % layout.align(), 0);
        // SAFETY: `p` is live with `layout`.
        unsafe { a.dealloc(p, layout) };
    }

    /// A Vec built the way the index builds its columns: grown past the
    /// threshold, then shrunk to its length (`shrink_to_fit` reallocates).
    #[test]
    fn a_vec_grows_and_shrinks_across_the_threshold() {
        let mut v: Vec<u32> = Vec::new();
        for i in 0..1_000_000u32 {
            v.push(i);
        }
        v.truncate(300_000);
        v.shrink_to_fit();
        assert!(v.iter().enumerate().all(|(i, &x)| x == i as u32));
        v.truncate(100);
        v.shrink_to_fit();
        assert_eq!(v.iter().sum::<u32>(), (0..100u32).sum::<u32>());
    }
}
