//! Options > General: what goz-gui puts in Windows for the user (see
//! `crate::integration`): starting with Windows, "Search goz..." on folders
//! in Explorer, the Start menu and Desktop shortcuts and the `goz:` URL
//! protocol, and (wave 4) the `.efu` file association, with Everything's
//! labels ("Start Everything on system
//! startup", "Show Search Everything folder context menu item", "Start
//! menu shortcut", "Desktop shortcut", "es: URL protocol") and ids. Each
//! box shows what is there now, not a setting: another program, or a copy
//! of goz-gui elsewhere, may have changed it. The Start menu shortcut
//! goz's installer makes is every user's, so its box is only shown then.

use windows_sys::Win32::Foundation::HWND;

use crate::integration::{self, Shortcut};
use crate::options::{
    Page, Rows, checked, combo_value, enable, fill_combo, order, select_combo, set_check,
};
use crate::text::Lang;
use crate::window::App;

/// Everything's control ids.
const STARTUP: u16 = 1059;
const FOLDER_ITEM: u16 = 1061;
const START_MENU: u16 = 1056;
const DESKTOP: u16 = 1058;
const URL: u16 = 1062;
const EFU: u16 = 1063;

/// goz-gui's own: the interface's language.
const LANGUAGE: u16 = 1100;

/// What the Language list offers: the system's, English, Chinese.
fn languages() -> Vec<(Lang, &'static str)> {
    Lang::ALL.iter().map(|&l| (l, l.label())).collect()
}

pub(super) struct General;

/// Each box: whether the thing is there, how to put it there or take it
/// away, and what to say when that fails.
struct Item {
    id: u16,
    has: fn() -> bool,
    set: fn(bool) -> bool,
    failed: &'static str,
}

const ITEMS: [Item; 6] = [
    Item {
        id: STARTUP,
        has: integration::starts_with_windows,
        set: integration::set_starts_with_windows,
        failed: "Starting with Windows could not be changed",
    },
    Item {
        id: FOLDER_ITEM,
        has: integration::has_folder_item,
        set: integration::set_folder_item,
        failed: "The folder item in Explorer could not be changed",
    },
    Item {
        id: START_MENU,
        has: || integration::has_shortcut(Shortcut::StartMenu),
        set: |on| integration::set_shortcut(Shortcut::StartMenu, on),
        failed: "The Start menu shortcut could not be changed",
    },
    Item {
        id: DESKTOP,
        has: || integration::has_shortcut(Shortcut::Desktop),
        set: |on| integration::set_shortcut(Shortcut::Desktop, on),
        failed: "The Desktop shortcut could not be changed",
    },
    Item {
        id: URL,
        has: integration::has_url_protocol,
        set: integration::set_url_protocol,
        failed: "The goz: URL protocol could not be changed",
    },
    // W4 (G1).
    Item {
        id: EFU,
        has: integration::has_efu_association,
        set: integration::set_efu_association,
        failed: "The EFU file association could not be changed",
    },
];

/// Whether the box is only shown: goz's installer put the shortcut there
/// for every user.
fn is_fixed(id: u16) -> bool {
    id == START_MENU && integration::is_in_every_start_menu()
}

impl Page for General {
    fn name(&self) -> &'static str {
        "General"
    }

    fn order(&self) -> u32 {
        order::GENERAL
    }

    fn build(&self, rows: &mut Rows<'_>) {
        rows.combo("&Language:", LANGUAGE, 60, 100)
            .check(STARTUP, "&Start goz-gui on system startup")
            .check(
                FOLDER_ITEM,
                "Show \"Search goz...\" folder context &menu item",
            )
            .check(START_MENU, "S&tart menu shortcut")
            .check(DESKTOP, "D&esktop shortcut")
            .check(URL, "goz: URL &protocol")
            .check(EFU, "EFU &file association");
    }

    fn fill(&self, app: &App, page: HWND) {
        fill_combo(page, LANGUAGE, &languages(), app.language());
        for item in &ITEMS {
            let fixed = is_fixed(item.id);
            set_check(page, item.id, fixed || (item.has)());
            enable(page, item.id, !fixed);
        }
    }

    /// Only what was changed is touched: a box left as it was leaves what
    /// is there alone.
    fn apply(&self, app: &App, page: HWND, problems: &mut Vec<String>) {
        app.set_language(combo_value(page, LANGUAGE, &languages()));
        for item in &ITEMS {
            if is_fixed(item.id) {
                continue;
            }
            let on = checked(page, item.id);
            if on != (item.has)() && !(item.set)(on) {
                problems.push(crate::text::tr(item.failed).into());
            }
        }
    }

    /// Everything's: none of them; the language is the system's.
    fn defaults(&self, page: HWND) {
        select_combo(page, LANGUAGE, &languages(), Lang::System);
        for item in &ITEMS {
            set_check(page, item.id, is_fixed(item.id));
        }
    }
}
