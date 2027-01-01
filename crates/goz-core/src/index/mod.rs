//! The in-memory volume index: entry storage, the FRN map, USN apply rules,
//! path reconstruction, and hard-link reconciliation.
//!
//! `store` holds the mechanical primitives (name arena, struct-of-arrays entry
//! table, FRN map) and is crate-private, since reaching them directly bypasses
//! every invariant the policy layer maintains; [`volume`] holds that policy
//! ([`VolumeIndex`]). See `volume` for the invariants (O(1) directory rename,
//! idempotent apply, orphan placeholders, slot-reuse safety).

// `pub(crate)`, not `pub`: the doc above designates `volume` as the policy layer
// over these primitives, and `NameArena::kill` / `EntryTable::set_parent` reach
// past every invariant it maintains. Not `mod`, which query::engine's tests
// (not a descendant of `index`) would fail to reach. The `pub use` below keeps
// the three types that are genuinely part of the index's vocabulary public.
pub mod columns;
pub mod saved;
pub(crate) mod store;
pub mod volume;

pub use columns::{Column, Columns};
pub(crate) use store::NameId;
pub use store::{ColumnValues, ComponentBytes, EntryFlags, FrnMap, NameRef};
pub use volume::{
    Anomaly, ApplyOutcome, ColumnSwitch, CompactPlan, EntryView, FolderSizePlan, IndexMemory,
    IndexStats, LinkTarget, ListedEntry, ListingOutcome, NTFS_ROOT_FRN, NameMergePlan, PathStatus,
    Resolved, Room, RoomPlan, StatInfo, VolumeIndex, WALK_ROOT_FRN, WtfName,
};

#[cfg(test)]
mod tests;
