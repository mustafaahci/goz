//! Changes that come from reading folders, for a volume without a journal.
//!
//! A FAT or exFAT file has no reference number, so its id is one the caller
//! mints, and what identifies it between two reads is its folder and name.
//! These entries have one link each, and their parents are always indexed
//! before them: none of this leaves anything under lost+found.

use super::{ListedEntry, ListingOutcome, Resolved, VolumeIndex};
use crate::fold::{fold, same_ignoring_case};
use crate::index::columns::{self, ATTRIB_UNKNOWN, Column};
use crate::index::store::{EntryFlags, NameId};
use crate::types::{EntryIdx, Frn};
use crate::usn::record::FILE_ATTRIBUTE_DIRECTORY;
use rustc_hash::{FxHashMap, FxHashSet};

impl VolumeIndex {
    /// The root folder's id.
    pub fn root_frn(&self) -> Frn {
        self.entries.frn(self.root)
    }

    /// The folder entry of `frn`.
    fn folder(&self, frn: Frn) -> Option<EntryIdx> {
        self.head_of(frn)
            .filter(|&idx| self.entries.flags(idx).contains(EntryFlags::DIR))
    }

    /// Whether `frn` is an indexed folder.
    pub fn is_folder(&self, frn: Frn) -> bool {
        self.folder(frn).is_some()
    }

    /// Every folder, the root first and each before the ones in it.
    pub fn folders(&self) -> impl Iterator<Item = Frn> + '_ {
        self.folder_entries().map(|idx| self.entries.frn(idx))
    }

    fn folder_entries(&self) -> impl Iterator<Item = EntryIdx> + '_ {
        core::iter::once(self.root)
            .chain(self.subtree_entries(self.root))
            .filter(|&idx| self.entries.flags(idx).contains(EntryFlags::DIR))
    }

    /// [`Self::folders`], each with the newest date of a file or folder in it.
    pub(crate) fn folders_dated(&self) -> impl Iterator<Item = (Frn, Option<i64>)> + '_ {
        self.folder_entries().map(|idx| {
            let newest = self.children(idx).filter_map(|c| self.entry(c).mtime());
            (self.entries.frn(idx), newest.max())
        })
    }

    /// The id of the folder `frn` is in, `None` for the root.
    pub fn parent_frn(&self, frn: Frn) -> Option<Frn> {
        let idx = self.head_of(frn).filter(|&idx| idx != self.root)?;
        Some(self.entries.frn(self.entries.parent(idx)))
    }

    /// The entry of `parent` named `name`: a folder in any case, or a file by
    /// its exact bytes. A file whose case differs is not looked for, since
    /// that would read the whole folder for every new name; listing the folder
    /// settles it.
    pub fn child_named(&self, parent: Frn, name: &[u8]) -> Option<Frn> {
        let parent = self.folder(parent)?;
        self.child_folder(parent, name)
            .or_else(|| self.child_exact(parent, self.names.find(name)?))
            .map(|idx| self.entries.frn(idx))
    }

    /// The folder in `parent` named `name`, else one whose name differs only in
    /// case. The scope index ignores accents and how they are spelled, and a
    /// filesystem does not, so its candidates are compared again.
    fn child_folder(&self, parent: EntryIdx, name: &[u8]) -> Option<EntryIdx> {
        let folded = fold(name);
        let named = |idx: EntryIdx| self.names.raw_bytes(self.entries.name_id(idx));
        let mut other_case = None;
        for idx in self.child_dirs(parent, &folded) {
            if named(idx) == name {
                return Some(idx);
            }
            if same_ignoring_case(named(idx), name) {
                other_case = Some(idx);
            }
        }
        other_case
    }

    /// The entry of `parent` with the name `id`. Goes through the entries of
    /// that name and those of the folder side by side, since either can be
    /// very many (`index.js` on a volume, a folder of photos), and ends with
    /// the shorter.
    fn child_exact(&self, parent: EntryIdx, id: NameId) -> Option<EntryIdx> {
        self.name_chain(id)
            .zip(self.children(parent))
            .find_map(|(named, child)| {
                if self.entries.parent(named) == parent {
                    Some(named)
                } else {
                    (self.entries.name_id(child) == id).then_some(child)
                }
            })
    }

    /// The folder at `path`, components separated by `\`, or how far the
    /// index goes towards it. The empty path is the root.
    pub fn resolve_folder<'a>(&self, path: &'a [u8]) -> Resolved<'a> {
        let mut at = self.root;
        for name in path.split(|&b| b == b'\\').filter(|c| !c.is_empty()) {
            match self.child_folder(at, name) {
                Some(next) => at = next,
                None => {
                    let nearest = self.entries.frn(at);
                    return Resolved::Missing { nearest, name };
                }
            }
        }
        Resolved::Found(self.entries.frn(at))
    }

    /// Removes an entry with everything below it, the deepest first. The root
    /// stays.
    pub fn remove_subtree(&mut self, frn: Frn) -> bool {
        let Some(top) = self.head_of(frn).filter(|&idx| idx != self.root) else {
            return false;
        };
        self.epoch += 1;
        self.generation += 1;
        let below: Vec<EntryIdx> = self.subtree_entries(top).collect();
        // The walk gives a folder before what it holds.
        for idx in below.into_iter().rev().chain([top]) {
            self.delete_frn(self.entries.frn(idx));
        }
        true
    }

    /// Renames or moves an entry, which keeps its id and what it holds.
    /// `false`, changing nothing, when it or the new folder is not indexed or
    /// the new folder is inside it.
    pub fn move_entry(&mut self, frn: Frn, parent: Frn, name: &[u8], name_lossy: bool) -> bool {
        let (Some(idx), Some(to)) = (self.head_of(frn), self.folder(parent)) else {
            return false;
        };
        if idx == self.root || self.is_at_or_below(to, idx) {
            return false;
        }
        self.epoch += 1;
        self.generation += 1;
        let is_dir = self.entries.flags(idx).contains(EntryFlags::DIR);
        self.rewrite_entry(idx, to, name, name_lossy, is_dir);
        true
    }

    /// Makes what `folder` holds equal `listed`, all it holds as just read.
    ///
    /// A name in both keeps its id and takes the new size and dates, unless a
    /// file became a folder or the reverse. A new name gets an id from `mint`;
    /// a name no longer listed goes with all below it. `now_ft` is the date
    /// recently changed of what is new or differs, 0 for none. `None` when
    /// `folder` is not an indexed folder. The generation moves only when
    /// something changed.
    pub fn reconcile_listing(
        &mut self,
        folder: Frn,
        listed: &[ListedEntry],
        now_ft: i64,
        mint: &mut dyn FnMut() -> Frn,
    ) -> Option<ListingOutcome> {
        let parent = self.folder(folder)?;
        self.epoch += 1;
        let mut out = ListingOutcome::default();
        let mut before: FxHashMap<NameId, EntryIdx> = self
            .children(parent)
            .map(|idx| (self.entries.name_id(idx), idx))
            .collect();
        let mut fresh: Vec<&ListedEntry> = Vec::new();
        // Only a damaged folder lists a name twice; the first one stands.
        let mut seen: FxHashSet<&[u8]> = FxHashSet::default();
        for e in listed.iter().filter(|e| seen.insert(&e.name)) {
            let known = self.names.find(&e.name).and_then(|id| before.remove(&id));
            match known {
                Some(idx) if self.entries.flags(idx).contains(EntryFlags::DIR) == e.is_dir() => {
                    if self.restat(idx, e, now_ft) {
                        out.changed += 1;
                    }
                }
                Some(idx) => {
                    self.remove_subtree(self.entries.frn(idx));
                    out.removed += 1;
                    fresh.push(e);
                }
                None => fresh.push(e),
            }
        }
        for idx in before.into_values() {
            self.remove_subtree(self.entries.frn(idx));
            out.removed += 1;
        }
        // After the removals, so the new entries reuse the slots.
        for e in fresh {
            let frn = mint();
            self.upsert_link(frn, folder, &e.name, e.name_lossy, e.is_dir());
            if let Some(idx) = self.head_of(frn) {
                self.write_stat(idx, e, now_ft);
            }
            if e.is_dir() {
                out.new_folders.push(frn);
            }
            out.added += 1;
        }
        if out.added + out.removed + out.changed > 0 {
            self.generation += 1;
        }
        out.wants_compact = self.names.should_compact() || self.folder_sizes_want_resum();
        out.wants_merge = self.names.wants_merge();
        Some(out)
    }

    /// Writes what `e` says of entry `idx` where the index holds something
    /// else, and returns whether the entry changed. A column just switched on
    /// takes its value without that, and so does a new date accessed, which is
    /// no change of the file.
    fn restat(&mut self, idx: EntryIdx, e: &ListedEntry, now_ft: i64) -> bool {
        let view = self.entry(idx);
        let cols = self.columns();
        let differs = |c: Column, ft: i64| {
            let (old, new) = (self.entries.date(c, idx), columns::date_of(ft));
            (
                cols.contains(c) && old != new,
                columns::known(old).is_some(),
            )
        };
        let (created, created_known) = differs(Column::DateCreated, e.stat.ctime);
        let (accessed, _) = differs(Column::DateAccessed, e.stat.atime);
        let attrib = self.entries.packed_attrib(idx);
        let attribs =
            cols.contains(Column::Attributes) && attrib != columns::packed_of(e.stat.attributes);
        let changed = !e.is_dir() && view.size() != Some(e.stat.size)
            || view.mtime() != Some(e.stat.mtime)
            || created && created_known
            || attribs && attrib != ATTRIB_UNKNOWN;
        if changed {
            self.write_stat(idx, e, now_ft);
        } else if created || accessed || attribs {
            self.set_stat_info(self.entries.frn(idx), &e.stat);
            self.dirty += 1;
        }
        changed
    }

    fn write_stat(&mut self, idx: EntryIdx, e: &ListedEntry, now_ft: i64) {
        self.set_stat_info(self.entries.frn(idx), &e.stat);
        if self.columns().contains(Column::RecentChange) {
            let date = columns::date_of(now_ft);
            self.entries.set_date(Column::RecentChange, idx, date);
        }
        self.dirty += 1;
    }
}

impl ListedEntry {
    /// Whether it is a folder.
    pub fn is_dir(&self) -> bool {
        self.stat.attributes & FILE_ATTRIBUTE_DIRECTORY != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{FrnMap, StatInfo, WALK_ROOT_FRN};

    fn listed(name: &str, dir: bool, size: u64) -> ListedEntry {
        ListedEntry {
            name: name.as_bytes().to_vec(),
            name_lossy: false,
            stat: StatInfo {
                size,
                mtime: 1,
                attributes: if dir { FILE_ATTRIBUTE_DIRECTORY } else { 0x20 },
                ..StatInfo::default()
            },
        }
    }

    #[test]
    fn a_listing_replaces_only_what_differs() {
        let mut ix = VolumeIndex::new(WALK_ROOT_FRN, FrnMap::sparse());
        let mut last = WALK_ROOT_FRN.0;
        let mut read = |ix: &mut VolumeIndex, entries: &[ListedEntry]| {
            let mut mint = || {
                last += 1;
                Frn(last)
            };
            let before = ix.generation();
            let out = ix.reconcile_listing(WALK_ROOT_FRN, entries, 5, &mut mint);
            let out = out.unwrap();
            let counts = (out.added, out.removed, out.changed);
            assert_eq!(ix.generation() != before, counts != (0, 0, 0));
            counts
        };
        let id = |ix: &VolumeIndex, name: &str| ix.child_named(WALK_ROOT_FRN, name.as_bytes());

        let mut now = vec![listed("a", false, 1), listed("b", false, 2)];
        assert_eq!(read(&mut ix, &now), (2, 0, 0));
        assert_eq!(read(&mut ix, &now), (0, 0, 0));
        let (a, b) = (id(&ix, "a"), id(&ix, "b"));

        // A new size keeps the id; a file that became a folder does not.
        now[0] = listed("a", false, 9);
        now[1] = listed("b", true, 0);
        assert_eq!(read(&mut ix, &now), (1, 1, 1));
        assert_eq!(id(&ix, "a"), a);
        assert_ne!(id(&ix, "b"), b);

        // A name listed twice counts once.
        now.push(listed("a", false, 7));
        now.push(listed("c", false, 3));
        now.push(listed("c", false, 4));
        assert_eq!(read(&mut ix, &now), (1, 0, 0));
        assert_eq!(read(&mut ix, &[]), (0, 3, 0));
        assert_eq!(id(&ix, "a"), None);
    }

    /// Reading a folder again fills a column switched on since, and that is
    /// not a change of what it holds; a new attribute is.
    #[test]
    fn a_listing_fills_a_new_column_without_a_change() {
        let mut ix = VolumeIndex::new(WALK_ROOT_FRN, FrnMap::sparse());
        let mut e = listed("a", false, 1);
        (e.stat.ctime, e.stat.atime) = (7, 8);
        let read = |ix: &mut VolumeIndex, e: &ListedEntry, now: i64| {
            let e = std::slice::from_ref(e);
            let out = ix.reconcile_listing(WALK_ROOT_FRN, e, now, &mut || Frn(2));
            out.unwrap().changed
        };
        read(&mut ix, &e, 0);
        for c in Column::ALL {
            ix.set_column(c, true);
        }
        let idx = ix.head_of(Frn(2)).unwrap();
        assert_eq!(read(&mut ix, &e, 50), 0);
        let v = ix.entry(idx);
        assert_eq!((v.ctime(), v.atime(), v.rtime()), (Some(7), Some(8), None));
        assert!(v.attrib().is_some());
        e.stat.atime = 9;
        assert_eq!(read(&mut ix, &e, 60), 0);
        assert_eq!(ix.entry(idx).atime(), Some(9));
        e.stat.attributes |= 2;
        assert_eq!(read(&mut ix, &e, 70), 1);
        assert_eq!(ix.entry(idx).rtime(), Some(70));
    }

    /// Found whether the name is common on the volume or the folder is large,
    /// and only in the folder asked for.
    #[test]
    fn a_child_is_found_by_its_name_and_folder() {
        let mut ix = VolumeIndex::new(WALK_ROOT_FRN, FrnMap::sparse());
        let mut last = WALK_ROOT_FRN.0;
        let mut mint = || {
            last += 1;
            Frn(last)
        };
        let dirs: Vec<_> = (0..20).map(|i| listed(&format!("d{i}"), true, 0)).collect();
        ix.reconcile_listing(WALK_ROOT_FRN, &dirs, 0, &mut mint);
        let mut files = vec![listed("index.js", false, 1)];
        for i in 0..19 {
            let other_case = format!("D{i}");
            let dir = ix.resolve_folder(other_case.as_bytes());
            let Resolved::Found(dir) = dir else {
                panic!("d{i} is not found in another case")
            };
            files.push(listed(&format!("only {i}"), false, 1));
            ix.reconcile_listing(dir, &files, 0, &mut mint);
        }
        for i in 0..20 {
            let dir = ix.child_named(WALK_ROOT_FRN, format!("d{i}").as_bytes());
            let has = |name: &str| ix.child_named(dir.unwrap(), name.as_bytes());
            let found = has("index.js");
            assert_eq!(found.is_some(), i < 19);
            assert!(found.is_none_or(|f| ix.parent_frn(f) == dir));
            assert_eq!(has("only 7").is_some(), (7..19).contains(&i));
            assert_eq!(has("INDEX.js"), None);
        }
    }
}
