//! The saved indexes of walked volumes: one file each, so that a volume that
//! takes minutes to read is searchable at once after a start. See
//! [`goz_core::index::saved`] for the format.
//!
//! The files are in `index` beside `gozd.ini`, in a folder only administrators
//! and SYSTEM may read: they name files of a disk that may not be attached
//! any more.
//!
//! Every use of a file runs under its lock. Whoever deletes one for good (the
//! volume is not wanted any more) first moves its epoch on, and a writer looks
//! at that right before it puts the new file in place. So an index saved by a
//! volume's last act cannot bring back what was deleted meanwhile.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use goz_core::index::saved::{
    Limits, SavedError, SavedHeader, SavedReader, SavedWriter, VolumeIdentity,
};
use goz_core::index::{Columns, VolumeIndex};
use goz_winfs::{NewFile, VolumeInfo};
use parking_lot::{Mutex, MutexGuard};

use crate::local_clock::now_filetime;
use crate::volume_state::VolumeState;

/// The largest file loaded.
const FILE_AT_MOST: u64 = 2 << 30;

/// How much is written at once. The index is locked for reading only while a
/// piece this long is made, about a millisecond.
const PIECE: usize = 1 << 20;

pub(crate) const EXTENSION: &str = "gozindex";

/// Where the indexes are saved.
pub(crate) struct Store {
    /// `None` saves and loads nothing.
    dir: Option<PathBuf>,
    /// Whether the options want indexes saved.
    on: fn() -> bool,
    slots: Mutex<HashMap<PathBuf, Arc<Slot>>>,
}

struct Slot {
    path: PathBuf,
    /// The volume it is of, unless it is known from the file alone.
    volume: Option<VolumeInfo>,
    /// How often the file was deleted for good.
    epoch: AtomicU64,
    file: Mutex<()>,
}

/// Where one volume's index is saved, as it was when its tail started.
#[derive(Clone)]
pub(crate) struct Place {
    slot: Arc<Slot>,
    epoch: u64,
    on: fn() -> bool,
    identity: VolumeIdentity,
}

/// A saved index, by its header.
pub(crate) struct Saved {
    pub volume: VolumeInfo,
    /// The folders indexed; empty for all.
    pub only: Vec<String>,
    /// A FILETIME.
    pub saved_ft: i64,
    pub place: Place,
}

/// The daemon's store.
pub(crate) fn store() -> &'static Store {
    static STORE: LazyLock<Store> = LazyLock::new(|| {
        Store::new(crate::config::dir().map(|d| d.join("index")), || {
            crate::config::current().save_fat_index
        })
    });
    &STORE
}

impl Store {
    pub(crate) fn new(dir: Option<PathBuf>, on: fn() -> bool) -> Self {
        Self {
            dir,
            on,
            slots: Mutex::new(HashMap::new()),
        }
    }

    /// Where the index of `volume`, `total_bytes` in size, goes.
    pub(crate) fn place(&self, volume: VolumeInfo, total_bytes: u64) -> Option<Place> {
        let identity = VolumeIdentity {
            guid: volume.guid_path.clone(),
            serial: volume.serial,
            total_bytes,
            filesystem: volume.filesystem.clone(),
        };
        let path = self.dir.as_ref()?.join(file_name(&identity));
        let slot = self.slot(path, Some(volume));
        Some(Place {
            epoch: slot.epoch.load(Ordering::Acquire),
            slot,
            on: self.on,
            identity,
        })
    }

    fn slot(&self, path: PathBuf, volume: Option<VolumeInfo>) -> Arc<Slot> {
        let new = |path: &PathBuf| {
            Arc::new(Slot {
                path: path.clone(),
                volume,
                epoch: AtomicU64::new(0),
                file: Mutex::new(()),
            })
        };
        let mut slots = self.slots.lock();
        slots.entry(path).or_insert_with_key(new).clone()
    }

    /// Every saved index.
    pub(crate) fn saved(&self) -> Vec<Saved> {
        let dir = self
            .dir
            .as_ref()
            .and_then(|dir| std::fs::read_dir(dir).ok());
        let files = dir.into_iter().flatten().flatten().map(|f| f.path());
        files
            .filter(|path| path.extension().is_some_and(|e| e == EXTENSION))
            .filter_map(|path| {
                let slot = self.slots.lock().get(&path).cloned();
                // One that is open cannot be replaced.
                let _file = slot.as_ref().map(|slot| slot.file.lock());
                let header = header_of(&path)?;
                let volume = volume_of(&header);
                Some(Saved {
                    saved_ft: header.saved_ft,
                    place: self.place(volume.clone(), header.volume.total_bytes)?,
                    volume,
                    only: header.only,
                })
            })
            .collect()
    }

    /// Deletes the saved index of every volume but those to `keep`, for good
    /// unless it is saved again by a tail that starts later.
    pub(crate) fn forget_unless(&self, keep: impl Fn(&VolumeInfo) -> bool) {
        let Some(dir) = &self.dir else {
            return;
        };
        // A file being written for the first time is not there yet.
        let known: Vec<_> = self.slots.lock().values().cloned().collect();
        for slot in &known {
            if !slot.volume.as_ref().is_some_and(&keep) {
                slot.forget();
            }
        }
        let files = std::fs::read_dir(dir).into_iter().flatten().flatten();
        for path in files.map(|f| f.path()) {
            let seen = known.iter().any(|slot| slot.path == path);
            if !seen && path.extension().is_some_and(|e| e == EXTENSION) {
                let of = header_of(&path).map(|h| volume_of(&h));
                if !of.as_ref().is_some_and(&keep) {
                    self.slot(path, of).forget();
                }
            }
        }
    }
}

impl Slot {
    fn forget(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        let _file = self.file.lock();
        delete(&self.path);
    }
}

fn delete(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => tracing::info!(file = %path.display(), "saved index deleted"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            tracing::warn!(file = %path.display(), error = %e, "a saved index cannot be deleted");
        }
    }
}

fn header_of(path: &Path) -> Option<SavedHeader> {
    let file = BufReader::new(File::open(path).ok()?);
    Some(SavedReader::open(file).ok()?.header().clone())
}

/// The volume a saved index is of, as it was last found.
fn volume_of(header: &SavedHeader) -> VolumeInfo {
    VolumeInfo {
        guid_path: header.volume.guid.clone(),
        mounts: header.mounts.clone(),
        is_fixed: !header.removable,
        is_removable: header.removable,
        filesystem: header.volume.filesystem.clone(),
        serial: header.volume.serial,
        label: header.label.clone(),
    }
}

/// A name no two volumes share, as far as their identities differ.
fn file_name(of: &VolumeIdentity) -> String {
    let id = of.guid.trim_start_matches(r"\\?\");
    let plain = |s: &str| s.replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "");
    format!(
        "{}-{:08x}-{:x}-{}.{EXTENSION}",
        plain(id),
        of.serial,
        of.total_bytes,
        plain(&of.filesystem)
    )
}

/// An index loaded, as [`goz_core::treesync::TreeSync::resume`] takes it.
pub(crate) struct Loaded {
    pub index: VolumeIndex,
    pub next_id: u64,
    pub header: SavedHeader,
}

/// How a save ended that did not fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Save {
    Done,
    /// Given up, or not wanted any more. The file is what it was.
    Left,
}

impl Place {
    /// Whether this may still be written.
    pub(crate) fn wanted(&self) -> bool {
        (self.on)() && self.slot.epoch.load(Ordering::Acquire) == self.epoch
    }

    /// The same place, its epoch the one of now.
    pub(crate) fn again(&self) -> Self {
        Self {
            epoch: self.slot.epoch.load(Ordering::Acquire),
            ..self.clone()
        }
    }

    /// Deletes the file, for good unless a tail that starts later saves it.
    pub(crate) fn forget(&self) {
        self.slot.forget();
    }

    /// The file's lock; `None` once `go_on` says to stop waiting for it.
    pub(crate) fn lock(&self, mut go_on: impl FnMut() -> bool) -> Option<MutexGuard<'_, ()>> {
        loop {
            if let Some(file) = self.slot.file.try_lock_for(Duration::from_millis(50)) {
                return Some(file);
            }
            if !go_on() {
                return None;
            }
        }
    }

    /// Loads the file, which `_file` locks, if it is of the folders `only`;
    /// `None` when there is none to use, or `go_on` says to stop. A file that is no good is deleted.
    pub(crate) fn load(
        &self,
        _file: &MutexGuard<'_, ()>,
        build: u16,
        only: &[String],
        want: Columns,
        go_on: impl FnMut() -> bool,
    ) -> Option<Loaded> {
        if !self.wanted() {
            return None;
        }
        let path = &self.slot.path;
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
            Err(e) => {
                tracing::warn!(file = %path.display(), error = %e, "a saved index cannot be opened");
                return None;
            }
        };
        let began = Instant::now();
        match self.read(file, build, only, want, go_on) {
            Ok(loaded) => {
                tracing::info!(
                    file = %path.display(),
                    entries = loaded.index.len(),
                    elapsed_ms = began.elapsed().as_millis() as u64,
                    "saved index loaded"
                );
                Some(loaded)
            }
            Err(SavedError::Stopped) => None,
            Err(e) => {
                tracing::warn!(file = %path.display(), error = %e, "a saved index is not used");
                // One that cannot be read now may be read later.
                if !matches!(e, SavedError::Io(_)) {
                    delete(path);
                }
                None
            }
        }
    }

    fn read(
        &self,
        file: File,
        build: u16,
        only: &[String],
        want: Columns,
        go_on: impl FnMut() -> bool,
    ) -> Result<Loaded, SavedError> {
        if file.metadata()?.len() > FILE_AT_MOST {
            return Err(SavedError::TooMuch("bytes"));
        }
        let reader = SavedReader::open(BufReader::with_capacity(PIECE, file))?;
        let header = reader.header().clone();
        if header.volume != self.identity {
            return Err(SavedError::Damaged("it is of another volume"));
        }
        if header.only != only {
            return Err(SavedError::Damaged("it is of other folders"));
        }
        let (index, next_id) = reader.load(build, want, Limits::default(), go_on)?;
        Ok(Loaded {
            index,
            next_id,
            header,
        })
    }

    /// Writes the index of `state` to the file. It must not change meanwhile:
    /// its tail calls this, or whoever comes after it. `between` is called
    /// after each piece and says whether to go on. `_file` locks the file.
    pub(crate) fn save(
        &self,
        _file: &MutexGuard<'_, ()>,
        state: &VolumeState,
        mut between: impl FnMut() -> bool,
    ) -> anyhow::Result<Save> {
        if !self.wanted() {
            return Ok(Save::Left);
        }
        if let Some(dir) = self.slot.path.parent() {
            if let Some(above) = dir.parent() {
                std::fs::create_dir_all(above)?;
            }
            goz_winfs::private_folder(dir)?;
        }
        let saved_ft = now_filetime();
        let header = SavedHeader {
            volume: self.identity.clone(),
            label: state.label.clone(),
            removable: state.is_removable,
            mounts: state.mounts.clone(),
            only: state.only.clone(),
            saved_ft,
            scanned_ft: state.walk.lock().scanned_ft.unwrap_or_default(),
            ..SavedHeader::default()
        };
        let began = Instant::now();
        let (mut writer, generation) = {
            let index = state.index.read();
            (SavedWriter::new(&index, header), index.generation())
        };
        let mut file = NewFile::private(&self.slot.path)?;
        let (mut piece, mut more, mut bytes) = (Vec::with_capacity(PIECE + 1024), true, 0u64);
        while more {
            more = writer.next(&state.index.read(), PIECE, &mut piece)?;
            file.write(&piece)?;
            bytes += piece.len() as u64;
            if bytes > FILE_AT_MOST {
                anyhow::bail!("the volume holds too much to be saved");
            }
            if !between() {
                return Ok(Save::Left);
            }
        }
        if !self.wanted() {
            return Ok(Save::Left);
        }
        file.commit()?;
        state.saved_generation.store(generation, Ordering::Release);
        state.walk.lock().saved_ft = Some(saved_ft);
        tracing::info!(
            volume = %state.mount_prefix(),
            bytes,
            elapsed_ms = began.elapsed().as_millis() as u64,
            "index saved"
        );
        Ok(Save::Done)
    }
}

/// Saves the index a tail left in memory, if it changed since it was saved
/// last. For a volume let go of: nothing writes its index any more. Calls
/// `has_file` once it has the file to itself.
pub(crate) fn save_what_is_left(state: &VolumeState, has_file: impl FnOnce()) {
    let place = state.saved.lock().clone();
    let Some((place, file)) = place.as_ref().and_then(|p| Some((p, p.lock(|| true)?))) else {
        return;
    };
    has_file();
    // A tail that runs, or that panicked, has left none.
    if state.walk_next_id.load(Ordering::Acquire) == 0 || !is_unsaved(state) {
        return;
    }
    if let Err(e) = place.save(&file, state, || true) {
        tracing::warn!(volume = %state.mount_prefix(), error = %e, "the index cannot be saved");
    }
}

/// Whether the index has changed since it was last saved or loaded.
pub(crate) fn is_unsaved(state: &VolumeState) -> bool {
    state.index.read().generation() != state.saved_generation.load(Ordering::Acquire)
}
