//! The tail of a volume without an MFT or a USN journal (exFAT, FAT32): one
//! dedicated OS thread that reads every folder into the index, then keeps it
//! live from change notifications, reading again only the folders that
//! changed.
//!
//! [`TreeSync`] decides what to read and what a change means; this thread is
//! its caller, and does the I/O in the order it asks for. The watch opens
//! before the first folder is read, so no change falls between the two.
//!
//! When Windows loses changes any folder may differ. The volume then reports
//! `Rescanning`, stays searchable, and once whatever wrote so much is done
//! every folder is read again into the same index. How soon is
//! [`LossPolicy`]'s to say.
//!
//! Windows refuses to rename a folder while one below it is open, and a rename
//! must not fail because of an indexer. So a folder is listed through
//! [`DirList`], which makes the rename wait and says so; the listing is then
//! dropped, and no folder opened until the rename is done.
//!
//! A read of every folder lists several at once on a disk that does not seek,
//! on threads of their own (see [`crate::readers`]). Folders that changed are
//! otherwise left to this thread.
//!
//! No index lock is held across disk I/O: a listing runs with none and is
//! applied under a short write lock.
//!
//! A complete index is saved now and then (see [`crate::saved_index`]). A
//! volume found again starts from that: it is searchable at once, flagged
//! incomplete until every folder has been read again into it, as after a loss.
//!
//! Folders are followed without a check for reparse points, which these
//! filesystems do not have.

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use goz_core::index::{
    Column, Columns, FrnMap, ListedEntry, ListingOutcome, StatInfo, VolumeIndex, WALK_ROOT_FRN,
};
use goz_core::notify::{self, Action, Change};
use goz_core::proto::IndexConfig;
use goz_core::treesync::{Job, Listing, Only, Timing, TreeSync};
use goz_core::types::VolumePhase;
use goz_core::wtf8;
use goz_winfs::{DirList, DirWatch, WatchRead};
use parking_lot::MutexGuard;

use crate::local_clock::now_filetime;
use crate::pulse::TailPulse;
use crate::readers::{Done, FolderRead, Readers, read_guarded};
use crate::saved_index::{self, Loaded, Place, Store};
use crate::tail::{self, TailHandle};
use crate::volume_state::{ColumnBuild, VolumeState};

/// How much Windows holds between two polls. More changes than fit are lost
/// and cost a read of every folder. 20,000 files created with nobody reading
/// overflow it; polled between folders it is emptied every few milliseconds.
const WATCH_BUFFER: u32 = 256 * 1024;

/// The longest wait for changes, and so for the stop flag to be seen.
const IDLE_POLL: Duration = Duration::from_millis(250);

/// A folder is read once it has been quiet for a moment, so a burst of changes
/// costs one listing, and every two seconds while it never is. A folder that
/// cannot be read is tried again soon, and in the end twice a minute.
const TIMING: Timing = Timing {
    quiet: 200,
    max_delay: 2_000,
    retry: 30_000,
};

/// How old a change may get, in ms, before the volume stops claiming to be
/// `Live`. Above [`Timing::max_delay`] and a listing, or a folder written to
/// steadily would flip the phase on every read.
const CATCH_UP_GRACE: u64 = 5_000;

/// How often the volume is asked whether it is still the one watched, and how
/// often a long listing is left to take in changes.
const MOUNTED_EVERY: Duration = Duration::from_secs(5);
const DRAIN_EVERY: Duration = Duration::from_millis(100);

/// How many folders are listed at once in a read of every folder. Four were a
/// little slower on an SSD, and sixteen hardly faster.
const READERS: usize = 8;

/// How long folders are then read one at a time after somebody waited for one
/// to be closed: whoever renames is often not done, and every open folder is
/// one more to wait for.
const ALONE_FOR: Duration = Duration::from_secs(1);

/// A listing is dropped for whoever waits for the folder, but not without end,
/// or a program that keeps renaming could keep a volume from ever being read:
/// after this many in a row, over this long, the next one is not. A few come
/// at once when a tool renames in a loop, and one alone can take long.
const GIVE_WAY_AT_MOST: u32 = 5;
const GIVE_WAY_FOR: Duration = Duration::from_secs(10);

/// How long the second half of a rename may take to follow the first.
const NEW_NAME_WAIT: Duration = Duration::from_millis(100);

/// The most buffers of changes taken in before a folder is read, or between
/// its listing and the use of it, so that a disk written to without a pause
/// does not keep every folder waiting.
///
/// Two are enough for [`TreeSync`], which needs every change recorded before
/// the listing ended: the read then pending may have ended earlier, and the
/// next one, started after the listing, gives all that Windows held.
const MOST_READS: usize = 8;

/// How often an index that changed is saved, besides after each read of every
/// folder and once its volume is let go of. What changes in between is found
/// again by the read after a start.
const SAVE_EVERY: Duration = Duration::from_secs(60 * 60);

/// Starts the tail of a walked volume. It first reads every folder: into the
/// index its last tail left, or the one saved to a file, so that what cannot
/// be read now is not lost, or else into a new one.
pub(crate) fn spawn(state: Arc<VolumeState>) -> io::Result<TailHandle> {
    let mount = state.mount_prefix().to_string();
    // The volume's own path rather than a drive letter: that can change, and
    // the `\\?\` form lets a path be as long as it likes.
    let root = state.guid.clone();
    tail::spawn_thread(mount, move |stop, pulse| {
        let store = saved_index::store();
        run(&state, &root, stop, pulse, crate::config::current, store);
    })
}

/// Indexes the folder `root` as the volume `state` and follows it until
/// `stop`, or until it can no longer be watched, which leaves it `Offline`.
fn run(
    state: &VolumeState,
    root: &str,
    stop: &AtomicBool,
    pulse: &TailPulse,
    options: impl Fn() -> IndexConfig,
    store: &Store,
) {
    let columns = || Columns::of_config(&options());
    let failed = |what: &str, e: &dyn std::fmt::Display| {
        tracing::warn!(volume = %state.mount_prefix(), error = %e, "{what}; its tail is stopping");
        *state.phase.write() = VolumePhase::Offline;
    };
    *state.phase.write() = if state.indexed.load(Ordering::Acquire) {
        VolumePhase::Rescanning
    } else {
        VolumePhase::Bootstrapping
    };
    let build = state.walks.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    let place = match place_of(state, root, store) {
        Ok(place) => place,
        Err(e) => return failed("the volume's size cannot be read", &e),
    };
    state.saved.lock().clone_from(&place);
    let go_on = || {
        pulse.beat();
        !stop.load(Ordering::Relaxed)
    };
    // The lock comes before the first change to the index, whichever way this
    // goes: the one left in memory may be on its way to the file.
    let file = place.as_ref().map(|p| p.lock(go_on));
    if let Some(None) = file {
        return; // stopped
    }
    // Set again by a tail that ends; one that panics never gets there.
    let next_id = state.walk_next_id.swap(0, Ordering::AcqRel);
    let loaded = match (&place, file.flatten()) {
        (Some(place), Some(file)) if next_id == 0 => {
            load(place, &file, state, build, columns(), go_on)
        }
        _ => None,
    };
    let unused = || state.walk_next_id.store(next_id, Ordering::Release);
    if stop.load(Ordering::Relaxed) {
        return unused();
    }
    let watch = match DirWatch::open(root, WATCH_BUFFER) {
        Ok(watch) => watch,
        Err(e) => {
            unused();
            return failed("the volume cannot be watched for changes", &e);
        }
    };
    // Since it was found, or since the file was loaded, another card may have
    // been put in its reader.
    if state.serial != 0 && goz_winfs::volume_serial(root).ok() != Some(state.serial) {
        unused();
        return failed(
            "the volume is another one now",
            &"its serial number differs",
        );
    }
    let only = Only::new(&state.only);
    // On a hard disk eight readers took half as long again as one, so a disk
    // that does not say is read by one.
    let readers = match goz_winfs::volume_seeks(root) {
        Some(false) => READERS,
        _ => 1,
    };
    let mut tail = WalkTail {
        state,
        root: root.encode_utf16().collect(),
        stop,
        pulse,
        clock: Instant::now(),
        watch,
        sync: TreeSync::new(build, TIMING, 0).only(only.clone()),
        losses: LossPolicy::default(),
        reading_all: None,
        pace: None,
        at_once: false,
        asked_mounted: None,
        gave_way: None,
        waited_for: false,
        last_wait: None,
        readers,
        all_read: false,
        next_save: Instant::now() + SAVE_EVERY,
        saving: true,
    };
    let next_id = match loaded {
        Some(loaded) => serve(state, loaded),
        None => next_id,
    };
    if next_id != 0 {
        tail.reading_all = Some(Instant::now());
        tail.sync = TreeSync::resume(&state.index.read(), build, next_id, TIMING, 0).only(only);
    } else {
        match tail.build(columns()) {
            Ok(true) => {}
            Ok(false) => return, // stopped
            Err(e) => return failed("the volume could not be read", &e),
        }
    }
    let ended = tail.follow(&options);
    let next_id = tail.sync.next_id();
    state.walk_next_id.store(next_id, Ordering::Release);
    if let Err(e) = ended {
        failed("the volume can no longer be watched for changes", &e);
    }
}

/// Where the index of the volume at `root` is saved; `None` when none is.
fn place_of(
    state: &VolumeState,
    root: &str,
    store: &Store,
) -> Result<Option<Place>, goz_winfs::WinError> {
    Ok(store.place(state.as_found(), goz_winfs::volume_total_bytes(root)?))
}

/// The saved index, ready to be served.
pub(crate) fn load(
    place: &Place,
    file: &MutexGuard<'_, ()>,
    state: &VolumeState,
    build: u16,
    columns: Columns,
    go_on: impl FnMut() -> bool,
) -> Option<Loaded> {
    let mut loaded = place.load(file, build, &state.only, columns, go_on)?;
    let index = &mut loaded.index;
    // No file has it, and no listing ever gives it: it counts from now.
    if columns.contains(Column::RecentChange) {
        index.settle_column(Column::RecentChange);
    }
    index.optimize_storage();
    crate::folder_sizes::on_build(index, false);
    state.column_build.lock().building = columns.minus(index.settled_columns());
    Some(loaded)
}

/// Serves a saved index, and returns the next id for it. What it says is as
/// old as the file, so the volume is not live.
fn serve(state: &VolumeState, loaded: Loaded) -> u64 {
    let scanned_ft = loaded.header.scanned_ft;
    {
        let mut walk = state.walk.lock();
        walk.scanned_ft = (scanned_ft != 0).then_some(scanned_ft);
        walk.saved_ft = Some(loaded.header.saved_ft);
    }
    tail::install_index(state, loaded.index, false, None, VolumePhase::Rescanning);
    let generation = state.index.read().generation();
    state.saved_generation.store(generation, Ordering::Release);
    // SAFETY: mi_collect takes no pointers and is safe from any thread.
    unsafe { libmimalloc_sys::mi_collect(true) };
    loaded.next_id
}

/// What one buffer of the watch said; the error is why its changes are lost.
type Changes = Result<Vec<Change>, String>;

/// The next buffer of changes, `None` when none came within `wait`.
fn read_changes(watch: &mut DirWatch, wait: Duration) -> Result<Option<Changes>> {
    Ok(match watch.poll(wait)? {
        WatchRead::Idle => None,
        WatchRead::Changes(buf) => Some(notify::parse(buf).map_err(|e| e.to_string())),
        WatchRead::Overflow => Some(Err("more came than its buffer holds".to_string())),
    })
}

/// The index a step works on: one being built, which nothing else sees, or the
/// one served, under its write lock.
trait IndexAccess {
    fn with<R>(&mut self, f: impl FnOnce(&mut VolumeIndex) -> R) -> R;
}

impl IndexAccess for VolumeIndex {
    fn with<R>(&mut self, f: impl FnOnce(&mut VolumeIndex) -> R) -> R {
        f(self)
    }
}

impl IndexAccess for &VolumeState {
    fn with<R>(&mut self, f: impl FnOnce(&mut VolumeIndex) -> R) -> R {
        f(&mut self.write_index())
    }
}

struct WalkTail<'a> {
    state: &'a VolumeState,
    /// The path every other is under, with its trailing separator.
    root: Vec<u16>,
    stop: &'a AtomicBool,
    pulse: &'a TailPulse,
    clock: Instant,
    watch: DirWatch,
    sync: TreeSync,
    losses: LossPolicy,
    /// When the read of every folder now under way began.
    reading_all: Option<Instant>,
    /// What tells when a folder of it is read at low priority; `None` when
    /// none is.
    pace: Option<Pace>,
    /// Somebody waits for the read of every folder now under way.
    at_once: bool,
    /// When the volume was last asked whether it is still mounted.
    asked_mounted: Option<Instant>,
    /// How many listings in a row were dropped for somebody waiting, and when
    /// the first was.
    gave_way: Option<(u32, Instant)>,
    /// Somebody waited for the last folder to be closed, and has not been seen
    /// to go on.
    waited_for: bool,
    /// When that was last so.
    last_wait: Option<Instant>,
    /// How many threads list folders in a read of every folder.
    readers: usize,
    /// Every folder has been read since the index was last saved.
    all_read: bool,
    /// When an index that changed is saved all the same.
    next_save: Instant,
    /// Whether the options wanted it saved when last asked.
    saving: bool,
}

impl WalkTail<'_> {
    /// Milliseconds since the tail started: the clock of everything here.
    fn now(&self) -> u64 {
        self.clock.elapsed().as_millis() as u64
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// An error once the volume watched is no longer the one mounted; asks
    /// every [`MOUNTED_EVERY`].
    fn check_mounted(&mut self) -> Result<()> {
        let asked = self.asked_mounted;
        if asked.is_none_or(|at| at.elapsed() >= MOUNTED_EVERY) {
            self.watch.check_mounted()?;
            self.asked_mounted = Some(Instant::now());
        }
        Ok(())
    }

    /// Reads the whole volume into an index of its own and serves it. `false`
    /// when stopped first. Folders that could not be read leave the volume
    /// incomplete, and are tried again.
    fn build(&mut self, columns: Columns) -> Result<bool> {
        let mut index = VolumeIndex::new(WALK_ROOT_FRN, FrnMap::sparse());
        for c in columns.iter() {
            index.set_column(c, true);
        }
        self.reading_all = Some(Instant::now());
        // Without them, for want of threads, this one reads alone.
        let mut readers = (self.readers > 1)
            .then(|| Readers::start(self.readers).ok())
            .flatten();
        // No date recently changed: what is already there did not just change.
        while !self.stopping() {
            self.sync.pause(self.state.paused.load(Ordering::Relaxed));
            let went_on = match &mut readers {
                Some(readers) if readers.ordered() > 0 || !self.reads_alone() => {
                    self.step_wide(&mut index, readers, 0)?.is_some()
                }
                _ => self.step(&mut index, 0)?.is_some(),
            };
            if !went_on {
                if self.sync.is_built() {
                    break;
                }
                self.drain(&mut index, IDLE_POLL)?;
            }
            self.publish_status();
        }
        drop(readers);
        if self.stopping() {
            return Ok(false);
        }
        // Nothing but the root means it could not be read, or that the volume
        // is empty.
        if self.sync.unread_folders() > 0 && index.folders().nth(1).is_none() {
            bail!("its root folder cannot be listed");
        }
        // What was read of a volume dismounted meanwhile may be of two.
        self.watch.check_mounted()?;
        if self.sync.unread_folders() == 0 {
            for c in columns.iter() {
                index.settle_column(c);
            }
        }
        index.optimize_storage();
        crate::folder_sizes::on_build(&mut index, false);
        self.end_read_all();
        tail::install_index(self.state, index, false, None, self.phase());
        // The heap of this thread lives on as the tail's: give back what the
        // build is done with.
        // SAFETY: mi_collect takes no pointers and is safe from any thread.
        unsafe { libmimalloc_sys::mi_collect(true) };
        self.publish_status();
        self.log_read("volume indexed; watching it for changes");
        Ok(true)
    }

    /// Keeps the index equal to the volume until stopped.
    fn follow(&mut self, options: &impl Fn() -> IndexConfig) -> Result<()> {
        let mut index = self.state;
        // While every folder is read again, and until what they have is done.
        let mut readers: Option<Readers> = None;
        while !self.stopping() {
            self.pulse.beat();
            self.check_mounted()?;
            let options = options();
            self.follow_columns(Columns::of_config(&options));
            // Switched off, the file was deleted: the disk may go any time.
            if options.save_fat_index && !self.saving {
                self.next_save = Instant::now();
            }
            self.saving = options.save_fat_index;
            self.sync.pause(self.state.paused.load(Ordering::Relaxed));
            if self.state.rescan_asked.swap(false, Ordering::AcqRel) {
                self.at_once = true;
                if self.reading_all.is_none() {
                    self.read_all();
                }
            } else if self.reading_all.is_none()
                && !self.state.paused.load(Ordering::Relaxed)
                && !self.losses.waiting()
                && self.is_scan_older_than(options.fat_rescan_hours)
            {
                self.read_all();
            }
            if !options.fat_low_priority || self.at_once || self.reading_all.is_none() {
                self.pace = None;
            } else if self.pace.is_none() {
                self.pace = Some(Pace::new(self.now()));
            }
            if self.losses.take_due(self.now()) {
                tracing::info!(volume = %self.state.mount_prefix(), "reading every folder again after lost changes");
                self.read_all();
            }
            let wait = match self.sync.next_due(self.now()) {
                Some(ms) => IDLE_POLL.min(Duration::from_millis(ms)),
                None => IDLE_POLL,
            };
            self.drain(&mut index, wait)?;
            if self.reading_all.is_none() {
                readers = readers.filter(|r| r.ordered() > 0);
            } else if readers.is_none() && self.readers > 1 {
                readers = Readers::start(self.readers).ok();
            }
            let due = self.sync.next_due(self.now()) == Some(0);
            let out = match &mut readers {
                Some(readers) if readers.ordered() > 0 || (due && !self.reads_alone()) => {
                    self.step_wide(&mut index, readers, now_filetime())?
                }
                _ if due => self.step(&mut index, now_filetime())?,
                _ => None,
            };
            if let Some(out) = out {
                if out.wants_merge {
                    tail::merge_names(self.state);
                }
                if out.wants_compact {
                    tail::compact_index(self.state);
                }
            }
            self.settle_columns();
            if self.reading_all.is_some() && self.sync.is_built() {
                self.end_read_all();
                self.log_read("every folder read again");
            }
            self.publish_status();
            self.save_if_due(&mut index)?;
        }
        Ok(())
    }

    /// Whether every folder was last read `hours` ago or longer; 0 for never.
    fn is_scan_older_than(&self, hours: u32) -> bool {
        const HOUR: i64 = 3_600 * 10_000_000;
        let scanned = self.state.walk.lock().scanned_ft;
        let wait = i64::from(hours).saturating_mul(HOUR);
        hours != 0 && scanned.is_some_and(|ft| now_filetime() - ft >= wait)
    }

    /// Saves the index when it is time to and it changed. The changes that
    /// come meanwhile are held back: the index must stay as it is, and the
    /// watch has room for only so many.
    fn save_if_due(&mut self, index: &mut impl IndexAccess) -> Result<()> {
        let now = Instant::now();
        if !self.all_read && (now < self.next_save || self.phase() != VolumePhase::Live) {
            return Ok(());
        }
        self.all_read = false;
        self.next_save = now + SAVE_EVERY;
        let Some(place) = self.place_to_save() else {
            return Ok(());
        };
        let mut held = Vec::new();
        let mut watched = Ok(());
        let (watch, pulse, stop) = (&mut self.watch, self.pulse, self.stop);
        let mut go_on = || {
            pulse.beat();
            for _ in 0..MOST_READS {
                match read_changes(watch, Duration::ZERO) {
                    Ok(Some(changes)) => held.push(changes),
                    Ok(None) => break,
                    Err(e) => {
                        watched = Err(e);
                        return false;
                    }
                }
            }
            !stop.load(Ordering::Relaxed)
        };
        let saved = match place.lock(&mut go_on) {
            Some(file) => place.save(&file, self.state, go_on).map(drop),
            None => Ok(()),
        };
        if let Err(e) = saved {
            tracing::warn!(volume = %self.state.mount_prefix(), error = %e, "the index cannot be saved; trying again later");
        }
        watched?;
        for changes in held {
            self.take_in(index, changes);
        }
        Ok(())
    }

    /// Where to save the index now; `None` when it is saved already, or not to
    /// be.
    fn place_to_save(&self) -> Option<Place> {
        let mut saved = self.state.saved.lock();
        let place = saved.as_mut()?;
        if !place.wanted() {
            // Saving was switched off and on again, and the file is gone.
            *place = place.again();
            self.state
                .saved_generation
                .store(u64::MAX, Ordering::Release);
            self.state.walk.lock().saved_ft = None;
        }
        (place.wanted() && saved_index::is_unsaved(self.state)).then(|| place.clone())
    }

    /// Reads the next folder due and applies what it holds; `None` when none
    /// is due.
    ///
    /// The changes are taken in before the folder is chosen and again before
    /// its listing is used, which [`TreeSync`] relies on.
    fn step(
        &mut self,
        index: &mut impl IndexAccess,
        now_ft: i64,
    ) -> Result<Option<ListingOutcome>> {
        self.pulse.beat();
        self.check_mounted()?;
        self.drain(index, Duration::ZERO)?;
        let now = self.now();
        let Some(job) = index.with(|ix| self.sync.next_job(ix, now)) else {
            return Ok(None);
        };
        let low = job.of_all && self.pace.as_ref().is_some_and(|p| p.low(now));
        self.read(index, job, low, now_ft).map(Some)
    }

    /// Reads the folder of a job and applies what it holds.
    fn read(
        &mut self,
        index: &mut impl IndexAccess,
        job: Job,
        low: bool,
        now_ft: i64,
    ) -> Result<ListingOutcome> {
        let losses = self.losses.count;
        let listing = self.list(index, &job.path, low)?;
        if job.of_all
            && listing.is_some()
            && let Some(pace) = &mut self.pace
        {
            pace.done(self.clock.elapsed().as_millis() as u64);
        }
        self.drain(index, Duration::ZERO)?;
        self.let_through(index)?;
        // With changes lost, the folder's path may name another by now: the
        // job is left, and the folder waits again.
        let same = self.losses.count == losses && !self.stopping();
        let now = self.now();
        let Some(listing) = listing.filter(|_| same) else {
            self.sync.give_up(job.id, now);
            return Ok(ListingOutcome::default());
        };
        Ok(index.with(|ix| self.sync.apply(ix, job.id, listing, now_ft, now)))
    }

    /// Whether folders are for now read one at a time, for whoever renames.
    fn reads_alone(&self) -> bool {
        self.last_wait.is_some_and(|at| at.elapsed() < ALONE_FOR)
    }

    /// [`Self::step`] with the folders listed by `readers`: applies those that
    /// are done and orders the next. `None` when none is due or being read.
    fn step_wide(
        &mut self,
        index: &mut impl IndexAccess,
        readers: &mut Readers,
        now_ft: i64,
    ) -> Result<Option<ListingOutcome>> {
        self.pulse.beat();
        self.check_mounted()?;
        let done = readers.take()?;
        // One drain is after the end of every read in `done`, and before the
        // next folders are chosen.
        self.drain(index, Duration::ZERO)?;
        let mut all = ListingOutcome::default();
        for folder in done {
            let out = self.take_folder(index, folder, now_ft)?;
            all.wants_merge |= out.wants_merge;
            all.wants_compact |= out.wants_compact;
        }
        if readers.wanted() {
            if readers.ordered() == 0 {
                self.waited_for = true;
                self.let_through(index)?;
                readers.go_on();
            }
            return Ok(Some(all));
        }
        let now = self.now();
        while self.reading_all.is_some()
            && readers.has_room()
            && !self.stopping()
            && !self.reads_alone()
        {
            let Some(job) = index.with(|ix| self.sync.next_job(ix, now)) else {
                break;
            };
            let path = self.path_of(&job.path);
            let low = job.of_all && self.pace.as_ref().is_some_and(|p| p.low(now));
            readers.order(job, path, low, self.losses.count);
        }
        Ok((readers.ordered() > 0).then_some(all))
    }

    /// Applies a folder that a reader is done with.
    fn take_folder(
        &mut self,
        index: &mut impl IndexAccess,
        done: Done,
        now_ft: i64,
    ) -> Result<ListingOutcome> {
        let now = self.now();
        let listing = match done.read {
            // As in `read`.
            _ if done.losses != self.losses.count || self.stopping() => None,
            None => return self.read(index, done.job, false, now_ft),
            Some(read) => self.listing_of(read),
        };
        let Some(listing) = listing else {
            self.sync.give_up(done.job.id, now);
            return Ok(ListingOutcome::default());
        };
        if done.job.of_all
            && let Some(pace) = &mut self.pace
        {
            pace.done(now);
        }
        Ok(index.with(|ix| self.sync.apply(ix, done.job.id, listing, now_ft, now)))
    }

    /// Hands the changes there are to [`TreeSync`], waiting up to `wait` for
    /// the first: all of them, or [`MOST_READS`] buffers when they keep coming.
    fn drain(&mut self, index: &mut impl IndexAccess, wait: Duration) -> Result<()> {
        let mut wait = wait.max(self.new_name_wait());
        let mut reads = 0;
        while !self.stopping() && (reads < MOST_READS || self.sync.awaits_new_name()) {
            reads += 1;
            if !self.take_changes(index, wait)? {
                break;
            }
            wait = self.new_name_wait();
        }
        self.expand_short_names(index);
        Ok(())
    }

    /// Waits for the rename the last folder was closed for. The next folder
    /// could be in its way again, and may not be found by its old path.
    fn let_through(&mut self, index: &mut impl IndexAccess) -> Result<()> {
        let end = Instant::now() + NEW_NAME_WAIT;
        if self.waited_for {
            self.last_wait = Some(Instant::now());
        }
        while self.waited_for && !self.stopping() {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            self.drain(index, left)?;
        }
        self.waited_for = false;
        Ok(())
    }

    /// [`Self::drain`] for while a folder is open: it never waits, as nobody
    /// can rename a folder above that one meanwhile. A rename's second half
    /// and short names are left to the drain that follows the listing.
    fn drain_while_listing(&mut self, index: &mut impl IndexAccess) -> Result<()> {
        for _ in 0..MOST_READS {
            if self.stopping() || !self.take_changes(index, Duration::ZERO)? {
                break;
            }
        }
        Ok(())
    }

    fn new_name_wait(&self) -> Duration {
        if self.sync.awaits_new_name() {
            NEW_NAME_WAIT
        } else {
            Duration::ZERO
        }
    }

    /// Hands one buffer of changes to [`TreeSync`]; `false` when none came
    /// within `wait`.
    fn take_changes(&mut self, index: &mut impl IndexAccess, wait: Duration) -> Result<bool> {
        let Some(changes) = read_changes(&mut self.watch, wait)? else {
            return Ok(false);
        };
        self.pulse.beat();
        self.take_in(index, changes);
        Ok(true)
    }

    fn take_in(&mut self, index: &mut impl IndexAccess, changes: Changes) {
        let now = self.now();
        match changes {
            Ok(changes) => {
                self.losses.changed(now);
                self.waited_for &= !changes
                    .iter()
                    .any(|c| matches!(c.action, Action::RenamedNew | Action::Removed));
                index.with(|ix| self.sync.on_changes(ix, &changes, now));
            }
            Err(why) => {
                self.losses.lost(now);
                tracing::warn!(volume = %self.state.mount_prefix(), why, "changes were lost; every folder will be read again");
            }
        }
    }

    /// Reports again, by its long name, a change that named a folder by its
    /// short one.
    fn expand_short_names(&mut self, index: &mut impl IndexAccess) {
        let long: Vec<Change> = self
            .sync
            .take_short_names()
            .into_iter()
            .filter_map(|short| with_long_names(&self.root, &short, goz_winfs::long_path))
            .map(|path| Change {
                action: Action::Added,
                path,
            })
            .collect();
        if !long.is_empty() {
            let now = self.now();
            index.with(|ix| self.sync.on_changes(ix, &long, now));
            self.sync.take_short_names();
        }
    }

    fn path_of(&self, rel: &[u8]) -> Vec<u16> {
        join(&self.root, rel)
    }

    /// Reads one folder, at `low` priority if it can; `None` when that was
    /// given up. An error is the watch's.
    fn list(
        &mut self,
        index: &mut impl IndexAccess,
        rel: &[u8],
        low: bool,
    ) -> Result<Option<Listing>> {
        let path = self.path_of(rel);
        let mut read = None;
        let enough = self.gave_way.is_some_and(|(times, since)| {
            times >= GIVE_WAY_AT_MOST && since.elapsed() >= GIVE_WAY_FOR
        });
        if !enough {
            read = self.list_giving_way(index, &path, low)?;
        }
        let read = match read {
            Some(read) => read,
            None => self.list_plainly(index, &path)?,
        };
        Ok(self.listing_of(read))
    }

    /// What a read says of its folder; `None` when that is nothing.
    fn listing_of(&self, read: FolderRead) -> Option<Listing> {
        Some(match read {
            FolderRead::GivenUp | FolderRead::Wanted => return None,
            FolderRead::All(entries) => Listing::Entries(entries),
            FolderRead::Failed(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Listing::Gone
            }
            FolderRead::Failed(e) => {
                tracing::debug!(volume = %self.state.mount_prefix(), error = %e, "a folder could not be read; trying it again later");
                Listing::Failed
            }
        })
    }

    /// Lists a folder until somebody waits for it to be closed. `None` when it
    /// cannot be listed this way; the plain listing then says what is wrong
    /// with it, if anything is.
    fn list_giving_way(
        &mut self,
        index: &mut impl IndexAccess,
        path: &[u16],
        low: bool,
    ) -> Result<Option<FolderRead>> {
        let Ok(mut folder) = DirList::open(path) else {
            return Ok(None);
        };
        if low {
            folder.low_priority();
        }
        let (mut drained, losses) = (Instant::now(), self.losses.count);
        let read = read_guarded(&mut folder, low, || {
            self.keep_up(index, &mut drained, losses)
        });
        match read {
            Ok(Some(FolderRead::All(_))) => self.gave_way = None,
            Ok(Some(FolderRead::Wanted)) => {
                let (times, since) = self.gave_way.unwrap_or((0, Instant::now()));
                self.gave_way = Some((times + 1, since));
            }
            _ => {}
        }
        self.waited_for = folder.close();
        read
    }

    /// Lists a folder as any program does, which blocks renames above it.
    fn list_plainly(&mut self, index: &mut impl IndexAccess, path: &[u16]) -> Result<FolderRead> {
        self.gave_way = None;
        let folder = match std::fs::read_dir(OsString::from_wide(path)) {
            Ok(folder) => folder,
            Err(e) => return Ok(FolderRead::Failed(e)),
        };
        let mut entries = Vec::new();
        let losses = self.losses.count;
        let mut drained = Instant::now();
        for entry in folder {
            if entries.len() % 64 == 0 && !self.keep_up(index, &mut drained, losses)? {
                return Ok(FolderRead::GivenUp);
            }
            match entry.and_then(|e| listed(&e)) {
                Ok(e) => entries.push(e),
                Err(e) => return Ok(FolderRead::Failed(e)),
            }
        }
        Ok(FolderRead::All(entries))
    }

    /// Takes in changes during a listing every [`DRAIN_EVERY`]; `false` when
    /// the listing has become pointless.
    ///
    /// A folder can hold a million files on a slow disk. Changes go on
    /// meanwhile: unread, they would overflow the watch, and one folder could
    /// keep the volume from ever being read to the end.
    fn keep_up(
        &mut self,
        index: &mut impl IndexAccess,
        drained: &mut Instant,
        losses: u64,
    ) -> Result<bool> {
        if drained.elapsed() < DRAIN_EVERY {
            return Ok(true);
        }
        self.pulse.beat();
        self.check_mounted()?;
        self.drain_while_listing(index)?;
        self.publish_status();
        *drained = Instant::now();
        Ok(!self.stopping() && self.losses.count == losses)
    }

    /// Has every folder read again, into the index as it is.
    fn read_all(&mut self) {
        self.reading_all = Some(Instant::now());
        let now = self.now();
        self.sync.resync(&self.state.index.read(), now);
    }

    /// Brings the optional columns in line with the options. One switched off
    /// is freed at once; one switched on is filled by reading every folder.
    fn follow_columns(&mut self, want: Columns) {
        if self.state.index.read().columns() == want {
            return;
        }
        tail::switch_columns(self.state, want);
        let settled = self.state.index.read().settled_columns();
        let unfilled = want.minus(settled).with(Column::RecentChange, false);
        if !unfilled.is_empty() {
            self.state.column_build.lock().building = unfilled;
            self.read_all();
        }
    }

    /// Lets queries read the optional columns from the index once every folder
    /// has been read since they were switched on.
    fn settle_columns(&self) {
        if !self.sync.is_built() || self.sync.unread_folders() > 0 {
            return;
        }
        let unsettled = {
            let index = self.state.index.read();
            index.columns().minus(index.settled_columns())
        };
        if unsettled.is_empty() {
            return;
        }
        let mut index = self.state.index.write();
        for c in unsettled.iter() {
            index.settle_column(c);
        }
        drop(index);
        *self.state.column_build.lock() = ColumnBuild::default();
    }

    fn end_read_all(&mut self) {
        if let Some(began) = self.reading_all.take() {
            let mut walk = self.state.walk.lock();
            walk.scanned_ft = Some(now_filetime());
            walk.scan_ms = began.elapsed().as_millis() as u64;
            self.all_read = true;
            self.at_once = false;
            // One asked for during the first read.
            self.state.rescan_asked.store(false, Ordering::Release);
        }
    }

    fn log_read(&self, what: &str) {
        let elapsed_ms = self.state.walk.lock().scan_ms;
        tracing::info!(
            volume = %self.state.mount_prefix(),
            filesystem = %self.state.filesystem,
            entries = self.state.index.read().len(),
            elapsed_ms,
            "{what}"
        );
    }

    /// The phase the volume is in now.
    fn phase(&self) -> VolumePhase {
        phase_of(
            self.sync.backlog_age(self.now()),
            self.sync.failed_in_a_row() > 0,
            self.losses.waiting() || self.reading_all.is_some() || self.sync.unread_folders() > 0,
        )
    }

    fn publish_status(&self) {
        let phase = self.phase();
        // Until there is an index the volume is `Bootstrapping`.
        if self.state.indexed.load(Ordering::Acquire) && *self.state.phase.read() != phase {
            tracing::debug!(volume = %self.state.mount_prefix(), ?phase, "phase changed");
            *self.state.phase.write() = phase;
        }
        let mut walk = self.state.walk.lock();
        walk.changes_lost = self.losses.count;
        walk.pending_folders = self.sync.pending_folders() as u64;
        walk.unread_folders = self.sync.unread_folders() as u64;
        let (read, of) = match self.reading_all {
            Some(_) => self.sync.progress(),
            None => (0, 0),
        };
        (walk.read_folders, walk.of_folders) = (read as u64, of as u64);
        walk.paused = self.state.paused.load(Ordering::Relaxed);
    }
}

fn join(root: &[u16], rel: &[u8]) -> Vec<u16> {
    let mut path = root.to_vec();
    path.extend(wtf8::to_utf16(rel));
    path
}

/// `rel`, a path below `root`, with its short names made long as `long_path`
/// says, as far as it still exists: what was deleted has no long name left,
/// but the folder it was in does. `None` when that changes nothing.
fn with_long_names(
    root: &[u16],
    rel: &[u8],
    long_path: impl Fn(&[u16]) -> Option<Vec<u16>>,
) -> Option<Vec<u8>> {
    let mut end = rel.len();
    loop {
        if let Some(long) = long_path(&join(root, &rel[..end])) {
            let mut path = Vec::new();
            wtf8::from_utf16(long.strip_prefix(root)?, &mut path);
            path.extend_from_slice(&rel[end..]);
            return (path != rel).then_some(path);
        }
        end = rel[..end].iter().rposition(|&b| b == b'\\')?;
    }
}

/// An entry as its folder lists it, not another read of the disk.
fn listed(entry: &std::fs::DirEntry) -> io::Result<ListedEntry> {
    let units: Vec<u16> = entry.file_name().encode_wide().collect();
    let mut name = Vec::with_capacity(units.len());
    wtf8::from_utf16(&units, &mut name);
    let meta = entry.metadata()?;
    Ok(ListedEntry {
        name_lossy: std::str::from_utf8(&name).is_err(),
        name,
        stat: StatInfo {
            size: meta.file_size(),
            mtime: meta.last_write_time() as i64,
            ctime: meta.creation_time() as i64,
            atime: meta.last_access_time() as i64,
            attributes: meta.file_attributes(),
        },
    })
}

/// The phase of a volume whose oldest unread change is `backlog` ms old.
/// `failing`: the last folder read could not be. `incomplete`: folders are
/// missing from the index, or all are to be read again.
fn phase_of(backlog: Option<u64>, failing: bool, incomplete: bool) -> VolumePhase {
    let behind = backlog.is_some_and(|age| age > CATCH_UP_GRACE);
    if behind && failing {
        VolumePhase::Offline
    } else if behind || failing || incomplete {
        VolumePhase::Rescanning
    } else {
        VolumePhase::Live
    }
}

/// When a folder of a read of every folder is read at low priority.
///
/// Windows serves such a read when the disk has nothing else to do, which on a
/// busy one can be hardly ever. So a second after the last folder was done the
/// next is read at normal priority, and the whole read comes to an end.
struct Pace {
    /// When the last folder was done, in ms.
    done: u64,
}

impl Pace {
    const NOT_DONE_FOR: u64 = 1_000;

    fn new(now: u64) -> Self {
        Self { done: now }
    }

    fn done(&mut self, now: u64) {
        self.done = now;
    }

    fn low(&self, now: u64) -> bool {
        now - self.done < Self::NOT_DONE_FOR
    }
}

/// When every folder is read again after changes were lost.
///
/// Changes are lost when something writes heavily, a backup most likely, and
/// reading every folder meanwhile would fight it for the disk and could lose
/// more. So it waits for quiet, though not for ever; and each loss soon after
/// the last read waits longer, so a disk that is always busy is not read
/// without end. Times are in ms, and starting values, not measured ones.
#[derive(Default)]
struct LossPolicy {
    /// Losses so far.
    count: u64,
    /// The first loss not yet made good.
    since: Option<u64>,
    last_change: u64,
    not_before: u64,
    pause: u64,
}

impl LossPolicy {
    const QUIET: u64 = 30_000;
    const QUIET_AT_MOST: u64 = 10 * 60_000;
    /// The pause after a read, doubled by each loss that follows within
    /// [`Self::FORGET`] of it.
    const PAUSE: u64 = 5 * 60_000;
    const PAUSE_AT_MOST: u64 = 4 * 3_600_000;
    const FORGET: u64 = 24 * 3_600_000;

    fn lost(&mut self, now: u64) {
        self.count += 1;
        self.since.get_or_insert(now);
        self.last_change = now;
    }

    fn changed(&mut self, now: u64) {
        self.last_change = now;
    }

    fn waiting(&self) -> bool {
        self.since.is_some()
    }

    /// Whether to read every folder now; says so once per loss.
    fn take_due(&mut self, now: u64) -> bool {
        let Some(since) = self.since else {
            return false;
        };
        let quiet = now - self.last_change >= Self::QUIET || now - since >= Self::QUIET_AT_MOST;
        if !quiet || now < self.not_before {
            return false;
        }
        self.since = None;
        self.pause = if self.pause == 0 || now - self.not_before >= Self::FORGET {
            Self::PAUSE
        } else {
            (self.pause * 2).min(Self::PAUSE_AT_MOST)
        };
        self.not_before = now + self.pause;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicU32;

    use goz_core::types::Frn;

    /// A folder that stands in for a volume. NTFS, but what is under test is
    /// the same: `goz_core::treesync` covers how FAT reports changes.
    struct Volume {
        dir: PathBuf,
        state: Arc<VolumeState>,
        tail: Option<TailHandle>,
        /// Where its index is saved, and the folder that is in.
        store: Arc<Store>,
        saved: PathBuf,
        /// The option `save_fat_index`, as the tail sees it.
        saving: Arc<AtomicBool>,
    }

    impl Volume {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let name = format!(
                "goz-walk-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let dir = std::env::temp_dir().join(name);
            fs::create_dir_all(dir.join("docs").join("deep")).unwrap();
            fs::write(dir.join("docs").join("deep").join("inner.txt"), "12345").unwrap();
            fs::write(dir.join("docs").join("a.txt"), "1").unwrap();
            let root = format!(r"\\?\{}\", dir.display());
            let saved = dir.with_extension("saved");
            Self {
                dir,
                state: Self::found(&root),
                tail: None,
                store: Arc::new(Store::new(Some(saved.join("index")), || true)),
                saved,
                saving: Arc::new(AtomicBool::new(true)),
            }
        }

        fn found(root: &str) -> Arc<VolumeState> {
            Arc::new(VolumeState::found_walked(&goz_winfs::VolumeInfo {
                guid_path: root.into(),
                mounts: vec![r"X:\".into()],
                filesystem: "exFAT".into(),
                ..Default::default()
            }))
        }

        /// Stops the tail and finds the volume anew, as after a start of gozd.
        fn restart(&mut self) {
            self.tail.take().unwrap().shutdown();
            saved_index::save_what_is_left(&self.state, || ());
            self.state = Self::found(&self.state.guid);
        }

        fn saved_files(&self) -> Vec<PathBuf> {
            let files = fs::read_dir(self.saved.join("index")).into_iter().flatten();
            let paths = files.map(|f| f.unwrap().path());
            paths
                .filter(|p| p.extension().unwrap() == saved_index::EXTENSION)
                .collect()
        }

        /// Starts a tail that follows the columns `columns` says.
        fn start(&mut self, columns: impl Fn() -> Columns + Send + 'static) {
            let (state, store) = (self.state.clone(), self.store.clone());
            let saving = self.saving.clone();
            let tail = tail::spawn_thread("X:\\".into(), move |stop, pulse| {
                let options = || {
                    let columns = columns();
                    IndexConfig {
                        index_date_created: columns.contains(Column::DateCreated),
                        save_fat_index: saving.load(Ordering::Relaxed),
                        ..IndexConfig::default()
                    }
                };
                run(&state, &state.guid, stop, pulse, options, &store);
            });
            self.tail = Some(tail.unwrap());
        }

        fn phase(&self) -> VolumePhase {
            self.state.phase.read().clone()
        }

        fn indexed(&self) -> BTreeMap<String, Option<u64>> {
            let index = self.state.index.read();
            index
                .live_entries()
                .filter(|&idx| !index.is_synthetic(idx))
                .map(|idx| {
                    let mut path = Vec::new();
                    index.path_of(idx, &mut path);
                    let e = index.entry(idx);
                    let size = if e.is_dir() { None } else { e.size() };
                    (String::from_utf8(path).unwrap(), size)
                })
                .collect()
        }

        fn on_disk(&self) -> BTreeMap<String, Option<u64>> {
            fn walk(dir: &Path, root: &Path, out: &mut BTreeMap<String, Option<u64>>) {
                for e in fs::read_dir(dir).unwrap() {
                    let e = e.unwrap();
                    let (path, meta) = (e.path(), e.metadata().unwrap());
                    let rel = path.strip_prefix(root).unwrap().to_str().unwrap();
                    out.insert(rel.to_owned(), meta.is_file().then_some(meta.len()));
                    if meta.is_dir() {
                        walk(&path, root, out);
                    }
                }
            }
            let mut out = BTreeMap::new();
            walk(&self.dir, &self.dir, &mut out);
            out
        }

        /// Waits until the volume is live and its index equals the disk.
        fn settle(&self) {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let behind = self.state.walk.lock().pending_folders;
                let live = self.phase() == VolumePhase::Live && behind == 0;
                if live && self.indexed() == self.on_disk() {
                    return;
                }
                if Instant::now() > deadline {
                    assert_eq!(self.indexed(), self.on_disk());
                    panic!("{:?}, {behind} folders waiting", self.phase());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        fn id(&self, path: &str) -> Option<Frn> {
            let index = self.state.index.read();
            index.live_entries().find_map(|idx| {
                let mut p = Vec::new();
                index.path_of(idx, &mut p);
                (p == path.as_bytes()).then(|| index.entry(idx).frn())
            })
        }
    }

    impl Drop for Volume {
        fn drop(&mut self) {
            if let Some(tail) = self.tail.take() {
                tail.shutdown();
            }
            let _ = fs::remove_dir_all(&self.dir);
            let _ = fs::remove_dir_all(&self.saved);
        }
    }

    /// A tail for a test to drive by hand.
    fn tail_of<'a>(
        v: &'a Volume,
        stop: &'a AtomicBool,
        pulse: &'a TailPulse,
        watch_buffer: u32,
    ) -> WalkTail<'a> {
        WalkTail {
            state: &v.state,
            root: v.state.guid.encode_utf16().collect(),
            stop,
            pulse,
            clock: Instant::now(),
            watch: DirWatch::open(&v.state.guid, watch_buffer).unwrap(),
            sync: TreeSync::new(1, TIMING, 0),
            losses: LossPolicy::default(),
            reading_all: None,
            pace: None,
            at_once: false,
            asked_mounted: None,
            gave_way: None,
            waited_for: false,
            last_wait: None,
            readers: READERS,
            all_read: false,
            next_save: Instant::now() + SAVE_EVERY,
            saving: true,
        }
    }

    #[test]
    fn a_volume_is_indexed_then_followed() {
        let mut v = Volume::new();
        assert_eq!(v.phase(), VolumePhase::Bootstrapping);
        v.start(|| Columns::NONE);
        v.settle();
        assert!(v.state.walk.lock().scanned_ft.is_some());
        let docs = v.dir.join("docs");
        let deep = v.id("docs\\deep").unwrap();

        fs::write(docs.join("new.txt"), "123").unwrap();
        fs::write(docs.join("a.txt"), "longer").unwrap();
        v.settle();
        fs::rename(&docs, v.dir.join("papers")).unwrap();
        v.settle();
        assert_eq!(v.id("papers\\deep"), Some(deep), "a rename keeps the ids");
        fs::remove_dir_all(v.dir.join("papers")).unwrap();
        v.settle();
        assert!(v.indexed().is_empty());
    }

    /// A tail started again reads every folder into the index it finds, which
    /// keeps its ids. After a panic that index is not trusted, and the new one
    /// shares no id with it: a page made before names nothing there.
    #[test]
    fn a_tail_started_again_keeps_the_index_unless_it_panicked() {
        let mut v = Volume::new();
        v.start(|| Columns::NONE);
        v.settle();
        let before = v.id("docs").unwrap();
        v.tail.take().unwrap().shutdown();
        fs::write(v.dir.join("missed.txt"), "x").unwrap();
        v.start(|| Columns::NONE);
        v.settle();
        assert_eq!(v.id("docs"), Some(before));

        v.tail.take().unwrap().shutdown();
        v.state.walk_next_id.store(0, Ordering::Release);
        v.start(|| Columns::NONE);
        let deadline = Instant::now() + Duration::from_secs(20);
        while v.id("docs") == Some(before) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        v.settle();
        assert_eq!(v.state.index.read().head_of(before), None);
    }

    /// A volume found again is searchable as it was saved, and says that this
    /// may be old until it has been read again.
    #[test]
    fn a_saved_index_is_served_until_the_volume_has_been_read() {
        let mut v = Volume::new();
        v.start(|| Columns::NONE);
        v.settle();
        fs::write(v.dir.join("new.txt"), "x").unwrap();
        v.settle();
        v.restart();
        let was = v.on_disk();

        let docs = v.dir.join("docs");
        fs::remove_file(v.dir.join("new.txt")).unwrap();
        fs::write(docs.join("later.txt"), "123").unwrap();
        fs::write(docs.join("a.txt"), "longer").unwrap();
        // The steps of `run`, to look at what is served between them.
        let (stop, pulse) = (AtomicBool::new(false), TailPulse::new());
        let place = place_of(&v.state, &v.state.guid, &v.store)
            .unwrap()
            .unwrap();
        let file = place.lock(|| true).unwrap();
        let loaded = load(&place, &file, &v.state, 1, Columns::NONE, || true).unwrap();
        drop(file);
        let next_id = serve(&v.state, loaded);
        assert_eq!(v.indexed(), was);
        assert_eq!(v.phase(), VolumePhase::Rescanning);
        assert!(v.state.walk.lock().scanned_ft.is_some());
        let mut tail = tail_of(&v, &stop, &pulse, WATCH_BUFFER);
        tail.sync = TreeSync::resume(&v.state.index.read(), 1, next_id, TIMING, 0);
        tail.reading_all = Some(Instant::now());
        tail.publish_status();
        assert_eq!(v.phase(), VolumePhase::Rescanning);
        let walk = *v.state.walk.lock();
        assert_eq!((walk.read_folders, walk.of_folders), (0, 3));
        assert!(walk.saved_ft.is_some());
        drop(tail);

        v.state = Volume::found(&v.state.guid);
        v.start(|| Columns::NONE);
        v.settle();
        assert_eq!(v.saved_files().len(), 1);
        assert_eq!(v.state.walk.lock().of_folders, 0);
    }

    /// With some folders chosen nothing else is indexed or saved, and what was
    /// saved for other folders is not used.
    #[test]
    fn only_the_chosen_folders_are_followed_and_saved() {
        let mut v = Volume::new();
        fs::create_dir(v.dir.join("private")).unwrap();
        fs::write(v.dir.join("private").join("secret.txt"), "x").unwrap();
        v.start(|| Columns::NONE);
        v.settle();
        v.restart();
        let holds_secret = |v: &Volume| {
            let file = fs::read(&v.saved_files()[0]).unwrap();
            file.windows(6).any(|w| w == b"secret")
        };
        assert!(holds_secret(&v));

        let wait_for = |v: &Volume, want: &[&str]| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while v.phase() != VolumePhase::Live || !v.indexed().keys().eq(want) {
                let now = v.indexed();
                assert!(Instant::now() < deadline, "{want:?}, not {now:?}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let chosen = |v: &Volume| {
            let found = Arc::into_inner(Volume::found(&v.state.guid)).unwrap();
            Arc::new(VolumeState {
                only: vec![r"DOCS\deep".into()],
                ..found
            })
        };
        let all = [
            "docs",
            r"docs\deep",
            r"docs\deep\inner.txt",
            r"docs\deep\secret.txt",
        ];
        v.state = chosen(&v);
        v.start(|| Columns::NONE);
        wait_for(&v, &all[..3]);
        let from = v.dir.join("private").join("secret.txt");
        let to = v.dir.join("docs").join("deep").join("secret.txt");
        fs::rename(&from, &to).unwrap();
        wait_for(&v, &all);
        fs::rename(&to, &from).unwrap();
        wait_for(&v, &all[..3]);
        v.restart();
        assert!(!holds_secret(&v));

        // Another choice of folders has the file deleted.
        for (state, used) in [
            (chosen(&v), true),
            (Volume::found(&v.state.guid), false),
            (chosen(&v), false),
        ] {
            let place = place_of(&state, &state.guid, &v.store).unwrap().unwrap();
            let file = place.lock(|| true).unwrap();
            let loaded = load(&place, &file, &state, 1, Columns::NONE, || true);
            assert_eq!(loaded.is_some(), used);
        }
    }

    /// Nothing is written for a volume that did not change, and a file that is
    /// no good is as none.
    #[test]
    fn a_saved_index_is_replaced_only_by_a_newer_one() {
        let mut v = Volume::new();
        v.start(|| Columns::NONE);
        v.settle();
        v.restart();
        let files = v.saved_files();
        let [file] = &files[..] else {
            panic!("{files:?}");
        };
        let first = fs::read(file).unwrap();
        v.start(|| Columns::NONE);
        v.settle();
        v.restart();
        assert_eq!(fs::read(file).unwrap(), first);

        for bad in [&b"noise"[..], &first[..first.len() / 2]] {
            fs::write(file, bad).unwrap();
            v.start(|| Columns::NONE);
            v.settle();
            v.restart();
            assert!(fs::read(file).unwrap().len() >= first.len());
        }
    }

    /// An index that changed is saved now and then while it is followed.
    #[test]
    fn a_changed_index_is_saved_when_it_is_time() {
        let v = Volume::new();
        let (stop, pulse) = (AtomicBool::new(false), TailPulse::new());
        *v.state.saved.lock() = place_of(&v.state, &v.state.guid, &v.store).unwrap();
        let mut tail = tail_of(&v, &stop, &pulse, WATCH_BUFFER);
        assert!(tail.build(Columns::NONE).unwrap());
        let mut index = tail.state;
        tail.save_if_due(&mut index).unwrap();
        assert!(!saved_index::is_unsaved(&v.state), "after the first read");

        while tail
            .take_changes(&mut index, Duration::from_millis(300))
            .unwrap()
        {}
        fs::remove_file(v.dir.join("docs").join("a.txt")).unwrap();
        tail.drain(&mut index, Duration::from_secs(5)).unwrap();
        assert!(saved_index::is_unsaved(&v.state));
        tail.save_if_due(&mut index).unwrap();
        assert!(saved_index::is_unsaved(&v.state), "not yet");

        // What happens while it is written is held back, and then not lost.
        let held = fs::read_dir(v.dir.join("docs")).unwrap().count();
        fs::create_dir(v.dir.join("papers")).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        tail.next_save = Instant::now();
        tail.save_if_due(&mut index).unwrap();
        assert!(!saved_index::is_unsaved(&v.state));
        while tail.step(&mut index, 1).unwrap().is_some() || tail.sync.pending_folders() > 0 {}
        assert_eq!(v.indexed(), v.on_disk());
        assert_eq!(held, 1);
    }

    /// What was deleted for good stays so, though the index was on its way to
    /// the file, and a tail started later may save it again.
    #[test]
    fn a_forgotten_index_is_not_brought_back() {
        let mut v = Volume::new();
        v.start(|| Columns::NONE);
        v.settle();
        v.tail.take().unwrap().shutdown();
        v.state.saved_generation.store(u64::MAX, Ordering::Release);
        let place = v.state.saved.lock().clone().unwrap();
        std::thread::scope(|scope| {
            let file = place.lock(|| true).unwrap();
            let mut forgets = false;
            let saved = place.save(&file, &v.state, || {
                if !forgets {
                    scope.spawn(|| place.forget());
                    while place.wanted() {
                        std::thread::yield_now();
                    }
                    forgets = true;
                }
                true
            });
            assert_eq!(saved.unwrap(), saved_index::Save::Left);
            drop(file);
        });
        assert!(v.saved_files().is_empty());
        saved_index::save_what_is_left(&v.state, || ());
        assert!(v.saved_files().is_empty());

        v.state = Volume::found(&v.state.guid);
        v.start(|| Columns::NONE);
        v.settle();
        v.restart();
        assert_eq!(v.saved_files().len(), 1);
        v.store.forget_unless(|of| of.filesystem == "exFAT");
        assert_eq!(v.saved_files().len(), 1);
        v.store.forget_unless(|_| false);
        assert!(v.saved_files().is_empty());
    }

    /// Switching saving off deletes the file, and on again writes it without
    /// waiting for the hour: the disk may be unplugged before.
    #[test]
    fn saving_switched_on_again_saves_at_once() {
        let mut v = Volume::new();
        v.start(|| Columns::NONE);
        v.settle();
        let until_files = |n: usize| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while v.saved_files().len() != n {
                assert!(Instant::now() < deadline, "{n} saved");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        until_files(1);
        v.saving.store(false, Ordering::Relaxed);
        std::thread::sleep(IDLE_POLL * 3);
        v.store.forget_unless(|_| false);
        std::thread::sleep(IDLE_POLL * 3);
        until_files(0);
        v.saving.store(true, Ordering::Relaxed);
        until_files(1);
    }

    /// A panic leaves an index that may be half changed: it is not saved.
    #[test]
    fn what_a_panic_left_is_not_saved() {
        let mut v = Volume::new();
        v.start(|| Columns::NONE);
        v.settle();
        v.tail.take().unwrap().shutdown();
        v.store.forget_unless(|_| false);
        *v.state.saved.lock() = place_of(&v.state, &v.state.guid, &v.store).unwrap();
        v.state.saved_generation.store(u64::MAX, Ordering::Release);
        v.state.walk_next_id.store(0, Ordering::Release);
        saved_index::save_what_is_left(&v.state, || ());
        assert!(v.saved_files().is_empty());
    }

    /// A folder nobody may read keeps a volume from claiming to be complete,
    /// and a tail started again does not lose what the index has of it.
    #[test]
    fn a_folder_that_cannot_be_read_is_neither_hidden_nor_lost() {
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let mut v = Volume::new();
        let docs = v.dir.join("docs");
        let lock = || {
            fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(&docs)
                .unwrap()
        };
        let read_but_one = |v: &Volume| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while v.state.walk.lock().unread_folders != 1 {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_ne!(v.phase(), VolumePhase::Live);
        };
        let locked = lock();
        v.start(|| Columns::NONE);
        read_but_one(&v);
        assert_eq!(v.id("docs\\a.txt"), None);
        drop(locked);
        v.settle();

        v.tail.take().unwrap().shutdown();
        let locked = lock();
        v.start(|| Columns::NONE);
        read_but_one(&v);
        assert!(v.id("docs\\deep\\inner.txt").is_some());
        drop(locked);
        v.settle();
    }

    #[test]
    fn a_column_switched_on_is_filled_and_one_switched_off_is_freed() {
        static ON: AtomicBool = AtomicBool::new(false);
        let created = || Columns::NONE.with(Column::DateCreated, ON.load(Ordering::Relaxed));
        let mut v = Volume::new();
        v.start(created);
        v.settle();
        let id = v.id("docs\\a.txt").unwrap();
        for on in [true, false] {
            ON.store(on, Ordering::Relaxed);
            let deadline = Instant::now() + Duration::from_secs(20);
            while v.state.index.read().settled_columns() != created() {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            let index = v.state.index.read();
            let idx = index.head_of(id).expect("the ids stay");
            assert_eq!(index.entry(idx).ctime().is_some(), on);
        }
    }

    /// A folder that cannot be watched is no volume to serve as complete.
    #[test]
    fn a_volume_that_cannot_be_watched_is_offline() {
        let mut v = Volume::new();
        fs::remove_dir_all(&v.dir).unwrap();
        v.start(|| Columns::NONE);
        let deadline = Instant::now() + Duration::from_secs(20);
        while !v.tail.as_ref().unwrap().is_finished() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(v.phase(), VolumePhase::Offline);
    }

    /// After changes are lost the volume says so until every folder has been
    /// read again, and is right after that.
    #[test]
    fn lost_changes_are_made_good() {
        let v = Volume::new();
        let (stop, pulse) = (AtomicBool::new(false), TailPulse::new());
        let mut tail = tail_of(&v, &stop, &pulse, 512);
        assert!(tail.build(Columns::NONE).unwrap());
        assert_eq!(v.phase(), VolumePhase::Live);

        for i in 0..200 {
            fs::write(
                v.dir.join("docs").join(format!("a rather long name {i}")),
                "x",
            )
            .unwrap();
        }
        let mut index = tail.state;
        tail.drain(&mut index, Duration::from_millis(200)).unwrap();
        assert!(tail.losses.count > 0);
        assert_eq!(tail.phase(), VolumePhase::Rescanning);

        tail.losses.since = None;
        tail.read_all();
        assert_eq!(tail.phase(), VolumePhase::Rescanning);
        while !tail.sync.is_built() {
            tail.step(&mut index, 1).unwrap();
        }
        tail.end_read_all();
        assert_eq!(tail.phase(), VolumePhase::Live);
        assert_eq!(v.indexed(), v.on_disk());
    }

    /// With a folder open nothing waits for a rename's second half, and the
    /// first is not taken for a removal: the drain after it gets the other.
    #[test]
    fn half_a_rename_is_kept_while_a_folder_is_open() {
        let v = Volume::new();
        let (stop, pulse) = (AtomicBool::new(false), TailPulse::new());
        let mut tail = tail_of(&v, &stop, &pulse, WATCH_BUFFER);
        assert!(tail.build(Columns::NONE).unwrap());
        let docs = v.id("docs").unwrap();
        // What made the folder may still be reported, and would end the wait.
        let mut index = tail.state;
        while tail
            .take_changes(&mut index, Duration::from_millis(300))
            .unwrap()
        {}
        let half = |action, path: &str| Change {
            action,
            path: path.into(),
        };
        let now = tail.now();
        index.with(|ix| {
            tail.sync
                .on_changes(ix, &[half(Action::RenamedOld, "docs")], now);
        });
        let began = Instant::now();
        tail.drain_while_listing(&mut index).unwrap();
        assert!(began.elapsed() < NEW_NAME_WAIT);
        assert!(tail.sync.awaits_new_name());
        tail.drain(&mut index, Duration::ZERO).unwrap();
        let waited = began.elapsed();
        assert!(tail.sync.awaits_new_name(), "ended by a change: {waited:?}");
        // Windows may end a wait up to a clock tick early.
        let least = NEW_NAME_WAIT - Duration::from_millis(16);
        assert!(waited >= least, "but after it, one does: {waited:?}");
        index.with(|ix| {
            tail.sync
                .on_changes(ix, &[half(Action::RenamedNew, "papers")], now);
        });
        assert_eq!(v.id("papers"), Some(docs));
    }

    /// Both ways to list a folder tell the same of it.
    #[test]
    fn a_folder_reads_the_same_either_way() {
        let v = Volume::new();
        let docs = v.dir.join("docs");
        for i in 0..1500 {
            fs::write(docs.join(format!("a rather long name ığüş {i}")), "x").unwrap();
        }
        fs::write(docs.join("big"), vec![0; 70_000]).unwrap();
        let odd = OsString::from_wide(&[0x61, 0xD800, 0x62]);
        fs::write(docs.join(odd), "x").unwrap();
        let mut hidden = fs::OpenOptions::new();
        hidden.write(true).create(true).attributes(2);
        hidden.open(docs.join("hidden")).unwrap();

        let (stop, pulse) = (AtomicBool::new(false), TailPulse::new());
        let mut tail = tail_of(&v, &stop, &pulse, WATCH_BUFFER);
        let mut index = tail.state;
        for folder in ["docs", "docs\\deep", ""] {
            let path = tail.path_of(folder.as_bytes());
            let mut both = || {
                let guarded = tail.list_giving_way(&mut index, &path, true).unwrap();
                let plain = tail.list_plainly(&mut index, &path).unwrap();
                let (Some(FolderRead::All(guarded)), FolderRead::All(plain)) = (guarded, plain)
                else {
                    panic!("{folder} was not read");
                };
                (format!("{guarded:?}"), format!("{plain:?}"))
            };
            // Another program, or the first listing, may change a date between
            // the two. What they tell differently stays different.
            let same = (0..5).any(|_| {
                let (guarded, plain) = both();
                guarded == plain
            });
            if !same {
                let (guarded, plain) = both();
                assert_eq!(guarded, plain);
            }
        }
        // Listed though somebody waits, once that has gone on for too long.
        tail.gave_way = Some((GIVE_WAY_AT_MOST, Instant::now() - GIVE_WAY_FOR));
        assert!(tail.list(&mut index, b"docs", false).unwrap().is_some());
        assert_eq!(tail.gave_way, None);
        for gone in ["none", "docs\\a.txt"] {
            let listing = tail.list(&mut index, gone.as_bytes(), false).unwrap();
            assert!(matches!(listing, Some(Listing::Gone)), "{gone}");
        }
    }

    /// A folder is renamed again and again while those below it are read all
    /// the time. Hardly a rename is refused (none can be ruled out: see
    /// `DirList::open`), and every reading ends.
    #[test]
    fn a_rename_is_let_through_while_folders_below_are_read() {
        const RENAMES: u32 = 200;
        let v = Volume::new();
        let (docs, papers) = (v.dir.join("docs"), v.dir.join("papers"));
        for i in 0..3000 {
            let name = format!("a rather long name {i}");
            fs::write(docs.join("deep").join(name), "").unwrap();
        }
        for i in 0..100 {
            fs::create_dir(docs.join(format!("small {i}"))).unwrap();
        }
        let (stop, pulse) = (AtomicBool::new(false), TailPulse::new());
        let mut tail = tail_of(&v, &stop, &pulse, WATCH_BUFFER);
        assert!(tail.build(Columns::NONE).unwrap());
        let mut index = tail.state;
        let refused = std::thread::scope(|scope| {
            let renames = scope.spawn(|| {
                let (mut from, mut to) = (&docs, &papers);
                let mut refused = 0;
                for _ in 0..RENAMES {
                    std::thread::sleep(Duration::from_millis(5));
                    match fs::rename(from, to) {
                        Ok(()) => (from, to) = (to, from),
                        Err(_) => refused += 1,
                    }
                }
                refused
            });
            while !renames.is_finished() {
                tail.read_all();
                while !tail.sync.is_built() {
                    tail.step(&mut index, 1).unwrap();
                }
            }
            renames.join().unwrap()
        });
        assert!(refused <= RENAMES / 20, "{refused} of {RENAMES} refused");
        tail.read_all();
        while tail.step(&mut index, 1).unwrap().is_some() {}
        assert_eq!(v.indexed(), v.on_disk());
    }

    /// A tree of `folders` folders, three deep, with a few files in each.
    fn many_folders(v: &Volume, folders: usize) {
        for i in 0..folders {
            let (a, b) = (format!("a{}", i % 7), format!("b{}", i % 31));
            let dir = v.dir.join("docs").join(a).join(b).join(format!("c{i}"));
            fs::create_dir_all(&dir).unwrap();
            for j in 0..i % 4 {
                fs::write(dir.join(format!("file {j}")), vec![0; i]).unwrap();
            }
        }
    }

    #[test]
    fn the_first_read_finds_the_same_however_many_read() {
        let v = Volume::new();
        many_folders(&v, 600);
        for readers in [1, 2, READERS] {
            let (stop, pulse) = (AtomicBool::new(false), TailPulse::new());
            let mut tail = tail_of(&v, &stop, &pulse, WATCH_BUFFER);
            tail.readers = readers;
            assert!(tail.build(Columns::NONE).unwrap());
            assert_eq!(v.phase(), VolumePhase::Live);
            assert_eq!(v.indexed(), v.on_disk(), "{readers}");
            assert_eq!(v.state.walk.lock().unread_folders, 0);
        }
    }

    /// The folder everything is in is renamed while many below it are open:
    /// each rename waits for all of them, and the index ends up right.
    #[test]
    fn a_rename_is_let_through_during_the_first_read() {
        let v = Volume::new();
        many_folders(&v, 1500);
        let (docs, papers) = (v.dir.join("docs"), v.dir.join("papers"));
        let (mut renamed, mut refused) = (0, 0);
        for _ in 0..10 {
            let (stop, pulse) = (AtomicBool::new(false), TailPulse::new());
            let mut tail = tail_of(&v, &stop, &pulse, WATCH_BUFFER);
            let done = AtomicBool::new(false);
            std::thread::scope(|scope| {
                let renames = scope.spawn(|| {
                    let (mut from, mut to) = (&docs, &papers);
                    let mut counts = (0, 0);
                    while !done.load(Ordering::Relaxed) || from != &docs {
                        std::thread::sleep(Duration::from_millis(15));
                        match fs::rename(from, to) {
                            Ok(()) => {
                                counts.0 += 1;
                                (from, to) = (to, from);
                            }
                            Err(_) => counts.1 += 1,
                        }
                    }
                    counts
                });
                let built = tail.build(Columns::NONE);
                done.store(true, Ordering::Relaxed);
                assert!(built.unwrap());
                let counts = renames.join().unwrap();
                (renamed, refused) = (renamed + counts.0, refused + counts.1);
            });
            let mut index = tail.state;
            while tail.sync.backlog_age(tail.now()).is_some() {
                tail.drain(&mut index, Duration::from_millis(20)).unwrap();
                tail.step(&mut index, 1).unwrap();
            }
            tail.drain(&mut index, Duration::from_millis(300)).unwrap();
            while tail.sync.backlog_age(tail.now()).is_some() {
                tail.step(&mut index, 1).unwrap();
            }
            assert_eq!(v.indexed(), v.on_disk());
        }
        println!("{renamed} renames, {refused} refused");
        assert!(renamed >= 20);
        assert!(refused <= renamed / 4, "{refused} refused, {renamed} not");
    }

    #[test]
    fn a_first_read_by_many_stops_when_told() {
        let v = Volume::new();
        many_folders(&v, 600);
        let (stop, pulse) = (AtomicBool::new(false), TailPulse::new());
        let mut tail = tail_of(&v, &stop, &pulse, WATCH_BUFFER);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(5));
                stop.store(true, Ordering::Relaxed);
            });
            assert!(!tail.build(Columns::NONE).unwrap());
        });
        assert!(!v.state.indexed.load(Ordering::Acquire));
        // Nothing of it is left open.
        fs::rename(v.dir.join("docs"), v.dir.join("papers")).unwrap();
    }

    /// Every folder is read again after changes nobody saw, by one and by
    /// many, and while the folder everything is in keeps being renamed. What
    /// changed gets the time it was found, and nothing else does.
    #[test]
    fn a_later_read_finds_the_same_however_many_read() {
        let v = Volume::new();
        many_folders(&v, 600);
        let columns = Columns::NONE.with(Column::RecentChange, true);
        let (docs, papers) = (v.dir.join("docs"), v.dir.join("papers"));
        for (turn, readers) in [1, 2, READERS, READERS].into_iter().enumerate() {
            let (stop, pulse) = (AtomicBool::new(false), TailPulse::new());
            let mut tail = tail_of(&v, &stop, &pulse, WATCH_BUFFER);
            tail.readers = readers;
            assert!(tail.build(columns).unwrap());
            let missed = format!("missed {turn}.txt");
            let deep = docs.join("a3").join("b3").join("c3");
            fs::write(deep.join(&missed), "x").unwrap();
            fs::remove_dir_all(docs.join("a5").join(format!("b{}", 5 + 7 * turn))).unwrap();
            tail.watch = DirWatch::open(&v.state.guid, WATCH_BUFFER).unwrap();
            assert_ne!(v.indexed(), v.on_disk());

            let (before, scanned) = (now_filetime(), v.state.walk.lock().scanned_ft);
            v.state.rescan_asked.store(true, Ordering::Release);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let deadline = Instant::now() + Duration::from_secs(20);
                    let late = || Instant::now() > deadline;
                    while v.state.walk.lock().scanned_ft == scanned && !late() {
                        if turn == 3 {
                            for (from, to) in [(&docs, &papers), (&papers, &docs)] {
                                while fs::rename(from, to).is_err() && !late() {
                                    std::thread::sleep(Duration::from_millis(5));
                                }
                            }
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    while v.indexed() != v.on_disk() && !late() {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    stop.store(true, Ordering::Relaxed);
                });
                let options = || IndexConfig {
                    index_recent_changes: true,
                    save_fat_index: false,
                    ..IndexConfig::default()
                };
                tail.follow(&options).unwrap();
            });
            assert!(v.state.walk.lock().scanned_ft > scanned, "{readers}");
            assert_eq!(v.indexed(), v.on_disk(), "{readers}");
            let changed = |path: &str| {
                let frn = v.id(path).unwrap();
                let index = v.state.index.read();
                index.entry(index.head_of(frn).unwrap()).rtime()
            };
            let found = changed(&format!(r"docs\a3\b3\c3\{missed}"));
            assert!(found.is_some_and(|ft| ft >= before), "{readers}");
            assert_eq!(changed(r"docs\a3\b3\c3\file 0"), None, "{readers}");
        }
    }

    /// Another thread keeps changing the tree, reusing a few names, while the
    /// tail builds and follows it. Once it stops, the index equals the disk.
    #[test]
    fn a_volume_changed_all_the_time_ends_up_right() {
        let mut v = Volume::new();
        v.start(|| Columns::NONE);
        let mut seed = 11_u64;
        let mut random = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let names = ["a", "b", "c", "é", "docs"];
        let started = Instant::now();
        let mut size = 0;
        for i in 0.. {
            if started.elapsed() > Duration::from_secs(3) {
                break;
            }
            let mut path = || {
                let mut p = v.dir.clone();
                for _ in 0..=random(3) {
                    p.push(names[random(names.len())]);
                }
                p
            };
            let (from, to) = (path(), path());
            // Most fail, as they should: the tree is what the rest make it.
            match i % 6 {
                0 | 1 => drop(fs::create_dir(&from)),
                2 => {
                    size += 1;
                    if !from.is_dir() {
                        let _ = fs::write(&from, vec![0; size]);
                    }
                }
                3 | 4 => drop(fs::rename(&from, &to)),
                _ => drop(fs::remove_dir(&from).or_else(|_| fs::remove_file(&from))),
            }
        }
        v.settle();
    }

    /// A deleted file has no long name, but the folder it was in does.
    #[test]
    fn a_path_gets_long_names_as_far_as_it_exists() {
        let root: Vec<u16> = r"\\?\v\".encode_utf16().collect();
        let long = |rel: &str| {
            let path = with_long_names(&root, rel.as_bytes(), |path| {
                match String::from_utf16(path).unwrap().as_str() {
                    r"\\?\v\LONGFO~1" => Some(r"\\?\v\long folder"),
                    r"\\?\v\LONGFO~1\kept.txt" => Some(r"\\?\v\long folder\kept.txt"),
                    r"\\?\v\a~1" => Some(r"\\?\v\a~1"),
                    _ => None,
                }
                .map(|p| p.encode_utf16().collect())
            });
            path.map(|p| String::from_utf8(p).unwrap())
        };
        let is = |s: &str| Some(s.to_owned());
        assert_eq!(long(r"LONGFO~1\kept.txt"), is(r"long folder\kept.txt"));
        assert_eq!(long(r"LONGFO~1\gone.txt"), is(r"long folder\gone.txt"));
        assert_eq!(long(r"LONGFO~1\gone\too"), is(r"long folder\gone\too"));
        assert_eq!(long("a~1"), None);
        assert_eq!(long(r"GONE~1\x"), None);
    }

    #[test]
    fn the_phase_says_whether_the_index_is_current() {
        use VolumePhase::{Live, Offline, Rescanning};
        let late = Some(CATCH_UP_GRACE + 1);
        assert_eq!(phase_of(None, false, false), Live);
        assert_eq!(phase_of(Some(CATCH_UP_GRACE), false, false), Live);
        assert_eq!(phase_of(Some(0), true, false), Rescanning);
        assert_eq!(phase_of(late, false, false), Rescanning);
        assert_eq!(phase_of(late, true, false), Offline);
        assert_eq!(phase_of(None, false, true), Rescanning);
        // A folder written to all the time is read before it counts as late.
        const { assert!(CATCH_UP_GRACE >= 2 * TIMING.max_delay) };
        // It waits no longer than the supervisor thinks a live tail may.
        const { assert!(IDLE_POLL.as_millis() < 1000) };
    }

    /// A read asked for can be paused: changes are followed meanwhile, and the
    /// volume is not live until it went on and ended.
    #[test]
    fn a_rescan_is_paused_and_resumed() {
        let mut v = Volume::new();
        v.start(|| Columns::NONE);
        v.settle();
        let scanned = || v.state.walk.lock().scanned_ft;
        let first = scanned();
        v.state.paused.store(true, Ordering::Relaxed);
        let until = |what: &str, done: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !done() {
                assert!(Instant::now() < deadline, "{what}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        until("a pause shows with nothing to read", &|| {
            v.state.walk.lock().paused
        });
        v.state.rescan_asked.store(true, Ordering::Release);
        until("the read waits", &|| v.state.walk.lock().of_folders != 0);
        fs::write(v.dir.join("new.txt"), "1").unwrap();
        until("a change is followed", &|| v.indexed() == v.on_disk());
        assert_eq!((v.phase(), scanned()), (VolumePhase::Rescanning, first));
        v.state.paused.store(false, Ordering::Relaxed);
        v.settle();
        assert!(scanned() > first);
    }

    /// The time is the clock's, as a computer asleep does not count.
    #[test]
    fn a_read_of_every_folder_is_due_after_some_hours() {
        let v = Volume::new();
        let (stop, pulse) = (AtomicBool::new(false), TailPulse::new());
        let tail = tail_of(&v, &stop, &pulse, WATCH_BUFFER);
        assert!(!tail.is_scan_older_than(1), "never read, so being read");
        let hours_ago = |h: i64| now_filetime() - h * 3_600 * 10_000_000;
        v.state.walk.lock().scanned_ft = Some(hours_ago(5));
        assert!(tail.is_scan_older_than(5) && !tail.is_scan_older_than(6));
        assert!(!tail.is_scan_older_than(0));
        // So many that they are no FILETIME.
        assert!(!tail.is_scan_older_than(300_000_000));
    }

    /// Low while folders keep getting done, normal once none is for a second.
    #[test]
    fn a_folder_that_waited_is_read_at_normal_priority() {
        let mut p = Pace::new(5_000);
        assert!(p.low(5_000) && p.low(5_999));
        assert!(!p.low(6_000) && !p.low(60_000));
        p.done(60_500);
        assert!(p.low(61_000) && !p.low(61_500));
    }

    #[test]
    fn a_loss_waits_for_quiet_and_each_more_waits_longer() {
        const MIN: u64 = 60_000;
        let mut p = LossPolicy::default();
        assert!(!p.take_due(MIN), "nothing was lost");
        p.lost(MIN);
        p.changed(MIN + 20_000);
        assert!(!p.take_due(MIN + 40_000), "something still writes");
        assert!(p.waiting() && p.take_due(MIN + 50_000));
        assert!(!p.waiting() && !p.take_due(2 * MIN), "once per loss");

        // The next one waits out the pause, and the one after twice that.
        let first = MIN + 50_000;
        p.lost(2 * MIN);
        assert!(!p.take_due(first + LossPolicy::PAUSE - 1));
        assert!(p.take_due(first + LossPolicy::PAUSE));
        let second = first + LossPolicy::PAUSE;
        p.lost(second + 1);
        assert!(!p.take_due(second + 2 * LossPolicy::PAUSE - 1));
        assert!(p.take_due(second + 2 * LossPolicy::PAUSE));

        // Never quiet: it is read all the same in the end.
        let day = 24 * 60 * MIN;
        let at = 3 * day;
        p.lost(at);
        p.changed(at + LossPolicy::QUIET_AT_MOST - 1);
        assert!(!p.take_due(at + LossPolicy::QUIET_AT_MOST - 1));
        assert!(p.take_due(at + LossPolicy::QUIET_AT_MOST));
        assert_eq!(p.pause, LossPolicy::PAUSE, "a day without a loss forgives");
    }
}
