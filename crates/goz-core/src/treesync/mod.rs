//! Keeps an index equal to a volume that has no journal, from change
//! notifications and folder listings.
//!
//! A notification says which name changed; what is there now only a listing
//! says. So [`TreeSync`] applies at once what a change makes certain (a name
//! is gone, an entry was renamed), marks the folder to be read again, and
//! takes a listing as the truth. The first build is the same thing with the
//! root to be read: every folder a listing adds is read in turn.
//!
//! The caller owns the I/O and calls, in a loop:
//!
//! 1. [`TreeSync::on_changes`] for the buffers the watch gives;
//! 2. [`TreeSync::next_job`], and reads the folder it names;
//! 3. `on_changes` again, for at least every change recorded before that read
//!    ended;
//! 4. [`TreeSync::apply`] with what it read.
//!
//! Step 3 is what makes this correct. A folder is read by its path, and
//! between steps 2 and 4 the path can come to name another folder: the
//! folder is renamed and a new one takes its name. Its listing under the old
//! folder's id would be wrong for good, since nothing changes there again to
//! correct it. The rename's notification is readable once the rename is done,
//! so step 3 sees it and the listing is dropped. It also means a listing never
//! runs ahead of the changes: every one that came before it has been applied.
//!
//! Several folders may be read at once, each job its own steps 2 to 4, and
//! applied in any order. One folder is never read twice at a time: the older
//! listing could be applied last, and nothing would correct it.
//!
//! The watch must be open before the root is first read. Then a change to a
//! folder after its last listing always marks it again, so when no folder is
//! waiting the index equals the volume. A lost notification breaks that until
//! every folder has been read again, which [`TreeSync::resync`] sets off.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};

use crate::fold::same_ignoring_case;
use crate::index::volume::walked_frn;
use crate::index::{ListedEntry, ListingOutcome, Resolved, VolumeIndex, WALK_ROOT_FRN};
use crate::notify::{Action, Change};
use crate::types::Frn;
use crate::wtf8;

/// When a changed folder is read again, in milliseconds.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// After this long without another change in it.
    pub quiet: u64,
    /// At the latest this long after the first change, however busy it is.
    pub max_delay: u64,
    /// At the latest this long after a listing that failed. The first tries
    /// come sooner, each waiting as long as the folder already has.
    pub retry: u64,
}

/// A folder to read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    /// Tells it from the others being read.
    pub id: u64,
    /// Its path from the volume's root, WTF-8; empty for the root.
    pub path: Vec<u8>,
    /// It is read because every folder is, not for a change in it.
    pub of_all: bool,
}

/// What reading a folder gave.
#[derive(Clone, Debug)]
pub enum Listing {
    Entries(Vec<ListedEntry>),
    /// Nothing is at the path, or it is no folder.
    Gone,
    /// It could not be read. It is tried again, and the volume is not in sync
    /// until it is read.
    Failed,
}

/// Which folders of a volume are indexed.
///
/// A folder above a chosen one is indexed too, as the way to it, with nothing
/// else it holds.
#[derive(Clone, Debug, Default)]
pub struct Only(Vec<Vec<u8>>);

/// Where a path is, as [`Only`] sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    /// A chosen folder, or below one.
    Inside,
    OnTheWay,
    Outside,
}

impl Only {
    /// `folders` as paths from the volume's root; none for all of it.
    pub fn new(folders: &[String]) -> Self {
        Self(folders.iter().map(|f| f.as_bytes().to_vec()).collect())
    }

    fn part(&self, path: &[u8]) -> Part {
        if self.0.is_empty() || self.0.iter().any(|top| is_at_or_below(path, top)) {
            Part::Inside
        } else if path.is_empty() || self.0.iter().any(|top| is_at_or_below(top, path)) {
            Part::OnTheWay
        } else {
            Part::Outside
        }
    }

    /// Leaves of what the folder at `path` holds the part that is indexed.
    fn retain(&self, path: &[u8], entries: &mut Vec<ListedEntry>) {
        if self.part(path) == Part::Inside {
            return;
        }
        let mut child = path.to_vec();
        entries.retain(|e| {
            child.truncate(path.len());
            if !path.is_empty() {
                child.push(b'\\');
            }
            child.extend_from_slice(&e.name);
            e.is_dir() && self.part(&child) != Part::Outside
        });
    }
}

/// How many changed folders are read before one of the read of every folder:
/// a disk written to without end must not keep that from ending.
const CHANGED_IN_A_ROW: u32 = 8;

/// A folder being read.
struct Reading {
    job: u64,
    folder: Frn,
    path: Vec<u8>,
    /// When it was first due, which a retry keeps.
    since: u64,
    /// It was added by a listing and has not been read before.
    fresh: bool,
    /// Its path may name another folder by now.
    stale: bool,
}

/// Folders waiting for their changes to settle.
#[derive(Default)]
struct Waiting {
    /// When each first changed, and when it is due.
    of: HashMap<Frn, (u64, u64)>,
    by_due: BTreeSet<(u64, Frn)>,
    by_since: BTreeSet<(u64, Frn)>,
}

impl Waiting {
    fn insert(&mut self, folder: Frn, since: u64, due: u64) {
        self.remove(folder);
        self.of.insert(folder, (since, due));
        self.by_due.insert((due, folder));
        self.by_since.insert((since, folder));
    }

    fn remove(&mut self, folder: Frn) -> Option<u64> {
        let (since, due) = self.of.remove(&folder)?;
        self.by_due.remove(&(due, folder));
        self.by_since.remove(&(since, folder));
        Some(since)
    }

    /// Forgets the folders no longer indexed, which else would count as
    /// waiting until they were due.
    fn forget_removed(&mut self, index: &VolumeIndex) {
        let gone: Vec<Frn> = self
            .of
            .keys()
            .copied()
            .filter(|&f| !index.is_folder(f))
            .collect();
        for folder in gone {
            self.remove(folder);
        }
    }

    fn since(&self, folder: Frn) -> Option<u64> {
        self.of.get(&folder).map(|&(since, _)| since)
    }
}

/// See the [module documentation](self).
pub struct TreeSync {
    timing: Timing,
    only: Only,
    /// The high 16 bits of every id minted, so an id of one build is never
    /// one of the build before it.
    build: u16,
    next_id: u64,
    waiting: Waiting,
    /// Folders added and not read yet, the oldest first. The last is read
    /// next, so a tree is walked down before across and the list stays short.
    fresh: Vec<(Frn, u64)>,
    /// How many were ever in `fresh` since the read of every folder began.
    found: usize,
    /// How many changed folders were read since the last of `fresh`.
    changed_in_a_row: u32,
    paused: bool,
    reading: Vec<Reading>,
    next_job: u64,
    /// The old name of a rename whose new name is in the next buffer.
    renamed_old: Option<(Vec<u8>, u64)>,
    failed_in_a_row: u32,
    /// Folders that could not be read when last tried.
    unread: HashSet<Frn>,
    short_names: Vec<Vec<u8>>,
}

impl TreeSync {
    /// Starts a build: the root is the first folder to read. The index it is
    /// used with must be new, with [`WALK_ROOT_FRN`] as its root.
    pub fn new(build: u16, timing: Timing, now: u64) -> Self {
        Self {
            timing,
            only: Only::default(),
            build,
            next_id: WALK_ROOT_FRN.0 + 1,
            waiting: Waiting::default(),
            fresh: vec![(WALK_ROOT_FRN, now)],
            found: 1,
            changed_in_a_row: 0,
            paused: false,
            reading: Vec::new(),
            next_job: 0,
            renamed_old: None,
            failed_in_a_row: 0,
            unread: HashSet::new(),
            short_names: Vec::new(),
        }
    }

    /// Goes on with an index an earlier `TreeSync` kept, whose next id was
    /// `next_id`: every folder is read again into it.
    pub fn resume(index: &VolumeIndex, build: u16, next_id: u64, timing: Timing, now: u64) -> Self {
        let mut sync = Self {
            next_id,
            ..Self::new(build, timing, now)
        };
        sync.resync(index, now);
        sync
    }

    /// Indexes only these folders. An index gone on with holds no others.
    #[must_use]
    pub fn only(mut self, folders: Only) -> Self {
        self.only = folders;
        self
    }

    /// The next id's low 48 bits, for [`Self::resume`]. The index takes these
    /// for an NTFS record number: a new entry with the ones of another
    /// replaces it, whatever the build in the high bits.
    pub fn next_id(&self) -> u64 {
        self.next_id
    }

    /// Has every folder read again: after changes were lost, when any folder
    /// may differ, or to fill a column just switched on. The index stays in
    /// use and is right again once nothing waits. The listings under way are
    /// given up.
    pub fn resync(&mut self, index: &VolumeIndex, now: u64) {
        self.waiting = Waiting::default();
        self.reading.clear();
        self.renamed_old = None;
        self.unread.clear();
        // The root first. Then those with the newest file, as changes come
        // where changes were; else from the root down. Any order is right: a
        // folder read before the one above it is read by the path it had, and
        // the one above then settles whether it is still that folder.
        let mut folders: Vec<_> = index.folders_dated().collect();
        if let Some((_, rest)) = folders.split_first_mut() {
            rest.sort_by_key(|&(_, newest)| Reverse(newest));
        }
        self.fresh = folders.iter().rev().map(|&(f, _)| (f, now)).collect();
        self.found = self.fresh.len();
    }

    /// Takes one buffer of changes, in order.
    pub fn on_changes(&mut self, index: &mut VolumeIndex, changes: &[Change], now: u64) {
        let before = index.len();
        for change in changes {
            if change.action == Action::RenamedNew
                && let Some((old, _)) = self.renamed_old.take()
            {
                self.renamed(index, &old, &change.path, now);
                continue;
            }
            self.settle_rename(index, now);
            match change.action {
                Action::Modified => {
                    if self.is_indexed(&change.path) {
                        let (dir, _) = split(&change.path);
                        self.mark_path(index, dir, &change.path, now);
                    }
                }
                Action::RenamedOld => {
                    self.renamed_old = Some((change.path.clone(), now));
                }
                Action::Added | Action::Removed | Action::RenamedNew => {
                    self.replaced(index, &change.path, now);
                }
            }
        }
        // Changes add nothing, so fewer entries is the sign of a removal.
        if index.len() < before {
            self.forget_removed(index);
        }
    }

    fn forget_removed(&mut self, index: &VolumeIndex) {
        self.waiting.forget_removed(index);
        self.unread.retain(|&f| index.is_folder(f));
    }

    /// Whether a rename's new name is still to come. It follows at once, and
    /// taken without it the rename is a removal: the folder's files are gone
    /// until it has been walked again.
    pub fn awaits_new_name(&self) -> bool {
        self.renamed_old.is_some()
    }

    /// Stops the read of every folder, or has it go on. Changed folders are
    /// read meanwhile as ever.
    pub fn pause(&mut self, on: bool) {
        self.paused = on;
    }

    /// The next folder to read, `None` while none is due that is not being
    /// read already. Every job ends with [`Self::apply`] or [`Self::give_up`].
    pub fn next_job(&mut self, index: &mut VolumeIndex, now: u64) -> Option<Job> {
        self.settle_rename(index, now);
        loop {
            let being_read = |f: Frn| self.reading.iter().any(|r| r.folder == f);
            // Changed folders first: they are few, and a long walk of new
            // ones must not hold them up.
            let turn =
                self.changed_in_a_row < CHANGED_IN_A_ROW || self.fresh.is_empty() || self.paused;
            let mut due = self.waiting.by_due.iter();
            let due = due
                .by_ref()
                .take_while(|(due, _)| turn && *due <= now)
                .find(|(_, f)| !being_read(*f));
            let (folder, since, fresh) = if let Some(&(_, folder)) = due {
                let since = self.waiting.remove(folder).unwrap_or(now);
                self.changed_in_a_row += 1;
                (folder, since, false)
            } else if self.paused {
                return None;
            } else {
                let at = self.fresh.iter().rposition(|&(f, _)| !being_read(f))?;
                let (folder, since) = self.fresh.remove(at);
                self.changed_in_a_row = 0;
                (folder, since, true)
            };
            let Some(idx) = index.head_of(folder) else {
                continue; // removed since
            };
            let mut path = Vec::new();
            index.path_of(idx, &mut path);
            let job = self.next_job;
            self.next_job += 1;
            self.reading.push(Reading {
                job,
                folder,
                path: path.clone(),
                since,
                fresh,
                stale: false,
            });
            return Some(Job {
                id: job,
                path,
                of_all: fresh,
            });
        }
    }

    /// Has the folder of a job that was not read to the end wait again.
    pub fn give_up(&mut self, job: u64, now: u64) {
        if let Some(reading) = self.take_reading(job) {
            self.again(&reading, now);
        }
    }

    /// `None` for a job given up by [`Self::resync`].
    fn take_reading(&mut self, job: u64) -> Option<Reading> {
        let at = self.reading.iter().position(|r| r.job == job)?;
        Some(self.reading.swap_remove(at))
    }

    /// Applies what the folder of `job` was found to hold. Every change
    /// recorded before the read ended must have been given to
    /// [`Self::on_changes`].
    pub fn apply(
        &mut self,
        index: &mut VolumeIndex,
        job: u64,
        listing: Listing,
        now_ft: i64,
        now: u64,
    ) -> ListingOutcome {
        self.settle_rename(index, now);
        let Some(reading) = self.take_reading(job) else {
            return ListingOutcome::default();
        };
        if !index.is_folder(reading.folder) {
            return ListingOutcome::default();
        }
        if reading.stale {
            self.again(&reading, now);
            return ListingOutcome::default();
        }
        match (listing, index.parent_frn(reading.folder)) {
            (Listing::Entries(mut entries), _) => {
                self.only.retain(&reading.path, &mut entries);
                self.failed_in_a_row = 0;
                self.unread.remove(&reading.folder);
                let (build, next_id) = (self.build, &mut self.next_id);
                let mut mint = || {
                    let id = *next_id;
                    *next_id += 1;
                    walked_frn(build, id)
                };
                let out = index
                    .reconcile_listing(reading.folder, &entries, now_ft, &mut mint)
                    .unwrap_or_default();
                self.found += out.new_folders.len();
                self.fresh
                    .extend(out.new_folders.iter().rev().map(|&f| (f, now)));
                if out.removed > 0 {
                    self.forget_removed(index);
                }
                out
            }
            // Its parent's listing settles whether it is gone. Until then it
            // counts as unread.
            (Listing::Gone, Some(parent)) => {
                self.mark(parent, now);
                self.retry(&reading, now);
                ListingOutcome::default()
            }
            (Listing::Failed, _) | (Listing::Gone, None) => {
                self.failed_in_a_row += 1;
                self.unread.insert(reading.folder);
                self.retry(&reading, now);
                ListingOutcome::default()
            }
        }
    }

    /// Whether every folder added has been read or tried once: the build is
    /// done, though changes made meanwhile may still wait.
    pub fn is_built(&self) -> bool {
        self.fresh.is_empty() && !self.reading.iter().any(|r| r.fresh)
    }

    /// How far the read of every folder is: how many are done, of how many
    /// known. A first build finds them as it goes.
    pub fn progress(&self) -> (usize, usize) {
        let left = self.fresh.len() + self.reading.iter().filter(|r| r.fresh).count();
        (self.found.saturating_sub(left), self.found)
    }

    /// How long the oldest change or unread folder has waited, `None` when the
    /// index equals the volume.
    pub fn backlog_age(&self, now: u64) -> Option<u64> {
        [
            self.waiting.by_since.first().map(|&(since, _)| since),
            self.fresh.first().map(|&(_, since)| since),
            self.reading.iter().map(|r| r.since).min(),
            self.renamed_old.as_ref().map(|&(_, since)| since),
        ]
        .into_iter()
        .flatten()
        .min()
        .map(|since| now.saturating_sub(since))
    }

    /// How long until a folder is due, 0 when one is now, `None` when none
    /// waits: how long the watch may be waited on.
    pub fn next_due(&self, now: u64) -> Option<u64> {
        let fresh = !self.fresh.is_empty() && !self.paused;
        if fresh || !self.reading.is_empty() || self.renamed_old.is_some() {
            return Some(0);
        }
        let &(due, _) = self.waiting.by_due.first()?;
        Some(due.saturating_sub(now))
    }

    /// Folders to be read.
    pub fn pending_folders(&self) -> usize {
        self.waiting.of.len() + self.fresh.len() + self.reading.len()
    }

    /// Listings that failed since one last succeeded.
    pub fn failed_in_a_row(&self) -> u32 {
        self.failed_in_a_row
    }

    /// Folders that could not be read when last tried, whatever was read
    /// since. While there are any, the index lacks what they hold.
    pub fn unread_folders(&self) -> usize {
        self.unread.len()
    }

    /// Takes the changed paths that go through what looks like a short (8.3)
    /// name the index does not know. Windows does not promise a long name in
    /// a notification, and the folder meant cannot be told from here: the
    /// caller expands as much of the path as still exists and, if that gives
    /// another one, reports it as a change again.
    pub fn take_short_names(&mut self) -> Vec<Vec<u8>> {
        core::mem::take(&mut self.short_names)
    }

    /// Whether a change at `path` can matter. One through a short name may be
    /// of a chosen folder: it is left for when its long name is known.
    fn is_indexed(&mut self, path: &[u8]) -> bool {
        let indexed = self.only.part(path) != Part::Outside;
        if !indexed && path.split(|&b| b == b'\\').any(is_short_name) {
            self.short_names.push(path.to_vec());
        }
        indexed
    }

    fn renamed(&mut self, index: &mut VolumeIndex, old: &[u8], new: &[u8], now: u64) {
        // Only what is indexed whole at both ends moves with all it holds.
        let whole = [old, new].map(|p| self.only.part(p)) == [Part::Inside; 2];
        if !whole && !same_ignoring_case(old, new) {
            self.replaced(index, old, now);
            self.replaced(index, new, now);
            return;
        }
        let (old_dir, old_name) = split(old);
        let (new_dir, new_name) = split(new);
        let known = match (index.resolve_folder(old_dir), index.resolve_folder(new_dir)) {
            (Resolved::Found(from), Resolved::Found(to)) => index
                .child_named(from, old_name)
                .map(|entry| (from, to, entry)),
            _ => None,
        };
        let Some((from, to, entry)) = known else {
            self.replaced(index, old, now);
            self.replaced(index, new, now);
            return;
        };
        self.path_changed(old);
        self.path_changed(new);
        // A listing under way of the folder this happened in still shows the
        // old name. Applied, it would drop a renamed folder and walk all it
        // holds again.
        if index.is_folder(entry) {
            for r in &mut self.reading {
                r.stale |= r.folder == from || r.folder == to;
            }
        }
        // Whatever had the new name was replaced.
        if let Some(other) = index.child_named(to, new_name).filter(|&e| e != entry) {
            index.remove_subtree(other);
        }
        let lossy = std::str::from_utf8(new_name).is_err();
        if !index.move_entry(entry, to, new_name, lossy) {
            index.remove_subtree(entry);
        }
        self.mark(from, now);
        self.mark(to, now);
    }

    /// The name at `path` came, went, or did one and then the other. Whatever
    /// the index has there is dropped before its folder is read again: a
    /// folder replaced by another of the same name, moved in with all it
    /// holds, gives no notification for what is below it, and a listing of
    /// its parent alone would show nothing changed.
    fn replaced(&mut self, index: &mut VolumeIndex, path: &[u8], now: u64) {
        if !self.is_indexed(path) {
            return;
        }
        self.path_changed(path);
        let (dir, name) = split(path);
        if let Resolved::Found(parent) = index.resolve_folder(dir) {
            if let Some(entry) = index.child_named(parent, name) {
                index.remove_subtree(entry);
            } else if is_short_name(name) {
                self.short_names.push(path.to_vec());
            }
        }
        self.mark_path(index, dir, path, now);
    }

    /// Notes that `path` may name something else from here on: a listing under
    /// way at or below it is not to be trusted.
    fn path_changed(&mut self, path: &[u8]) {
        for r in &mut self.reading {
            r.stale |= is_at_or_below(&r.path, path);
        }
    }

    /// Marks the folder at `dir`, or the nearest one above it that is
    /// indexed: reading that one finds the rest, which is then walked.
    /// `changed` is the path the change named.
    fn mark_path(&mut self, index: &VolumeIndex, dir: &[u8], changed: &[u8], now: u64) {
        match index.resolve_folder(dir) {
            Resolved::Found(folder) => self.mark(folder, now),
            Resolved::Missing { nearest, name } => {
                if is_short_name(name) {
                    self.short_names.push(changed.to_vec());
                }
                self.mark(nearest, now);
            }
        }
    }

    fn mark(&mut self, folder: Frn, now: u64) {
        let since = self.waiting.since(folder).unwrap_or(now);
        let due = (now + self.timing.quiet).min(since + self.timing.max_delay);
        self.waiting.insert(folder, since, due);
    }

    /// Puts back a folder whose listing was dropped, to be read at once.
    fn again(&mut self, r: &Reading, now: u64) {
        if r.fresh {
            self.fresh.push((r.folder, r.since));
        } else {
            self.waiting.insert(r.folder, r.since, now);
        }
    }

    /// Puts back a folder that could not be read, to be tried later.
    fn retry(&mut self, r: &Reading, now: u64) {
        let wait = (now - r.since).clamp(self.timing.quiet, self.timing.retry);
        self.waiting.insert(r.folder, r.since, now + wait);
    }

    /// An old name whose new one did not follow is a removal.
    fn settle_rename(&mut self, index: &mut VolumeIndex, now: u64) {
        if let Some((old, _)) = self.renamed_old.take() {
            self.replaced(index, &old, now);
        }
    }
}

/// A path's folder and last name.
fn split(path: &[u8]) -> (&[u8], &[u8]) {
    match memchr::memrchr(b'\\', path) {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => (&[], path),
    }
}

/// Whether `path` is `top` or below it, ignoring case.
fn is_at_or_below(path: &[u8], top: &[u8]) -> bool {
    let mut parts = path.split(|&b| b == b'\\');
    top.split(|&b| b == b'\\')
        .all(|t| parts.next().is_some_and(|p| same_ignoring_case(p, t)))
}

/// Whether `name` has the shape of a generated 8.3 name: `ALONGF~1.TXT`.
fn is_short_name(name: &[u8]) -> bool {
    let units = wtf8::to_utf16(name);
    let (base, ext) = match units.iter().rposition(|&u| u == u16::from(b'.')) {
        Some(i) => (&units[..i], &units[i + 1..]),
        None => (&units[..], &[][..]),
    };
    let Some(tilde) = base.iter().rposition(|&u| u == u16::from(b'~')) else {
        return false;
    };
    let digits = &base[tilde + 1..];
    base.len() <= 8
        && ext.len() <= 3
        && !digits.is_empty()
        && digits.iter().all(|u| (0x30..0x3A).contains(u))
}

#[cfg(test)]
mod tests;
