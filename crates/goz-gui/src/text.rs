//! The interface's language: the text goz-gui shows, in the user's own.
//!
//! Every string the window, its dialogs, menus and status bar show is
//! written in English in the code and passes through [`tr`] as it is put
//! where the user reads it (`crate::menu`, `crate::dialog`,
//! `crate::status`, ...). A string the dictionary does not have stays
//! English, so a translation can be added one at a time, and a language
//! that is only half done still works.
//!
//! What a file keeps is never translated: settings values, `Filters.csv`,
//! `Bookmarks.csv`, `Session.json` and an EFU's column titles go through
//! the functions that name things (`Filter::title`, `columns::title`,
//! `sort_name`) and not through this module. The display functions
//! (`columns::display_title`, `Filter::display_title`, ...) translate what
//! those name for the screen.

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU8, Ordering};

#[cfg(test)]
mod coverage;
mod zh_cn;

/// The language of the interface, as Options > General offers it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Lang {
    /// The system's UI language (`GetUserDefaultUILanguage`).
    #[default]
    System,
    /// English.
    En,
    /// Chinese, Simplified (`zh-CN`).
    ZhCn,
}

impl Lang {
    /// The languages Options > General lists.
    pub const ALL: [Lang; 3] = [Lang::System, Lang::En, Lang::ZhCn];

    /// The language the settings' `language` number names: `0` the system's,
    /// else the language's LCID.
    pub fn from_number(n: i64) -> Lang {
        match n {
            1033 => Lang::En,
            2052 => Lang::ZhCn,
            _ => Lang::System,
        }
    }

    /// The number the settings keep: the LCID, or `0` for the system's.
    pub fn number(self) -> u16 {
        match self {
            Lang::System => 0,
            Lang::En => 1033,
            Lang::ZhCn => 2052,
        }
    }

    /// The language's name in itself, as its list shows it.
    pub fn label(self) -> &'static str {
        match self {
            Lang::System => "System default",
            Lang::En => "English",
            Lang::ZhCn => "简体中文",
        }
    }

    /// `self` as the interface is, with the system's language (`system`,
    /// English or Chinese) resolved.
    pub fn resolved(self, system: Lang) -> Lang {
        match self {
            Lang::System => system,
            Lang::En | Lang::ZhCn => self,
        }
    }
}

/// The interface's language now: English (0) or Chinese (1). Tests start
/// in English, as the strings they read were written.
static CURRENT: AtomicU8 = AtomicU8::new(0);

/// The language the interface is in now (English before [`set`], and in
/// tests, which read the English strings).
pub fn lang() -> Lang {
    if CURRENT.load(Ordering::Relaxed) == 1 {
        Lang::ZhCn
    } else {
        Lang::En
    }
}

/// Whether the interface is in Chinese.
pub fn is_zh() -> bool {
    lang() == Lang::ZhCn
}

/// The face the window's own fonts use, when the interface's language
/// wants one other than Windows' message font. See [`message_face_for`].
pub fn message_face() -> Option<&'static str> {
    message_face_for(crate::win::locale::user_ui_language(), lang())
}

/// The face for a system whose UI language is `system` (a LANGID) showing
/// the interface in `lang`: Microsoft YaHei UI when the interface is Chinese
/// and the system is not, as on an English Windows set to Chinese in
/// Options, whose message font may not have the glyphs. A Chinese Windows,
/// Simplified or Traditional, keeps its own message font, which already
/// shows Chinese: Traditional Windows' is Microsoft JhengHei UI, and YaHei
/// would draw everything in it, the user's file names too, in the
/// mainland's shapes.
fn message_face_for(system: u16, lang: Lang) -> Option<&'static str> {
    (lang == Lang::ZhCn && !is_chinese(system)).then_some("Microsoft YaHei UI")
}

/// Sets the interface's language from the settings' `language` value: the
/// system's own when it says `System`. The `GOZ_GUI_LANG` test override
/// takes precedence both at startup and when settings change.
pub fn set(setting: Lang) {
    let system = if system_is_chinese() {
        Lang::ZhCn
    } else {
        Lang::En
    };
    let lang = hook().unwrap_or(setting).resolved(system);
    CURRENT.store(u8::from(lang == Lang::ZhCn), Ordering::Relaxed);
}

/// `GOZ_GUI_LANG` (tests and screenshots): `en`, `zh-CN` or `system`.
fn hook() -> Option<Lang> {
    let v = std::env::var("GOZ_GUI_LANG").ok()?;
    match v.trim().to_ascii_lowercase().as_str() {
        "en" | "en-us" => Some(Lang::En),
        "zh" | "zh-cn" | "zh-hans" => Some(Lang::ZhCn),
        "system" => Some(Lang::System),
        _ => None,
    }
}

/// Whether the user's UI language is Chinese (any script; the interface
/// has Simplified Chinese only).
fn system_is_chinese() -> bool {
    is_chinese(crate::win::locale::user_ui_language())
}

/// Whether the LANGID `id` is Chinese in any script or region.
fn is_chinese(id: u16) -> bool {
    // LANG_CHINESE, the primary language's 10 bits of a LANGID.
    id & 0x3ff == 0x04
}

/// The dictionary: each English string the interface shows and what it
/// says in Chinese, in no particular order.
static DICTIONARY: LazyLock<HashMap<&'static str, &'static str>> =
    LazyLock::new(|| zh_cn::ENTRIES.iter().copied().collect());

/// `text` in the interface's language; the text itself when the dictionary
/// has no translation for it (or the language is English).
pub fn tr(text: &str) -> &str {
    tr_in(lang(), text)
}

/// [`tr`] for `lang` given, without the global: what the tests use.
pub fn tr_in(lang: Lang, text: &str) -> &str {
    if lang != Lang::ZhCn {
        return text;
    }
    DICTIONARY.get(text).copied().unwrap_or(text)
}

/// A menu item's label in the interface's language: the text before its
/// tab (the shortcut after it, `Ctrl+X`, stays as it is).
pub fn menu_label(lang: Lang, text: &str) -> String {
    if lang != Lang::ZhCn {
        return text.to_owned();
    }
    match text.split_once('\t') {
        Some((label, shortcut)) => match DICTIONARY.get(label) {
            Some(zh) => format!("{zh}\t{shortcut}"),
            None => text.to_owned(),
        },
        None => tr_in(lang, text).to_owned(),
    }
}

/// The way to a menu item, `Tools > Start goz Service`, from the labels of
/// the menus and the item on it (`&Tools`, `&Start goz Service`): each in
/// the interface's language, as the menu shows it, without its access key.
pub fn menu_path(labels: &[&str]) -> String {
    let mut out = String::new();
    for label in labels {
        if !out.is_empty() {
            out.push_str(" > ");
        }
        out.push_str(&without_access_key(tr(label)));
    }
    out
}

/// `label` as words, without its access key: `&Tools` is `Tools`, and
/// `工具(&T)` is `工具` (an `&&`, an `&` shown as itself, stays one `&`).
fn without_access_key(label: &str) -> String {
    // Chinese Windows' `(&T)`, after the words or before their `...`.
    let bracketed = label
        .match_indices("(&")
        .map(|(at, _)| at)
        .find(|&at| label.as_bytes().get(at + 3) == Some(&b')'));
    let (head, tail) = match bracketed {
        Some(at) => (&label[..at], &label[at + 4..]),
        None => (label, ""),
    };
    let mut out = String::with_capacity(label.len());
    let mut chars = head.chars().chain(tail.chars());
    while let Some(c) = chars.next() {
        if c == '&' {
            out.extend(chars.next());
        } else {
            out.push(c);
        }
    }
    out
}

/// `template` in the interface's language with its placeholders filled by
/// `args`: a message whose words come from the language and whose values
/// (`3`, a path, a file name) are goz-gui's.
///
/// The English template fills each `{}` with the next of `args`, in order.
/// A translation whose words want the values in another order numbers them
/// instead: `{0}` is the first of `args`, `{1}` the second, and each may
/// come more than once. A template uses one way or the other, never both
/// (the dictionary's tests hold its entries to that). A `{}` or `{N}` with
/// no value in `args` is left empty, and a value no placeholder asks for is
/// left out.
pub fn fmt(template: &str, args: &[&dyn Display]) -> String {
    fill(tr(template), args)
}

/// `template`, already in its language, with its placeholders filled by
/// `args` as [`fmt`] says.
fn fill(template: &str, args: &[&dyn Display]) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let mut rest = template;
    let mut next = 0;
    while let Some(at) = rest.find('{') {
        out.push_str(&rest[..at]);
        let Some((slot, len)) = placeholder(&rest[at..]) else {
            out.push('{');
            rest = &rest[at + 1..];
            continue;
        };
        let index = match slot {
            Slot::Next => {
                next += 1;
                next - 1
            }
            Slot::At(index) => index,
        };
        if let Some(arg) = args.get(index) {
            out.push_str(&arg.to_string());
        }
        rest = &rest[at + len..];
    }
    out.push_str(rest);
    out
}

/// Which of [`fmt`]'s `args` a placeholder takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    /// `{}`: the one after the last `{}`'s.
    Next,
    /// `{N}`: the one at index `N`.
    At(usize),
}

/// The placeholder `s` starts with, `{}` or `{N}`, and its length in bytes;
/// `None` when `s` does not start with one.
fn placeholder(s: &str) -> Option<(Slot, usize)> {
    let inner = s.strip_prefix('{')?;
    let digits = inner.bytes().take_while(u8::is_ascii_digit).count();
    if inner.as_bytes().get(digits) != Some(&b'}') {
        return None;
    }
    let slot = if digits == 0 {
        Slot::Next
    } else {
        Slot::At(inner[..digits].parse().ok()?)
    };
    Some((slot, digits + 2))
}

/// The placeholders of `template`, in the order it has them.
#[cfg(test)]
fn placeholders(template: &str) -> Vec<Slot> {
    template
        .char_indices()
        .filter_map(|(at, _)| placeholder(&template[at..]).map(|(slot, _)| slot))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_translation_is_the_english_text() {
        assert_eq!(tr_in(Lang::En, "&File"), "&File");
        assert_eq!(
            tr_in(Lang::ZhCn, "a string no language has"),
            "a string no language has"
        );
    }

    #[test]
    fn the_system_language_is_english_or_chinese() {
        assert_eq!(Lang::System.resolved(Lang::En), Lang::En);
        assert_eq!(Lang::System.resolved(Lang::ZhCn), Lang::ZhCn);
        assert_eq!(Lang::En.resolved(Lang::ZhCn), Lang::En);
        assert_eq!(Lang::ZhCn.resolved(Lang::En), Lang::ZhCn);
    }

    #[test]
    fn a_chinese_interface_on_an_english_system_uses_yahei() {
        // en-US
        assert_eq!(
            message_face_for(0x0409, Lang::ZhCn),
            Some("Microsoft YaHei UI")
        );
        assert_eq!(message_face_for(0x0409, Lang::En), None);
    }

    #[test]
    fn a_chinese_system_keeps_its_own_message_font() {
        // zh-CN, zh-TW, zh-HK, zh-SG, and zh-MO with it.
        for system in [0x0804, 0x0404, 0x0C04, 0x1004, 0x1404] {
            assert_eq!(message_face_for(system, Lang::ZhCn), None, "{system:#06x}");
            assert_eq!(message_face_for(system, Lang::En), None, "{system:#06x}");
        }
    }

    #[test]
    fn languages_read_and_write_the_settings_number() {
        for lang in Lang::ALL {
            assert_eq!(Lang::from_number(i64::from(lang.number())), lang);
        }
        // A number that is not one of the three is the system's.
        assert_eq!(Lang::from_number(7), Lang::System);
        assert_eq!(Lang::from_number(-1), Lang::System);
    }

    #[test]
    fn a_template_is_filled_in_order() {
        assert_eq!(fmt("{} item", &[&3]), "3 item");
        assert_eq!(fmt("{} of {}", &[&3, &"9"]), "3 of 9");
        assert_eq!(fmt("plain", &[]), "plain");
        assert_eq!(fmt("{} extra", &[]), " extra");
        assert_eq!(fmt("none {}", &[&1, &2]), "none 1");
    }

    #[test]
    fn a_numbered_template_puts_its_values_where_it_says() {
        assert_eq!(fmt("{1} from {0}", &[&"a", &"b"]), "b from a");
        assert_eq!(fmt("{0} and {0}", &[&7]), "7 and 7");
        assert_eq!(fmt("{2} past the end", &[&1]), " past the end");
        assert_eq!(fmt("{1}", &[&1, &2, &3]), "2");
    }

    #[test]
    fn a_chinese_template_puts_each_value_in_its_own_place() {
        let zh = |en| tr_in(Lang::ZhCn, en);
        let ask = fill(
            zh(
                "Import {} from {}?\n\nThe files they replace are kept beside them (goz-gui.before-import.ini, ...), and goz-gui restarts to use them.",
            ),
            &[&"goz-gui.ini", &r"D:\Backup"],
        );
        assert!(ask.starts_with(r"从 D:\Backup 导入 goz-gui.ini？"), "{ask}");
        let made = fill(
            zh("Made \"{}\" in {}; it is not among the results of this search"),
            &[&"New folder", &r"C:\Work"],
        );
        assert!(
            made.starts_with(r"已在 C:\Work 中创建“New folder”"),
            "{made}"
        );
    }

    #[test]
    fn a_brace_that_is_not_a_placeholder_is_kept() {
        assert_eq!(fmt("{a} {", &[&1]), "{a} {");
        assert_eq!(
            fmt("{99999999999999999999999}", &[&1]),
            "{99999999999999999999999}"
        );
    }

    #[test]
    fn a_template_lists_its_placeholders() {
        assert_eq!(placeholders("{} of {}"), [Slot::Next, Slot::Next]);
        assert_eq!(placeholders("从 {1} 导入 {0}"), [Slot::At(1), Slot::At(0)]);
        assert_eq!(placeholders("{x} {"), []);
    }

    #[test]
    fn a_menu_path_names_the_menus_as_they_are_shown() {
        assert_eq!(
            menu_path(&["&Tools", "&Start goz Service"]),
            "Tools > Start goz Service"
        );
        assert_eq!(without_access_key("工具(&T)"), "工具");
        assert_eq!(without_access_key("导出(&X)..."), "导出...");
        assert_eq!(without_access_key("Copy && &Paste"), "Copy & Paste");
        let zh: Vec<String> = ["&Tools", "&Start goz Service"]
            .iter()
            .map(|label| without_access_key(tr_in(Lang::ZhCn, label)))
            .collect();
        assert_eq!(zh.join(" > "), "工具 > 启动 goz 服务");
    }

    #[test]
    fn a_menu_label_keeps_its_shortcut() {
        assert_eq!(menu_label(Lang::En, "&Open\tCtrl+O"), "&Open\tCtrl+O");
        assert_eq!(menu_label(Lang::ZhCn, "&Open\tCtrl+O"), "打开(&O)\tCtrl+O");
    }

    #[test]
    fn every_translation_is_whole_and_fills_the_same_placeholders() {
        let mut seen = std::collections::HashSet::new();
        for &(en, zh) in zh_cn::ENTRIES {
            assert!(seen.insert(en), "{en} is in the dictionary twice");
            assert!(!zh.is_empty(), "{en} has an empty translation");
            assert_fills_the_same_places(en, zh);
            assert_eq!(
                en.matches('&').count(),
                zh.matches('&').count(),
                "{en} and {zh} have a different number of access keys"
            );
        }
    }

    /// Panics unless the translation `zh` fills the places the English
    /// `en` has: as many `{}`s, or each of the English's values by number
    /// (`{0}` up to one fewer than its `{}`s), and not both ways.
    fn assert_fills_the_same_places(en: &str, zh: &str) {
        let en_slots = placeholders(en);
        assert!(
            en_slots.iter().all(|&slot| slot == Slot::Next),
            "{en} numbers its placeholders; an English key fills them in order with {{}}"
        );
        let n = en_slots.len();
        let zh_slots = placeholders(zh);
        let next = zh_slots.iter().filter(|&&slot| slot == Slot::Next).count();
        let mut numbered: Vec<usize> = zh_slots
            .iter()
            .filter_map(|&slot| match slot {
                Slot::At(i) => Some(i),
                Slot::Next => None,
            })
            .collect();
        assert!(
            next == 0 || numbered.is_empty(),
            "{zh} (for {en}) mixes {{}} and numbered placeholders"
        );
        if numbered.is_empty() {
            assert_eq!(n, next, "{en} and {zh} fill a different number of places");
        } else {
            numbered.sort_unstable();
            numbered.dedup();
            assert_eq!(
                numbered,
                (0..n).collect::<Vec<_>>(),
                "{zh} does not number each of the {n} values of {en} once or more"
            );
        }
    }

    /// The access key of a label, upper case: the letter after its `&`
    /// (`&&` is an `&` shown as itself, not one).
    fn access_key(label: &str) -> Option<char> {
        let mut chars = label.chars();
        while let Some(c) = chars.next() {
            if c == '&' {
                match chars.next() {
                    Some('&') => {}
                    key => return key.map(|k| k.to_ascii_uppercase()),
                }
            }
        }
        None
    }

    #[test]
    fn a_translation_keeps_the_access_key_of_its_english() {
        for &(en, zh) in zh_cn::ENTRIES {
            let key = access_key(en);
            assert_eq!(key, access_key(zh), "{en} and {zh} have other access keys");
            if let Some(key) = key {
                // Chinese Windows' way: the letter in brackets after the words.
                assert!(
                    zh.contains(&format!("(&{key})")),
                    "{zh} (for {en}) does not end its words with (&{key})"
                );
            }
        }
    }

    #[test]
    fn a_translation_fills_the_places_of_its_english() {
        assert_fills_the_same_places("{} of {}", "{} / {}");
        assert_fills_the_same_places("{} of {}", "{1} {0}");
        assert_fills_the_same_places("{} of {}", "{0}: {1}, {0}");
        assert_fills_the_same_places("plain", "平");
    }

    #[test]
    #[should_panic(expected = "different number")]
    fn a_translation_with_a_place_too_few_fails() {
        assert_fills_the_same_places("{} of {}", "{}");
    }

    #[test]
    #[should_panic(expected = "once or more")]
    fn a_translation_that_skips_a_value_fails() {
        assert_fills_the_same_places("{} of {}", "{1} {1}");
    }

    #[test]
    #[should_panic(expected = "once or more")]
    fn a_translation_that_numbers_past_the_values_fails() {
        assert_fills_the_same_places("{} of {}", "{0} {1} {2}");
    }

    #[test]
    #[should_panic(expected = "mixes")]
    fn a_translation_that_mixes_the_two_ways_fails() {
        assert_fills_the_same_places("{} of {}", "{} {1}");
    }
}
