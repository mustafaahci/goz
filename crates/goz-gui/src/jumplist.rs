//! goz-gui on the taskbar (Everything 1.5's `taskbar-identity`): an
//! AppUserModelID of its own for each instance (so a pinned goz-gui and
//! its windows group as one button, and a test instance never touches the
//! real one's), the window's relaunch command (what a pin made from the
//! running window starts), and a jump list with the recent searches and
//! the bookmarks: clicking one starts `goz-gui -s ...`, which a running
//! goz-gui takes over (`crate::instance`).
//!
//! The jump list is made on a thread of its own (the shell's destination
//! list can take a while), from what the window hands it.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{E_FAIL, PROPERTYKEY};
use windows::core::GUID;

use crate::win::com::Apartment;
use crate::win::shell::{self, JumpList, ObjectCollection, PropertyStore, ShellLink};

/// The most searches, and bookmarks, the jump list shows.
pub const MAX_ITEMS: usize = 10;

/// The longest title an entry gets; a longer search is cut with "…".
const TITLE_MAX: usize = 80;

/// The shell's AppUserModel keys ({9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3}),
/// and the title of a jump list entry (System.Title).
const APP_USER_MODEL: GUID = GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3);
const PKEY_RELAUNCH_COMMAND: PROPERTYKEY = PROPERTYKEY {
    fmtid: APP_USER_MODEL,
    pid: 2,
};
const PKEY_RELAUNCH_ICON: PROPERTYKEY = PROPERTYKEY {
    fmtid: APP_USER_MODEL,
    pid: 3,
};
const PKEY_RELAUNCH_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: APP_USER_MODEL,
    pid: 4,
};
const PKEY_ID: PROPERTYKEY = PROPERTYKEY {
    fmtid: APP_USER_MODEL,
    pid: 5,
};
const PKEY_TITLE: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xf29f85e0_4ff9_1068_ab91_08002b27b3d9),
    pid: 2,
};

static APP_ID: OnceLock<String> = OnceLock::new();

/// Entries the user took off the jump list (by their arguments): never put
/// back while goz-gui runs, as the shell asks.
static REMOVED: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// Each `update`'s turn: its thread makes the list only if no newer one
/// was asked for.
static TURNS: Turns = Turns::new();

/// Orders the threads that make the jump list. Each update takes a turn,
/// and its thread makes the list only while its turn is the latest, one
/// thread at a time. Threads that start together may run in any order,
/// but an older list is never made after a newer one, so the list the
/// shell keeps is the newest.
struct Turns {
    latest: AtomicU64,
    making: Mutex<()>,
}

impl Turns {
    const fn new() -> Self {
        Turns {
            latest: AtomicU64::new(0),
            making: Mutex::new(()),
        }
    }

    /// A new turn, which makes every earlier one stale.
    fn take(&self) -> u64 {
        self.latest.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Runs `make` if `turn` is still the latest, and no other thread is
    /// making a list; `None` when a newer turn was taken.
    fn run_if_latest<R>(&self, turn: u64, make: impl FnOnce() -> R) -> Option<R> {
        let _making = self.making.lock().unwrap_or_else(|p| p.into_inner());
        (self.latest.load(Ordering::SeqCst) == turn).then(make)
    }
}

/// The AppUserModelID of the instance with `key` (`crate::instance::key`:
/// its data folder and `-instance` name).
pub fn app_id_for(key: &str) -> String {
    let id: String = format!("goz.{key}")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
        .take(128)
        .collect();
    id
}

/// Takes the instance's AppUserModelID for the process: before any window
/// is made.
pub fn set_app_id(key: &str) {
    let id = APP_ID.get_or_init(|| app_id_for(key));
    let _ = shell::set_app_user_model_id(id);
}

/// A command-line argument quoted as `CommandLineToArgvW` reads it back.
pub fn quote_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_owned();
    }
    let mut out = String::from("\"");
    let mut slashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => slashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
                out.push('"');
                slashes = 0;
                continue;
            }
            _ => {}
        }
        if c != '\\' {
            out.extend(std::iter::repeat_n('\\', slashes));
            slashes = 0;
            out.push(c);
        }
    }
    out.extend(std::iter::repeat_n('\\', slashes * 2));
    out.push('"');
    out
}

fn args_line(args: &[String]) -> String {
    args.iter()
        .map(|a| quote_arg(a))
        .collect::<Vec<_>>()
        .join(" ")
}

/// An entry's title: the search on one line, cut to a sensible length.
pub fn title(text: &str) -> String {
    let one: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if one.chars().count() <= TITLE_MAX {
        one
    } else {
        let mut cut: String = one.chars().take(TITLE_MAX - 1).collect();
        cut.push('…');
        cut
    }
}

/// The jump list's entries: `(category, title, arguments)`, recent
/// searches first.
pub fn entries(
    searches: &[String],
    marks: &[(String, Vec<String>)],
    instance: Option<&str>,
) -> Vec<(&'static str, String, String)> {
    let mut base: Vec<String> = Vec::new();
    if let Some(name) = instance {
        base.push("-instance".into());
        base.push(name.into());
    }
    let mut out = Vec::new();
    for s in searches.iter().filter(|s| !s.is_empty()).take(MAX_ITEMS) {
        let mut args = base.clone();
        args.push("-s".into());
        args.push(s.clone());
        out.push((
            crate::text::tr("Recent Searches"),
            title(s),
            args_line(&args),
        ));
    }
    for (name, a) in marks.iter().take(MAX_ITEMS) {
        let mut args = base.clone();
        args.extend(a.iter().cloned());
        out.push((crate::text::tr("Bookmarks"), title(name), args_line(&args)));
    }
    out
}

/// The entries' titles and arguments by category, with the categories in
/// the order the entries first name them. The categories come from the
/// entries themselves, so the list is made in the language they were
/// made in, even if the language has changed since.
fn categories<'a>(
    items: &'a [(&'static str, String, String)],
) -> Vec<(&'static str, Vec<(&'a str, &'a str)>)> {
    let mut out: Vec<(&'static str, Vec<(&'a str, &'a str)>)> = Vec::new();
    for (category, title, args) in items {
        let entry = (title.as_str(), args.as_str());
        match out.iter_mut().find(|(c, _)| c == category) {
            Some((_, group)) => group.push(entry),
            None => out.push((category, vec![entry])),
        }
    }
    out
}

fn exe_path() -> String {
    std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Gives the window the instance's AppUserModelID and its relaunch
/// command, name and icon (a pin made from the running window starts the
/// same goz-gui).
pub fn set_relaunch(hwnd: windows_sys::Win32::Foundation::HWND, instance: Option<&str>) {
    let Some(id) = APP_ID.get() else { return };
    let exe = exe_path();
    let mut command = quote_arg(&exe);
    if let Some(name) = instance {
        command.push_str(" -instance ");
        command.push_str(&quote_arg(name));
    }
    // The window is this thread's; the store is released as it drops.
    let Ok(store) = PropertyStore::for_window(hwnd) else {
        return;
    };
    let _ = store.set_string(&PKEY_ID, id);
    let _ = store.set_string(&PKEY_RELAUNCH_COMMAND, &command);
    let _ = store.set_string(&PKEY_RELAUNCH_NAME, "goz-gui");
    let _ = store.set_string(&PKEY_RELAUNCH_ICON, &format!("{exe},0"));
    let _ = store.commit();
}

/// The data folder's `jump-list.log` when the test hook
/// (`GOZ_GUI_JUMP_LIST_LOG`) asks for one.
fn log_path() -> Option<std::path::PathBuf> {
    std::env::var_os("GOZ_GUI_JUMP_LIST_LOG")?;
    crate::store::location::data_file("jump-list.log")
}

/// Whether this goz-gui may make a jump list: a test run (a data folder of
/// its own, `GOZ_GUI_DATA_DIR`) leaves the shell's lists alone unless the
/// test hook asks for one (and then deletes it as it ends).
fn allowed() -> bool {
    std::env::var_os("GOZ_GUI_DATA_DIR").is_none() || log_path().is_some()
}

/// Makes the jump list again, on a thread of its own.
pub fn update(searches: Vec<String>, marks: Vec<(String, Vec<String>)>, instance: Option<String>) {
    if !allowed() {
        return;
    }
    let Some(id) = APP_ID.get().cloned() else {
        return;
    };
    let items = entries(&searches, &marks, instance.as_deref());
    let turn = TURNS.take();
    let spawned = std::thread::Builder::new()
        .name("goz-gui jump list".into())
        .spawn(move || {
            let result = TURNS.run_if_latest(turn, || commit(&id, &items));
            if let Some(path) = log_path() {
                let mut text = String::new();
                for (category, title, args) in &items {
                    text.push_str(&format!("{category}\t{title}\t{args}\r\n"));
                }
                text.push_str(&match result {
                    Some(Ok(skipped)) => {
                        format!("committed\t{skipped} removed by the user\r\n")
                    }
                    Some(Err(e)) => format!("failed\t{e}\r\n"),
                    None => "superseded\ta newer list was asked for\r\n".to_owned(),
                });
                use std::io::Write;
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                {
                    let _ = f.write_all(text.as_bytes());
                }
            }
        });
    drop(spawned);
}

/// Builds and commits the list; the number of entries left out because
/// the user removed them.
fn commit(id: &str, items: &[(&'static str, String, String)]) -> windows::core::Result<usize> {
    // This thread's own apartment, for the rest of its life; every COM
    // object is released as it drops.
    Apartment::sta().ok_or_else(|| windows::core::Error::from(E_FAIL))?;
    (|| {
        let list = JumpList::new()?;
        list.set_app_id(id)?;
        let removed = list.begin_list()?;
        let mut gone = REMOVED.lock().unwrap_or_else(|p| p.into_inner());
        let gone = gone.get_or_insert_with(HashSet::new);
        for i in 0..removed.count().unwrap_or(0) {
            if let Ok(link) = removed.link_at(i)
                && let Ok(args) = link.arguments()
            {
                gone.insert(args);
            }
        }
        let exe = exe_path();
        let mut skipped = 0;
        for (category, group) in categories(items) {
            let collection = ObjectCollection::new()?;
            let mut any = false;
            for (title, args) in group {
                if gone.contains(args) {
                    skipped += 1;
                    continue;
                }
                let link = ShellLink::new()?;
                link.set_path(&exe)?;
                link.set_arguments(args)?;
                link.set_icon_location(&exe, 0)?;
                link.set_description(title)?;
                let store = link.property_store()?;
                store.set_string(&PKEY_TITLE, title)?;
                store.commit()?;
                collection.add(&link)?;
                any = true;
            }
            if any {
                list.append_category(category, &collection)?;
            }
        }
        list.commit_list()?;
        Ok(skipped)
    })()
}

/// The test hook's clean-up: a test instance's jump list goes as it ends.
pub fn delete_for_test() {
    if log_path().is_none() {
        return;
    }
    let Some(id) = APP_ID.get() else { return };
    // As in `commit`.
    if Apartment::sta().is_none() {
        return;
    }
    if let Ok(list) = JumpList::new() {
        let _ = list.delete_list(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_quoted_as_windows_reads_them() {
        assert_eq!(quote_arg("abc"), "abc");
        assert_eq!(quote_arg(""), "\"\"");
        assert_eq!(quote_arg("a b"), "\"a b\"");
        assert_eq!(quote_arg(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quote_arg(r"C:\x y\"), r#""C:\x y\\""#);
        assert_eq!(quote_arg(r#"a\"b"#), r#""a\\\"b""#);
        assert_eq!(quote_arg(r"C:\dir"), r"C:\dir");
    }

    #[test]
    fn entries_are_searches_then_bookmarks() {
        let searches = vec!["report pdf".to_owned(), String::new(), "x".to_owned()];
        let marks = vec![(
            "Music".to_owned(),
            vec![
                "-s".into(),
                "*.mp3".into(),
                "-filter".into(),
                "Audio".into(),
            ],
        )];
        let e = entries(&searches, &marks, None);
        assert_eq!(e.len(), 3);
        assert_eq!(
            e[0],
            (
                "Recent Searches",
                "report pdf".into(),
                "-s \"report pdf\"".into()
            )
        );
        assert_eq!(e[1].2, "-s x");
        assert_eq!(
            e[2],
            ("Bookmarks", "Music".into(), "-s *.mp3 -filter Audio".into())
        );
        let named = entries(&searches[..1], &[], Some("work"));
        assert_eq!(named[0].2, "-instance work -s \"report pdf\"");
        let many: Vec<String> = (0..30).map(|i| i.to_string()).collect();
        assert_eq!(entries(&many, &[], None).len(), MAX_ITEMS);
    }

    #[test]
    fn categories_keep_the_order_and_titles_the_entries_have() {
        let item = |c: &'static str, t: &str| (c, t.to_owned(), format!("-s {t}"));
        let items = vec![
            item("最近搜索", "a"),
            item("最近搜索", "b"),
            item("书签", "Music"),
        ];
        assert_eq!(
            categories(&items),
            vec![
                ("最近搜索", vec![("a", "-s a"), ("b", "-s b")]),
                ("书签", vec![("Music", "-s Music")]),
            ]
        );
        let stray = vec![item("Bookmarks", "x"), item("Recent Searches", "y")];
        let grouped = categories(&stray);
        assert_eq!(grouped[0].0, "Bookmarks");
        assert_eq!(grouped[1].0, "Recent Searches");
        let mixed = vec![item("A", "1"), item("B", "2"), item("A", "3")];
        assert_eq!(
            categories(&mixed),
            vec![
                ("A", vec![("1", "-s 1"), ("3", "-s 3")]),
                ("B", vec![("2", "-s 2")]),
            ]
        );
        assert!(categories(&[]).is_empty());
    }

    #[test]
    fn a_category_with_no_entries_is_left_out() {
        let searches = vec!["report".to_owned()];
        let e = entries(&searches, &[], None);
        let grouped = categories(&e);
        assert_eq!(grouped.len(), 1);
        assert_eq!(grouped[0].0, e[0].0);
        assert!(categories(&entries(&[], &[], None)).is_empty());
    }

    #[test]
    fn a_stale_turn_makes_no_list() {
        let turns = Turns::new();
        let older = turns.take();
        let newer = turns.take();
        assert_eq!(turns.run_if_latest(newer, || "newer"), Some("newer"));
        assert_eq!(turns.run_if_latest(older, || "older"), None);
        let latest = turns.take();
        assert_eq!(turns.run_if_latest(latest, || 1), Some(1));
        assert_eq!(turns.run_if_latest(latest, || 2), Some(2));
    }

    #[test]
    fn the_newest_list_is_made_last_whatever_order_the_threads_run_in() {
        let turns = std::sync::Arc::new(Turns::new());
        let made = std::sync::Arc::new(Mutex::new(Vec::new()));
        let threads: Vec<_> = (0..16)
            .map(|_| {
                let turn = turns.take();
                let (turns, made) = (turns.clone(), made.clone());
                std::thread::spawn(move || {
                    turns.run_if_latest(turn, || made.lock().unwrap().push(turn));
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let made = made.lock().unwrap();
        assert_eq!(made.last(), Some(&16));
        assert!(made.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn titles_are_one_line_and_not_too_long() {
        assert_eq!(title("a\r\nb"), "a  b");
        let long = "x".repeat(200);
        assert_eq!(title(&long).chars().count(), TITLE_MAX);
        assert!(title(&long).ends_with('…'));
        assert_eq!(app_id_for("goz-gui-00ff"), "goz.goz-gui-00ff");
        assert!(app_id_for(&"y".repeat(300)).len() <= 128);
    }
}
