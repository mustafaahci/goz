//! Options > Indexes > FAT Volumes, goz's own: which exFAT and FAT32 volumes
//! gozd indexes and how, each volume's state, and what can be done to one now.
//!
//! The check boxes, and for each volume whether it is indexed and which folders
//! of it, are settings: kept on the page until OK or Apply. The buttons act at
//! once. All of it is gozd's, asked and changed as on the Indexes page; the list
//! is asked again every [`POLL_MS`], as a first read can take minutes.

use std::cell::{Cell, RefCell};
use std::sync::{Arc, Mutex};

use goz_core::proto::{VolumeChange, VolumeChoice};
use goz_core::types::VolumePhase;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::SystemServices::SS_LEFT;
use windows_sys::Win32::UI::Controls::{
    LVCF_TEXT, LVCF_WIDTH, LVCOLUMNW, LVIF_TEXT, LVIS_FOCUSED, LVIS_SELECTED, LVITEMW,
    LVN_ITEMCHANGED, LVNI_SELECTED, LVS_EX_DOUBLEBUFFER, LVS_EX_FULLROWSELECT, LVS_EX_LABELTIP,
    LVS_NOSORTHEADER, LVS_REPORT, LVS_SHOWSELALWAYS, LVS_SINGLESEL, NM_CUSTOMDRAW, NMLVCUSTOMDRAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BN_CLICKED, CBN_SELCHANGE, EN_CHANGE, ES_AUTOHSCROLL, ES_AUTOVSCROLL, ES_MULTILINE, ES_NUMBER,
    ES_WANTRETURN, WM_COMMAND, WM_DESTROY, WM_NOTIFY, WM_TIMER, WS_EX_CLIENTEDGE, WS_TABSTOP,
    WS_VSCROLL,
};

use super::indexes::{Requests, WM_LOADED, lock, request};
use crate::dialog::{Class, app_look, fill_last_column, list_custom_draw};
use crate::format;
use crate::indexes::{IndexChange, IndexConfig, IndexSettings, Key, Volume};
use crate::options::{
    LABEL, Page, RESTORE, Rows, checked, combo_value, enable, fill_combo, item, order,
    select_combo, set_check, set_text, text,
};
use crate::win::{self, Msg, dlg, lv, parcel};
use crate::window::App;

const FIXED: u16 = 1601;
const REMOVABLE: u16 = 1602;
const LIST: u16 = 1603;
const CHOICE: u16 = 1604;
const FOLDERS: u16 = 1605;
const RESCAN: u16 = 1606;
const PAUSE: u16 = 1607;
const FORGET: u16 = 1608;
const SAVE: u16 = 1609;
const OFFLINE: u16 = 1610;
const LOW_PRIORITY: u16 = 1611;
const HOURS: u16 = 1612;
const NOTE: u16 = 1613;

const TIMER: usize = 1;
const POLL_MS: u32 = 2000;

pub(super) const SWITCHES: [(Key, u16); 5] = [
    (Key::IndexFatVolumes, FIXED),
    (Key::IndexRemovableFatVolumes, REMOVABLE),
    (Key::SaveFatIndex, SAVE),
    (Key::SearchOfflineFatVolumes, OFFLINE),
    (Key::FatLowPriority, LOW_PRIORITY),
];

const CHOICES: [(VolumeChoice, &str); 3] = [
    (VolumeChoice::Auto, "As the boxes above say"),
    (VolumeChoice::Include, "Always"),
    (VolumeChoice::Exclude, "Never"),
];

/// The list's columns and their widths at 96 DPI; the last takes the rest.
const COLUMNS: [(&str, i32); 4] = [
    ("Volume", 52),
    ("Label", 86),
    ("File system", 70),
    ("State", 160),
];

/// What gozd said last.
#[derive(Clone, Debug, Default, PartialEq)]
struct Known {
    config: IndexConfig,
    volumes: Vec<Volume>,
}

/// A volume's settings as the page shows them, not applied yet.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Edit {
    guid: String,
    serial: u32,
    choice: VolumeChoice,
    folders: String,
}

pub(super) struct FatVolumes {
    source: Arc<dyn IndexSettings>,
    requests: Arc<Mutex<Requests<Known>>>,
    known: RefCell<Option<Known>>,
    edits: RefCell<Vec<Edit>>,
    /// The next answer fills the settings too, not only the list.
    refill: Cell<bool>,
    /// The page is changing its own controls: that is no change of the
    /// user's.
    busy: Cell<bool>,
}

fn load(source: &dyn IndexSettings) -> Result<Known, String> {
    Ok(Known {
        config: source.get()?,
        volumes: source.volumes()?,
    })
}

/// The folders typed, one a line.
fn folders_of(typed: &str) -> Vec<String> {
    let lines = typed.lines().map(str::trim).filter(|l| !l.is_empty());
    lines.map(str::to_owned).collect()
}

/// What makes `volume` as `edit` has it; nothing when it is so already.
fn change_of(volume: &Volume, edit: &Edit) -> Option<VolumeChange> {
    let folders = folders_of(&edit.folders);
    let only = edit.choice == VolumeChoice::Include;
    if edit.choice == volume.fat.choice && (!only || folders == volume.fat.only) {
        return None;
    }
    Some(if only {
        VolumeChange::Only(folders)
    } else {
        VolumeChange::Choose(edit.choice)
    })
}

/// The State column.
fn state_of(volume: &Volume) -> String {
    let fat = &volume.fat;
    if !fat.attached {
        let Some(saved_ft) = fat.saved_ft else {
            return crate::text::tr("Not attached").into();
        };
        let mut date = Vec::new();
        format::date(saved_ft, &mut date);
        let date = String::from_utf16_lossy(&date);
        return crate::text::fmt("Not attached, saved {}", &[&date]);
    }
    let status = volume.status.as_ref().filter(|_| fat.indexed);
    let Some((status, walk)) = status.and_then(|s| Some((s, s.walk.as_ref()?))) else {
        let what = if fat.indexed {
            "Starting"
        } else {
            "Not indexed"
        };
        return crate::text::tr(what).into();
    };
    if let phase @ (VolumePhase::Failed { .. } | VolumePhase::Offline) = &status.phase {
        return crate::window::phase_text(phase);
    }
    crate::indexes::progress(walk).unwrap_or_else(|| {
        crate::text::fmt("Indexed, {} entries", &[&format::grouped(status.entries)])
    })
}

fn cells_of(volume: &Volume) -> [String; 4] {
    let fat = &volume.fat;
    let mount = fat.mounts.first().map_or("", String::as_str);
    let mount = mount.trim_end_matches('\\');
    [
        if fat.attached {
            mount.to_owned()
        } else {
            format!("({mount})")
        },
        fat.label.clone(),
        fat.filesystem.clone(),
        state_of(volume),
    ]
}

impl FatVolumes {
    pub(super) fn new() -> FatVolumes {
        FatVolumes {
            source: crate::indexes::source(),
            requests: Arc::default(),
            known: RefCell::new(None),
            edits: RefCell::new(Vec::new()),
            refill: Cell::new(true),
            busy: Cell::new(false),
        }
    }

    fn quietly(&self, f: impl FnOnce()) {
        let was = self.busy.replace(true);
        f();
        self.busy.set(was);
    }

    fn ask(&self, page: HWND) {
        let asked = request(
            &self.source,
            &self.requests,
            |source| (load(source), ()),
            |()| {},
        );
        if asked.is_none() {
            set_text(
                page,
                NOTE,
                crate::text::tr("The settings could not be read."),
            );
        }
    }

    /// Makes `change` and each of `volumes`' (its name and what to do), then
    /// asks gozd again; window `hwnd` is told how it went. False if no thread
    /// could be had.
    fn send(&self, change: IndexChange, volumes: Vec<(String, VolumeChange)>, hwnd: HWND) -> bool {
        let hwnd = hwnd as usize;
        let work = move |source: &dyn IndexSettings| {
            let mut said = Ok(String::new());
            if !change.is_empty() {
                said = source.set(&change);
            }
            for (name, change) in &volumes {
                if said.is_ok() {
                    said = source.change_volume(name, change);
                }
            }
            let said = said.unwrap_or_else(|why| {
                crate::text::fmt("gozd's index settings were not changed: {}", &[&why])
            });
            (load(source), said)
        };
        let then = move |said| {
            parcel::post(hwnd as HWND, crate::window::WM_INDEX_SET, 0, said);
        };
        request(&self.source, &self.requests, work, then).is_some()
    }

    /// The volume selected in the list.
    fn selected(&self, page: HWND) -> Option<Volume> {
        let at = lv::next_item(item(page, LIST), -1, LVNI_SELECTED);
        let known = self.known.borrow();
        known
            .as_ref()?
            .volumes
            .get(usize::try_from(at).ok()?)
            .cloned()
    }

    /// What the page shows, or is to show, for `volume`.
    fn edit_of(&self, volume: &Volume) -> Edit {
        let edits = self.edits.borrow();
        let kept = edits.iter().find(|e| (&*e.guid, e.serial) == volume.id());
        kept.cloned().unwrap_or_else(|| Edit {
            guid: volume.fat.guid.clone(),
            serial: volume.fat.serial,
            choice: volume.fat.choice,
            folders: volume.fat.only.join("\r\n"),
        })
    }

    /// Keeps what the user set for the volume selected.
    fn keep_edit(&self, page: HWND) {
        let Some(volume) = self.selected(page) else {
            return;
        };
        let edit = Edit {
            choice: combo_value(page, CHOICE, &CHOICES),
            folders: text(page, FOLDERS),
            ..self.edit_of(&volume)
        };
        let mut edits = self.edits.borrow_mut();
        edits.retain(|e| (&*e.guid, e.serial) != volume.id());
        edits.push(edit);
    }

    fn show_selected(&self, page: HWND) {
        let edit = self.selected(page).map(|v| self.edit_of(&v));
        let (choice, folders) = edit.map_or_else(Default::default, |e| (e.choice, e.folders));
        self.quietly(|| {
            select_combo(page, CHOICE, &CHOICES, choice);
            if text(page, FOLDERS) != folders {
                set_text(page, FOLDERS, &folders);
            }
        });
    }

    /// Shows `new`'s volumes, the one selected before still selected.
    fn show_list(&self, page: HWND, new: &[Volume]) {
        let list = item(page, LIST);
        let before = self.selected(page);
        let rows = |volumes: &[Volume]| -> Vec<_> { volumes.iter().map(cells_of).collect() };
        let was = match &*self.known.borrow() {
            Some(known) => rows(&known.volumes),
            None => Vec::new(),
        };
        let now = rows(new);
        self.quietly(|| {
            if was.len() != now.len() || was.is_empty() {
                lv::delete_all_items(list);
                for (at, cells) in now.iter().enumerate() {
                    let at = at as i32;
                    let new = LVITEMW {
                        mask: LVIF_TEXT,
                        iItem: at,
                        ..Default::default()
                    };
                    lv::insert_item(list, new, Some(&cells[0]));
                    for (sub, cell) in cells.iter().enumerate().skip(1) {
                        lv::set_item_text(list, at, sub as i32, cell);
                    }
                }
            } else {
                // Only what changed, or the list would flicker.
                for (at, (was, now)) in was.iter().zip(&now).enumerate() {
                    for (sub, (was, now)) in was.iter().zip(now).enumerate() {
                        if was != now {
                            lv::set_item_text(list, at as i32, sub as i32, now);
                        }
                    }
                }
            }
            let same = |v: &Volume| before.as_ref().is_some_and(|b| b.id() == v.id());
            if !new.is_empty() {
                let at = new.iter().position(same).unwrap_or(0);
                let on = LVIS_SELECTED | LVIS_FOCUSED;
                lv::set_item_state(list, at as i32, on, on);
            }
            fill_last_column(list);
        });
    }

    fn show_config(&self, page: HWND, config: &IndexConfig) {
        self.quietly(|| {
            for (key, id) in SWITCHES {
                set_check(page, id, config.get(key));
            }
            set_text(page, HOURS, &config.rescan_hours.to_string());
        });
    }

    fn answered(&self, page: HWND, got: Result<Known, String>) {
        let known = match got {
            Ok(known) => known,
            Err(why) => {
                self.show_list(page, &[]);
                *self.known.borrow_mut() = None;
                // What the user set and did not apply stays for when it answers.
                set_text(page, NOTE, &why);
                self.update_enabled(page);
                return;
            }
        };
        self.show_list(page, &known.volumes);
        let refill = self.refill.take();
        if refill {
            self.edits.borrow_mut().clear();
            self.show_config(page, &known.config);
        }
        if refill || self.known.borrow().is_none() {
            let note = "These are gozd's settings, for every user of this computer; changing them takes goz-gui run as administrator.";
            set_text(page, NOTE, crate::text::tr(note));
        }
        *self.known.borrow_mut() = Some(known);
        self.show_selected(page);
        self.update_enabled(page);
    }

    /// A button: does `change` to the volume selected.
    fn act(&self, app: &App, page: HWND, change: VolumeChange) {
        if let Some(volume) = self.selected(page)
            && !self.send(
                IndexChange::default(),
                vec![(volume.name(), change)],
                app.hwnd,
            )
        {
            app.options_applied(vec![
                crate::text::tr("gozd's index settings could not be changed").into(),
            ]);
        }
        self.update_enabled(page);
    }
}

impl Page for FatVolumes {
    fn name(&self) -> &'static str {
        "FAT Volumes"
    }

    fn parent(&self) -> Option<&'static str> {
        Some("Indexes")
    }

    fn order(&self) -> u32 {
        order::FAT_VOLUMES
    }

    fn build(&self, rows: &mut Rows<'_>) {
        let w = rows.width();
        rows.check(FIXED, "Index &fixed exFAT and FAT32 volumes")
            .check(REMOVABLE, "Index &removable exFAT and FAT32 volumes")
            .control(
                Class::Named("SysListView32"),
                "",
                LIST,
                WS_TABSTOP | LVS_REPORT | LVS_SHOWSELALWAYS | LVS_SINGLESEL | LVS_NOSORTHEADER,
                WS_EX_CLIENTEDGE,
                (0, 0, w, 50),
            )
            .skip(54)
            .combo("&Index this volume:", CHOICE, 76, 104)
            .control(
                Class::Static,
                "&Only these folders of it, one a line:",
                LABEL,
                SS_LEFT,
                0,
                (0, 0, w, 9),
            )
            .skip(10)
            .control(
                Class::Edit,
                "",
                FOLDERS,
                WS_TABSTOP
                    | WS_VSCROLL
                    | (ES_MULTILINE | ES_WANTRETURN | ES_AUTOVSCROLL | ES_AUTOHSCROLL) as u32,
                WS_EX_CLIENTEDGE,
                (0, 0, w, 27),
            )
            .skip(31);
        for (at, id, label) in [
            (0, RESCAN, "Rescan &Now"),
            (62, PAUSE, "&Pause"),
            (124, FORGET, "For&get Saved Index"),
        ] {
            let w = if id == FORGET { 80 } else { 58 };
            rows.control(Class::Button, label, id, WS_TABSTOP, 0, (at, 0, w, 14));
        }
        rows.skip(18)
            .check(SAVE, "Sa&ve the index, to search at once after a start")
            .check(
                OFFLINE,
                "Search volumes that are not &attached, as last saved",
            )
            .check(LOW_PRIORITY, "Check folders at low &disk priority")
            .control(
                Class::Static,
                "&Check all folders every",
                LABEL,
                SS_LEFT,
                0,
                (0, 2, 82, 9),
            )
            .control(
                Class::Edit,
                "",
                HOURS,
                WS_TABSTOP | (ES_AUTOHSCROLL | ES_NUMBER) as u32,
                WS_EX_CLIENTEDGE,
                (82, 0, 30, 13),
            )
            .control(
                Class::Static,
                "hours (0: only when needed)",
                LABEL,
                SS_LEFT,
                0,
                (116, 2, w - 116, 9),
            )
            .skip(16)
            .control(Class::Static, "", NOTE, SS_LEFT, 0, (0, 0, w, 18));
    }

    fn fill(&self, _app: &App, page: HWND) {
        let list = item(page, LIST);
        let ex = LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_LABELTIP;
        lv::set_extended_style(list, ex, ex);
        let dpi = crate::custom::window_dpi(page) as i32;
        for (i, (title, width)) in COLUMNS.into_iter().enumerate() {
            let column = LVCOLUMNW {
                mask: LVCF_TEXT | LVCF_WIDTH,
                cx: width * dpi / 96,
                ..Default::default()
            };
            lv::insert_column(list, i as i32, column, Some(crate::text::tr(title)));
        }
        fill_last_column(list);
        fill_combo(page, CHOICE, &CHOICES, VolumeChoice::Auto);
        set_text(
            page,
            NOTE,
            crate::text::tr("Asking gozd for its index settings…"),
        );
        *self.known.borrow_mut() = None;
        self.edits.borrow_mut().clear();
        self.refill.set(true);
        let must_ask = lock(&self.requests).made(page as usize);
        if must_ask {
            self.ask(page);
        }
        win::set_timer(page, TIMER, POLL_MS);
    }

    fn update_enabled(&self, page: HWND) {
        let known = self.known.borrow().is_some();
        for (_, id) in SWITCHES {
            enable(page, id, known);
        }
        enable(page, OFFLINE, known && checked(page, SAVE));
        enable(page, HOURS, known);
        enable(page, RESTORE, known);

        let volume = self.selected(page);
        enable(page, CHOICE, volume.is_some());
        let only = combo_value(page, CHOICE, &CHOICES) == VolumeChoice::Include;
        enable(page, FOLDERS, volume.is_some() && only);
        let idle = !lock(&self.requests).waiting();
        let walk = volume.as_ref().and_then(|v| v.status.as_ref()?.walk);
        enable(page, RESCAN, idle && walk.is_some());
        // With nothing being read there is nothing to pause.
        let pauses = walk.is_some_and(|w| w.paused || w.of_folders != 0);
        enable(page, PAUSE, idle && pauses);
        let paused = walk.is_some_and(|w| w.paused);
        let label = if paused { "Re&sume" } else { "&Pause" };
        let label = crate::text::tr(label);
        if text(page, PAUSE) != label {
            set_text(page, PAUSE, label);
        }
        let saved = volume.is_some_and(|v| v.fat.saved_ft.is_some() || !v.fat.attached);
        enable(page, FORGET, idle && saved);
    }

    fn changed(&self, _page: HWND, id: u16, code: u32) -> bool {
        !self.busy.get() && id != LIST && matches!(code, BN_CLICKED | CBN_SELCHANGE | EN_CHANGE)
    }

    fn apply(&self, app: &App, page: HWND, problems: &mut Vec<String>) {
        let (change, volumes) = {
            let known = self.known.borrow();
            let Some(known) = known.as_ref() else {
                return;
            };
            let mut new = known.config;
            for (key, id) in SWITCHES {
                new.set(key, checked(page, id));
            }
            new.rescan_hours = hours(&text(page, HOURS), new.rescan_hours);
            let volumes: Vec<_> = known
                .volumes
                .iter()
                .filter_map(|v| Some((v.name(), change_of(v, &self.edit_of(v))?)))
                .collect();
            (known.config.change_to(&new), volumes)
        };
        if change.is_empty() && volumes.is_empty() {
            return;
        }
        self.refill.set(true);
        if !self.send(change, volumes, app.hwnd) {
            problems.push(crate::text::tr("gozd's index settings could not be changed").into());
        }
    }

    /// The boxes' defaults; the volumes keep what was chosen for them.
    fn defaults(&self, page: HWND) {
        if self.known.borrow().is_some() {
            self.show_config(page, &IndexConfig::default());
        }
    }

    fn message(&self, app: &App, page: HWND, m: &Msg) -> Option<isize> {
        match m.id {
            WM_DESTROY => {
                lock(&self.requests).gone(page as usize);
                None
            }
            WM_LOADED => {
                let got = lock(&self.requests).answer.take()?;
                self.answered(page, got);
                Some(0)
            }
            WM_TIMER if m.w == TIMER => {
                let waiting = lock(&self.requests).waiting();
                if !waiting && win::is_visible(page) {
                    self.ask(page);
                }
                Some(0)
            }
            WM_NOTIFY => {
                let n = m.notify()?;
                if n.from() != item(page, LIST) {
                    return None;
                }
                match n.code() {
                    NM_CUSTOMDRAW => {
                        let cd = n.get::<NMLVCUSTOMDRAW>()?;
                        let answer = list_custom_draw(n.from(), &cd, app_look().dark);
                        dlg::set_result(page, answer);
                        Some(1)
                    }
                    LVN_ITEMCHANGED if !self.busy.get() => {
                        self.show_selected(page);
                        self.update_enabled(page);
                        Some(0)
                    }
                    _ => None,
                }
            }
            WM_COMMAND if !self.busy.get() => {
                let (id, code) = (win::loword(m.w), u32::from(win::hiword(m.w)));
                let change = match (id, code) {
                    (CHOICE, CBN_SELCHANGE) | (FOLDERS, EN_CHANGE) => {
                        self.keep_edit(page);
                        return None; // a change, noted by the dialog
                    }
                    (RESCAN, BN_CLICKED) => VolumeChange::Rescan,
                    (FORGET, BN_CLICKED) => VolumeChange::Forget,
                    (PAUSE, BN_CLICKED) => {
                        let volume = self.selected(page)?;
                        match volume.status.and_then(|s| s.walk) {
                            Some(walk) if walk.paused => VolumeChange::Resume,
                            _ => VolumeChange::Pause,
                        }
                    }
                    _ => return None,
                };
                self.act(app, page, change);
                Some(1)
            }
            _ => None,
        }
    }
}

/// Hours as typed, 0 for never; `fallback` if not a number.
fn hours(text: &str, fallback: u32) -> u32 {
    text.trim().parse().unwrap_or(fallback)
}

#[cfg(test)]
mod tests {
    use super::*;
    use goz_core::proto::{FatVolume, VolumeStatus, WalkInfo};

    #[test]
    fn no_hours_stay_none() {
        assert_eq!(hours("0", 24), 0);
        assert_eq!(hours(" 24 ", 0), 24);
        assert_eq!(hours("", 24), 24);
    }

    fn volume() -> Volume {
        Volume {
            fat: FatVolume {
                mounts: vec![r"X:\".into()],
                attached: true,
                indexed: true,
                serial: 0x1A2B_003C,
                ..FatVolume::default()
            },
            status: Some(VolumeStatus {
                guid: String::new(),
                mounts: Vec::new(),
                phase: VolumePhase::Live,
                entries: 1234,
                generation: 0,
                metadata_pending: false,
                journal_max_bytes: None,
                has_orphans: false,
                has_parent_cycle: false,
                names_waiting: 0,
                placeholders_created: 0,
                delete_of_unknown: 0,
                stale_slots: 0,
                link_reconciles_dropped: 0,
                memory: None,
                columns: Vec::new(),
                filesystem: "exFAT".into(),
                walk: Some(WalkInfo::default()),
            }),
        }
    }

    #[test]
    fn a_volumes_state_is_said_in_a_few_words() {
        let mut v = volume();
        assert_eq!(state_of(&v), "Indexed, 1,234 entries");
        let walk = |v: &mut Volume, scanned_ft, paused| {
            v.status.as_mut().unwrap().walk = Some(WalkInfo {
                read_folders: 5,
                of_folders: 1200,
                scanned_ft,
                paused,
                ..WalkInfo::default()
            });
            state_of(v)
        };
        assert_eq!(walk(&mut v, None, false), "Reading folders: 5, 1,200 found");
        assert_eq!(walk(&mut v, Some(1), false), "Checking folders: 5 of 1,200");
        assert_eq!(
            walk(&mut v, Some(1), true),
            "Paused, 5 of 1,200 folders read"
        );
        v.status.as_mut().unwrap().phase = VolumePhase::Offline;
        assert_eq!(state_of(&v), "offline");
        v.status = None;
        assert_eq!(state_of(&v), "Starting");
        assert_eq!(v.name(), "X:");
        v.fat.indexed = false;
        assert_eq!(state_of(&v), "Not indexed");
        v.fat.attached = false;
        assert_eq!(state_of(&v), "Not attached");
        assert_eq!(
            (v.name(), &cells_of(&v)[0][..]),
            ("1A2B-003C".into(), "(X:)")
        );
        v.fat.saved_ft = Some(134_000_000_000_000_000);
        assert!(state_of(&v).starts_with("Not attached, saved "));
    }

    /// gozd not answering once takes nothing from what was set on the page.
    #[test]
    fn an_edit_outlives_a_failed_answer() {
        let page = FatVolumes::new();
        let none = std::ptr::null_mut();
        page.answered(none, Ok(Known::default()));
        let edit = Edit {
            guid: "guid".into(),
            serial: 1,
            choice: VolumeChoice::Include,
            folders: "DCIM".into(),
        };
        page.edits.borrow_mut().push(edit.clone());
        page.answered(none, Err("no answer".into()));
        assert!(page.known.borrow().is_none());
        page.answered(none, Ok(Known::default()));
        assert_eq!(*page.edits.borrow(), [edit]);
        page.refill.set(true);
        page.answered(none, Ok(Known::default()));
        assert!(page.edits.borrow().is_empty(), "applied");
    }

    /// Only what differs is sent; folders count while the volume is indexed
    /// for itself.
    #[test]
    fn an_edit_is_one_change_or_none() {
        let mut v = volume();
        let edit = |choice, folders: &str| Edit {
            guid: String::new(),
            serial: 0,
            choice,
            folders: folders.into(),
        };
        use VolumeChoice::{Auto, Exclude, Include};
        let only =
            |folders: &[&str]| VolumeChange::Only(folders.iter().map(|&f| f.to_owned()).collect());
        assert_eq!(change_of(&v, &edit(Auto, "a")), None);
        assert_eq!(
            change_of(&v, &edit(Exclude, "a")),
            Some(VolumeChange::Choose(Exclude))
        );
        assert_eq!(change_of(&v, &edit(Include, "")), Some(only(&[])));
        v.fat.choice = Include;
        v.fat.only = vec!["a b".into(), "c".into()];
        assert_eq!(change_of(&v, &edit(Include, "a b\r\n\r\n c \r\n")), None);
        assert_eq!(change_of(&v, &edit(Include, "c")), Some(only(&["c"])));
    }

    #[test]
    fn the_rows_fit_the_page() {
        let mut t = crate::dialog::Template::child(crate::options::PAGE_W, crate::options::PAGE_H);
        let mut rows = Rows::new(&mut t);
        FatVolumes::new().build(&mut rows);
        assert!(rows.y() + 18 <= crate::options::PAGE_H, "{}", rows.y());
    }
}
