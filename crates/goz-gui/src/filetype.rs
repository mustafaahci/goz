//! The Extension and Type columns' text.
//!
//! Extension is the name after its last dot. Type is the shell's name for
//! the kind of file ("Text Document", "File folder"), which it answers from
//! the registry by extension alone without touching the file; each answer
//! is kept, so a row costs a hash lookup once its extension has been seen.
//! The window's paints never ask the shell themselves: they take the names
//! known and have the others looked up on a thread (`typeinfo`), whose
//! answers are kept here ([`learn`]).
//!
//! Kind is goz-gui's own column: which of the built-in filters (Audio,
//! Document, Image...) finds the file, so a sort by it puts all pictures
//! together whatever their types.
//!
//! gozd sorts by both, but knows neither: it runs as another user, and the
//! names are in this one's language. So it is given the text of every
//! extension ([`labels`]). Windows names an extension nobody registered by
//! one rule ("XYZ File"), so only the registered ones are listed.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{LazyLock, OnceLock};

use goz_core::proto::Labels;
use goz_core::types::{SortDir, SortKey, SortSpec};

use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows_sys::Win32::UI::Shell::{
    SHGFI_SMALLICON, SHGFI_SYSICONINDEX, SHGFI_TYPENAME, SHGFI_USEFILEATTRIBUTES,
};

use crate::client::Row;
use crate::filter::Filter;
use crate::highlight::fold;
use crate::win;
use crate::win::com::Apartment;
use crate::win::reg::{self, Hive};

/// The text after the name's last dot: empty for a folder, and for a name
/// with no dot or ending in one.
pub fn extension(name: &[u16], is_dir: bool) -> &[u16] {
    if is_dir {
        return &[];
    }
    match name.iter().rposition(|&c| c == u16::from(b'.')) {
        Some(dot) => &name[dot + 1..],
        None => &[],
    }
}

/// A row's extension, as the Extension column shows it.
pub fn of_row(row: &Row) -> &[u16] {
    extension(row.name(), row.is_dir)
}

/// The key a type is kept under: its extension, case-folded, or `None`
/// for a folder (folders share one type).
pub type Key = Option<Vec<u16>>;

/// A row's type's [`Key`].
pub fn key(row: &Row) -> Key {
    (!row.is_dir).then(|| of_row(row).iter().map(|&c| fold(c)).collect())
}

/// The shell's answers by `key`.
type Types = HashMap<Key, Rc<[u16]>>;

thread_local! {
    /// The answers this thread was given (the UI thread's, in the app).
    static TYPES: RefCell<Types> = RefCell::new(HashMap::new());
}

/// The name of type `key` if this thread knows it: looked up here before,
/// or learnt from the type thread.
pub fn known(key: &Key) -> Option<Rc<[u16]>> {
    TYPES.with(|t| t.borrow().get(key).cloned())
}

/// Keeps `name` as type `key`'s, looked up elsewhere (`typeinfo`), unless
/// this thread has one already.
pub fn learn(key: Key, name: Vec<u16>) {
    TYPES.with(|t| {
        t.borrow_mut().entry(key).or_insert_with(|| name.into());
    });
}

/// The shell's type name for `row` ("Application", "File folder"), looked
/// up once per extension, on this thread if it does not know it: for text
/// that must be right at once (Copy Property, File > Export, the preview's
/// details). Empty when the shell has none.
pub fn name(row: &Row) -> Rc<[u16]> {
    let key = key(row);
    if let Some(found) = known(&key) {
        return found;
    }
    // No borrow is held across the shell's call.
    let (_, found) = look_up(key.as_deref(), false);
    let found: Rc<[u16]> = found.into();
    TYPES.with(|t| t.borrow_mut().insert(key, Rc::clone(&found)));
    found
}

/// Asks the shell about files with extension `ext`, or about folders when
/// `None`: the type's name (empty when it has none), and with `icon` its
/// icon's index in the system image lists (`None` when it gave none).
/// Asking for both costs one call, not two.
pub fn look_up(ext: Option<&[u16]>, icon: bool) -> (Option<i32>, Vec<u16>) {
    let (mut probe, attrs): (Vec<u16>, u32) = match ext {
        None => ("folder".encode_utf16().collect(), FILE_ATTRIBUTE_DIRECTORY),
        Some(ext) => {
            let mut p: Vec<u16> = "file".encode_utf16().collect();
            if !ext.is_empty() {
                p.push(u16::from(b'.'));
                p.extend_from_slice(ext);
            }
            (p, FILE_ATTRIBUTE_NORMAL)
        }
    };
    probe.push(0);
    let mut flags = SHGFI_TYPENAME | SHGFI_USEFILEATTRIBUTES;
    if icon {
        flags |= SHGFI_SYSICONINDEX | SHGFI_SMALLICON;
    }
    // An attribute-only lookup by name (nothing is read from disk).
    let (found, info) = win::shell::file_info(&probe, attrs, flags);
    if found == 0 {
        return (None, Vec::new());
    }
    let len = info
        .szTypeName
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(info.szTypeName.len());
    (icon.then_some(info.iIcon), info.szTypeName[..len].to_vec())
}

/// The kinds by extension: the built-in filters' lists.
static KINDS: LazyLock<HashMap<&str, Filter>> = LazyLock::new(|| {
    Filter::ALL
        .into_iter()
        .filter_map(|f| Some((f, f.extensions()?)))
        .flat_map(|(f, exts)| exts.split(';').map(move |e| (e, f)))
        .collect()
});

/// What a row is, as the built-in filter that finds it; `None` for a file
/// none of them does.
pub fn kind(row: &Row) -> Option<Filter> {
    match key(row) {
        None => Some(Filter::Folder),
        Some(ext) => KINDS.get(&*String::from_utf16_lossy(&ext)).copied(),
    }
}

/// What gozd orders a sort by type or kind by; `None` for any other sort.
/// The first one by type asks the shell for every registered type, about
/// half a second, on the calling thread: not the window's.
pub fn labels(sort: SortSpec) -> Option<Labels> {
    static TYPES: OnceLock<Labels> = OnceLock::new();
    match sort.key {
        SortKey::Type => Some(TYPES.get_or_init(type_labels).clone()),
        SortKey::Kind => Some(kind_labels(sort.dir)),
        _ => None,
    }
}

/// The kinds in the order of their names as shown; the files of no kind
/// last, whichever way the sort runs, as unknown sizes and dates are.
fn kind_labels(dir: SortDir) -> Labels {
    let mut kinds: Vec<Filter> = Filter::ALL
        .into_iter()
        .filter(|f| f.extensions().is_some())
        .collect();
    kinds.sort_by_key(|f| f.display_title().to_lowercase());
    let place = |f: &Filter| kinds.iter().position(|k| k == f).map_or(0, |i| i + 1);
    Labels {
        by_extension: KINDS
            .iter()
            .map(|(&ext, f)| (ext.to_owned(), place(f).to_string()))
            .collect(),
        other: None,
        plain: match dir {
            SortDir::Asc => "9",
            SortDir::Desc => "0",
        }
        .to_owned(),
    }
}

/// The types as the shell names them, those its rule gives left out.
fn type_labels() -> Labels {
    /// An extension nobody registers, to see the rule by.
    const PROBE: &str = "gozprobe";
    let _com = Apartment::sta();
    let name = |ext: &str| {
        let ext: Vec<u16> = ext.encode_utf16().collect();
        String::from_utf16_lossy(&look_up(Some(&ext), false).1)
    };
    let probe = name(PROBE);
    let other = probe
        .to_lowercase()
        .find(PROBE)
        .and_then(|at| Some((probe.get(..at)?, probe.get(at + PROBE.len()..)?)))
        .map(|(before, after)| (before.to_owned(), after.to_owned()));
    let ruled = |ext: &str| match &other {
        Some((before, after)) => format!("{before}{}{after}", ext.to_uppercase()),
        None => String::new(),
    };
    const CHOSEN: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts";
    let mut exts: Vec<String> = reg::subkeys(Hive::ClassesRoot, "")
        .into_iter()
        .chain(reg::subkeys(Hive::CurrentUser, CHOSEN))
        .filter_map(|key| {
            let key = String::from_utf16_lossy(&key);
            Some(key.strip_prefix('.')?.to_lowercase())
        })
        .collect();
    exts.sort_unstable();
    exts.dedup();
    Labels {
        by_extension: exts
            .into_iter()
            .map(|ext| (name(&ext), ext))
            .filter(|(name, ext)| *name != ruled(ext))
            .map(|(name, ext)| (ext, name))
            .collect(),
        plain: name(""),
        other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use goz_core::query::LabelOrder;

    /// What a label sort says of `row`'s place is what its column shows.
    #[test]
    fn labels_are_what_the_type_column_shows() {
        let order = LabelOrder::new(&labels(SortSpec::default_for(SortKey::Type)).expect("types"));
        for file in [
            "a.txt",
            "a.EXE",
            "a.jpg",
            "a.lnk",
            "a.goz-none",
            "a.b c",
            "noext",
            "a.zip",
            "a.html",
            "a.abcdefghijk",
            ".gitignore",
            "a.dll",
            "a.ini",
        ] {
            let shown = String::from_utf16_lossy(&name(&row(&format!(r"C:\{file}"), false)));
            let key = order.key(&goz_core::fold::fold(file.as_bytes()), false);
            assert_eq!(key, Some(goz_core::fold::fold(shown.as_bytes())), "{file}");
        }
    }

    #[test]
    fn kinds_are_the_built_in_filters() {
        let of = |path: &str| kind(&row(path, false));
        assert_eq!(of(r"C:\a.JPG"), Some(Filter::Image));
        assert_eq!(of(r"C:\a.png"), Some(Filter::Image));
        assert_eq!(of(r"C:\a.docx"), Some(Filter::Document));
        assert_eq!(of(r"C:\a.mp3"), Some(Filter::Audio));
        assert_eq!(of(r"C:\a.dll"), None);
        assert_eq!(of(r"C:\noext"), None);
        assert_eq!(kind(&row(r"C:\a.jpg", true)), Some(Filter::Folder));
        // Each extension is of one kind.
        let listed = Filter::ALL.iter().filter_map(|f| f.extensions());
        assert_eq!(
            listed.map(|e| e.split(';').count()).sum::<usize>(),
            KINDS.len()
        );
    }

    #[test]
    fn files_of_no_kind_come_last_either_way() {
        for dir in [SortDir::Asc, SortDir::Desc] {
            let sort = SortSpec {
                key: SortKey::Kind,
                dir,
            };
            let order = LabelOrder::new(&labels(sort).expect("kinds"));
            let cmp = |a: &str, b: &str| {
                let c = order.cmp((a.as_bytes(), false), (b.as_bytes(), false));
                if dir == SortDir::Desc { c.reverse() } else { c }
            };
            assert!(cmp("a.dll", "a.jpg").is_gt());
            assert!(cmp("noext", "a.mp4").is_gt());
            assert!(cmp("a.png", "b.jpg").is_eq());
            assert_eq!(cmp("a.mp3", "a.jpg").is_lt(), dir == SortDir::Asc);
        }
    }

    fn ext(name: &str, is_dir: bool) -> String {
        let name: Vec<u16> = name.encode_utf16().collect();
        String::from_utf16_lossy(extension(&name, is_dir))
    }

    fn row(path: &str, is_dir: bool) -> Row {
        let path: Box<[u16]> = path.encode_utf16().collect();
        let name_start = path.iter().rposition(|&c| c == u16::from(b'\\')).unwrap() + 1;
        Row {
            path,
            name_start: name_start as u32,
            size: None,
            mtime: None,
            ctime: None,
            is_dir,
            offline: false,
            icon: std::cell::Cell::new(0),
            more: Default::default(),
            asked: Default::default(),
        }
    }

    #[test]
    fn the_extension_is_after_the_last_dot() {
        assert_eq!(ext("notepad.exe", false), "exe");
        assert_eq!(ext("archive.tar.GZ", false), "GZ");
        assert_eq!(ext(".gitignore", false), "gitignore");
        assert_eq!(ext("README", false), "");
        assert_eq!(ext("trailing.", false), "");
        assert_eq!(ext("", false), "");
        // Folders have none, dots or not.
        assert_eq!(ext("v1.2", true), "");
    }

    #[test]
    fn a_type_is_kept_by_its_folded_extension() {
        let w = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        assert_eq!(key(&row(r"C:\a\x.TXT", false)), Some(w("txt")));
        assert_eq!(key(&row(r"C:\a\noext", false)), Some(Vec::new()));
        assert_eq!(key(&row(r"C:\a\v1.2", true)), None);
    }

    #[test]
    fn types_come_from_the_shell_and_are_kept() {
        // The shell's words depend on the machine; that there are some, and
        // that one extension in any case is asked once, does not.
        let folder = name(&row(r"C:\Windows", true));
        assert!(!folder.is_empty());
        let a = name(&row(r"C:\a\x.TXT", false));
        let b = name(&row(r"C:\b\y.txt", false));
        assert!(!a.is_empty());
        assert!(Rc::ptr_eq(&a, &b), "one lookup per extension");
        assert!(!name(&row(r"C:\a\noext", false)).is_empty());
    }

    #[test]
    fn a_name_learnt_is_kept_and_never_replaced() {
        let key = key(&row(r"C:\a\x.goz-learnt", false));
        assert_eq!(known(&key), None);
        learn(key.clone(), "First".encode_utf16().collect());
        // A second answer for the same type (looked up here meanwhile, say)
        // leaves the one kept, so text already shown does not change.
        learn(key.clone(), "Second".encode_utf16().collect());
        let kept = known(&key).expect("kept");
        assert_eq!(String::from_utf16_lossy(&kept), "First");
        assert!(Rc::ptr_eq(&kept, &name(&row(r"C:\b\y.GOZ-LEARNT", false))));
    }
}
