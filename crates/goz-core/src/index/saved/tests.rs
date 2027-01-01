use std::collections::BTreeMap;

use proptest::prelude::*;

use super::*;
use crate::index::Resolved;

type Rows = BTreeMap<
    Vec<u8>,
    (
        bool,
        Option<u64>,
        Option<i64>,
        [Option<i64>; 2],
        Option<u32>,
    ),
>;

fn rows(ix: &VolumeIndex) -> Rows {
    ix.live_entries()
        .filter(|&idx| !ix.is_synthetic(idx))
        .map(|idx| {
            let mut path = Vec::new();
            ix.path_of(idx, &mut path);
            let e = ix.entry(idx);
            let size = if e.is_dir() { None } else { e.size() };
            let dates = [e.ctime(), e.atime()];
            (path, (e.is_dir(), size, e.mtime(), dates, e.attrib()))
        })
        .collect()
}

fn listed(name: &[u8], dir: bool, n: u64) -> ListedEntry {
    ListedEntry {
        name: name.to_vec(),
        name_lossy: std::str::from_utf8(name).is_err(),
        stat: StatInfo {
            size: if dir { 0 } else { n },
            mtime: n as i64 + 1,
            ctime: n as i64 + 2,
            atime: n as i64 + 3,
            attributes: if dir { FILE_ATTRIBUTE_DIRECTORY } else { 0x21 },
        },
    }
}

/// An index of `folders` folders, each inside one of those before it, with
/// `files` files in each.
fn index_of(folders: usize, files: usize, columns: Columns) -> VolumeIndex {
    let mut ix = VolumeIndex::new(WALK_ROOT_FRN, FrnMap::sparse());
    for c in columns.iter() {
        ix.set_column(c, true);
        ix.settle_column(c);
    }
    let mut inside: BTreeMap<usize, Vec<ListedEntry>> = BTreeMap::new();
    for n in 1..folders {
        let name = format!("Folder ığüş {n}");
        let e = listed(name.as_bytes(), true, n as u64);
        inside.entry((n - 1) / 3).or_default().push(e);
    }
    let mut next = WALK_ROOT_FRN.0;
    let mut mint = || {
        next += 1;
        walked_frn(1, next)
    };
    let mut ids = vec![WALK_ROOT_FRN];
    for n in 0..folders {
        let mut entries = inside.remove(&n).unwrap_or_default();
        for i in 0..files {
            let name = format!("IMG_{n:05}_{i:05} holiday.JPG");
            entries.push(listed(name.as_bytes(), false, (n * files + i) as u64));
        }
        if n == 1 {
            // An unpaired surrogate.
            entries.push(listed(b"a\xED\xA0\x80b", false, 7));
        }
        let out = ix.reconcile_listing(ids[n], &entries, 0, &mut mint);
        ids.extend(out.unwrap().new_folders);
    }
    ix
}

fn all() -> Columns {
    Columns::NONE
        .with(Column::DateCreated, true)
        .with(Column::DateAccessed, true)
        .with(Column::Attributes, true)
}

fn header() -> SavedHeader {
    SavedHeader {
        volume: VolumeIdentity {
            guid: r"\\?\Volume{1}\".into(),
            serial: 0xDEAD_BEEF,
            total_bytes: 1 << 40,
            filesystem: "exFAT".into(),
        },
        label: "BACKUP ığüş".into(),
        mounts: vec![r"G:\".into()],
        saved_ft: 5,
        ..SavedHeader::default()
    }
}

fn save(ix: &VolumeIndex, piece: usize) -> Vec<u8> {
    let mut writer = SavedWriter::new(ix, header());
    let (mut file, mut out) = (Vec::new(), Vec::new());
    loop {
        let more = writer.next(ix, piece, &mut out).unwrap();
        file.extend(&out);
        if !more {
            return file;
        }
    }
}

fn load(file: &[u8], want: Columns) -> Result<(VolumeIndex, u64), SavedError> {
    SavedReader::open(file)?.load(2, want, Limits::default(), || true)
}

/// `file` with its checksum made right again.
fn resealed(mut file: Vec<u8>) -> Vec<u8> {
    let end = file.len() - 4;
    let mut crc = Crc::new();
    crc.add(&file[..end]);
    file[end..].copy_from_slice(&crc.value().to_le_bytes());
    file
}

/// A file with this body, its number of entries given.
fn file_of(body: &[u8], entries: u64) -> Vec<u8> {
    let json = serde_json::to_vec(&header()).unwrap();
    let mut file = MAGIC.to_vec();
    file.extend(VERSION.to_le_bytes());
    file.extend((json.len() as u32).to_le_bytes());
    file.extend(json);
    file.extend(body);
    file.extend(entries.to_le_bytes());
    file.extend([0; 4]);
    resealed(file)
}

fn record(name: &[u8], dir: bool) -> Vec<u8> {
    let mut r = (name.len() as u16).to_le_bytes().to_vec();
    r.extend(name);
    r.push(u8::from(dir));
    if !dir {
        r.extend(1u64.to_le_bytes());
    }
    r.extend(1i64.to_le_bytes());
    r
}

#[test]
fn the_checksum_is_the_usual_one() {
    let mut crc = Crc::new();
    crc.add(b"1234");
    crc.add(b"56789");
    assert_eq!(crc.value(), 0xCBF4_3926);
}

/// The same whatever the size of a piece, which can end inside a folder.
#[test]
fn what_was_saved_is_what_is_loaded() {
    let ix = index_of(40, 7, all());
    let file = save(&ix, 1 << 20);
    for piece in [1, 50, 999] {
        assert_eq!(save(&ix, piece), file);
    }
    let reader = SavedReader::open(&file[..]).unwrap();
    assert_eq!(reader.header().volume, header().volume);
    assert_eq!(reader.header().label, header().label);
    let (again, next_id) = load(&file, all()).unwrap();
    assert_eq!(rows(&again), rows(&ix));
    assert_eq!(again.settled_columns(), all());
    assert!(again.child_chains_match_rebuild() && again.dir_index_matches_rebuild());
    // The ids are new ones, and the next is above them all.
    let ids: Vec<Frn> = again.live_entries().map(|i| again.entry(i).frn()).collect();
    for id in ids.iter().filter(|f| f.0 >> 48 == 2) {
        assert!(id.0 & ((1 << 48) - 1) < next_id);
    }
    assert!(matches!(
        again.resolve_folder("folder ığüş 1".as_bytes()),
        Resolved::Found(_)
    ));
    let empty = VolumeIndex::new(WALK_ROOT_FRN, FrnMap::sparse());
    let (empty, next_id) = load(&save(&empty, 99), Columns::NONE).unwrap();
    assert!(rows(&empty).is_empty());
    assert_eq!(next_id, WALK_ROOT_FRN.0 + 1);
}

/// A folder's size is the sum of what it holds, and is not saved.
#[test]
fn folder_sizes_are_left_out() {
    let mut ix = index_of(10, 3, Columns::NONE);
    let file = save(&ix, 1 << 20);
    ix.set_folder_sizes(true);
    assert_eq!(save(&ix, 1 << 20), file);
}

/// What the file has and nobody wants is skipped; what is wanted and not in
/// the file is switched on, and is not said to be known.
#[test]
fn columns_switched_since_are_told_apart() {
    let created = Columns::NONE.with(Column::DateCreated, true);
    let ix = index_of(5, 4, created);
    let file = save(&ix, 1 << 20);
    let (plain, _) = load(&file, Columns::NONE).unwrap();
    assert!(plain.columns().is_empty());
    let want = created.with(Column::Attributes, true);
    let (both, _) = load(&file, want).unwrap();
    assert_eq!(both.columns(), want);
    assert_eq!(both.settled_columns(), created);
    assert!(
        rows(&both)
            .values()
            .all(|r| r.3[0].is_some() && r.4.is_none())
    );
    // One that was not settled when saved is not in the file.
    let mut ix = ix;
    ix.set_column(Column::DateAccessed, true);
    assert_eq!(save(&ix, 1 << 20), file);
}

/// Attributes nobody has read yet stay unknown, and do not make a file a
/// folder.
#[test]
fn what_was_unknown_stays_unknown() {
    let mut body = Vec::new();
    for (name, dir) in [(b"f", false), (b"d", true)] {
        let mut r = record(name, dir);
        r.truncate(r.len() - 8);
        if !dir {
            r.truncate(r.len() - 8);
            r.extend(SIZE_UNKNOWN.to_le_bytes());
        }
        r.extend(MTIME_UNKNOWN.to_le_bytes());
        body.extend(r);
    }
    body.extend([0; 4]);
    let (ix, _) = load(&file_of(&body, 2), Columns::NONE).unwrap();
    let found = rows(&ix);
    assert_eq!(found[&b"f"[..]], (false, None, None, [None; 2], None));
    assert!(found[&b"d"[..]].0);

    let mut ix = index_of(2, 2, Columns::NONE);
    ix.set_column(Column::Attributes, true);
    ix.settle_column(Column::Attributes);
    let attributes = Columns::NONE.with(Column::Attributes, true);
    let (again, _) = load(&save(&ix, 99), attributes).unwrap();
    assert_eq!(rows(&again), rows(&ix));
}

#[test]
fn a_change_while_saving_is_noticed() {
    let mut ix = index_of(10, 10, Columns::NONE);
    let mut writer = SavedWriter::new(&ix, header());
    let mut out = Vec::new();
    assert!(writer.next(&ix, 100, &mut out).unwrap());
    ix.reconcile_listing(WALK_ROOT_FRN, &[], 0, &mut || Frn(9999));
    assert_eq!(writer.next(&ix, 100, &mut out), Err(Changed));
}

#[test]
fn a_file_that_is_not_right_is_refused() {
    let none = Columns::NONE;
    let good = file_of(&[record(b"a", false), vec![0, 0]].concat(), 1);
    assert!(load(&good, none).is_ok());
    assert!(matches!(load(b"", none), Err(SavedError::NotOne)));
    assert!(matches!(
        load(b"GOZWALK!....", none),
        Err(SavedError::NotOne)
    ));
    let mut newer = good.clone();
    newer[8] = 2;
    assert!(matches!(load(&newer, none), Err(SavedError::Version(2))));
    let mut long_header = good.clone();
    long_header[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        load(&long_header, none),
        Err(SavedError::TooMuch(_))
    ));
    let longer = [&good[..], b"x"].concat();
    assert!(matches!(load(&longer, none), Err(SavedError::Damaged(_))));

    for name in [
        &b"."[..],
        b"..",
        b"a\\b",
        b"a\0b",
        b"\xFF",
        b"\xC0\xAF",
        b"\xED\xA0\xBD\xED\xB8\x80",
        &[b'a'; 766],
    ] {
        let file = file_of(&[record(name, false), vec![0, 0]].concat(), 1);
        assert!(
            matches!(load(&file, none), Err(SavedError::Damaged(_))),
            "{name:?}"
        );
    }
    let twice = [record(b"a", false), record(b"a", true), vec![0; 4]].concat();
    for (body, entries) in [(twice, 2), ([record(b"a", false), vec![0, 0]].concat(), 2)] {
        let file = file_of(&body, entries);
        assert!(matches!(load(&file, none), Err(SavedError::Damaged(_))));
    }
}

/// A right checksum does not make a file fit.
#[test]
fn a_file_cannot_make_the_loader_hold_more_than_its_limits() {
    let limits = Limits {
        entries: 1_000,
        per_folder: 500,
        depth: 20,
        name_bytes: 20_000,
        memory: 4 << 20,
    };
    let try_it = |body: Vec<u8>, entries: u64, limits: Limits| {
        let file = file_of(&body, entries);
        let reader = SavedReader::open(&file[..]).unwrap();
        match reader.load(1, Columns::NONE, limits, || true) {
            Err(SavedError::TooMuch(what)) => what,
            Err(e) => panic!("{e}"),
            Ok(_) => "",
        }
    };
    let wide = |n: usize, len: usize| {
        let mut body = Vec::new();
        for i in 0..n {
            body.extend(record(format!("{i:0len$}").as_bytes(), false));
        }
        body.extend([0, 0]);
        body
    };
    // One folder inside another.
    let deep = |n: usize| {
        let one = [record(b"d", true), vec![0, 0]].concat();
        [one.repeat(n), vec![0, 0]].concat()
    };
    assert_eq!(try_it(wide(400, 10), 400, limits), "");
    assert_eq!(try_it(wide(501, 10), 501, limits), "entries");
    assert_eq!(try_it(wide(400, 100), 400, limits), "names");
    let tight = Limits {
        memory: 100_000,
        ..limits
    };
    assert_eq!(try_it(wide(400, 10), 400, tight), "memory");
    assert_eq!(try_it(deep(20), 20, limits), "");
    assert_eq!(try_it(deep(21), 21, limits), "depth");
}

#[test]
fn loading_stops_when_told_to() {
    let file = save(&index_of(50, 1, Columns::NONE), 1 << 20);
    let mut asked = 0;
    let out =
        SavedReader::open(&file[..])
            .unwrap()
            .load(1, Columns::NONE, Limits::default(), || {
                asked += 1;
                asked < 10
            });
    assert!(matches!(out, Err(SavedError::Stopped)));
}

proptest! {
    /// Whatever the bytes are: an error or an index that holds together, and
    /// with the checksum made right as well.
    #[test]
    fn no_file_breaks_the_loader(
        changes in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..6),
        cut in prop::option::weighted(0.3, any::<prop::sample::Index>()),
        seal in any::<bool>(),
    ) {
        let mut file = save(&index_of(6, 3, all()), 1 << 20);
        if let Some(cut) = cut {
            let end = cut.index(file.len() - 4) + 4;
            file.truncate(end);
        }
        for (at, byte) in &changes {
            let at = at.index(file.len());
            file[at] = *byte;
        }
        if seal {
            file = resealed(file);
        }
        if let Ok((ix, _)) = load(&file, all()) {
            prop_assert!(ix.parents_are_live());
            prop_assert!(ix.child_chains_match_rebuild());
            prop_assert!(!ix.has_orphans());
        }
    }
}

/// `cargo test --release -p goz-core -- --ignored --nocapture a_million`
#[test]
#[ignore = "a measurement"]
fn a_million_entries() {
    let ix = index_of(50_000, 19, Columns::NONE);
    let t = std::time::Instant::now();
    let file = save(&ix, 1 << 20);
    let saved = t.elapsed();
    let t = std::time::Instant::now();
    let (mut again, _) = load(&file, Columns::NONE).unwrap();
    let loaded = t.elapsed();
    again.optimize_storage();
    again.set_folder_sizes(true);
    println!(
        "{} entries, {} MB; saved in {saved:?}, loaded in {loaded:?}, ready in {:?}",
        again.len(),
        file.len() / 1_000_000,
        t.elapsed()
    );
}
