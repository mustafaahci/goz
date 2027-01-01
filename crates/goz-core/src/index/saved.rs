//! A walked index as a file, so that a volume that is slow to read is
//! searchable at once after a start.
//!
//! The file holds what listing every folder gave, not the index's own arrays:
//! loading it goes through [`VolumeIndex::reconcile_listing`] and can make
//! only what listings can. It is untrusted input to a service that runs as
//! SYSTEM, so nothing is reserved on the word of a length in it, and what is
//! loaded is held to [`Limits`]. What it says is as old as the file: the
//! caller reads every folder again.
//!
//! ```text
//! magic    8 bytes   "GOZWALK\0"
//! version  u32 LE    VERSION
//! header   u32 LE length, then SavedHeader as JSON
//! folders, the root first and each after the one it is in:
//!   entries, each:
//!     name_len  u16 LE    1 or more
//!     name      WTF-8
//!     is_dir    u8        0 or 1
//!     size      u64 LE    of a file only; all ones: unknown
//!     mtime     i64 LE    the least: unknown
//!     ctime     i64 LE    iff the header says so; 0: unknown
//!     atime     i64 LE    likewise
//!     attrib    u32 LE    likewise; all ones: unknown
//!   0u16
//! entries  u64 LE    of all folders
//! crc      u32 LE    CRC-32 of everything before it
//! ```
//!
//! The n-th folder of the file is the n-th one named in it, counted from the
//! root as 0, so no folder carries an id.

use std::io::{self, Read};

use serde::{Deserialize, Serialize};

use super::volume::{MAX_PATH_HOPS, walked_frn};
use super::{Column, Columns, FrnMap, ListedEntry, StatInfo, VolumeIndex, WALK_ROOT_FRN};
use crate::index::store::{MTIME_UNKNOWN, SIZE_UNKNOWN};
use crate::types::{EntryIdx, Frn};
use crate::usn::record::FILE_ATTRIBUTE_DIRECTORY;
use crate::wtf8;

const MAGIC: [u8; 8] = *b"GOZWALK\0";
const VERSION: u32 = 1;
const HEADER_AT_MOST: u32 = 1 << 20;

/// 255 UTF-16 units, the longest name of exFAT and FAT32.
const NAME_BYTES_AT_MOST: usize = 255 * 3;

/// What the file is of. Fields may be added: a reader skips those it does not
/// know and takes the default for those it misses.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedHeader {
    pub volume: VolumeIdentity,
    pub label: String,
    pub removable: bool,
    /// Where it was mounted last.
    pub mounts: Vec<String>,
    /// The folders indexed, as paths from the root; empty for all.
    pub only: Vec<String>,
    /// When it was written (FILETIME).
    pub saved_ft: i64,
    /// When every folder had last been read.
    pub scanned_ft: i64,
    pub has_ctime: bool,
    pub has_atime: bool,
    pub has_attributes: bool,
}

/// What tells one volume from another. All of it must be the same: a format
/// keeps the GUID and changes the serial, two cards in one reader share the
/// GUID, and a clone shares the serial.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct VolumeIdentity {
    /// The volume GUID path.
    pub guid: String,
    pub serial: u32,
    pub total_bytes: u64,
    pub filesystem: String,
}

impl SavedHeader {
    fn columns(&self) -> Columns {
        Columns::NONE
            .with(Column::DateCreated, self.has_ctime)
            .with(Column::DateAccessed, self.has_atime)
            .with(Column::Attributes, self.has_attributes)
    }
}

/// How much a file may make the loader hold.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub entries: u64,
    pub per_folder: usize,
    /// How deep folders may sit.
    pub depth: u16,
    /// Name bytes of the whole volume. Folding makes at most three times as
    /// many of them, and the index can hold 2 GiB of those.
    pub name_bytes: u64,
    /// What the index and the folder being loaded may take. A buffer that
    /// grows holds up to twice its share for a moment.
    pub memory: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            entries: 16_000_000,
            per_folder: 4_000_000,
            depth: 1_024,
            name_bytes: 1 << 29,
            memory: 2 << 30,
        }
    }
}

/// Why a saved index was not loaded.
#[derive(Debug, thiserror::Error)]
pub enum SavedError {
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("not a saved index")]
    NotOne,
    #[error("version {0} of the file is not known")]
    Version(u32),
    #[error("the file is damaged: {0}")]
    Damaged(&'static str),
    #[error("the file holds too much: {0}")]
    TooMuch(&'static str),
    #[error("stopped")]
    Stopped,
}

/// The index changed while it was being written out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the index changed while it was being saved")]
pub struct Changed;

/// Writes an index piece by piece, so that no lock on it need be held while
/// the disk is written to.
pub struct SavedWriter {
    header: Option<SavedHeader>,
    columns: Columns,
    epoch: u64,
    /// Every folder met so far, in the order of the file.
    folders: Vec<EntryIdx>,
    next_folder: usize,
    /// Where in the folder before `next_folder` the last piece ended.
    next_child: Option<EntryIdx>,
    entries: u64,
    crc: Crc,
}

impl SavedWriter {
    /// Which columns the file has is `index`'s to say: those whose every
    /// value is known.
    pub fn new(index: &VolumeIndex, header: SavedHeader) -> Self {
        let settled = index.settled_columns();
        let header = SavedHeader {
            has_ctime: settled.contains(Column::DateCreated),
            has_atime: settled.contains(Column::DateAccessed),
            has_attributes: settled.contains(Column::Attributes),
            ..header
        };
        Self {
            columns: header.columns(),
            header: Some(header),
            epoch: index.epoch(),
            folders: vec![index.root()],
            next_folder: 0,
            next_child: None,
            entries: 0,
            crc: Crc::new(),
        }
    }

    /// Replaces `out` with the next piece, about `bytes` long, and returns
    /// whether more follows.
    pub fn next(
        &mut self,
        index: &VolumeIndex,
        bytes: usize,
        out: &mut Vec<u8>,
    ) -> Result<bool, Changed> {
        out.clear();
        if index.epoch() != self.epoch {
            return Err(Changed);
        }
        if let Some(header) = self.header.take() {
            let json = serde_json::to_vec(&header).unwrap_or_default();
            out.extend(MAGIC);
            out.extend(VERSION.to_le_bytes());
            out.extend((json.len() as u32).to_le_bytes());
            out.extend(json);
        }
        while out.len() < bytes {
            let mut child = self.next_child.take();
            if child.is_none() {
                let Some(&folder) = self.folders.get(self.next_folder) else {
                    out.extend(self.entries.to_le_bytes());
                    self.crc.add(out);
                    out.extend(self.crc.value().to_le_bytes());
                    return Ok(false);
                };
                self.next_folder += 1;
                child = index.first_child(folder);
            }
            while let Some(idx) = child {
                if out.len() >= bytes {
                    self.next_child = Some(idx);
                    break;
                }
                if !index.is_synthetic(idx) {
                    self.entry(index, idx, out);
                }
                child = index.next_child(idx);
            }
            if self.next_child.is_none() {
                out.extend(0u16.to_le_bytes());
            }
        }
        self.crc.add(out);
        Ok(true)
    }

    fn entry(&mut self, index: &VolumeIndex, idx: EntryIdx, out: &mut Vec<u8>) {
        let e = index.entry(idx);
        out.extend((e.name().len() as u16).to_le_bytes());
        out.extend(e.name());
        out.push(u8::from(e.is_dir()));
        if e.is_dir() {
            self.folders.push(idx);
        } else {
            out.extend(e.size().unwrap_or(SIZE_UNKNOWN).to_le_bytes());
        }
        out.extend(e.mtime().unwrap_or(MTIME_UNKNOWN).to_le_bytes());
        if self.columns.contains(Column::DateCreated) {
            out.extend(e.ctime().unwrap_or(0).to_le_bytes());
        }
        if self.columns.contains(Column::DateAccessed) {
            out.extend(e.atime().unwrap_or(0).to_le_bytes());
        }
        if self.columns.contains(Column::Attributes) {
            out.extend(e.attrib().unwrap_or(u32::MAX).to_le_bytes());
        }
        self.entries += 1;
    }
}

/// A file being loaded, its header read: whether it is the one wanted is for
/// the caller to say before the rest is.
pub struct SavedReader<R> {
    src: Source<R>,
    header: SavedHeader,
}

impl<R: Read> SavedReader<R> {
    pub fn open(from: R) -> Result<Self, SavedError> {
        let mut src = Source::new(from);
        match src.array() {
            Ok(MAGIC) => {}
            Ok(_) | Err(SavedError::Damaged(_)) => return Err(SavedError::NotOne),
            Err(e) => return Err(e),
        }
        let version = u32::from_le_bytes(src.array()?);
        if version != VERSION {
            return Err(SavedError::Version(version));
        }
        let len = u32::from_le_bytes(src.array()?);
        if len > HEADER_AT_MOST {
            return Err(SavedError::TooMuch("header"));
        }
        let mut json = vec![0; len as usize];
        src.fill(&mut json)?;
        let header =
            serde_json::from_slice(&json).map_err(|_| SavedError::Damaged("its header"))?;
        Ok(Self { src, header })
    }

    pub fn header(&self) -> &SavedHeader {
        &self.header
    }

    /// The index, with the columns `want` on, and the next id as
    /// [`TreeSync::resume`](crate::treesync::TreeSync::resume) takes it. A
    /// column the file lacks is not settled. `build` is as for
    /// [`TreeSync::new`](crate::treesync::TreeSync::new). `go_on` is asked
    /// now and then.
    pub fn load(
        mut self,
        build: u16,
        want: Columns,
        limits: Limits,
        mut go_on: impl FnMut() -> bool,
    ) -> Result<(VolumeIndex, u64), SavedError> {
        let stored = self.header.columns();
        let mut index = VolumeIndex::new(WALK_ROOT_FRN, FrnMap::sparse());
        for c in want.iter().filter(|&c| stored.contains(c)) {
            index.set_column(c, true);
            index.settle_column(c);
        }
        let mut next_id = WALK_ROOT_FRN.0 + 1;
        let mut mint = || {
            next_id += 1;
            walked_frn(build, next_id - 1)
        };
        let depth = limits.depth.min(MAX_PATH_HOPS as u16);
        let mut folders: Vec<(Frn, u16)> = vec![(WALK_ROOT_FRN, 0)];
        let mut at = 0;
        let (mut entries, mut names) = (0u64, 0u64);
        let mut listed: Vec<ListedEntry> = Vec::new();
        while let Some(&(folder, deep)) = folders.get(at) {
            at += 1;
            if !go_on() {
                return Err(SavedError::Stopped);
            }
            let mut held = index.memory().total().allocated;
            listed.clear();
            while let Some(e) = self.entry(stored)? {
                entries += 1;
                names += e.name.len() as u64;
                held += cost_of(&e);
                if entries > limits.entries || listed.len() >= limits.per_folder {
                    return Err(SavedError::TooMuch("entries"));
                }
                if names > limits.name_bytes {
                    return Err(SavedError::TooMuch("names"));
                }
                if held > limits.memory {
                    return Err(SavedError::TooMuch("memory"));
                }
                if e.is_dir() && deep >= depth {
                    return Err(SavedError::TooMuch("depth"));
                }
                listed.push(e);
            }
            let out = index
                .reconcile_listing(folder, &listed, 0, &mut mint)
                .unwrap_or_default();
            // A name twice would also shift the folders after it.
            if out.added as usize != listed.len() {
                return Err(SavedError::Damaged("a name is there twice"));
            }
            folders.extend(out.new_folders.iter().map(|&f| (f, deep + 1)));
        }
        if u64::from_le_bytes(self.src.array()?) != entries {
            return Err(SavedError::Damaged("its number of entries"));
        }
        let crc = self.src.crc.value();
        if u32::from_le_bytes(self.src.array()?) != crc {
            return Err(SavedError::Damaged("its checksum"));
        }
        if !self.src.at_end()? {
            return Err(SavedError::Damaged("something follows its end"));
        }
        for c in want.iter() {
            index.set_column(c, true);
        }
        Ok((index, next_id))
    }

    /// The next entry of a folder, `None` at its end.
    fn entry(&mut self, stored: Columns) -> Result<Option<ListedEntry>, SavedError> {
        let src = &mut self.src;
        let len = usize::from(u16::from_le_bytes(src.array()?));
        if len == 0 {
            return Ok(None);
        }
        if len > NAME_BYTES_AT_MOST {
            return Err(SavedError::Damaged("a name is too long"));
        }
        let mut name = vec![0; len];
        src.fill(&mut name)?;
        let name_lossy = check_name(&name)?;
        let is_dir = match src.array()? {
            [0] => false,
            [1] => true,
            _ => return Err(SavedError::Damaged("the kind of an entry")),
        };
        let mut stat = StatInfo::default();
        if !is_dir {
            stat.size = u64::from_le_bytes(src.array()?);
        }
        stat.mtime = i64::from_le_bytes(src.array()?);
        if stored.contains(Column::DateCreated) {
            stat.ctime = i64::from_le_bytes(src.array()?);
        }
        if stored.contains(Column::DateAccessed) {
            stat.atime = i64::from_le_bytes(src.array()?);
        }
        if stored.contains(Column::Attributes) {
            stat.attributes = u32::from_le_bytes(src.array()?);
        }
        // The kind is the entry's own to say: unknown attributes have every
        // bit.
        stat.attributes &= !FILE_ATTRIBUTE_DIRECTORY;
        if is_dir {
            stat.attributes |= FILE_ATTRIBUTE_DIRECTORY;
        }
        Ok(Some(ListedEntry {
            name,
            name_lossy,
            stat,
        }))
    }
}

/// About what an entry takes while its folder is loaded, in the listing and
/// then in the index as well.
fn cost_of(e: &ListedEntry) -> u64 {
    (size_of::<ListedEntry>() + 160 + 5 * e.name.len()) as u64
}

/// Whether `name` has an unpaired surrogate; an error when no listing could
/// have given it.
fn check_name(name: &[u8]) -> Result<bool, SavedError> {
    if matches!(name, b"." | b"..") || name.iter().any(|b| matches!(b, 0 | b'\\')) {
        return Err(SavedError::Damaged("a name is none"));
    }
    if std::str::from_utf8(name).is_ok() {
        return Ok(false);
    }
    let mut again = Vec::with_capacity(name.len());
    wtf8::from_utf16(&wtf8::to_utf16(name), &mut again);
    if again != name {
        return Err(SavedError::Damaged("a name is not WTF-8"));
    }
    Ok(true)
}

/// Reads exact lengths and keeps the checksum of what was taken.
struct Source<R> {
    from: R,
    buf: Box<[u8]>,
    at: usize,
    end: usize,
    crc: Crc,
}

impl<R: Read> Source<R> {
    fn new(from: R) -> Self {
        Self {
            from,
            buf: vec![0; 64 * 1024].into(),
            at: 0,
            end: 0,
            crc: Crc::new(),
        }
    }

    /// Whether nothing is left.
    fn at_end(&mut self) -> Result<bool, SavedError> {
        while self.at == self.end {
            match self.from.read(&mut self.buf) {
                Ok(0) => return Ok(true),
                Ok(n) => (self.at, self.end) = (0, n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(false)
    }

    fn fill(&mut self, mut out: &mut [u8]) -> Result<(), SavedError> {
        while !out.is_empty() {
            if self.at_end()? {
                return Err(SavedError::Damaged("it ends early"));
            }
            let n = out.len().min(self.end - self.at);
            let (now, rest) = out.split_at_mut(n);
            now.copy_from_slice(&self.buf[self.at..self.at + n]);
            self.crc.add(now);
            self.at += n;
            out = rest;
        }
        Ok(())
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], SavedError> {
        let mut out = [0; N];
        self.fill(&mut out)?;
        Ok(out)
    }
}

/// CRC-32 as zip and Ethernet have it: against damage, not against malice.
struct Crc(u32);

impl Crc {
    const TABLE: [u32; 256] = {
        let mut table = [0; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut bit = 0;
            while bit < 8 {
                c = if c & 1 == 1 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
                bit += 1;
            }
            table[i] = c;
            i += 1;
        }
        table
    };

    fn new() -> Self {
        Self(!0)
    }

    fn add(&mut self, bytes: &[u8]) {
        self.0 = bytes.iter().fold(self.0, |crc, &b| {
            Self::TABLE[usize::from(crc as u8 ^ b)] ^ (crc >> 8)
        });
    }

    fn value(&self) -> u32 {
        !self.0
    }
}

#[cfg(test)]
mod tests;
