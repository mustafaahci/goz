//! [`TreeSync`] against a filesystem kept in memory, whose changes happen at
//! any point of the loop: before a folder is read, between the read and the
//! listing's use, and with their notifications split over buffers.

use std::collections::{BTreeMap, VecDeque};

use proptest::prelude::*;

use super::*;
use crate::index::{FrnMap, StatInfo};

const TIMING: Timing = Timing {
    quiet: 20,
    max_delay: 100,
    retry: 50,
};

/// How a filesystem reports a move and a rename over another file.
#[derive(Clone, Copy, Debug)]
enum Style {
    /// As measured on exFAT and FAT32.
    Fat,
    /// A pair whatever the folders, the replaced name removed first (NTFS).
    Pairs,
}

const STYLES: [Style; 2] = [Style::Fat, Style::Pairs];

struct Node {
    parent: usize,
    name: String,
    dir: bool,
    size: u64,
    mtime: i64,
    live: bool,
}

/// Node 0 is the root. A node's size is unique, so an index that holds the
/// contents of the wrong folder never compares equal.
struct Fake {
    nodes: Vec<Node>,
    events: VecDeque<Change>,
    style: Style,
    sizes: u64,
    failing: bool,
    /// A folder that cannot be read.
    broken: Option<&'static str>,
    lists: usize,
}

impl Fake {
    fn new(style: Style) -> Self {
        let root = Node {
            parent: 0,
            name: String::new(),
            dir: true,
            size: 0,
            mtime: 1,
            live: true,
        };
        Self {
            nodes: vec![root],
            events: VecDeque::new(),
            style,
            sizes: 0,
            failing: false,
            broken: None,
            lists: 0,
        }
    }

    fn path(&self, mut n: usize) -> String {
        let mut parts = Vec::new();
        while n != 0 {
            parts.push(self.nodes[n].name.as_str());
            n = self.nodes[n].parent;
        }
        parts.reverse();
        parts.join("\\")
    }

    fn event(&mut self, action: Action, path: String) {
        self.events.push_back(Change {
            action,
            path: path.into_bytes(),
        });
    }

    fn child(&self, parent: usize, name: &str) -> Option<usize> {
        (1..self.nodes.len()).find(|&n| {
            let node = &self.nodes[n];
            node.live && node.parent == parent && node.name.eq_ignore_ascii_case(name)
        })
    }

    fn at(&self, path: &str) -> Option<usize> {
        path.split('\\')
            .filter(|c| !c.is_empty())
            .try_fold(0, |at, name| self.child(at, name))
    }

    fn create(&mut self, parent: usize, name: &str, dir: bool) -> Option<usize> {
        if self.child(parent, name).is_some() {
            return None;
        }
        self.sizes += 1;
        self.nodes.push(Node {
            parent,
            name: name.to_owned(),
            dir,
            size: self.sizes,
            mtime: 1,
            live: true,
        });
        let n = self.nodes.len() - 1;
        self.event(Action::Added, self.path(n));
        Some(n)
    }

    fn write(&mut self, n: usize) {
        self.sizes += 1;
        self.nodes[n].size = self.sizes;
        self.event(Action::Modified, self.path(n));
    }

    /// Deletes a file, or a folder from the bottom up.
    fn delete(&mut self, n: usize) {
        let held: Vec<usize> = (1..self.nodes.len())
            .filter(|&c| self.nodes[c].live && self.nodes[c].parent == n)
            .collect();
        for c in held {
            self.delete(c);
        }
        self.event(Action::Removed, self.path(n));
        self.nodes[n].live = false;
    }

    fn is_inside(&self, mut n: usize, top: usize) -> bool {
        while n != 0 {
            if n == top {
                return true;
            }
            n = self.nodes[n].parent;
        }
        top == 0
    }

    fn rename(&mut self, n: usize, parent: usize, name: &str) {
        if n == 0 || self.is_inside(parent, n) {
            return;
        }
        let old = self.path(n);
        let same_folder = parent == self.nodes[n].parent;
        let target = self.child(parent, name);
        match target {
            Some(t) if t == n => return, // a change of case alone is ignored
            Some(t) if self.nodes[t].dir || self.nodes[n].dir => return,
            _ => {}
        }
        if let (Some(t), Style::Fat) = (target, self.style) {
            // The target keeps its name and takes the contents.
            self.nodes[t].size = self.nodes[n].size;
            self.nodes[n].live = false;
            self.event(Action::Removed, old);
            self.event(Action::Modified, self.path(t));
            return;
        }
        if let Some(t) = target {
            self.event(Action::Removed, self.path(t));
            self.nodes[t].live = false;
        }
        self.nodes[n].parent = parent;
        self.nodes[n].name = name.to_owned();
        let new = self.path(n);
        let pair = same_folder || matches!(self.style, Style::Pairs);
        let actions = if pair {
            [Action::RenamedOld, Action::RenamedNew]
        } else {
            [Action::Removed, Action::Added]
        };
        self.event(actions[0], old);
        self.event(actions[1], new);
    }

    fn list(&mut self, path: &[u8]) -> Listing {
        self.lists += 1;
        if self.failing || self.broken.is_some_and(|b| b.as_bytes() == path) {
            return Listing::Failed;
        }
        let dir = self
            .at(std::str::from_utf8(path).unwrap())
            .filter(|&n| self.nodes[n].dir);
        let Some(dir) = dir else {
            return Listing::Gone;
        };
        let entries = self
            .nodes
            .iter()
            .skip(1)
            .filter(|n| n.live && n.parent == dir)
            .map(|n| ListedEntry {
                name: n.name.clone().into_bytes(),
                name_lossy: false,
                stat: StatInfo {
                    size: n.size,
                    mtime: n.mtime,
                    attributes: if n.dir { 0x10 } else { 0x20 },
                    ..StatInfo::default()
                },
            })
            .collect();
        Listing::Entries(entries)
    }

    /// Every path, with a file's size.
    fn tree(&self) -> BTreeMap<String, Option<u64>> {
        (1..self.nodes.len())
            .filter(|&n| self.nodes[n].live)
            .map(|n| {
                let node = &self.nodes[n];
                (self.path(n), (!node.dir).then_some(node.size))
            })
            .collect()
    }
}

struct Run {
    fs: Fake,
    index: VolumeIndex,
    sync: TreeSync,
    now: u64,
    /// The folders chosen; none for all.
    only: Vec<String>,
}

impl Run {
    fn new(style: Style) -> Self {
        Self {
            fs: Fake::new(style),
            index: VolumeIndex::new(WALK_ROOT_FRN, FrnMap::sparse()),
            sync: TreeSync::new(1, TIMING, 0),
            now: 0,
            only: Vec::new(),
        }
    }

    fn choose(&mut self, only: &[&str]) {
        self.only = only.iter().map(|&s| s.to_owned()).collect();
        self.sync = TreeSync::new(1, TIMING, 0).only(Only::new(&self.only));
    }

    /// What of the filesystem is to be indexed.
    fn chosen(&self) -> BTreeMap<String, Option<u64>> {
        let below = |path: &str, top: &str| {
            let (path, top) = (path.to_ascii_lowercase(), top.to_ascii_lowercase());
            path == top || path.starts_with(&format!("{top}\\"))
        };
        let is_dir = |top: &str| self.fs.at(top).is_some_and(|n| self.fs.nodes[n].dir);
        let mut tree = self.fs.tree();
        tree.retain(|path, size| {
            self.only.is_empty()
                || self.only.iter().any(|top| {
                    (below(path, top) && is_dir(top)) || (size.is_none() && below(top, path))
                })
        });
        tree
    }

    /// Reads every change, `batch` to a buffer.
    fn drain(&mut self, batch: usize) {
        self.drain_some(batch, self.fs.events.len());
    }

    /// Reads the `count` oldest changes.
    fn drain_some(&mut self, batch: usize, count: usize) {
        let left = self.fs.events.len() - count;
        while self.fs.events.len() > left {
            let n = (self.fs.events.len() - left).min(batch);
            let changes: Vec<Change> = self.fs.events.drain(..n).collect();
            self.sync.on_changes(&mut self.index, &changes, self.now);
        }
    }

    /// One turn of the caller's loop. `during` changes the filesystem between
    /// the job and the read (0), and between the read and its use (1).
    fn turn(&mut self, batch: usize, mut during: impl FnMut(&mut Fake, usize)) -> bool {
        self.drain(batch);
        let Some(job) = self.sync.next_job(&mut self.index, self.now) else {
            return false;
        };
        during(&mut self.fs, 0);
        let listing = self.fs.list(&job.path);
        during(&mut self.fs, 1);
        self.drain(batch);
        self.sync
            .apply(&mut self.index, job.id, listing, 5, self.now);
        true
    }

    /// [`Self::turn`] for a watch that is never idle: some changes are not
    /// read before the job, and of those after it only the ones recorded when
    /// the read ended.
    fn busy_turn(&mut self, batch: usize, mut during: impl FnMut(&mut Fake, usize)) {
        self.drain_some(batch, self.fs.events.len() / 2);
        let Some(job) = self.sync.next_job(&mut self.index, self.now) else {
            return;
        };
        during(&mut self.fs, 0);
        let listing = self.fs.list(&job.path);
        let recorded = self.fs.events.len();
        during(&mut self.fs, 1);
        self.drain_some(batch, recorded);
        self.sync
            .apply(&mut self.index, job.id, listing, 5, self.now);
    }

    /// Runs until nothing waits.
    fn settle(&mut self) {
        for _ in 0..100_000 {
            if !self.turn(usize::MAX, |_, _| {}) {
                if self.sync.backlog_age(self.now).is_none() {
                    return;
                }
                self.now += 10;
            }
        }
        panic!("never settled");
    }

    fn tree(&self) -> BTreeMap<String, Option<u64>> {
        let mut out = BTreeMap::new();
        for idx in self.index.live_entries() {
            if self.index.is_synthetic(idx) {
                continue;
            }
            let mut path = Vec::new();
            self.index.path_of(idx, &mut path);
            let e = self.index.entry(idx);
            let size = if e.is_dir() { None } else { e.size() };
            let twice = out.insert(String::from_utf8(path).unwrap(), size);
            assert!(twice.is_none(), "a path is indexed twice");
        }
        out
    }

    fn check(&self) {
        assert_eq!(self.tree(), self.chosen());
        assert!(!self.index.has_orphans());
        assert!(self.index.dir_index_matches_rebuild());
        assert!(self.index.child_chains_match_rebuild());
        assert!(self.index.name_chains_match_rebuild());
        assert!(self.index.name_refcounts_match_chains());
        assert!(self.index.name_order_matches_rebuild());
        assert!(self.index.parents_are_live());
        if self.index.folder_sizes() {
            assert_eq!(self.index.folder_size_drift(), 0);
        }
    }

    /// `docs\deep\inner.txt`, `docs\a.txt` and `other`, indexed.
    fn sample(style: Style) -> (Self, [usize; 5]) {
        let mut r = Self::new(style);
        let docs = r.fs.create(0, "docs", true).unwrap();
        let deep = r.fs.create(docs, "deep", true).unwrap();
        let inner = r.fs.create(deep, "inner.txt", false).unwrap();
        let a = r.fs.create(docs, "a.txt", false).unwrap();
        let other = r.fs.create(0, "other", true).unwrap();
        r.settle();
        r.check();
        r.fs.lists = 0;
        (r, [docs, deep, inner, a, other])
    }

    fn id(&self, path: &str) -> Option<Frn> {
        let (dir, name) = split(path.as_bytes());
        match self.index.resolve_folder(dir) {
            Resolved::Found(f) => self.index.child_named(f, name),
            Resolved::Missing { .. } => None,
        }
    }
}

#[test]
fn single_changes_are_followed() {
    for style in STYLES {
        let (mut r, [docs, deep, inner, a, other]) = Run::sample(style);
        let steps: [&dyn Fn(&mut Fake); 6] = [
            &|fs| {
                fs.create(deep, "new.txt", false);
            },
            &|fs| fs.write(a),
            &|fs| fs.rename(a, docs, "b.txt"),
            &|fs| fs.rename(inner, other, "b.txt"),
            &|fs| fs.rename(inner, docs, "b.txt"), // over another file
            &|fs| fs.delete(docs),
        ];
        for step in steps {
            step(&mut r.fs);
            r.settle();
            r.check();
        }
    }
}

#[test]
fn a_folder_renamed_in_place_is_not_walked_again() {
    for style in STYLES {
        let (mut r, [docs, ..]) = Run::sample(style);
        let deep = r.id("docs\\deep");
        r.fs.rename(docs, 0, "papers");
        r.settle();
        r.check();
        assert_eq!(r.fs.lists, 1, "the root only");
        assert_eq!(r.id("papers\\deep"), deep, "what it holds kept its id");
    }
}

#[test]
fn a_moved_folder_brings_what_it_holds() {
    for style in STYLES {
        let (mut r, [_, deep, .., other]) = Run::sample(style);
        r.fs.rename(deep, other, "deep");
        r.settle();
        r.check();
    }
}

#[test]
fn a_folder_replaced_by_one_of_the_same_name_is_read_anew() {
    for style in STYLES {
        let (mut r, [docs, .., other]) = Run::sample(style);
        // Empty, so its removal reports nothing inside it.
        let empty = r.fs.create(docs, "empty", true).unwrap();
        let twin = r.fs.create(other, "twin", true).unwrap();
        r.fs.create(twin, "theirs.txt", false);
        r.settle();
        // Nothing is reported for what the folder moved in holds.
        r.fs.delete(empty);
        r.fs.rename(twin, docs, "empty");
        r.settle();
        r.check();
    }
}

/// While `docs\deep` is being read, it or the folder above it is renamed and
/// another folder takes the name.
#[test]
fn a_listing_of_another_folder_is_dropped() {
    for style in STYLES {
        for moment in [0, 1] {
            for whole in ["docs", "docs\\deep"] {
                let (mut r, [_, deep, ..]) = Run::sample(style);
                let target = r.fs.at(whole).unwrap();
                let parent = r.fs.nodes[target].parent;
                let name = r.fs.nodes[target].name.clone();
                r.fs.create(deep, "late.txt", false);
                r.drain(1);
                r.now += 1000;
                let turned = r.turn(1, |fs, at| {
                    if at != moment {
                        return;
                    }
                    fs.rename(target, parent, "aside");
                    let mut d = fs.create(parent, &name, true).unwrap();
                    if whole == "docs" {
                        d = fs.create(d, "deep", true).unwrap();
                    }
                    fs.create(d, "impostor.txt", false);
                });
                assert!(turned);
                r.settle();
                r.check();
            }
        }
    }
}

#[test]
fn a_rename_split_over_two_buffers_is_one() {
    let (mut r, [docs, ..]) = Run::sample(Style::Fat);
    let id = r.id("docs");
    r.fs.rename(docs, 0, "papers");
    r.drain(1);
    r.settle();
    r.check();
    assert_eq!(r.id("papers"), id);
}

#[test]
fn an_old_name_alone_is_a_removal() {
    let (mut r, [docs, ..]) = Run::sample(Style::Fat);
    r.fs.rename(docs, 0, "papers");
    r.fs.events.pop_back();
    r.settle();
    r.check();
}

#[test]
fn a_change_under_a_folder_not_indexed_is_found() {
    let (mut r, [docs, ..]) = Run::sample(Style::Fat);
    let x = r.fs.create(docs, "x", true).unwrap();
    let y = r.fs.create(x, "y", true).unwrap();
    r.fs.create(y, "z.txt", false);
    // Only the deepest notification.
    let last = r.fs.events.pop_back().unwrap();
    r.fs.events = VecDeque::from([last]);
    r.settle();
    r.check();
}

#[test]
fn a_busy_folder_is_read_within_the_longest_delay() {
    let (mut r, [_, _, _, a, _]) = Run::sample(Style::Fat);
    let start = r.now;
    while r.fs.lists == 0 {
        r.now += 5;
        r.fs.write(a);
        r.turn(usize::MAX, |_, _| {});
        assert!(r.now - start <= TIMING.max_delay + 10);
    }
    assert!(r.now - start >= TIMING.max_delay);
    // One change alone waits only the quiet time.
    r.settle();
    r.fs.lists = 0;
    let start = r.now;
    r.fs.write(a);
    r.drain(1);
    while r.fs.lists == 0 {
        r.now += 5;
        r.turn(usize::MAX, |_, _| {});
    }
    assert_eq!(r.now - start, TIMING.quiet);
}

#[test]
fn a_folder_that_cannot_be_read_waits_and_is_tried_again() {
    let (mut r, [docs, ..]) = Run::sample(Style::Fat);
    r.fs.create(docs, "new.txt", false);
    r.fs.failing = true;
    for _ in 0..50 {
        r.turn(usize::MAX, |_, _| {});
        r.now += 10;
    }
    assert!(r.sync.failed_in_a_row() > 1);
    assert!(r.sync.backlog_age(r.now).unwrap() >= 480);
    r.fs.failing = false;
    r.settle();
    r.check();
    assert_eq!(r.sync.failed_in_a_row(), 0);
}

#[test]
fn a_folder_that_cannot_be_read_is_forgotten_once_removed() {
    let (mut r, [_, deep, ..]) = Run::sample(Style::Fat);
    r.fs.create(deep, "new.txt", false);
    r.fs.failing = true;
    while r.sync.failed_in_a_row() < 4 {
        r.turn(usize::MAX, |_, _| {});
        r.now += 10;
    }
    r.fs.failing = false;
    r.fs.delete(deep);
    r.drain(1);
    r.now += TIMING.quiet;
    r.turn(1, |_, _| {});
    assert_eq!(r.sync.pending_folders(), 0);
    r.check();
}

#[test]
fn a_short_name_the_index_does_not_know_is_reported() {
    let (mut r, _) = Run::sample(Style::Fat);
    let mut report = |path: &str| {
        let change = Change {
            action: Action::Modified,
            path: path.as_bytes().to_vec(),
        };
        r.sync.on_changes(&mut r.index, &[change], 0);
        r.sync.take_short_names()
    };
    assert_eq!(report("docs\\ALONGF~1\\x.txt"), [b"docs\\ALONGF~1\\x.txt"]);
    assert!(report("docs\\not here\\x.txt").is_empty());
    assert!(report("docs\\backup~\\x.txt").is_empty());
}

#[test]
fn lost_changes_are_found_by_reading_every_folder() {
    for style in STYLES {
        let (mut r, [docs, deep, inner, _, other]) = Run::sample(style);
        let kept = r.id("docs\\deep");
        r.fs.write(inner);
        r.fs.create(deep, "new.txt", false);
        r.fs.delete(other);
        r.fs.create(docs, "folder", true);
        r.fs.events.clear();
        r.sync.resync(&r.index, r.now);
        assert!(!r.sync.is_built());
        r.settle();
        r.check();
        assert_eq!(r.id("docs\\deep"), kept, "what is still there kept its id");
        assert_eq!(r.fs.lists, 4, "each folder once");
    }
}

#[test]
fn accents_tell_folders_apart_and_case_does_not() {
    let mut r = Run::new(Style::Fat);
    let plain = r.fs.create(0, "cafe", true).unwrap();
    let accent = r.fs.create(0, "café", true).unwrap();
    r.settle();
    assert_ne!(r.id("CAFE"), r.id("CAFÉ"));
    assert_eq!(r.id("CAFÉ"), r.id("café"));
    r.fs.create(accent, "x", false);
    r.fs.create(plain, "y", false);
    r.settle();
    r.check();
}

#[test]
fn one_accent_spelled_two_ways_is_two_folders() {
    for swap in [false, true] {
        let mut r = Run::new(Style::Fat);
        let mut names = ["caf\u{e9}", "cafe\u{301}"];
        if swap {
            names.reverse();
        }
        let folders = names.map(|n| r.fs.create(0, n, true).unwrap());
        r.settle();
        for f in folders {
            r.fs.create(f, "new", false);
            r.settle();
            r.check();
        }
        r.fs.rename(folders[1], 0, "moved");
        r.settle();
        r.check();
    }
}

/// Another sync takes the index over: it adds entries without replacing any.
#[test]
fn a_sync_goes_on_with_the_index_of_another() {
    let (mut r, [docs, ..]) = Run::sample(Style::Fat);
    r.index.optimize_storage();
    let kept = r.id("docs\\deep");
    r.fs.create(docs, "missed", true);
    r.fs.events.clear();
    r.sync = TreeSync::resume(&r.index, 2, r.sync.next_id(), TIMING, r.now);
    r.settle();
    r.check();
    assert_eq!(r.id("docs\\deep"), kept);
}

/// A full read starts where files are newest, after the root.
#[test]
fn folders_with_the_newest_files_are_read_first() {
    let (mut r, [_, _, inner, a, _]) = Run::sample(Style::Fat);
    (r.fs.nodes[inner].mtime, r.fs.nodes[a].mtime) = (9, 5);
    for n in [inner, a] {
        r.fs.write(n);
    }
    r.settle();
    r.sync.resync(&r.index, r.now);
    let mut read = Vec::new();
    while let Some(job) = r.sync.next_job(&mut r.index, r.now) {
        let listing = r.fs.list(&job.path);
        r.sync.apply(&mut r.index, job.id, listing, 5, r.now);
        read.push(String::from_utf8(job.path).unwrap());
    }
    assert_eq!(read, ["", "docs\\deep", "docs", "other"]);
    r.check();
}

/// Changes without end do not hold up the read of every folder.
#[test]
fn a_full_read_goes_on_while_folders_change() {
    let (mut r, [docs, ..]) = Run::sample(Style::Fat);
    r.sync.resync(&r.index, r.now);
    let mut turns = 0;
    while !r.sync.is_built() {
        r.fs.create(docs, &format!("{turns}"), false);
        r.drain(1);
        r.now += TIMING.max_delay;
        r.turn(usize::MAX, |_, _| {});
        turns += 1;
    }
    assert!((20..50).contains(&turns), "{turns}");
}

/// A paused read of every folder leaves the changes, and goes on where it was.
#[test]
fn a_paused_full_read_still_follows_changes() {
    let (mut r, [docs, ..]) = Run::sample(Style::Fat);
    r.fs.create(docs, "missed", false);
    r.fs.events.clear();
    r.sync.resync(&r.index, r.now);
    r.turn(usize::MAX, |_, _| {});
    r.sync.pause(true);
    let before = r.sync.progress();
    assert!(!r.turn(usize::MAX, |_, _| {}));
    assert_eq!(r.sync.next_due(r.now), None);
    r.fs.create(0, "new", false);
    r.drain(1);
    r.now += TIMING.quiet;
    assert_eq!(r.sync.next_due(r.now), Some(0));
    assert!(r.turn(usize::MAX, |_, _| {}) && r.tree().contains_key("new"));
    assert!(!r.sync.is_built());
    assert_eq!(r.sync.progress(), before);
    r.sync.pause(false);
    r.settle();
    r.check();
}

/// A folder renamed into the choice is read whole, one renamed out of it goes,
/// and changes elsewhere have nothing read.
#[test]
fn only_the_chosen_folders_are_indexed() {
    for style in STYLES {
        let mut r = Run::new(style);
        r.choose(&["Photos", "docs\\work"]);
        let junk = r.fs.create(0, "junk", true).unwrap();
        let old = r.fs.create(junk, "old", true).unwrap();
        r.fs.create(old, "a.txt", false);
        r.settle();
        r.check();
        assert!(r.tree().is_empty());

        r.fs.rename(junk, 0, "PHOTOS");
        let docs = r.fs.create(0, "docs", true).unwrap();
        r.fs.create(docs, "not this", false);
        let work = r.fs.create(docs, "work", true).unwrap();
        r.fs.create(work, "b.txt", false);
        r.settle();
        r.check();
        assert_eq!(r.tree().len(), 6);

        let lists = r.fs.lists;
        let note = r.fs.create(docs, "nor this", false).unwrap();
        r.fs.write(note);
        r.settle();
        assert_eq!(r.fs.lists, lists, "{style:?}");

        r.fs.rename(docs, junk, "docs");
        r.settle();
        r.check();
        assert!(r.tree().contains_key("PHOTOS\\docs\\not this"));
        r.fs.rename(junk, 0, "junk");
        r.settle();
        r.check();
        assert!(r.tree().is_empty());
    }
}

/// A chosen folder named by its short name in a change is followed.
#[test]
fn a_short_name_outside_the_choice_is_asked_for() {
    let mut r = Run::new(Style::Fat);
    r.choose(&["Long folder name"]);
    r.settle();
    let change = |path: &str| Change {
        action: Action::Modified,
        path: path.as_bytes().to_vec(),
    };
    let changes = [change("LONGFO~1\\a.txt"), change("other\\a.txt")];
    r.sync.on_changes(&mut r.index, &changes, r.now);
    assert_eq!(r.sync.take_short_names(), [changes[0].path.clone()]);
}

/// The first read counts what it finds, a later one knows how many there are;
/// a folder found, or gone, on the way changes neither end of it.
#[test]
fn progress_counts_every_folder_once() {
    let (mut r, [docs, deep, ..]) = Run::sample(Style::Fat);
    assert_eq!(r.sync.progress(), (4, 4));
    r.fs.create(docs, "found", true);
    r.fs.delete(deep);
    r.fs.events.clear();
    r.sync.resync(&r.index, r.now);
    let mut last = r.sync.progress();
    assert_eq!(last, (0, 4));
    while !r.sync.is_built() {
        r.turn(usize::MAX, |_, _| {});
        let now = r.sync.progress();
        assert!(now.0 > last.0 && now.0 <= now.1, "{last:?} then {now:?}");
        last = now;
    }
    assert_eq!(last, (5, 5));
}

/// Reading another folder says nothing about the one that could not be read.
#[test]
fn a_folder_that_was_not_read_is_counted_until_it_is() {
    let (mut r, [docs, ..]) = Run::sample(Style::Fat);
    r.fs.broken = Some("docs");
    r.sync.resync(&r.index, r.now);
    while !r.sync.is_built() {
        r.turn(usize::MAX, |_, _| {});
    }
    assert_eq!(r.sync.failed_in_a_row(), 0);
    assert_eq!(r.sync.unread_folders(), 1);
    r.check(); // it keeps what it had

    r.fs.broken = None;
    r.settle();
    assert_eq!(r.sync.unread_folders(), 0);

    r.fs.broken = Some("docs");
    r.sync.resync(&r.index, r.now);
    while !r.sync.is_built() {
        r.turn(usize::MAX, |_, _| {});
    }
    r.fs.delete(docs);
    r.settle();
    assert_eq!(r.sync.unread_folders(), 0, "it is gone");
    r.check();
}

#[derive(Clone, Debug)]
enum Op {
    Create(usize, u8, bool),
    Write(usize),
    Delete(usize),
    Rename(usize, usize, u8),
    /// A folder is renamed aside, or deleted, and another one takes its name:
    /// a new one, or one moved there. Rare by chance, and what a listing or a
    /// change is most easily applied wrongly for.
    Replace(usize, bool, Option<usize>),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        5 => (any::<usize>(), 0u8..7, any::<bool>()).prop_map(|(p, n, d)| Op::Create(p, n, d)),
        1 => any::<usize>().prop_map(Op::Write),
        2 => any::<usize>().prop_map(Op::Delete),
        5 => (any::<usize>(), any::<usize>(), 0u8..7).prop_map(|(t, p, n)| Op::Rename(t, p, n)),
        3 => (any::<usize>(), any::<bool>(), any::<Option<usize>>())
            .prop_map(|(t, aside, by)| Op::Replace(t, aside, by)),
    ]
}

fn ops(max: usize) -> impl Strategy<Value = Vec<Op>> {
    prop::collection::vec(op(), 0..max)
}

/// Few names, so they are reused all the time.
fn run_op(fs: &mut Fake, op: &Op) {
    let live = |fs: &Fake, dirs: bool| -> Vec<usize> {
        (usize::from(!dirs)..fs.nodes.len())
            .filter(|&n| fs.nodes[n].live && (!dirs || fs.nodes[n].dir))
            .collect()
    };
    let pick = |v: Vec<usize>, sel: usize| v.get(sel % v.len().max(1)).copied();
    // The last is an é too, spelled as macOS does: another name.
    let names = ["a", "b", "c", "A", "é", "e", "e\u{301}"];
    let name = |n: u8| names[usize::from(n)];
    match *op {
        Op::Create(p, n, dir) => {
            let p = pick(live(fs, true), p).unwrap();
            fs.create(p, name(n), dir);
        }
        Op::Write(t) => {
            if let Some(t) = pick(live(fs, false), t).filter(|&t| !fs.nodes[t].dir) {
                fs.write(t);
            }
        }
        Op::Delete(t) => {
            if let Some(t) = pick(live(fs, false), t) {
                fs.delete(t);
            }
        }
        Op::Rename(t, p, n) => {
            let p = pick(live(fs, true), p).unwrap();
            if let Some(t) = pick(live(fs, false), t) {
                fs.rename(t, p, name(n));
            }
        }
        Op::Replace(t, aside, by) => {
            let Some(t) = pick(live(fs, true), t).filter(|&t| t != 0) else {
                return;
            };
            let (parent, taken) = (fs.nodes[t].parent, fs.nodes[t].name.clone());
            if aside {
                fs.sizes += 1;
                let free = format!("aside{}", fs.sizes);
                fs.rename(t, parent, &free);
            } else {
                fs.delete(t);
            }
            match by.and_then(|by| pick(live(fs, true), by)) {
                Some(by) => fs.rename(by, parent, &taken),
                None => {
                    let new = fs.create(parent, &taken, true).unwrap();
                    fs.create(new, "a", false);
                }
            }
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1500))]

    /// Whatever happens to the filesystem and whenever, once it rests the
    /// index equals it.
    #[test]
    fn the_index_converges(
        before in ops(25),
        // Each turn: changes before it, before the read, before its use, the
        // size of a buffer, the time that passes, whether the changes before
        // it are lost, and whether the watch is never idle.
        turns in prop::collection::vec(
            (ops(3), ops(3), ops(3), 1usize..4, 0u64..60, prop::bool::weighted(0.1), any::<bool>()),
            0..30,
        ),
        pairs in any::<bool>(),
        folder_sizes in any::<bool>(),
        seed in any::<u64>(),
        only in prop::sample::subsequence(vec!["a", "b\\c", "A\\é\\b", "e\\a", "c\\a\\b"], 0..4),
    ) {
        let mut r = Run::new(if pairs { Style::Pairs } else { Style::Fat });
        r.choose(&only);
        if folder_sizes {
            r.index.set_folder_sizes(true);
        }
        for op in &before {
            run_op(&mut r.fs, op);
        }
        for (first, reading, using, batch, pass, lost, busy) in &turns {
            for op in first {
                run_op(&mut r.fs, op);
            }
            if *lost {
                r.fs.events.clear();
                r.sync.resync(&r.index, r.now);
                // No order of the folders may matter.
                r.sync.fresh.sort_by_key(|(f, _)| f.0.wrapping_mul(seed | 1));
            }
            let during = |fs: &mut Fake, at| {
                for op in if at == 0 { reading } else { using } {
                    run_op(fs, op);
                }
            };
            if *busy {
                r.busy_turn(*batch, during);
            } else {
                r.turn(*batch, during);
            }
            r.now += pass;
        }
        r.settle();
        r.check();
    }
}

/// A folder that changes while it is read is read again only after that: of
/// two listings of it the older could be applied last, for good.
#[test]
fn a_folder_is_not_read_twice_at_once() {
    let (mut r, [docs, ..]) = Run::sample(Style::Fat);
    r.fs.create(docs, "first", false);
    r.drain(1);
    r.now += TIMING.quiet;
    let job = r.sync.next_job(&mut r.index, r.now).unwrap();
    let old = r.fs.list(&job.path);
    r.fs.create(docs, "second", false);
    r.drain(1);
    r.now += TIMING.quiet;
    assert_eq!(r.sync.next_job(&mut r.index, r.now), None);
    r.sync.apply(&mut r.index, job.id, old, 5, r.now);
    assert!(!r.tree().contains_key("docs\\second"));
    r.settle();
    r.check();

    // One waits as changed and as one of all: it is given out once, and the
    // others meanwhile.
    r.sync.resync(&r.index, r.now);
    r.fs.create(docs, "third", false);
    r.drain(1);
    r.now += TIMING.quiet;
    let jobs: Vec<Job> = std::iter::from_fn(|| r.sync.next_job(&mut r.index, r.now)).collect();
    let paths: Vec<_> = jobs.iter().map(|j| j.path.as_slice()).collect();
    assert_eq!(paths, [&b"docs"[..], b"", b"docs\\deep", b"other"]);
    for job in jobs {
        r.sync.give_up(job.id, r.now);
    }
    r.settle();
    r.check();
}

/// One step of a caller that reads several folders at once.
#[derive(Clone, Debug)]
enum Step {
    Change(Op),
    /// Some of the changes are taken in, so many to a buffer.
    Take(usize, usize),
    Start,
    Read(usize),
    /// A folder read is applied once the changes recorded before its read
    /// ended are taken in.
    Apply(usize),
    GiveUp(usize),
    /// A folder being read, or one above it, is replaced as in [`Op::Replace`].
    Replace(usize, usize, bool),
    Lose,
    Pass(u64),
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        6 => op().prop_map(Step::Change),
        2 => (0usize..6, 1usize..4).prop_map(|(n, batch)| Step::Take(n, batch)),
        6 => Just(Step::Start),
        6 => any::<usize>().prop_map(Step::Read),
        6 => any::<usize>().prop_map(Step::Apply),
        1 => any::<usize>().prop_map(Step::GiveUp),
        3 => (any::<usize>(), 0usize..3, any::<bool>())
            .prop_map(|(i, up, aside)| Step::Replace(i, up, aside)),
        1 => Just(Step::Lose),
        2 => (0u64..60).prop_map(Step::Pass),
    ]
}

/// A job, and once read what its folder held and how many changes had been
/// recorded by then.
struct Flying {
    job: Job,
    read: Option<(Listing, usize)>,
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(3000))]

    /// The same with several folders being read at once, and applied in
    /// another order than they were read in.
    #[test]
    fn the_index_converges_however_many_are_read_at_once(
        before in ops(25),
        steps in prop::collection::vec(step(), 0..120),
        pairs in any::<bool>(),
        only in prop::sample::subsequence(vec!["a", "b\\c", "e\\a"], 0..3),
    ) {
        let mut r = Run::new(if pairs { Style::Pairs } else { Style::Fat });
        r.choose(&only);
        for op in &before {
            run_op(&mut r.fs, op);
        }
        let mut flying: Vec<Flying> = Vec::new();
        // Changes taken in so far, so that a count of them names a moment.
        let mut taken = 0;
        for step in &steps {
            match step {
                Step::Change(op) => run_op(&mut r.fs, op),
                Step::Take(n, batch) => {
                    let n = (*n).min(r.fs.events.len());
                    r.drain_some(*batch, n);
                    taken += n;
                }
                Step::Start => {
                    if let Some(job) = r.sync.next_job(&mut r.index, r.now) {
                        flying.push(Flying { job, read: None });
                    }
                }
                Step::Read(i) if !flying.is_empty() => {
                    let i = i % flying.len();
                    let f = &mut flying[i];
                    if f.read.is_none() {
                        let listing = r.fs.list(&f.job.path);
                        f.read = Some((listing, taken + r.fs.events.len()));
                    }
                }
                Step::Apply(i) if !flying.is_empty() => {
                    let f = flying.remove(i % flying.len());
                    let Some((listing, recorded)) = f.read else {
                        flying.push(f);
                        continue;
                    };
                    let n = recorded.saturating_sub(taken);
                    r.drain_some(2, n);
                    taken += n;
                    r.sync.apply(&mut r.index, f.job.id, listing, 5, r.now);
                }
                Step::GiveUp(i) if !flying.is_empty() => {
                    let f = flying.remove(i % flying.len());
                    r.sync.give_up(f.job.id, r.now);
                }
                Step::Replace(i, up, aside) if !flying.is_empty() => {
                    let path = &flying[i % flying.len()].job.path;
                    let Some(mut n) = r.fs.at(std::str::from_utf8(path).unwrap()) else {
                        continue;
                    };
                    for _ in 0..*up {
                        n = r.fs.nodes[n].parent;
                    }
                    let dirs = r.fs.nodes[..n].iter().filter(|n| n.live && n.dir).count();
                    run_op(&mut r.fs, &Op::Replace(dirs, *aside, None));
                }
                Step::Lose => {
                    taken += r.fs.events.len();
                    r.fs.events.clear();
                    r.sync.resync(&r.index, r.now);
                }
                Step::Pass(ms) => r.now += ms,
                Step::Read(_) | Step::Apply(_) | Step::GiveUp(_) | Step::Replace(..) => {}
            }
        }
        for f in flying {
            r.sync.give_up(f.job.id, r.now);
        }
        r.settle();
        r.check();
    }
}
