//! Options > Indexes, laid out as Everything 1.5's page (its labels, ids,
//! places and access keys), over gozd's index settings (`crate::indexes`).
//!
//! The switches are gozd's, read and written through an `IndexSettings`
//! on a thread of the page's own: the page shows "Asking gozd..." until the
//! answer comes, then gozd's settings, or (a gozd that cannot report them)
//! every switch greyed with the reason. Apply sends only what changed, then
//! reads the settings back, so the page never shows a change gozd did not
//! make; the status bar says how it went. A page made again while Apply is
//! under way (a new language makes every page again) waits for that answer
//! rather than ask gozd before the change is in.
//!
//! goz always indexes file sizes and dates modified, so those two stay on
//! and greyed. The database location, the multi-user database file name,
//! the journal and Force Rebuild are Everything's own, with nothing in
//! gozd to set: they are shown greyed, as Everything lays the page out.
//! What is goz's own, for exFAT and FAT32 volumes, is on a page below
//! (`fat_volumes.rs`).

use std::cell::Cell;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::SystemServices::SS_LEFT;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BS_AUTOCHECKBOX, ES_AUTOHSCROLL, ES_NUMBER, WM_APP, WM_DESTROY, WS_EX_CLIENTEDGE, WS_TABSTOP,
};

use crate::dialog::Class;
use crate::indexes::{IndexChange, IndexConfig, IndexSettings, Key};
use crate::options::{Page, RESTORE, Rows, checked, enable, order, set_check, set_text};
use crate::win::{self, Msg, parcel};
use crate::window::App;

// Everything's control ids.
const DB_LABEL: u16 = 1402;
const DB_LOCATION: u16 = 1187;
const DB_BROWSE: u16 = 1188;
const MULTI_USER: u16 = 1189;
const RECENT: u16 = 1193;
const JOURNAL: u16 = 1539;
const JOURNAL_LABEL: u16 = 1540;
const JOURNAL_SIZE: u16 = 1541;
const JOURNAL_UNIT: u16 = 1542;
const SIZE: u16 = 1194;
const FAST_SIZE: u16 = 1195;
const FOLDER_SIZE: u16 = 1204;
const CREATED: u16 = 1196;
const FAST_CREATED: u16 = 1197;
const MODIFIED: u16 = 1198;
const FAST_MODIFIED: u16 = 1199;
const ACCESSED: u16 = 1200;
const FAST_ACCESSED: u16 = 1201;
const ATTRIBUTES: u16 = 1202;
const FAST_ATTRIBUTES: u16 = 1203;
const FAST_EXTENSION: u16 = 1206;
const FORCE_REBUILD: u16 = 1191;
/// goz-gui's own: what the page says of gozd's settings.
const NOTE: u16 = 1600;

/// The page's own message: the settings' source answered.
pub(super) const WM_LOADED: u32 = WM_APP + 423;

/// Each setting shown here and its check box.
const SWITCHES: [(Key, u16); 11] = [
    (Key::IndexRecentChanges, RECENT),
    (Key::FastSizeSort, FAST_SIZE),
    (Key::IndexFolderSize, FOLDER_SIZE),
    (Key::IndexDateCreated, CREATED),
    (Key::FastDateCreatedSort, FAST_CREATED),
    (Key::FastDateModifiedSort, FAST_MODIFIED),
    (Key::IndexDateAccessed, ACCESSED),
    (Key::FastDateAccessedSort, FAST_ACCESSED),
    (Key::IndexAttributes, ATTRIBUTES),
    (Key::FastAttributesSort, FAST_ATTRIBUTES),
    (Key::FastExtensionSort, FAST_EXTENSION),
];

/// Everything's own, with nothing in gozd to set: always greyed (their
/// labels stay as Everything has them, not greyed).
const EVERYTHINGS_OWN: [u16; 7] = [
    DB_LOCATION,
    DB_BROWSE,
    MULTI_USER,
    JOURNAL,
    JOURNAL_SIZE,
    SIZE,
    MODIFIED,
];

const ALWAYS: &str = "goz always indexes file sizes and dates modified. The database \
                      location, the journal and Force Rebuild are Everything's own: gozd keeps \
                      its index in its service's folder, keeps no journal and rebuilds by itself.";

/// What the page knows of gozd's settings.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Known {
    Asking,
    Settings(IndexConfig),
    Unavailable(String),
}

/// The page's requests to the settings' source, shared with the threads
/// that run them: which window hears of an answer, and which answer it
/// shows.
///
/// Every request (the page asking as it is made, or Apply's change and
/// read-back) takes the next number, and only the answer to the last one
/// started counts: one asked before Apply's change may hold the settings
/// from before it, whenever it comes. The window told
/// is the page's as made last, so a page made again while a request is
/// under way hears of its answer in place of the window it was started
/// for.
#[derive(Debug, Default)]
pub(super) struct Requests<T> {
    /// The page's window as made now; 0 while there is none.
    page: usize,
    /// The number of the last request started (the first is 1).
    started: u64,
    /// The number of the latest request answered.
    answered: u64,
    /// That answer, until the page takes it.
    pub(super) answer: Option<Result<T, String>>,
}

impl<T> Requests<T> {
    /// A request starts: its number. An answer not taken yet is out of date.
    fn start(&mut self) -> u64 {
        self.answer = None;
        self.started += 1;
        self.started
    }

    /// Request `n`, the last started, could not be run: nothing waits for
    /// it.
    fn unstart(&mut self, n: u64) {
        if n == self.started && n > self.answered {
            self.started -= 1;
        }
    }

    /// Whether the last request started has not answered yet.
    pub(super) fn waiting(&self) -> bool {
        self.answered < self.started
    }

    /// The page's window was made: it hears of the answers from now on.
    /// True when it must ask gozd. While a request is under way it waits
    /// for that answer instead: a read of its own could reach gozd before
    /// Apply's change and show the settings from before it.
    pub(super) fn made(&mut self, page: usize) -> bool {
        self.page = page;
        !self.waiting()
    }

    /// The page's window `page` is going: no window hears of an answer
    /// until the page is made again.
    pub(super) fn gone(&mut self, page: usize) {
        if self.page == page {
            self.page = 0;
        }
    }

    /// Request `n` answered `got`. Kept unless a later request was started;
    /// then the window to tell, if the page has one.
    fn answered(&mut self, n: u64, got: Result<T, String>) -> Option<usize> {
        if n <= self.answered {
            return None;
        }
        self.answered = n;
        if n < self.started {
            return None;
        }
        self.answer = Some(got);
        (self.page != 0).then_some(self.page)
    }
}

/// Runs `work` on `source` on a thread of its own, as the latest of the
/// page's `requests`. Its answer is kept for the page (unless a later
/// request's came first) and the page's window as made by then hears of it
/// ([`WM_LOADED`]); then `then` runs with the rest of what `work` gave. `None`
/// if no thread could be had.
pub(super) fn request<A: Send + 'static, T: Send + 'static>(
    source: &Arc<dyn IndexSettings>,
    requests: &Arc<Mutex<Requests<A>>>,
    work: impl FnOnce(&dyn IndexSettings) -> (Result<A, String>, T) + Send + 'static,
    then: impl FnOnce(T) + Send + 'static,
) -> Option<JoinHandle<()>> {
    let source = Arc::clone(source);
    let shared = Arc::clone(requests);
    let n = lock(requests).start();
    let spawned = std::thread::Builder::new()
        .name("goz-index-settings".into())
        .spawn(move || {
            let (got, rest) = work(&*source);
            let tell = lock(&shared).answered(n, got);
            if let Some(page) = tell {
                // No payload. A page gone since drops it, and the one made
                // next asks again.
                win::post_app(page as HWND, WM_LOADED, 0, 0);
            }
            then(rest);
        });
    match spawned {
        Ok(thread) => Some(thread),
        Err(_) => {
            lock(requests).unstart(n);
            None
        }
    }
}

pub(super) fn lock<A>(requests: &Mutex<Requests<A>>) -> MutexGuard<'_, Requests<A>> {
    requests.lock().unwrap_or_else(|e| e.into_inner())
}

pub(super) struct Indexes {
    source: Arc<dyn IndexSettings>,
    /// The page's requests, shared with their threads.
    requests: Arc<Mutex<Requests<IndexConfig>>>,
    /// The settings as gozd has them (what Apply changes from).
    loaded: Cell<Option<IndexConfig>>,
}

impl Indexes {
    pub(super) fn new() -> Indexes {
        Indexes::over(crate::indexes::source())
    }

    fn over(source: Arc<dyn IndexSettings>) -> Indexes {
        Indexes {
            source,
            requests: Arc::new(Mutex::new(Requests::default())),
            loaded: Cell::new(None),
        }
    }

    fn requests(&self) -> MutexGuard<'_, Requests<IndexConfig>> {
        lock(&self.requests)
    }

    fn request<T: Send + 'static>(
        &self,
        work: impl FnOnce(&dyn IndexSettings) -> (Result<IndexConfig, String>, T) + Send + 'static,
        then: impl FnOnce(T) + Send + 'static,
    ) -> Option<JoinHandle<()>> {
        request(&self.source, &self.requests, work, then)
    }

    /// Asks the source; the page hears when it said.
    fn ask(&self, page: HWND) {
        if self.request(|source| (source.get(), ()), |()| {}).is_none() {
            show(
                page,
                &Known::Unavailable(crate::text::tr("The settings could not be read.").into()),
            );
        }
    }

    /// Sends `change` to the source, then reads the settings back so the
    /// page shows what gozd has; window `hwnd` is told how it went.
    fn send(&self, change: IndexChange, hwnd: HWND) -> Option<JoinHandle<()>> {
        let hwnd = hwnd as usize;
        self.request(
            move |source| {
                let said = match source.set(&change) {
                    Ok(done) => done,
                    Err(why) => {
                        crate::text::fmt("gozd's index settings were not changed: {}", &[&why])
                    }
                };
                (source.get(), said)
            },
            move |said| {
                // The window claims the text with the message; it is
                // dropped if the message could not be posted.
                parcel::post(hwnd as HWND, crate::window::WM_INDEX_SET, 0, said);
            },
        )
    }
}

/// The note under the switches.
fn note_of(known: &Known) -> String {
    match known {
        Known::Asking => crate::text::fmt(
            "Asking gozd for its index settings…\n\n{}",
            &[&crate::text::tr(ALWAYS)],
        ),
        Known::Settings(_) => crate::text::fmt(
            "These are gozd's settings, for every user of this computer; changing them takes goz-gui run as administrator.\n\n{}",
            &[&crate::text::tr(ALWAYS)],
        ),
        Known::Unavailable(why) => crate::text::fmt(
            "{} Until then they cannot be shown or changed here.\n\n{}",
            &[&why, &crate::text::tr(ALWAYS)],
        ),
    }
}

/// Shows `known` in the page's controls.
fn show(page: HWND, known: &Known) {
    // goz's own: on, greyed.
    set_check(page, SIZE, true);
    set_check(page, MODIFIED, true);
    for id in EVERYTHINGS_OWN {
        enable(page, id, false);
    }
    let settings = match known {
        Known::Settings(c) => Some(*c),
        _ => None,
    };
    for (key, id) in SWITCHES {
        set_check(page, id, settings.is_some_and(|c| c.get(key)));
    }
    enable(page, FORCE_REBUILD, false);
    set_text(page, NOTE, &note_of(known));
}

/// The switches as the page shows them, over `base`.
fn shown(page: HWND, base: IndexConfig) -> IndexConfig {
    let mut c = base;
    for (key, id) in SWITCHES {
        c.set(key, checked(page, id));
    }
    c
}

impl Page for Indexes {
    fn name(&self) -> &'static str {
        "Indexes"
    }

    fn order(&self) -> u32 {
        order::INDEXES
    }

    /// Everything's page at 100 %: its pixels (left 775, top 377 in a page
    /// at 763, 365) in dialog units of 1.5 × 1.625 pixels, from the rows'
    /// origin (8, 7).
    fn build(&self, rows: &mut Rows<'_>) {
        let check = WS_TABSTOP | BS_AUTOCHECKBOX as u32;
        let left = 82;
        let right_x = 90;
        let right_w = 167;
        rows.control(
            Class::Static,
            "Database &location:",
            DB_LABEL,
            SS_LEFT,
            0,
            (0, 0, 257, 9),
        )
        .control(
            Class::Edit,
            "",
            DB_LOCATION,
            WS_TABSTOP | ES_AUTOHSCROLL as u32,
            WS_EX_CLIENTEDGE,
            (0, 12, 203, 13),
        )
        .control(
            Class::Button,
            "&Browse...",
            DB_BROWSE,
            WS_TABSTOP,
            0,
            (207, 11, 50, 14),
        )
        .control(
            Class::Button,
            "&Multi-user database filename",
            MULTI_USER,
            check,
            0,
            (0, 29, 257, 10),
        )
        .control(
            Class::Button,
            "Index recent chan&ges",
            RECENT,
            check,
            0,
            (0, 42, 257, 10),
        )
        .control(
            Class::Button,
            "Enable journal",
            JOURNAL,
            check,
            0,
            (0, 57, left, 10),
        )
        .control(
            Class::Static,
            "Maximum size:",
            JOURNAL_LABEL,
            SS_LEFT,
            0,
            (right_x, 58, 50, 9),
        )
        .control(
            Class::Edit,
            "1024",
            JOURNAL_SIZE,
            WS_TABSTOP | (ES_AUTOHSCROLL | ES_NUMBER) as u32,
            WS_EX_CLIENTEDGE,
            (140, 55, 50, 13),
        )
        .control(
            Class::Static,
            "KB",
            JOURNAL_UNIT,
            SS_LEFT,
            0,
            (194, 58, 12, 9),
        )
        .control(
            Class::Button,
            "Index file &size",
            SIZE,
            check,
            0,
            (0, 72, left, 10),
        )
        .control(
            Class::Button,
            "Fast s&ize sort",
            FAST_SIZE,
            check,
            0,
            (right_x, 72, right_w, 10),
        )
        .control(
            Class::Button,
            "Index folder si&ze",
            FOLDER_SIZE,
            check,
            0,
            (0, 85, 257, 10),
        )
        .control(
            Class::Button,
            "Index &date created",
            CREATED,
            check,
            0,
            (0, 98, left, 10),
        )
        .control(
            Class::Button,
            "Fast date created sort",
            FAST_CREATED,
            check,
            0,
            (right_x, 98, right_w, 10),
        )
        .control(
            Class::Button,
            "Index da&te modified",
            MODIFIED,
            check,
            0,
            (0, 111, left, 10),
        )
        .control(
            Class::Button,
            "Fast date modified s&ort",
            FAST_MODIFIED,
            check,
            0,
            (right_x, 111, right_w, 10),
        )
        .control(
            Class::Button,
            "Index dat&e accessed",
            ACCESSED,
            check,
            0,
            (0, 124, left, 10),
        )
        .control(
            Class::Button,
            "Fast date accessed sort",
            FAST_ACCESSED,
            check,
            0,
            (right_x, 124, right_w, 10),
        )
        .control(
            Class::Button,
            "I&ndex attributes",
            ATTRIBUTES,
            check,
            0,
            (0, 137, left, 10),
        )
        .control(
            Class::Button,
            "Fast attrib&utes sort",
            FAST_ATTRIBUTES,
            check,
            0,
            (right_x, 137, right_w, 10),
        )
        .control(
            Class::Button,
            "Fast e&xtension sort",
            FAST_EXTENSION,
            check,
            0,
            (right_x, 150, right_w, 10),
        )
        .control(
            Class::Button,
            "&Force Rebuild",
            FORCE_REBUILD,
            WS_TABSTOP,
            0,
            (0, 162, 59, 14),
        )
        .control(Class::Static, "", NOTE, SS_LEFT, 0, (0, 182, 257, 50));
    }

    fn fill(&self, _app: &App, page: HWND) {
        // The last answer while the dialog is open; asked again each time
        // the page is made (gozd may have changed meanwhile), unless Apply
        // is still under way: its read-back is the answer then.
        self.loaded.set(None);
        show(page, &Known::Asking);
        let must_ask = self.requests().made(page as usize);
        if must_ask {
            self.ask(page);
        }
    }

    /// Greyed: everything until gozd's settings are known; a fast sort
    /// while its index is off, as Everything.
    fn update_enabled(&self, page: HWND) {
        let known = self.loaded.get().is_some();
        for (key, id) in SWITCHES {
            let needs = key.needs().is_none_or(|n| {
                let (_, nid) = SWITCHES[SWITCHES.iter().position(|&(k, _)| k == n).unwrap_or(0)];
                checked(page, nid)
            });
            enable(page, id, known && needs);
        }
        enable(page, RESTORE, known);
    }

    fn apply(&self, app: &App, page: HWND, problems: &mut Vec<String>) {
        let Some(old) = self.loaded.get() else {
            // Nothing could change: every switch was greyed.
            return;
        };
        let new = shown(page, old);
        let change = old.change_to(&new);
        if change.is_empty() {
            return;
        }
        if self.send(change, app.hwnd).is_none() {
            problems.push(crate::text::tr("gozd's index settings could not be changed").into());
        }
    }

    /// Everything's defaults, once gozd's settings are known.
    fn defaults(&self, page: HWND) {
        if self.loaded.get().is_none() {
            return;
        }
        let d = IndexConfig::default();
        for (key, id) in SWITCHES {
            set_check(page, id, d.get(key));
        }
    }

    fn message(&self, _app: &App, page: HWND, m: &Msg) -> Option<isize> {
        if m.id == WM_DESTROY {
            self.requests().gone(page as usize);
            return None;
        }
        if m.id != WM_LOADED {
            return None;
        }
        let got = self.requests().answer.take()?;
        let known = match got {
            Ok(c) => {
                self.loaded.set(Some(c));
                Known::Settings(c)
            }
            Err(why) => {
                self.loaded.set(None);
                Known::Unavailable(why)
            }
        };
        show(page, &known);
        self.update_enabled(page);
        Some(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::indexes::Volume;
    use goz_core::proto::VolumeChange;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    #[test]
    fn the_note_says_what_the_page_knows() {
        assert!(note_of(&Known::Asking).starts_with("Asking gozd"));
        let why = note_of(&Known::Unavailable("gozd 0.6.0 cannot.".into()));
        assert!(why.starts_with("gozd 0.6.0 cannot. Until then they cannot be shown"));
        assert!(note_of(&Known::Settings(IndexConfig::default())).contains("administrator"));
    }

    /// A gozd whose change waits until the test lets it through, as one
    /// behind an administrator prompt does, and that counts its reads.
    struct Slow {
        config: Mutex<IndexConfig>,
        reads: AtomicUsize,
        go: Mutex<mpsc::Receiver<()>>,
    }

    impl IndexSettings for Slow {
        fn get(&self) -> Result<IndexConfig, String> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            Ok(*self.config.lock().unwrap())
        }

        fn set(&self, change: &IndexChange) -> Result<String, String> {
            self.go.lock().unwrap().recv().map_err(|e| e.to_string())?;
            let mut c = self.config.lock().unwrap();
            for (name, on) in change.pairs() {
                if let Some(k) = Key::named(name) {
                    c.set(k, on);
                }
            }
            Ok("changed".into())
        }

        fn volumes(&self) -> Result<Vec<Volume>, String> {
            Ok(Vec::new())
        }

        fn change_volume(&self, _name: &str, _change: &VolumeChange) -> Result<String, String> {
            Ok(String::new())
        }
    }

    fn answered(r: &mut Requests<IndexConfig>, n: u64, c: IndexConfig) -> Option<usize> {
        r.answered(n, Ok(c))
    }

    #[test]
    fn a_page_made_again_during_apply_waits_for_its_answer() {
        let old = IndexConfig::default();
        let mut new = old;
        new.set(Key::IndexAttributes, true);
        let mut r = Requests::default();
        // The page is made and asks; gozd answers.
        assert!(r.made(1));
        let ask = r.start();
        assert_eq!(answered(&mut r, ask, old), Some(1));
        assert_eq!(r.answer.take(), Some(Ok(old)));
        // Apply starts, then the dialog makes the page again in a new
        // language: the new window waits for Apply and asks nothing.
        let apply = r.start();
        r.gone(1);
        assert!(!r.made(2));
        // Apply's read-back goes to the window made again.
        assert_eq!(answered(&mut r, apply, new), Some(2));
        assert_eq!(r.answer.take(), Some(Ok(new)));
        assert!(!r.waiting());
    }

    #[test]
    fn an_older_answer_after_a_newer_one_is_dropped() {
        let old = IndexConfig::default();
        let mut new = old;
        new.set(Key::FastExtensionSort, true);
        let mut r = Requests::default();
        r.made(1);
        let first = r.start();
        let second = r.start();
        assert_eq!(answered(&mut r, second, new), Some(1));
        assert_eq!(answered(&mut r, first, old), None);
        assert_eq!(r.answer, Some(Ok(new)));
    }

    /// The page asked, then Apply changed the settings: what the page asked
    /// for is from before, whether it comes now or waits to be taken.
    #[test]
    fn an_answer_from_before_apply_is_not_shown() {
        let old = IndexConfig::default();
        let mut new = old;
        new.set(Key::IndexAttributes, true);
        let mut r = Requests::default();
        r.made(1);
        let ask = r.start();
        let apply = r.start();
        assert_eq!(answered(&mut r, ask, old), None);
        assert!(r.answer.is_none() && r.waiting());
        assert_eq!(answered(&mut r, apply, new), Some(1));
        assert_eq!(r.answer.take(), Some(Ok(new)));

        let ask = r.start();
        assert_eq!(answered(&mut r, ask, old), Some(1));
        r.start();
        assert!(r.answer.is_none());
    }

    #[test]
    fn an_answer_with_no_page_to_tell_is_asked_for_again() {
        let mut r = Requests::default();
        r.made(1);
        let apply = r.start();
        r.gone(1);
        // A window that is not the page's now goes without changing that.
        r.gone(7);
        assert_eq!(answered(&mut r, apply, IndexConfig::default()), None);
        // Its message went to no window: the page made next asks.
        assert!(r.made(2));
    }

    #[test]
    fn a_request_that_could_not_start_is_not_waited_for() {
        let mut r = Requests::default();
        let n = r.start();
        r.unstart(n);
        assert!(!r.waiting());
        assert!(r.made(1));
        // One that did start still is.
        let n = r.start();
        let later = r.start();
        r.unstart(later);
        assert!(r.waiting());
        assert_eq!(answered(&mut r, n, IndexConfig::default()), Some(1));
        assert!(!r.waiting());
    }

    #[test]
    fn the_page_made_again_shows_what_apply_read_back_from_gozd() {
        let (go, wait) = mpsc::channel();
        let slow = Arc::new(Slow {
            config: Mutex::new(IndexConfig::default()),
            reads: AtomicUsize::new(0),
            go: Mutex::new(wait),
        });
        let page = Indexes::over(Arc::clone(&slow) as Arc<dyn IndexSettings>);
        let old = IndexConfig::default();
        let mut new = old;
        new.set(Key::IndexDateAccessed, true);
        // Apply: gozd takes the change only once the test lets it.
        let apply = page
            .send(old.change_to(&new), core::ptr::null_mut())
            .expect("a thread for Apply");
        // The page made again meanwhile asks nothing of its own.
        assert!(!page.requests().made(0));
        go.send(()).unwrap();
        apply.join().unwrap();
        assert_eq!(slow.reads.load(Ordering::SeqCst), 1, "Apply's read-back");
        assert_eq!(page.requests().answer.take(), Some(Ok(new)));
        // Once it is in, a page made again asks gozd.
        assert!(page.requests().made(0));
    }

    #[test]
    fn every_setting_has_its_switch_once() {
        let fat = super::super::fat_volumes::SWITCHES;
        for k in Key::ALL {
            assert_eq!(
                SWITCHES
                    .iter()
                    .chain(&fat)
                    .filter(|&&(key, _)| key == k)
                    .count(),
                1,
                "{k:?}"
            );
        }
        let mut ids: Vec<u16> = SWITCHES
            .iter()
            .map(|&(_, id)| id)
            .chain(EVERYTHINGS_OWN)
            .collect();
        ids.extend([
            FORCE_REBUILD,
            NOTE,
            RESTORE,
            DB_LABEL,
            JOURNAL_LABEL,
            JOURNAL_UNIT,
        ]);
        let n = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), n, "ids of their own");
    }
}
