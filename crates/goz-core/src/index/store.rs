//! Low-level index storage: the interned name store, the struct-of-arrays
//! entry table, and the FRN → entry map. These carry no policy: [`super::volume`]
//! owns the apply/rename/link rules; this file just stores bytes and columns
//! compactly.
//!
//! Names are INTERNED: only ~31% of the names on a real Windows volume are
//! unique (node_modules alone contributes tens of thousands of copies of
//! `index.js`), so each distinct name is stored once and every entry carries a
//! 4-byte [`NameId`]. Entries sharing a name are linked through a doubly-linked
//! same-name chain (`next_same` / `prev_same` columns, head in the store), which
//! is how a query scan hit over the deduplicated haystack expands back into
//! entries. The chains are kept EXACT (eager O(1) unlink on tombstone), never
//! lazily repaired: a stale singly-linked chain can cycle through reused slots,
//! and an exact chain needs no per-candidate staleness guard at query time.

use super::columns::{ATTRIB_UNKNOWN, Column, Columns, DATE_UNKNOWN};
use crate::types::{EntryIdx, Frn, NIL};
use rustc_hash::FxHashMap;

/// Interned-name handle: an index into the name store's tables.
pub(crate) type NameId = u32;

/// A slice of a `NameStore` byte buffer: byte offset + byte length. Names are
/// capped at 64 KiB (an NTFS component is ≤ 255 UTF-16 units ≈ ≤ 1020 WTF-8
/// bytes) and the arenas are assumed to stay under 2 GiB (bit 31 of `off` is
/// a buffer selector; nothing enforces the bound, `push` truncates if it ever
/// did not hold), so `u32`/`u16` are ample.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct NameRef {
    /// Byte offset into the arena. Bit 31 (`RAW_IN_FOLDED`) on a RAW ref means
    /// the raw bytes live in the FOLDED arena (the name folds to itself, so
    /// one copy serves both).
    pub off: u32,
    /// Byte length of the name (excludes the NUL separator).
    pub len: u16,
}

/// Bit 31 of `NameRef::off` on a raw ref: the bytes live in the folded arena.
const RAW_IN_FOLDED: u32 = 1 << 31;

/// One interned name: a handle into the raw and folded buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) struct NamePair {
    /// Original-case bytes for display and path reconstruction. May carry
    /// [`RAW_IN_FOLDED`] in `off`.
    pub raw: NameRef,
    /// Case-folded bytes for the query scan, always in the folded arena.
    pub folded: NameRef,
}

// Per-entry SoA columns are multiplied by millions of files and per-name
// tables by millions of unique names: a silent layout regression (a widened
// column, `EntryFlags` past a `u8`) costs hundreds of MB on a 10M-file volume
// with no other signal. Pin the sizes.
const _: () = assert!(size_of::<NameRef>() == 8);
const _: () = assert!(size_of::<NamePair>() == 16);
const _: () = assert!(size_of::<EntryFlags>() == 1);
const _: () = assert!(size_of::<Frn>() == 8);
const _: () = assert!(size_of::<EntryIdx>() == 4);
const _: () = assert!(size_of::<NameId>() == 4);

/// Freshly compacted name storage plus the id remap for every kept name, built
/// WITHOUT touching the index so the expensive work (the copy, the intern
/// table, the name order and its ranks) runs off the exclusive lock. Apply
/// with [`NameStore::install_compacted`], which only swaps buffers; after
/// that the value holds the old ones, to be freed off the lock.
pub(crate) struct CompactedNames {
    raw: Vec<u8>,
    folded: Vec<u8>,
    pairs: Vec<NamePair>,
    refcount: Vec<u32>,
    head: Vec<EntryIdx>,
    by_bytes: hashbrown::HashTable<NameId>,
    order: Vec<NameId>,
    unranked: Vec<NameId>,
    rank_of: Vec<u32>,
    /// Clear until the caller marks the names folders bear
    /// ([`Self::mark_folder`]).
    folder_bearer: Vec<u64>,
    /// `remap[old_id]` = new id, or [`NIL`] for a dropped (refcount-0) name.
    pub(crate) remap: Vec<NameId>,
}

impl CompactedNames {
    /// Notes that a folder bears the new id `id`.
    pub(crate) fn mark_folder(&mut self, id: NameId) {
        self.folder_bearer[id as usize / 64] |= 1 << (id % 64);
    }
}

/// The interned name store: every distinct name once, in two NUL-separated
/// byte buffers (original-case `raw`, case-folded `folded`), plus per-name
/// tables indexed by [`NameId`].
///
/// NUL cannot occur in an NTFS name, so the separators, and the zero-fill
/// written over a dead name's bytes when its last reference drops, mean a
/// substring search over the contiguous `folded` buffer can never match
/// across a boundary or inside a dead name. `pairs[id].folded.off` is
/// ascending in `id` (appends only grow the buffer and compaction preserves
/// order), which is what lets a scan map hit offsets back to ids with a
/// forward merge-walk instead of a per-hit binary search.
///
/// When a name case-folds to itself (56% of real-world names), the raw bytes
/// are NOT stored: the raw ref points into the folded arena via
/// [`RAW_IN_FOLDED`].
#[derive(Debug, Default)]
pub(crate) struct NameStore {
    raw: Vec<u8>,
    folded: Vec<u8>,
    pairs: Vec<NamePair>,
    /// Live references per name; 0 = dead, awaiting compaction.
    refcount: Vec<u32>,
    /// Head of the same-name entry chain (see `EntryTable::next_same`).
    head: Vec<EntryIdx>,
    /// One bit per id, set when a folder takes the name: a name whose bit is
    /// clear is borne by files alone, so a query that keeps files or folders
    /// (`file:`, `folder:`, or the files an `ext:` keeps) can count its
    /// entries by refcount, or skip it, on the pass over the distinct names,
    /// and walk the chain only of a name a folder may bear. A bit stays set
    /// after its folders go, which only costs such a walk, until compaction
    /// recomputes them all (see `VolumeIndex::apply_compaction`). Folders are
    /// a few percent of the names of a real volume.
    folder_bearer: Vec<u64>,
    /// raw bytes → id. Stores only the id (4 bytes/name); key bytes live in
    /// the arenas and are compared through `raw_bytes`.
    by_bytes: hashbrown::HashTable<NameId>,
    /// Dead bytes in `raw` + `folded`, the compaction cue.
    garbage: usize,
    /// Ids in folded-name order (ties by id): what a name-sorted page walks
    /// instead of sorting. Built once by [`Self::build_order`] after
    /// bootstrap; names interned later wait in `unranked` until
    /// [`Self::merge_unranked`] folds them in. Dead ids linger until a merge
    /// or compaction drops them (their chains are empty).
    order: Vec<NameId>,
    /// Per id: the position in `order` of the first live id with the same
    /// folded bytes (equal names share it, so it orders like the bytes), or
    /// [`UNRANKED`] while the id waits.
    rank_of: Vec<u32>,
    /// Ids interned since the last merge, in intern order.
    unranked: Vec<NameId>,
    /// Ranked ids that died since the last merge: each widens the probes a
    /// query's binary search makes around it, so they count toward a merge.
    dead_ranked: usize,
    /// Set once the buffers are trimmed for a live index (see
    /// [`Self::shrink_with_headroom`]): from then on the arenas and the
    /// per-name tables grow by a sixteenth, not by doubling (see
    /// [`room_for`]). The intern table is a hash table and keeps doubling its
    /// buckets.
    settled: bool,
}

/// Grown copies of a [`NameStore`]'s buffers (see [`NameStore::plan_room`]);
/// `None` where a buffer has the room. After an install it holds the old
/// buffers.
pub(crate) struct NameRoom {
    raw: Option<Vec<u8>>,
    folded: Option<Vec<u8>>,
    pairs: Option<Vec<NamePair>>,
    refcount: Option<Vec<u32>>,
    head: Option<Vec<EntryIdx>>,
    rank_of: Option<Vec<u32>>,
    folder_bearer: Option<Vec<u64>>,
    /// The table's length when planned, and the table.
    by_bytes: Option<(usize, hashbrown::HashTable<NameId>)>,
}

impl NameRoom {
    fn grows(&self) -> bool {
        self.raw.is_some()
            || self.folded.is_some()
            || self.pairs.is_some()
            || self.refcount.is_some()
            || self.head.is_some()
            || self.rank_of.is_some()
            || self.folder_bearer.is_some()
            || self.by_bytes.is_some()
    }
}

/// A merge of the waiting names into the order, built off the write lock
/// (see [`NameStore::plan_merge`]). After an install it holds the old order
/// and ranks.
pub(crate) struct NameMerge {
    order: Vec<NameId>,
    rank_of: Vec<u32>,
    /// How many names waited, and how many ids there were, when planned.
    unranked: usize,
    ids: usize,
}

/// A name not (yet) in the order.
pub(crate) const UNRANKED: u32 = u32::MAX;

fn hash_bytes(b: &[u8]) -> u64 {
    use core::hash::{Hash, Hasher};
    let mut h = rustc_hash::FxHasher::default();
    b.hash(&mut h);
    h.finish()
}

/// Shrinks a Vec to its length plus ~1.6% headroom (see
/// `NameStore::shrink_with_headroom` for why never to exact-fit).
fn shrink_vec<T: Clone>(v: &mut Vec<T>) {
    shrink_to_room(v, v.len() + v.len() / 64 + 64);
}

/// Shrinks `v` to room for `room` items by copying it into an allocation of
/// that size. `shrink_to` would not return the memory: mimalloc reallocates a
/// block in place when the new size is at least half of it, so a column that
/// had just doubled past 2^22 entries kept the whole doubled block committed.
fn shrink_to_room<T: Clone>(v: &mut Vec<T>, room: usize) {
    if v.capacity() > room {
        let mut fresh = Vec::with_capacity(room);
        fresh.extend_from_slice(v);
        *v = fresh;
    }
}

/// The least a settled buffer grows by, so a small one does not regrow every
/// few appends.
const GROW_MIN: usize = 1024;

/// Makes room for `more` items at the end of `v`, growing it by a sixteenth
/// of its length instead of doubling. A buffer of a settled index (one the
/// journal now changes a little at a time) used to double on the first
/// append past its headroom and keep the doubled block for the daemon's
/// life; this costs a copy of it now and then, for at most a sixteenth of
/// slack.
fn room_for<T>(v: &mut Vec<T>, more: usize) {
    if v.capacity() - v.len() < more {
        v.reserve_exact((v.len() / 16).max(more).max(GROW_MIN));
    }
}

/// A copy of `v` with room for `more` items past its length, grown as
/// [`room_for`] would grow it in place, or `None` when `v` already has the
/// room. Built off the write lock (see [`super::volume::RoomPlan`]): a
/// growth copies the whole buffer and faults in its pages, which held the
/// lock 28.5 ms when a 5.1M-entry volume's columns grew.
fn grown<T: Clone>(v: &Vec<T>, more: usize) -> Option<Vec<T>> {
    if v.capacity() - v.len() >= more {
        return None;
    }
    let mut fresh = Vec::with_capacity(v.len() + (v.len() / 16).max(more).max(GROW_MIN));
    fresh.extend_from_slice(v);
    Some(fresh)
}

/// Swaps a buffer [`grown`] built into `slot` when it still holds what
/// `slot` holds, leaving the old buffer in `fresh` to be freed after the
/// lock is released. A plan built from another state is dropped unused.
fn swap_grown<T>(slot: &mut Vec<T>, fresh: &mut Option<Vec<T>>) {
    if let Some(v) = fresh
        && v.len() == slot.len()
    {
        core::mem::swap(v, slot);
    }
}

/// `NameStore::folded_bytes_of` over explicit tables, for closures that sort
/// or merge ids while another field is mutably borrowed.
fn folded_in<'a>(pairs: &'a [NamePair], folded: &'a [u8], id: NameId) -> &'a [u8] {
    let r = pairs[id as usize].folded;
    &folded[r.off as usize..r.off as usize + r.len as usize]
}

/// `NameStore::raw_bytes` over explicit tables: the intern table's rehash
/// closures need to hash names while `by_bytes` is mutably borrowed, so they
/// borrow the byte tables disjointly and go through this.
fn raw_bytes_in<'a>(
    pairs: &'a [NamePair],
    raw: &'a [u8],
    folded: &'a [u8],
    id: NameId,
) -> &'a [u8] {
    let r = pairs[id as usize].raw;
    let buf = if r.off & RAW_IN_FOLDED != 0 {
        folded
    } else {
        raw
    };
    let off = (r.off & !RAW_IN_FOLDED) as usize;
    &buf[off..off + r.len as usize]
}

/// Recomputes every rank from the order: equal folded names share the
/// position of the first live one of them; dead and waiting ids rank with
/// nothing.
fn rank_into(
    order: &[NameId],
    refcount: &[u32],
    pairs: &[NamePair],
    folded: &[u8],
    rank_of: &mut [u32],
) {
    rank_of.iter_mut().for_each(|r| *r = UNRANKED);
    let mut group_start = 0usize;
    let mut prev_live: Option<&[u8]> = None;
    for (pos, &id) in order.iter().enumerate() {
        if refcount[id as usize] == 0 {
            continue;
        }
        let f = folded_in(pairs, folded, id);
        if prev_live != Some(f) {
            group_start = pos;
            prev_live = Some(f);
        }
        rank_of[id as usize] = group_start as u32;
    }
}

impl NameStore {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Number of name ids ever allocated (live + dead-awaiting-compaction).
    pub(crate) fn ids(&self) -> usize {
        self.pairs.len()
    }

    /// Interns `name`, bumping its refcount (creating it on first sight).
    /// Panics only if `name` exceeds 64 KiB, which no NTFS component can.
    pub(crate) fn intern(&mut self, name: &[u8]) -> NameId {
        debug_assert!(name.len() <= u16::MAX as usize, "name exceeds 64 KiB");
        let hash = hash_bytes(name);
        if let Some(&id) = self.by_bytes.find(hash, |&id| {
            self.raw_bytes_of(self.pairs[id as usize]) == name
        }) {
            self.refcount[id as usize] += 1;
            return id;
        }

        let folded_bytes = crate::fold::fold(name);
        debug_assert!(
            folded_bytes.len() <= u16::MAX as usize,
            "folded name exceeds 64 KiB"
        );
        let folded = Self::push(&mut self.folded, &folded_bytes, self.settled);
        let raw = if folded_bytes.as_slice() == name {
            NameRef {
                off: folded.off | RAW_IN_FOLDED,
                len: folded.len,
            }
        } else {
            Self::push(&mut self.raw, name, self.settled)
        };

        let id = self.pairs.len() as NameId;
        if self.settled {
            room_for(&mut self.pairs, 1);
            room_for(&mut self.refcount, 1);
            room_for(&mut self.head, 1);
            room_for(&mut self.rank_of, 1);
        }
        self.pairs.push(NamePair { raw, folded });
        self.refcount.push(1);
        self.head.push(NIL);
        self.rank_of.push(UNRANKED);
        self.unranked.push(id);
        if id as usize / 64 == self.folder_bearer.len() {
            if self.settled {
                room_for(&mut self.folder_bearer, 1);
            }
            self.folder_bearer.push(0);
        }
        let Self {
            by_bytes,
            pairs,
            raw: raw_buf,
            folded: folded_buf,
            ..
        } = self;
        by_bytes.insert_unique(hash, id, |&i| {
            hash_bytes(raw_bytes_in(pairs, raw_buf, folded_buf, i))
        });
        id
    }

    /// The id of `name` if it was ever interned; no entry may bear it now.
    pub(crate) fn find(&self, name: &[u8]) -> Option<NameId> {
        self.by_bytes
            .find(hash_bytes(name), |&id| {
                self.raw_bytes_of(self.pairs[id as usize]) == name
            })
            .copied()
    }

    /// Appends `bytes` and their NUL separator to an arena, growing it as a
    /// settled buffer when `settled` (see [`room_for`]).
    fn push(buf: &mut Vec<u8>, bytes: &[u8], settled: bool) -> NameRef {
        if settled {
            room_for(buf, bytes.len() + 1);
        }
        let off = buf.len() as u32;
        buf.extend_from_slice(bytes);
        buf.push(0);
        NameRef {
            off,
            len: bytes.len() as u16,
        }
    }

    /// The raw (original-case) bytes of `id`.
    #[inline]
    pub(crate) fn raw_bytes(&self, id: NameId) -> &[u8] {
        self.raw_bytes_of(self.pairs[id as usize])
    }

    #[inline]
    fn raw_bytes_of(&self, pair: NamePair) -> &[u8] {
        let r = pair.raw;
        let buf = if r.off & RAW_IN_FOLDED != 0 {
            &self.folded
        } else {
            &self.raw
        };
        let off = (r.off & !RAW_IN_FOLDED) as usize;
        &buf[off..off + r.len as usize]
    }

    /// The folded bytes of `id`.
    #[inline]
    pub(crate) fn folded_bytes_of(&self, id: NameId) -> &[u8] {
        let r = self.pairs[id as usize].folded;
        &self.folded[r.off as usize..r.off as usize + r.len as usize]
    }

    /// The whole folded buffer, for a contiguous query scan.
    #[inline]
    pub(crate) fn folded_haystack(&self) -> &[u8] {
        &self.folded
    }

    /// All interned pairs, indexed by id; `folded.off` ascending. The scan's
    /// merge-walk indexes this directly.
    #[inline]
    pub(crate) fn pairs(&self) -> &[NamePair] {
        &self.pairs
    }

    /// Notes that a folder bears `id`.
    #[inline]
    pub(crate) fn mark_folder(&mut self, id: NameId) {
        self.folder_bearer[id as usize / 64] |= 1 << (id % 64);
    }

    /// Whether a folder may bear `id`: `false` means files alone do.
    #[inline]
    pub(crate) fn may_bear_folder(&self, id: NameId) -> bool {
        self.folder_bearer[id as usize / 64] & (1 << (id % 64)) != 0
    }

    /// The folder-bearer bits of ids `64 * w..64 * w + 64`, bit `i` for id
    /// `64 * w + i` (see [`Self::may_bear_folder`]).
    #[inline]
    pub(crate) fn folder_word(&self, w: usize) -> u64 {
        self.folder_bearer.get(w).copied().unwrap_or(0)
    }

    #[inline]
    pub(crate) fn chain_head(&self, id: NameId) -> EntryIdx {
        self.head[id as usize]
    }

    #[inline]
    pub(crate) fn set_chain_head(&mut self, id: NameId, e: EntryIdx) {
        self.head[id as usize] = e;
    }

    /// Drops one reference to `id`. When the last reference goes, the name's
    /// bytes are zero-filled (so the scan can never match them), the intern
    /// entry is removed (so the id can never be returned again), and the
    /// bytes are accounted as garbage for the compaction trigger.
    pub(crate) fn release(&mut self, id: NameId) {
        let i = id as usize;
        debug_assert!(self.refcount[i] > 0, "release of a dead name");
        self.refcount[i] -= 1;
        if self.refcount[i] > 0 {
            return;
        }
        debug_assert!(
            self.head[i] == NIL,
            "a name died while entries still chain to it"
        );
        let pair = self.pairs[i];
        let hash = hash_bytes(self.raw_bytes_of(pair));
        if let Ok(entry) = self.by_bytes.find_entry(hash, |&cand| cand == id) {
            entry.remove();
        }
        if self.rank_of[i] != UNRANKED {
            self.dead_ranked += 1;
        }
        // Zero the folded bytes (the scan haystack) and, if separately
        // stored, the raw bytes. Garbage counts both plus separators.
        let f = pair.folded;
        for b in &mut self.folded[f.off as usize..f.off as usize + f.len as usize] {
            *b = 0;
        }
        self.garbage += f.len as usize + 1;
        if pair.raw.off & RAW_IN_FOLDED == 0 {
            let r = pair.raw;
            for b in &mut self.raw[r.off as usize..r.off as usize + r.len as usize] {
                *b = 0;
            }
            self.garbage += r.len as usize + 1;
        }
    }

    /// `true` once the buffers exceed 8 KiB and dead bytes exceed 25% of
    /// them, the compaction cue.
    pub(crate) fn should_compact(&self) -> bool {
        let total = self.raw.len() + self.folded.len();
        total > 8192 && self.garbage * 4 > total
    }

    /// Builds compacted storage keeping only live (refcount > 0) names, in id
    /// order, WITHOUT mutating `self`: the copy is the whole cost of a
    /// compaction and must not run while queries are blocked. The caller
    /// applies with [`Self::install_compacted`] under a brief exclusive lock.
    pub(crate) fn plan_compact(&self) -> CompactedNames {
        // The live names and their bytes, separators included, so each buffer
        // gets the room a publish leaves (see `shrink_vec`): sized from the
        // old arenas, the raw one came up short and doubled, and the folded
        // one kept every dead byte the compaction removed.
        let (mut live, mut raw_bytes, mut folded_bytes) = (0usize, 0usize, 0usize);
        for (pair, &rc) in self.pairs.iter().zip(&self.refcount) {
            if rc > 0 {
                live += 1;
                folded_bytes += pair.folded.len as usize + 1;
                if pair.raw.off & RAW_IN_FOLDED == 0 {
                    raw_bytes += pair.raw.len as usize + 1;
                }
            }
        }
        let room = |n: usize| n + n / 64 + 64;
        let mut c = CompactedNames {
            raw: Vec::with_capacity(room(raw_bytes)),
            folded: Vec::with_capacity(room(folded_bytes)),
            pairs: Vec::with_capacity(room(live)),
            refcount: Vec::with_capacity(room(live)),
            head: Vec::with_capacity(room(live)),
            by_bytes: hashbrown::HashTable::with_capacity(live),
            order: Vec::new(),
            unranked: Vec::new(),
            rank_of: Vec::with_capacity(room(live)),
            folder_bearer: vec![0; live.div_ceil(64)],
            remap: vec![NIL; self.pairs.len()],
        };
        for (i, &rc) in self.refcount.iter().enumerate() {
            if rc == 0 {
                continue;
            }
            let pair = self.pairs[i];
            let folded = Self::push(&mut c.folded, self.folded_bytes_of(i as NameId), false);
            let raw = if pair.raw.off & RAW_IN_FOLDED != 0 {
                NameRef {
                    off: folded.off | RAW_IN_FOLDED,
                    len: folded.len,
                }
            } else {
                Self::push(&mut c.raw, self.raw_bytes_of(pair), false)
            };
            c.remap[i] = c.pairs.len() as NameId;
            c.pairs.push(NamePair { raw, folded });
            c.refcount.push(rc);
            c.head.push(self.head[i]);
        }
        // The intern table, the order and the ranks over the new ids. The
        // order and the waiting list carry old ids: renumbering keeps
        // relative order, so the order stays sorted, and drops the dead.
        let renumber = |ids: &[NameId]| -> Vec<NameId> {
            // Sized up front: a filtered `collect` grows by doubling.
            let mut out = Vec::with_capacity(ids.len());
            out.extend(ids.iter().filter_map(|&id| {
                let n = c.remap[id as usize];
                (n != NIL).then_some(n)
            }));
            out
        };
        c.order = renumber(&self.order);
        c.unranked = renumber(&self.unranked);
        {
            let CompactedNames {
                raw,
                folded,
                pairs,
                by_bytes,
                ..
            } = &mut c;
            for id in 0..pairs.len() as NameId {
                let hash = hash_bytes(raw_bytes_in(pairs, raw, folded, id));
                by_bytes.insert_unique(hash, id, |&i| {
                    hash_bytes(raw_bytes_in(pairs, raw, folded, i))
                });
            }
        }
        c.rank_of.resize(c.pairs.len(), UNRANKED);
        rank_into(&c.order, &c.refcount, &c.pairs, &c.folded, &mut c.rank_of);
        c
    }

    /// Installs storage built by [`Self::plan_compact`], leaving the old
    /// buffers in `c` to be freed off the lock. The caller must rewrite every
    /// entry's name id through `c.remap`, and must have marked in `c` the
    /// name of every folder ([`CompactedNames::mark_folder`]): the
    /// folder-bearer bits start clear, so that bits whose folders are gone
    /// stop costing queries a chain walk. Buffer swaps only; this is the
    /// half that runs under the exclusive lock.
    ///
    /// The plan is only valid if the index has not changed since it was
    /// built; the volume's single-writer discipline (one tail thread, which
    /// plans and applies back to back under an upgradable lock) provides that.
    pub(crate) fn install_compacted(&mut self, c: &mut CompactedNames) {
        core::mem::swap(&mut self.raw, &mut c.raw);
        core::mem::swap(&mut self.folded, &mut c.folded);
        core::mem::swap(&mut self.pairs, &mut c.pairs);
        core::mem::swap(&mut self.refcount, &mut c.refcount);
        core::mem::swap(&mut self.head, &mut c.head);
        core::mem::swap(&mut self.by_bytes, &mut c.by_bytes);
        core::mem::swap(&mut self.order, &mut c.order);
        core::mem::swap(&mut self.unranked, &mut c.unranked);
        core::mem::swap(&mut self.rank_of, &mut c.rank_of);
        core::mem::swap(&mut self.folder_bearer, &mut c.folder_bearer);
        self.garbage = 0;
        self.dead_ranked = 0;
    }

    // -- name order ---------------------------------------------------------

    /// Ids in folded-name order (ties by id). Dead ids may linger until the
    /// next merge or compaction; their chains are empty and their refcount 0.
    #[inline]
    pub(crate) fn order(&self) -> &[NameId] {
        &self.order
    }

    /// Ids interned since the last merge, in intern order.
    #[inline]
    pub(crate) fn unranked(&self) -> &[NameId] {
        &self.unranked
    }

    #[cfg(test)]
    pub(crate) fn is_ranked(&self, id: NameId) -> bool {
        self.rank_of[id as usize] != UNRANKED
    }

    /// The rank of `id`: the position in the order of the first live id with
    /// the same folded bytes, or [`UNRANKED`]. Read by the test invariant.
    #[cfg(test)]
    pub(crate) fn rank(&self, id: NameId) -> u32 {
        self.rank_of[id as usize]
    }

    #[inline]
    pub(crate) fn refcount(&self, id: NameId) -> u32 {
        self.refcount[id as usize]
    }

    /// Sorts every live id into the name order and ranks it: the one full
    /// sort, run once after bootstrap (about 100 ms per million names across
    /// cores). Names that arrive later wait in `unranked` until
    /// [`Self::merge_unranked`] folds them in.
    pub(crate) fn build_order(&mut self) {
        use rayon::slice::ParallelSliceMut;
        let mut order: Vec<NameId> = {
            let Self {
                pairs,
                folded,
                refcount,
                ..
            } = &*self;
            let mut order: Vec<NameId> = (0..pairs.len() as NameId)
                .filter(|&id| refcount[id as usize] > 0)
                .collect();
            order.par_sort_unstable_by(|&a, &b| {
                folded_in(pairs, folded, a)
                    .cmp(folded_in(pairs, folded, b))
                    .then(a.cmp(&b))
            });
            order
        };
        core::mem::swap(&mut self.order, &mut order);
        self.unranked.clear();
        self.dead_ranked = 0;
        self.rerank();
    }

    /// Whether enough names sit outside the order that queries pay for it: an
    /// unranked name costs a query a binary search, a dead ranked name widens
    /// the probes around it. Past 1024 of either, or 0.1% of the ranked
    /// names, the tail folds them in with [`Self::merge_unranked`].
    pub(crate) fn wants_merge(&self) -> bool {
        let limit = 1024.max(self.order.len() / 1000);
        self.unranked.len() > limit || self.dead_ranked > limit
    }

    /// Folds the unranked ids into the order and drops the dead ones: one
    /// O(n) merge, a few milliseconds per million names, run under the write
    /// lock on the tail's apply path. Deliberately a merge, never a re-sort.
    pub(crate) fn merge_unranked(&mut self) {
        if self.order.is_empty() {
            self.build_order();
            return;
        }
        self.order = self.merged_order();
        self.unranked.clear();
        self.dead_ranked = 0;
        self.rerank();
    }

    /// Whether so many names wait outside the order that the apply merges
    /// them itself: eight times what [`Self::wants_merge`] asks a merge
    /// for, which only a caller that never merges off the lock leaves.
    pub(crate) fn wants_merge_now(&self) -> bool {
        let limit = 8 * 1024.max(self.order.len() / 1000);
        self.unranked.len() > limit || self.dead_ranked > limit
    }

    /// The merge [`Self::merge_unranked`] makes, built without changing the
    /// store so it runs off the write lock: the merged order and every rank.
    /// O(names) with a byte compare a name, 25 ms on 1.6M names under the
    /// lock every 1,600 new ones. `None` while no order is built.
    pub(crate) fn plan_merge(&self) -> Option<NameMerge> {
        if self.order.is_empty() {
            return None;
        }
        let order = self.merged_order();
        let mut rank_of = Vec::with_capacity(self.rank_of.capacity());
        rank_of.resize(self.rank_of.len(), UNRANKED);
        rank_into(
            &order,
            &self.refcount,
            &self.pairs,
            &self.folded,
            &mut rank_of,
        );
        Some(NameMerge {
            order,
            rank_of,
            unranked: self.unranked.len(),
            ids: self.pairs.len(),
        })
    }

    /// Installs a merge [`Self::plan_merge`] built, leaving the old order
    /// and ranks in `merge`. Swaps only. `false`, and nothing changed, when
    /// names were interned since the plan.
    pub(crate) fn install_merge(&mut self, merge: &mut NameMerge) -> bool {
        if merge.unranked != self.unranked.len()
            || merge.ids != self.pairs.len()
            || merge.rank_of.len() != self.rank_of.len()
        {
            return false;
        }
        core::mem::swap(&mut self.order, &mut merge.order);
        core::mem::swap(&mut self.rank_of, &mut merge.rank_of);
        self.unranked.clear();
        self.dead_ranked = 0;
        true
    }

    /// The order with the waiting names merged in and the dead dropped:
    /// one O(n) merge, deliberately never a re-sort.
    fn merged_order(&self) -> Vec<NameId> {
        let Self {
            pairs,
            folded,
            refcount,
            order,
            unranked,
            ..
        } = self;
        let key = |id: NameId| (folded_in(pairs, folded, id), id);
        let mut new: Vec<NameId> = unranked
            .iter()
            .copied()
            .filter(|&id| refcount[id as usize] > 0)
            .collect();
        new.sort_unstable_by(|&a, &b| key(a).cmp(&key(b)));
        let mut merged = Vec::with_capacity(order.len() + new.len());
        let mut old_live = order
            .iter()
            .copied()
            .filter(|&id| refcount[id as usize] > 0)
            .peekable();
        let mut new_it = new.into_iter().peekable();
        while let (Some(o), Some(n)) = (old_live.peek().copied(), new_it.peek().copied()) {
            if key(n) < key(o) {
                merged.push(n);
                new_it.next();
            } else {
                merged.push(o);
                old_live.next();
            }
        }
        merged.extend(old_live);
        merged.extend(new_it);
        merged
    }

    /// Recomputes every rank from the order (see [`rank_into`]).
    fn rerank(&mut self) {
        let Self {
            order,
            rank_of,
            pairs,
            folded,
            refcount,
            ..
        } = self;
        rank_into(order, refcount, pairs, folded, rank_of);
    }

    /// The integer a name-sorted candidate is ordered by: `2 * rank + 1` for
    /// a ranked id; for an unranked one, `2 * rank + 1` of the ranked group
    /// its folded bytes equal, else `2 * p` for the position `p` where they
    /// would be inserted, which lands strictly between the neighbouring
    /// ranked keys. So an unranked name sorts exactly where a full re-sort
    /// would put it. Two unranked names between the same neighbours tie on
    /// the key; the caller breaks that on the folded bytes.
    pub(crate) fn rank_key(&self, id: NameId) -> u64 {
        let r = self.rank_of[id as usize];
        if r != UNRANKED {
            return 2 * u64::from(r) + 1;
        }
        let x = self.folded_bytes_of(id);
        let p = self.insertion_point(x);
        match self.first_live_at(p) {
            Some(pos) if self.folded_bytes_of(self.order[pos]) == x => {
                2 * u64::from(self.rank_of[self.order[pos] as usize]) + 1
            }
            _ => 2 * p as u64,
        }
    }

    /// First position at or after `from` holding a live id.
    fn first_live_at(&self, from: usize) -> Option<usize> {
        (from..self.order.len()).find(|&p| self.refcount[self.order[p] as usize] > 0)
    }

    /// A position `p` in the order such that every live id before `p` folds
    /// below `x` and every live id from `p` on folds at or above it. Dead ids
    /// are zero-filled and no longer in byte order, so the search probes past
    /// them; any `p` inside a run of dead ids is equally valid, since nothing
    /// live lies between.
    fn insertion_point(&self, x: &[u8]) -> usize {
        let (mut lo, mut hi) = (0usize, self.order.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match self.first_live_at(mid).filter(|&p| p < hi) {
                None => hi = mid, // [mid, hi) is all dead
                Some(p) => {
                    if self.folded_bytes_of(self.order[p]) < x {
                        lo = p + 1;
                    } else {
                        hi = mid;
                    }
                }
            }
        }
        lo
    }

    /// Grown copies of the buffers that `names` more names of `raw_bytes`
    /// and `folded_bytes` more bytes (separators included) would make grow,
    /// built off the write lock; `None` when every buffer has the room. The
    /// intern table is rebuilt at twice its buckets, as a growth in place
    /// would, and its items hashed here rather than under the lock.
    pub(crate) fn plan_room(
        &self,
        names: usize,
        raw_bytes: usize,
        folded_bytes: usize,
    ) -> Option<NameRoom> {
        let by_bytes = (self.by_bytes.capacity() - self.by_bytes.len() < names).then(|| {
            let (pairs, raw, folded) = (&self.pairs, &self.raw, &self.folded);
            let mut table = hashbrown::HashTable::with_capacity(
                (self.by_bytes.capacity() * 2).max(self.by_bytes.len() + names),
            );
            for &id in self.by_bytes.iter() {
                let hash = hash_bytes(raw_bytes_in(pairs, raw, folded, id));
                table.insert_unique(hash, id, |&i| {
                    hash_bytes(raw_bytes_in(pairs, raw, folded, i))
                });
            }
            (self.by_bytes.len(), table)
        });
        let room = NameRoom {
            raw: grown(&self.raw, raw_bytes),
            folded: grown(&self.folded, folded_bytes),
            pairs: grown(&self.pairs, names),
            refcount: grown(&self.refcount, names),
            head: grown(&self.head, names),
            rank_of: grown(&self.rank_of, names),
            folder_bearer: grown(&self.folder_bearer, names / 64 + 1),
            by_bytes,
        };
        room.grows().then_some(room)
    }

    /// Installs what [`Self::plan_room`] built, leaving the old buffers in
    /// `room` to be freed off the lock. Swaps only.
    pub(crate) fn install_room(&mut self, room: &mut NameRoom) {
        swap_grown(&mut self.raw, &mut room.raw);
        swap_grown(&mut self.folded, &mut room.folded);
        swap_grown(&mut self.pairs, &mut room.pairs);
        swap_grown(&mut self.refcount, &mut room.refcount);
        swap_grown(&mut self.head, &mut room.head);
        swap_grown(&mut self.rank_of, &mut room.rank_of);
        swap_grown(&mut self.folder_bearer, &mut room.folder_bearer);
        if let Some((len, table)) = &mut room.by_bytes
            && *len == self.by_bytes.len()
        {
            core::mem::swap(table, &mut self.by_bytes);
        }
    }

    /// Every buffer's bytes, by name, for a detailed breakdown.
    pub(crate) fn parts_mem(&self) -> Vec<(&'static str, ComponentBytes)> {
        vec![
            ("names raw", ComponentBytes::of_vec(&self.raw)),
            ("names folded", ComponentBytes::of_vec(&self.folded)),
            ("name pairs", ComponentBytes::of_vec(&self.pairs)),
            ("name refcount", ComponentBytes::of_vec(&self.refcount)),
            ("name head", ComponentBytes::of_vec(&self.head)),
            ("name order", ComponentBytes::of_vec(&self.order)),
            ("name rank_of", ComponentBytes::of_vec(&self.rank_of)),
            ("name unranked", ComponentBytes::of_vec(&self.unranked)),
            (
                "name folder_bearer",
                ComponentBytes::of_vec(&self.folder_bearer),
            ),
            ("name intern table", self.intern_mem()),
        ]
    }

    fn intern_mem(&self) -> ComponentBytes {
        let intern_per = (size_of::<NameId>() + 1) as u64;
        let intern_buckets = ((self.by_bytes.capacity() as u64 * 8) / 7).next_power_of_two();
        ComponentBytes {
            used: self.by_bytes.len() as u64 * intern_per,
            allocated: intern_buckets * intern_per,
        }
    }

    pub(crate) fn raw_mem(&self) -> ComponentBytes {
        ComponentBytes::of_vec(&self.raw)
    }

    pub(crate) fn folded_mem(&self) -> ComponentBytes {
        ComponentBytes::of_vec(&self.folded)
    }

    /// Per-name table bytes (pairs + refcounts + chain heads + intern table).
    pub(crate) fn tables_mem(&self) -> ComponentBytes {
        ComponentBytes::of_vec(&self.pairs)
            + ComponentBytes::of_vec(&self.refcount)
            + ComponentBytes::of_vec(&self.head)
            + ComponentBytes::of_vec(&self.order)
            + ComponentBytes::of_vec(&self.rank_of)
            + ComponentBytes::of_vec(&self.unranked)
            + ComponentBytes::of_vec(&self.folder_bearer)
            + self.intern_mem()
    }

    /// Returns growth slack to the OS, keeping ~1.6% headroom. Called once
    /// post-bootstrap: the buffers grew by doubling, so up to half their
    /// allocation can be slack. NOT an exact-fit shrink: a Vec shrunk to
    /// exactly its length doubles its whole allocation on the very next
    /// journal append, which un-does the shrink for the daemon's lifetime.
    /// The headroom absorbs live churn instead (tens of thousands of new
    /// names on a large volume before any buffer regrows), and past it the
    /// buffers grow by a sixteenth (see [`room_for`]).
    pub(crate) fn shrink_with_headroom(&mut self) {
        self.settled = true;
        shrink_vec(&mut self.raw);
        shrink_vec(&mut self.folded);
        shrink_vec(&mut self.pairs);
        shrink_vec(&mut self.refcount);
        shrink_vec(&mut self.head);
        shrink_vec(&mut self.order);
        shrink_vec(&mut self.rank_of);
        shrink_vec(&mut self.unranked);
        shrink_vec(&mut self.folder_bearer);
        let Self {
            by_bytes,
            pairs,
            raw,
            folded,
            ..
        } = self;
        by_bytes.shrink_to_fit(|&id| hash_bytes(raw_bytes_in(pairs, raw, folded, id)));
    }
}

/// Heap bytes one index component holds. `used` is what the live data needs;
/// `allocated` is what the component actually reserved (capacity), so
/// `allocated - used` is reclaimable slack. Both count heap payload only, not
/// the struct headers (a few dozen bytes against hundreds of MB).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ComponentBytes {
    pub used: u64,
    pub allocated: u64,
}

impl ComponentBytes {
    pub(crate) fn of_vec<T>(v: &Vec<T>) -> Self {
        let w = size_of::<T>() as u64;
        ComponentBytes {
            used: v.len() as u64 * w,
            allocated: v.capacity() as u64 * w,
        }
    }
}

impl core::ops::Add for ComponentBytes {
    type Output = ComponentBytes;
    fn add(self, other: ComponentBytes) -> ComponentBytes {
        ComponentBytes {
            used: self.used + other.used,
            allocated: self.allocated + other.allocated,
        }
    }
}

/// Per-entry flag bits.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub struct EntryFlags(u8);

impl EntryFlags {
    pub const DIR: EntryFlags = EntryFlags(1 << 0);
    /// The slot is dead and on the free list.
    pub const TOMBSTONE: EntryFlags = EntryFlags(1 << 1);
    /// The synthetic lost+found root.
    pub const LOST_FOUND: EntryFlags = EntryFlags(1 << 2);
    /// A parent stand-in created before its real record was seen; carries a
    /// synthetic name until the real record fills it in.
    pub const PLACEHOLDER: EntryFlags = EntryFlags(1 << 3);
    /// The name contained unpaired UTF-16 surrogates (WTF-8, not UTF-8).
    pub const NON_UNICODE_NAME: EntryFlags = EntryFlags(1 << 4);

    pub const EMPTY: EntryFlags = EntryFlags(0);

    #[inline]
    pub fn contains(self, other: EntryFlags) -> bool {
        self.0 & other.0 == other.0
    }

    #[inline]
    #[must_use]
    pub fn with(self, other: EntryFlags, on: bool) -> EntryFlags {
        if on {
            EntryFlags(self.0 | other.0)
        } else {
            EntryFlags(self.0 & !other.0)
        }
    }
}

impl core::fmt::Debug for EntryFlags {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut parts = Vec::new();
        for (bit, name) in [
            (Self::DIR, "DIR"),
            (Self::TOMBSTONE, "TOMBSTONE"),
            (Self::LOST_FOUND, "LOST_FOUND"),
            (Self::PLACEHOLDER, "PLACEHOLDER"),
            (Self::NON_UNICODE_NAME, "NON_UNICODE_NAME"),
        ] {
            if self.contains(bit) {
                parts.push(name);
            }
        }
        write!(f, "EntryFlags({})", parts.join("|"))
    }
}

/// Sentinel size meaning "unknown" (not yet enriched from FILE_LAYOUT / stat).
pub(crate) const SIZE_UNKNOWN: u64 = u64::MAX;
/// Sentinel mtime meaning "unknown".
pub(crate) const MTIME_UNKNOWN: i64 = i64::MIN;

/// Struct-of-arrays entry storage. Every column is indexed by [`EntryIdx`];
/// one entry exists per link name, so a hard-linked file has several entries
/// sharing an [`Frn`], chained through `next_link`. Entries sharing an
/// interned name are chained through `next_same`/`prev_same` (head in
/// [`NameStore`]); [`super::volume`] keeps those chains exact.
#[derive(Debug, Default)]
pub(crate) struct EntryTable {
    frn: Vec<Frn>,
    parent: Vec<EntryIdx>,
    name_id: Vec<NameId>,
    flags: Vec<EntryFlags>,
    size: Vec<u64>,
    mtime: Vec<i64>,
    next_link: Vec<EntryIdx>,
    next_same: Vec<EntryIdx>,
    prev_same: Vec<EntryIdx>,
    /// Head of this entry's CHILD chain (meaningful for directories; NIL for
    /// files). With `next_child`/`prev_child` this makes a scope subtree
    /// enumerable, which turns a folder-scoped query from an O(volume) scan
    /// with a per-candidate ancestry check into an O(subtree) walk.
    first_child: Vec<EntryIdx>,
    /// Doubly-linked sibling chain (same discipline as `next_same`: exact,
    /// eagerly unlinked, because a lazily-repaired singly-linked chain can
    /// cycle through reused slots).
    next_child: Vec<EntryIdx>,
    prev_child: Vec<EntryIdx>,
    /// The optional columns (see [`super::columns`]): empty, holding no
    /// memory, while off; one value per slot while on.
    ctime: Vec<i64>,
    atime: Vec<i64>,
    rtime: Vec<i64>,
    attrib: Vec<u16>,
    /// Which of them are on.
    columns: Columns,
    free: Vec<EntryIdx>,
    live: usize,
    /// Set once the columns are trimmed for a live index (see
    /// [`Self::shrink_with_headroom`]): from then on they grow by a
    /// sixteenth, not by doubling (see [`room_for`]).
    settled: bool,
}

/// Generates, over the entry columns: [`EntryRoom`] and the
/// `EntryTable` methods that reserve, grow off the lock, install and
/// measure every column alike. The optional columns after the `;` take
/// part only while they are on: off, they hold no memory and get none.
macro_rules! entry_columns {
    ($($col:ident: $ty:ty),* ; $($opt:ident: $oty:ty = $c:expr),* $(,)?) => {
        /// Grown copies of the entry columns (see [`EntryTable::plan_room`]);
        /// `None` where a column has the room. After an install it holds
        /// the old columns.
        pub(crate) struct EntryRoom {
            $($col: Option<Vec<$ty>>,)*
            $($opt: Option<Vec<$oty>>,)*
        }

        impl EntryRoom {
            fn grows(&self) -> bool {
                false $(|| self.$col.is_some())* $(|| self.$opt.is_some())*
            }
        }

        impl EntryTable {
            fn reserve_columns(&mut self, slots: usize) {
                $(self.$col.reserve_exact(slots.saturating_sub(self.$col.len()));)*
                $(if self.columns.contains($c) {
                    self.$opt.reserve_exact(slots.saturating_sub(self.$opt.len()));
                })*
            }

            fn plan_columns(&self, more: usize) -> EntryRoom {
                EntryRoom {
                    $($col: grown(&self.$col, more),)*
                    $($opt: if self.columns.contains($c) {
                        grown(&self.$opt, more)
                    } else {
                        None
                    },)*
                }
            }

            fn install_columns(&mut self, room: &mut EntryRoom) {
                $(swap_grown(&mut self.$col, &mut room.$col);)*
                $(swap_grown(&mut self.$opt, &mut room.$opt);)*
            }

            /// Every column's bytes, by name, for a detailed breakdown;
            /// an optional column only while it is on.
            pub(crate) fn columns_mem(&self) -> Vec<(&'static str, ComponentBytes)> {
                let mut parts = vec![
                    $((stringify!($col), ComponentBytes::of_vec(&self.$col)),)*
                ];
                $(if self.columns.contains($c) {
                    parts.push((stringify!($opt), ComponentBytes::of_vec(&self.$opt)));
                })*
                parts.push(("free", ComponentBytes::of_vec(&self.free)));
                parts
            }
        }
    };
}

entry_columns! {
    frn: Frn,
    parent: EntryIdx,
    name_id: NameId,
    flags: EntryFlags,
    size: u64,
    mtime: i64,
    next_link: EntryIdx,
    next_same: EntryIdx,
    prev_same: EntryIdx,
    first_child: EntryIdx,
    next_child: EntryIdx,
    prev_child: EntryIdx;
    ctime: i64 = Column::DateCreated,
    atime: i64 = Column::DateAccessed,
    rtime: i64 = Column::RecentChange,
    attrib: u16 = Column::Attributes,
}

impl EntryTable {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Reserves room for `slots` entries in every column before a build
    /// and settles the columns, so past the room they grow by a sixteenth
    /// (see [`room_for`]) instead of doubling. Sized from the volume's MFT
    /// record count, a build no longer passes through columns twice what
    /// they hold, nor copies them at each doubling.
    pub(crate) fn reserve(&mut self, slots: usize) {
        self.reserve_columns(slots);
        self.settled = true;
    }

    /// Grown copies of the columns, for `slots` more entries than the free
    /// list holds, built off the write lock; `None` when the columns have
    /// the room.
    pub(crate) fn plan_room(&self, slots: usize) -> Option<EntryRoom> {
        let more = slots.saturating_sub(self.free.len());
        if more == 0 {
            return None;
        }
        let room = self.plan_columns(more);
        room.grows().then_some(room)
    }

    /// Installs what [`Self::plan_room`] built, leaving the old columns in
    /// `room` to be freed off the lock. Swaps only.
    pub(crate) fn install_room(&mut self, room: &mut EntryRoom) {
        self.install_columns(room);
    }

    /// The name-id column, for a compaction to rewrite off the lock.
    pub(crate) fn name_ids(&self) -> &Vec<NameId> {
        &self.name_id
    }

    /// Swaps in a name-id column a compaction rewrote, leaving the old one
    /// in `ids`. Ignored unless it is as long as the column.
    pub(crate) fn swap_name_ids(&mut self, ids: &mut Vec<NameId>) {
        if ids.len() == self.name_id.len() {
            core::mem::swap(ids, &mut self.name_id);
        }
    }

    /// Allocates a slot (reusing a freed one when available). The caller
    /// links the entry into its name's chain.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn alloc(
        &mut self,
        frn: Frn,
        parent: EntryIdx,
        name_id: NameId,
        flags: EntryFlags,
        size: u64,
        mtime: i64,
        next_link: EntryIdx,
    ) -> EntryIdx {
        self.live += 1;
        if let Some(idx) = self.free.pop() {
            let i = idx as usize;
            self.frn[i] = frn;
            self.parent[i] = parent;
            self.name_id[i] = name_id;
            self.flags[i] = flags;
            self.size[i] = size;
            self.mtime[i] = mtime;
            self.next_link[i] = next_link;
            self.next_same[i] = NIL;
            self.prev_same[i] = NIL;
            self.first_child[i] = NIL;
            self.next_child[i] = NIL;
            self.prev_child[i] = NIL;
            self.reset_columns(i);
            idx
        } else {
            if self.settled {
                self.make_room();
            }
            let idx = self.frn.len() as EntryIdx;
            self.frn.push(frn);
            self.parent.push(parent);
            self.name_id.push(name_id);
            self.flags.push(flags);
            self.size.push(size);
            self.mtime.push(mtime);
            self.next_link.push(next_link);
            self.next_same.push(NIL);
            self.prev_same.push(NIL);
            self.first_child.push(NIL);
            self.next_child.push(NIL);
            self.prev_child.push(NIL);
            self.push_columns();
            idx
        }
    }

    /// Unknown in each column that is on, for a reused slot.
    fn reset_columns(&mut self, i: usize) {
        if self.columns.is_empty() {
            return;
        }
        if let Some(v) = self.ctime.get_mut(i) {
            *v = DATE_UNKNOWN;
        }
        if let Some(v) = self.atime.get_mut(i) {
            *v = DATE_UNKNOWN;
        }
        if let Some(v) = self.rtime.get_mut(i) {
            *v = DATE_UNKNOWN;
        }
        if let Some(v) = self.attrib.get_mut(i) {
            *v = ATTRIB_UNKNOWN;
        }
    }

    /// Unknown in each column that is on, for a new slot.
    fn push_columns(&mut self) {
        if self.columns.is_empty() {
            return;
        }
        let settled = self.settled;
        for c in self.columns.iter() {
            match c {
                Column::DateCreated => push_settled(&mut self.ctime, DATE_UNKNOWN, settled),
                Column::DateAccessed => push_settled(&mut self.atime, DATE_UNKNOWN, settled),
                Column::RecentChange => push_settled(&mut self.rtime, DATE_UNKNOWN, settled),
                Column::Attributes => push_settled(&mut self.attrib, ATTRIB_UNKNOWN, settled),
            }
        }
    }

    /// The optional columns that are on.
    pub(crate) fn columns(&self) -> Columns {
        self.columns
    }

    /// Switches column `c` on, every slot unknown, or off, freeing it.
    pub(crate) fn set_column(&mut self, c: Column, on: bool) {
        if self.columns.contains(c) == on {
            return;
        }
        self.columns = self.columns.with(c, on);
        let n = if on { self.frn.len() } else { 0 };
        match c {
            Column::DateCreated => self.ctime = sized(n, DATE_UNKNOWN),
            Column::DateAccessed => self.atime = sized(n, DATE_UNKNOWN),
            Column::RecentChange => self.rtime = sized(n, DATE_UNKNOWN),
            Column::Attributes => self.attrib = sized(n, ATTRIB_UNKNOWN),
        }
    }

    /// Column `c` as switching it on makes it, every slot unknown, built
    /// without changing the table so it can be made off the write lock (see
    /// [`Self::install_column`]). It gets the room the entry columns have,
    /// so it grows with them.
    pub(crate) fn plan_column(&self, c: Column) -> ColumnValues {
        let (n, room) = (self.frn.len(), self.frn.capacity());
        match c {
            Column::Attributes => ColumnValues::Attrib(filled(n, room, ATTRIB_UNKNOWN)),
            _ => ColumnValues::Date(filled(n, room, DATE_UNKNOWN)),
        }
    }

    /// Switches column `c` on with the values [`Self::plan_column`] built,
    /// when it is still off and they still cover every slot; otherwise
    /// hands them back. Swaps only.
    pub(crate) fn install_column(
        &mut self,
        c: Column,
        values: ColumnValues,
    ) -> Result<(), ColumnValues> {
        if self.columns.contains(c) || values.len() != self.frn.len() {
            return Err(values);
        }
        match (c, values) {
            (Column::DateCreated, ColumnValues::Date(v)) => self.ctime = v,
            (Column::DateAccessed, ColumnValues::Date(v)) => self.atime = v,
            (Column::RecentChange, ColumnValues::Date(v)) => self.rtime = v,
            (Column::Attributes, ColumnValues::Attrib(v)) => self.attrib = v,
            (_, values) => return Err(values),
        }
        self.columns = self.columns.with(c, true);
        Ok(())
    }

    /// Switches column `c` off, handing back its values so the caller can
    /// free them after the write lock (`None` while it is off).
    pub(crate) fn take_column(&mut self, c: Column) -> Option<ColumnValues> {
        if !self.columns.contains(c) {
            return None;
        }
        self.columns = self.columns.with(c, false);
        Some(match c {
            Column::DateCreated => ColumnValues::Date(core::mem::take(&mut self.ctime)),
            Column::DateAccessed => ColumnValues::Date(core::mem::take(&mut self.atime)),
            Column::RecentChange => ColumnValues::Date(core::mem::take(&mut self.rtime)),
            Column::Attributes => ColumnValues::Attrib(core::mem::take(&mut self.attrib)),
        })
    }

    /// Where column `c`'s values are, to tell a swap from a copy.
    #[cfg(test)]
    pub(crate) fn column_ptr(&self, c: Column) -> usize {
        match c {
            Column::DateCreated => self.ctime.as_ptr() as usize,
            Column::DateAccessed => self.atime.as_ptr() as usize,
            Column::RecentChange => self.rtime.as_ptr() as usize,
            Column::Attributes => self.attrib.as_ptr() as usize,
        }
    }

    /// A date column's value at `idx` (a FILETIME, or unknown); unknown
    /// while the column is off.
    #[inline]
    pub(crate) fn date(&self, c: Column, idx: EntryIdx) -> i64 {
        let col = match c {
            Column::DateCreated => &self.ctime,
            Column::DateAccessed => &self.atime,
            Column::RecentChange => &self.rtime,
            Column::Attributes => return DATE_UNKNOWN,
        };
        col.get(idx as usize).copied().unwrap_or(DATE_UNKNOWN)
    }

    /// The attributes column's value at `idx`; unknown while it is off.
    #[inline]
    pub(crate) fn packed_attrib(&self, idx: EntryIdx) -> u16 {
        self.attrib
            .get(idx as usize)
            .copied()
            .unwrap_or(ATTRIB_UNKNOWN)
    }

    /// Sets a date column at `idx`, when it is on.
    #[inline]
    pub(crate) fn set_date(&mut self, c: Column, idx: EntryIdx, date: i64) {
        let col = match c {
            Column::DateCreated => &mut self.ctime,
            Column::DateAccessed => &mut self.atime,
            Column::RecentChange => &mut self.rtime,
            Column::Attributes => return,
        };
        if let Some(v) = col.get_mut(idx as usize) {
            *v = date;
        }
    }

    /// Sets the attributes column at `idx`, when it is on.
    #[inline]
    pub(crate) fn set_packed_attrib(&mut self, idx: EntryIdx, packed: u16) {
        if let Some(v) = self.attrib.get_mut(idx as usize) {
            *v = packed;
        }
    }

    /// The heap bytes of column `c`.
    pub(crate) fn column_memory(&self, c: Column) -> ComponentBytes {
        match c {
            Column::DateCreated => ComponentBytes::of_vec(&self.ctime),
            Column::DateAccessed => ComponentBytes::of_vec(&self.atime),
            Column::RecentChange => ComponentBytes::of_vec(&self.rtime),
            Column::Attributes => ComponentBytes::of_vec(&self.attrib),
        }
    }

    /// Marks a slot dead and pushes it on the free list. The caller must have
    /// already unlinked the entry from its same-name chain, moved its
    /// children out and released its name.
    pub(crate) fn tombstone(&mut self, idx: EntryIdx) {
        let i = idx as usize;
        debug_assert!(!self.flags[i].contains(EntryFlags::TOMBSTONE));
        self.flags[i] = EntryFlags::TOMBSTONE;
        // A dead slot keeps no link into the tree or the name store: its
        // parent may die too, and a compaction gives its name id to another
        // name or to none.
        self.parent[i] = NIL;
        self.name_id[i] = NIL;
        self.next_link[i] = NIL;
        self.next_same[i] = NIL;
        self.prev_same[i] = NIL;
        debug_assert!(
            self.first_child[i] == NIL,
            "tombstoning a directory that still has chained children"
        );
        self.first_child[i] = NIL;
        self.next_child[i] = NIL;
        self.prev_child[i] = NIL;
        self.free.push(idx);
        self.live -= 1;
    }

    #[inline]
    pub(crate) fn is_tombstone(&self, idx: EntryIdx) -> bool {
        self.flags[idx as usize].contains(EntryFlags::TOMBSTONE)
    }

    /// Number of live (non-tombstoned) entries, including root and lost+found.
    pub(crate) fn live(&self) -> usize {
        self.live
    }

    /// Total allocated slots (live + tombstoned-awaiting-reuse).
    pub(crate) fn capacity(&self) -> usize {
        self.frn.len()
    }

    #[inline]
    pub(crate) fn frn(&self, idx: EntryIdx) -> Frn {
        self.frn[idx as usize]
    }
    #[inline]
    pub(crate) fn parent(&self, idx: EntryIdx) -> EntryIdx {
        self.parent[idx as usize]
    }
    #[inline]
    pub(crate) fn name_id(&self, idx: EntryIdx) -> NameId {
        self.name_id[idx as usize]
    }
    #[inline]
    pub(crate) fn flags(&self, idx: EntryIdx) -> EntryFlags {
        self.flags[idx as usize]
    }
    #[inline]
    pub(crate) fn size(&self, idx: EntryIdx) -> u64 {
        self.size[idx as usize]
    }
    #[inline]
    pub(crate) fn mtime(&self, idx: EntryIdx) -> i64 {
        self.mtime[idx as usize]
    }
    #[inline]
    pub(crate) fn next_link(&self, idx: EntryIdx) -> EntryIdx {
        self.next_link[idx as usize]
    }
    #[inline]
    pub(crate) fn next_same(&self, idx: EntryIdx) -> EntryIdx {
        self.next_same[idx as usize]
    }
    #[inline]
    pub(crate) fn prev_same(&self, idx: EntryIdx) -> EntryIdx {
        self.prev_same[idx as usize]
    }
    #[inline]
    pub(crate) fn first_child(&self, idx: EntryIdx) -> EntryIdx {
        self.first_child[idx as usize]
    }
    #[inline]
    pub(crate) fn next_child(&self, idx: EntryIdx) -> EntryIdx {
        self.next_child[idx as usize]
    }
    #[inline]
    pub(crate) fn prev_child(&self, idx: EntryIdx) -> EntryIdx {
        self.prev_child[idx as usize]
    }

    #[inline]
    pub(crate) fn set_parent(&mut self, idx: EntryIdx, parent: EntryIdx) {
        self.parent[idx as usize] = parent;
    }
    #[inline]
    pub(crate) fn set_name_id(&mut self, idx: EntryIdx, id: NameId) {
        self.name_id[idx as usize] = id;
    }
    #[inline]
    pub(crate) fn set_flags(&mut self, idx: EntryIdx, flags: EntryFlags) {
        self.flags[idx as usize] = flags;
    }
    #[inline]
    pub(crate) fn set_size(&mut self, idx: EntryIdx, size: u64) {
        self.size[idx as usize] = size;
    }
    #[inline]
    pub(crate) fn set_mtime(&mut self, idx: EntryIdx, mtime: i64) {
        self.mtime[idx as usize] = mtime;
    }
    #[inline]
    pub(crate) fn set_next_link(&mut self, idx: EntryIdx, next: EntryIdx) {
        self.next_link[idx as usize] = next;
    }
    #[inline]
    pub(crate) fn set_next_same(&mut self, idx: EntryIdx, next: EntryIdx) {
        self.next_same[idx as usize] = next;
    }
    #[inline]
    pub(crate) fn set_prev_same(&mut self, idx: EntryIdx, prev: EntryIdx) {
        self.prev_same[idx as usize] = prev;
    }
    #[inline]
    pub(crate) fn set_first_child(&mut self, idx: EntryIdx, child: EntryIdx) {
        self.first_child[idx as usize] = child;
    }
    #[inline]
    pub(crate) fn set_next_child(&mut self, idx: EntryIdx, next: EntryIdx) {
        self.next_child[idx as usize] = next;
    }
    #[inline]
    pub(crate) fn set_prev_child(&mut self, idx: EntryIdx, prev: EntryIdx) {
        self.prev_child[idx as usize] = prev;
    }

    pub(crate) fn iter_live(&self) -> impl Iterator<Item = EntryIdx> + '_ {
        (0..self.frn.len() as EntryIdx).filter(|&i| !self.is_tombstone(i))
    }

    pub(crate) fn memory(&self) -> ComponentBytes {
        ComponentBytes::of_vec(&self.frn)
            + ComponentBytes::of_vec(&self.parent)
            + ComponentBytes::of_vec(&self.name_id)
            + ComponentBytes::of_vec(&self.flags)
            + ComponentBytes::of_vec(&self.size)
            + ComponentBytes::of_vec(&self.mtime)
            + ComponentBytes::of_vec(&self.next_link)
            + ComponentBytes::of_vec(&self.next_same)
            + ComponentBytes::of_vec(&self.prev_same)
            + ComponentBytes::of_vec(&self.first_child)
            + ComponentBytes::of_vec(&self.next_child)
            + ComponentBytes::of_vec(&self.prev_child)
            + ComponentBytes::of_vec(&self.ctime)
            + ComponentBytes::of_vec(&self.atime)
            + ComponentBytes::of_vec(&self.rtime)
            + ComponentBytes::of_vec(&self.attrib)
            + ComponentBytes::of_vec(&self.free)
    }

    /// Room for one more slot in every column, each grown as a settled
    /// buffer (see [`room_for`]).
    fn make_room(&mut self) {
        room_for(&mut self.frn, 1);
        room_for(&mut self.parent, 1);
        room_for(&mut self.name_id, 1);
        room_for(&mut self.flags, 1);
        room_for(&mut self.size, 1);
        room_for(&mut self.mtime, 1);
        room_for(&mut self.next_link, 1);
        room_for(&mut self.next_same, 1);
        room_for(&mut self.prev_same, 1);
        room_for(&mut self.first_child, 1);
        room_for(&mut self.next_child, 1);
        room_for(&mut self.prev_child, 1);
    }

    /// Returns Vec-doubling slack to the OS, keeping ~1.6% headroom so live
    /// churn does not regrow every column at once (see
    /// `NameStore::shrink_with_headroom`), and past it the columns grow by a
    /// sixteenth (see [`room_for`]). Called once post-bootstrap.
    pub(crate) fn shrink_with_headroom(&mut self) {
        self.settled = true;
        shrink_vec(&mut self.frn);
        shrink_vec(&mut self.parent);
        shrink_vec(&mut self.name_id);
        shrink_vec(&mut self.flags);
        shrink_vec(&mut self.size);
        shrink_vec(&mut self.mtime);
        shrink_vec(&mut self.next_link);
        shrink_vec(&mut self.next_same);
        shrink_vec(&mut self.prev_same);
        shrink_vec(&mut self.first_child);
        shrink_vec(&mut self.next_child);
        shrink_vec(&mut self.prev_child);
        shrink_vec(&mut self.ctime);
        shrink_vec(&mut self.atime);
        shrink_vec(&mut self.rtime);
        shrink_vec(&mut self.attrib);
        shrink_vec(&mut self.free);
    }
}

/// A grown [`FrnMap`] backing (see [`FrnMap::plan_room`]).
pub(crate) enum FrnRoom {
    Dense(Vec<EntryIdx>),
    /// The map's length when planned, and the grown map.
    Sparse(usize, FxHashMap<u64, EntryIdx>),
}

/// A column of `n` copies of `fill`, or an empty one holding no memory.
fn sized<T: Clone>(n: usize, fill: T) -> Vec<T> {
    if n == 0 { Vec::new() } else { vec![fill; n] }
}

/// `n` copies of `fill` with room for `room` (at least `n`).
fn filled<T: Clone>(n: usize, room: usize, fill: T) -> Vec<T> {
    if n == 0 {
        return Vec::new();
    }
    let mut v = Vec::with_capacity(room.max(n));
    v.resize(n, fill);
    v
}

/// One optional column's values, built or freed off the write lock (see
/// [`VolumeIndex::plan_columns`](super::VolumeIndex::plan_columns) and
/// [`VolumeIndex::switch_columns`](super::VolumeIndex::switch_columns)).
#[derive(Debug)]
pub enum ColumnValues {
    Date(Vec<i64>),
    Attrib(Vec<u16>),
}

impl ColumnValues {
    fn len(&self) -> usize {
        match self {
            Self::Date(v) => v.len(),
            Self::Attrib(v) => v.len(),
        }
    }

    /// Where the values are, to tell a swap from a copy.
    #[cfg(test)]
    pub(crate) fn ptr(&self) -> usize {
        match self {
            Self::Date(v) => v.as_ptr() as usize,
            Self::Attrib(v) => v.as_ptr() as usize,
        }
    }
}

/// Appends `v` to an optional column, which grows by a sixteenth once the
/// index has settled, as the other columns do (see [`room_for`]).
fn push_settled<T>(col: &mut Vec<T>, v: T, settled: bool) {
    if settled {
        room_for(col, 1);
    }
    col.push(v);
}

/// How many records past twice its length a dense [`FrnMap`] still grows to
/// before [`FrnMap::set`] switches it to the sparse backing.
const DENSE_GROWTH_SLACK: u64 = 1 << 16;

/// Maps a 48-bit MFT record number to its chain-head [`EntryIdx`].
///
/// Keyed by record number (not the full FRN) so slot reuse is detectable:
/// the caller re-checks the stored entry's full FRN and, on a sequence
/// mismatch, treats the slot as free. Bootstrap builds the `Sparse` variant
/// (record numbers arrive before their density is known);
/// [`FrnMap::densify_if_smaller`] swaps to `Dense` at publish when the record
/// space is compact, which on a real NTFS volume it essentially always is.
#[derive(Debug)]
pub enum FrnMap {
    /// `Vec` indexed by record number; [`NIL`] marks an empty slot.
    Dense(Vec<EntryIdx>),
    /// Fallback for sparse / arbitrary record-number spaces.
    Sparse(FxHashMap<u64, EntryIdx>),
}

impl FrnMap {
    /// A hash-backed map (the default; safe for any record-number space).
    pub fn sparse() -> Self {
        FrnMap::Sparse(FxHashMap::default())
    }

    /// A dense map pre-sized for record numbers in `0..capacity`. `capacity` is
    /// only a sizing hint: `set` grows the `Vec` for a larger record number, or
    /// goes sparse for a far one, and `get` bounds-checks.
    pub fn dense(capacity: usize) -> Self {
        FrnMap::Dense(vec![NIL; capacity])
    }

    #[inline]
    pub fn get(&self, record: u64) -> Option<EntryIdx> {
        match self {
            FrnMap::Dense(v) => v.get(record as usize).copied().filter(|&i| i != NIL),
            FrnMap::Sparse(m) => m.get(&record).copied(),
        }
    }

    /// Maps `record` to `idx`. A dense map switches to the sparse backing for
    /// a record number far past its end: a real MFT grows a little at a time,
    /// but a corrupt journal record can carry any 48-bit number, and growing
    /// the `Vec` to it would abort the daemon on a failed allocation.
    #[inline]
    pub fn set(&mut self, record: u64, idx: EntryIdx) {
        if let FrnMap::Dense(v) = self
            && record > v.len() as u64 * 2 + DENSE_GROWTH_SLACK
        {
            let records = v.iter().enumerate().filter(|&(_, &i)| i != NIL);
            *self = FrnMap::Sparse(records.map(|(r, &i)| (r as u64, i)).collect());
        }
        match self {
            FrnMap::Dense(v) => {
                let r = record as usize;
                if r >= v.len() {
                    // A dense map exists only once a volume is live, so it
                    // grows as a settled buffer: `resize` alone doubles.
                    room_for(v, r + 1 - v.len());
                    v.resize(r + 1, NIL);
                }
                v[r] = idx;
            }
            FrnMap::Sparse(m) => {
                m.insert(record, idx);
            }
        }
    }

    #[inline]
    pub fn remove(&mut self, record: u64) {
        match self {
            FrnMap::Dense(v) => {
                if let Some(slot) = v.get_mut(record as usize) {
                    *slot = NIL;
                }
            }
            FrnMap::Sparse(m) => {
                m.remove(&record);
            }
        }
    }

    /// Switches a sparse map to the dense backing when a `Vec` indexed by
    /// record number would cost less than the hash map's bucket array.
    ///
    /// MFT record numbers are dense by construction (record N sits at byte
    /// N x 1024 of the MFT, and NTFS reuses freed records before extending),
    /// so on a real volume the record space is barely larger than the live
    /// file count and the dense form wins by ~5x: 4 bytes per record versus
    /// ~17 per hash bucket at power-of-two capacity. The size check keeps a
    /// pathological space (sparse snapshots, non-NTFS IDs) on the hash map.
    ///
    /// Called once per volume when it goes live: bootstrap has seen every
    /// record by then, so `max key` is the true bound, and `set` still grows
    /// the Vec if the journal later mints a higher record number (or goes
    /// back to sparse if that number is far past the end).
    pub fn densify_if_smaller(&mut self) {
        let FrnMap::Sparse(m) = self else { return };
        let Some(&max) = m.keys().max() else { return };
        let per_bucket = (size_of::<(u64, EntryIdx)>() + 1) as u128;
        let buckets = ((m.capacity() as u128 * 8) / 7).next_power_of_two();
        let dense_bytes = (max as u128 + 1) * size_of::<EntryIdx>() as u128;
        if dense_bytes < buckets * per_bucket {
            let mut v = vec![NIL; max as usize + 1];
            for (&record, &idx) in m.iter() {
                v[record as usize] = idx;
            }
            *self = FrnMap::Dense(v);
        }
    }

    /// Returns a dense map's slack to the allocator. It grows by a sixteenth
    /// (see [`room_for`]), so an exact fit does not double on the next
    /// record.
    pub(crate) fn shrink_to_fit(&mut self) {
        if let FrnMap::Dense(v) = self {
            shrink_to_room(v, v.len());
        }
    }

    /// A grown copy of the map with room for `records` more records and for
    /// record numbers up to `max_record`, built off the write lock; `None`
    /// when it has the room, or when `max_record` is so far past a dense
    /// map's end that [`Self::set`] will switch it to the sparse backing.
    pub(crate) fn plan_room(&self, records: usize, max_record: u64) -> Option<FrnRoom> {
        match self {
            FrnMap::Dense(v) => {
                if max_record > v.len() as u64 * 2 + DENSE_GROWTH_SLACK {
                    return None;
                }
                let more = (max_record as usize + 1).saturating_sub(v.len());
                grown(v, more).map(FrnRoom::Dense)
            }
            FrnMap::Sparse(m) => (m.capacity() - m.len() < records).then(|| {
                let mut fresh = FxHashMap::with_capacity_and_hasher(
                    (m.capacity() * 2).max(m.len() + records),
                    Default::default(),
                );
                fresh.extend(m.iter().map(|(&k, &v)| (k, v)));
                FrnRoom::Sparse(m.len(), fresh)
            }),
        }
    }

    /// Installs what [`Self::plan_room`] built, leaving the old backing in
    /// `room` to be freed off the lock.
    pub(crate) fn install_room(&mut self, room: &mut FrnRoom) {
        match (self, room) {
            (FrnMap::Dense(v), FrnRoom::Dense(fresh)) if fresh.len() == v.len() => {
                core::mem::swap(v, fresh);
            }
            (FrnMap::Sparse(m), FrnRoom::Sparse(len, fresh)) if *len == m.len() => {
                core::mem::swap(m, fresh);
            }
            _ => {}
        }
    }

    /// A short label for diagnostics ("dense" / "sparse").
    pub fn kind(&self) -> &'static str {
        match self {
            FrnMap::Dense(_) => "dense",
            FrnMap::Sparse(_) => "sparse",
        }
    }

    pub(crate) fn memory(&self) -> ComponentBytes {
        match self {
            FrnMap::Dense(v) => ComponentBytes::of_vec(v),
            FrnMap::Sparse(m) => {
                // hashbrown allocates power-of-two bucket arrays at 7/8 max
                // load; estimate from the usable capacity it reports. Each
                // bucket holds a (u64, u32) pair (padded to 16) + 1 control
                // byte. An estimate, but within ~2x of truth is enough to
                // rank this map against the other components.
                let buckets = ((m.capacity() as u64 * 8) / 7).next_power_of_two();
                let per_bucket = (size_of::<(u64, EntryIdx)>() + 1) as u64;
                let used = m.len() as u64 * per_bucket;
                ComponentBytes {
                    used,
                    allocated: buckets * per_bucket,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{GROW_MIN, room_for, shrink_to_room};

    /// A full buffer grows by a sixteenth of its length, or by `GROW_MIN` when
    /// that is more, and one with room left does not grow.
    #[test]
    fn a_settled_buffer_grows_by_a_sixteenth() {
        let mut big: Vec<u32> = vec![0; 64_000];
        room_for(&mut big, 1);
        assert_eq!(big.capacity(), 64_000 + 4_000);

        let mut small: Vec<u32> = vec![0; 10];
        room_for(&mut small, 1);
        assert_eq!(small.capacity(), 10 + GROW_MIN);

        let mut roomy: Vec<u32> = Vec::with_capacity(100);
        roomy.push(1);
        room_for(&mut roomy, 1);
        assert_eq!(roomy.capacity(), 100);
    }

    /// A trimmed buffer is a new allocation of exactly the room asked for,
    /// holding the same items. It must move: shrunk in place, mimalloc kept
    /// the whole old block committed.
    #[test]
    fn a_trimmed_buffer_holds_only_its_room() {
        let mut v: Vec<u32> = Vec::with_capacity(1 << 20);
        v.extend(0..1000);
        let old = v.as_ptr();
        shrink_to_room(&mut v, 1100);
        assert_ne!(v.as_ptr(), old, "trimmed in place");
        assert_eq!(v.capacity(), 1100);
        assert!(v.iter().copied().eq(0..1000));
    }

    /// A settled store grows its per-name tables and both arenas by a
    /// sixteenth past the publish headroom, and so does a store compacted
    /// after it settled. The names differ from their folded form, so the
    /// raw arena is written too.
    #[test]
    fn a_settled_store_grows_by_a_sixteenth() {
        let mut names = super::NameStore::default();
        let ids: Vec<_> = (0..20_000)
            .map(|i| names.intern(format!("F{i}.TXT").as_bytes()))
            .collect();
        names.shrink_with_headroom();
        for i in 0..2_000 {
            names.intern(format!("New{i}.TXT").as_bytes());
        }
        let check = |names: &super::NameStore, stage: &str| {
            let tables = [
                ("pairs", names.pairs.len(), names.pairs.capacity()),
                ("refcount", names.refcount.len(), names.refcount.capacity()),
                ("head", names.head.len(), names.head.capacity()),
                ("rank_of", names.rank_of.len(), names.rank_of.capacity()),
                ("raw", names.raw.len(), names.raw.capacity()),
                ("folded", names.folded.len(), names.folded.capacity()),
            ];
            for (what, len, cap) in tables {
                assert!(cap * 10 <= len * 11, "{stage} {what}: len {len} cap {cap}");
            }
        };
        check(&names, "grown");

        for &id in &ids[..12_000] {
            names.release(id);
        }
        let mut compacted = names.plan_compact();
        names.install_compacted(&mut compacted);
        check(&names, "compacted");
        for i in 0..2_000 {
            names.intern(format!("Late{i}.TXT").as_bytes());
        }
        check(&names, "compacted and grown");
    }
}
