//! goz-gui's command line: the subset of Everything's switches that makes
//! sense for goz, read the same way whether goz-gui starts with it or a
//! running goz-gui is handed it by a second start (see `crate::instance`).
//!
//! Switches start with `-` or `/` and are matched without case:
//! `-s`/`-search <text>`, `-p`/`-path <folder>`, `-filter <name>`,
//! `-sort <name>` with `-sort-ascending`/`-sort-descending`,
//! `-case`/`-nocase`, `-matchpath`/`-nomatchpath`, `-startup` (start in the
//! background, no window), `-toggle-window`, `-exit` (close the running
//! goz-gui), `-instance <name>`, `-url <goz:link>` (a `goz:` link, see
//! `crate::url`; it takes the rest of the line), `-preview`/`-no-preview`
//! (show or hide the preview pane), `-new-window` and `-no-new-window` (a
//! window of its own, File > New Window's, or the running one whatever
//! Options > UI says), and `-x <x>`, `-y <y>`, `-width <w>`, `-height <h>`
//! (where the window goes, in screen pixels). Anything else is search
//! text, as if after `-s`.
//!
//! Wave 4 (G1): `-filelist <file>` (or a bare `.efu` path) opens a file
//! list; `-create-file-list <file> <folders>` writes one and ends, with
//! `-create-file-list-no-subfolders`, `-no-folders` and `-no-files`;
//! `-install-efu-association` / `-uninstall-efu-association` (and their
//! `-current-user-` forms) set the `.efu` association and end; `-wait-pid
//! <pid>` (goz-gui's own, restarting) waits for that process to end first.
//!
//! Wave 6: `-create-file-list-include-only-files <filter>`,
//! `-exclude-files`, `-include-only-folders` and `-exclude-folders`
//! (Everything's, see `crate::filelist::create`); `-edit <file>` opens the
//! list in the File List Editor and `-filelist-editor` the editor alone.

use goz_core::types::{SortDir, SortKey};

use crate::bookmarks::any_sort_key as sort_key;
use crate::filter::Filter;

/// What a command line asks for. Fields left `None` keep the window's.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Launch {
    pub search: Option<String>,
    /// Search this folder (and its subfolders): its path, quoted, before
    /// the search text.
    pub path: Option<String>,
    pub filter: Option<Filter>,
    pub sort: Option<SortKey>,
    pub dir: Option<SortDir>,
    pub match_case: Option<bool>,
    pub match_path: Option<bool>,
    /// Start without showing the window (starting with Windows).
    pub startup: bool,
    pub toggle_window: bool,
    pub exit: bool,
    /// A named instance: its own single-instance key.
    pub instance: Option<String>,
    /// `-preview` / `-no-preview`: show or hide the preview pane.
    pub preview: Option<bool>,
    /// `-new-window` (`Some(true)`): a window of its own (File > New
    /// Window), not handed to the one running; `-no-new-window`
    /// (`Some(false)`): handed over even when Options > UI says a start
    /// opens another window.
    pub new_window: Option<bool>,
    /// Where the window goes: its left, top, width and height in screen
    /// pixels; each one missing stays as it is.
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    // W4 (G1: data and file tools).
    /// `-filelist <file>`, or a bare `.efu` path: search that file list.
    pub filelist: Option<String>,
    /// `-create-file-list <file> <folders>`: write a file list and end.
    pub create_file_list: Option<(String, String)>,
    pub create_options: crate::filelist::create::Options,
    /// `-install-efu-association` (true) / `-uninstall-efu-association`.
    pub efu_association: Option<bool>,
    /// W6: `-edit <file>`: that list in the File List Editor.
    pub edit: Option<String>,
    /// W6: `-filelist-editor`: the File List Editor.
    pub filelist_editor: bool,
    /// `-wait-pid <pid>`: wait for that process to end before starting.
    pub wait_pid: Option<u32>,
}

impl Launch {
    /// Whether it asks for anything about the search itself.
    pub fn changes_search(&self) -> bool {
        self.search.is_some()
            || self.path.is_some()
            || self.filter.is_some()
            || self.sort.is_some()
            || self.dir.is_some()
            || self.match_case.is_some()
            || self.match_path.is_some()
    }

    /// W6: whether it asks for the File List Editor (`-edit`,
    /// `-filelist-editor`) and nothing of the window itself: the window is
    /// not shown for it.
    pub fn editor_only(&self) -> bool {
        (self.edit.is_some() || self.filelist_editor)
            && !self.changes_search()
            && self.filelist.is_none()
            && !self.toggle_window
            && self.preview.is_none()
            && !self.places_window()
            && self.new_window != Some(true)
    }

    /// Whether it says where the window goes.
    pub fn places_window(&self) -> bool {
        self.x.is_some() || self.y.is_some() || self.width.is_some() || self.height.is_some()
    }

    /// The window's place (left, top, width, height) with what it asks for
    /// put over `now`; `None` without a place to start from and not all
    /// four asked for.
    pub fn place_over(&self, now: Option<(i32, i32, i32, i32)>) -> Option<(i32, i32, i32, i32)> {
        if let (Some(x), Some(y), Some(w), Some(h)) = (self.x, self.y, self.width, self.height) {
            return Some((x, y, w, h));
        }
        let (x, y, w, h) = now?;
        Some((
            self.x.unwrap_or(x),
            self.y.unwrap_or(y),
            self.width.unwrap_or(w),
            self.height.unwrap_or(h),
        ))
    }

    /// The search text to put in the box: the folder as a quoted path term
    /// (with its trailing backslash, so only what is inside it matches),
    /// then the text.
    pub fn search_text(&self) -> Option<String> {
        let folder = self.path.as_deref().map(|p| {
            let p = p.trim_end_matches(['\\', '/']);
            format!("\"{p}\\\"")
        });
        match (folder, self.search.as_deref()) {
            (None, None) => None,
            (Some(f), None) | (Some(f), Some("")) => Some(f),
            (None, Some(s)) => Some(s.to_owned()),
            (Some(f), Some(s)) => Some(format!("{f} {s}")),
        }
    }
}

/// Whether a bare argument names an Everything File List (`*.efu` is a
/// search).
fn is_file_list_arg(arg: &str) -> bool {
    arg.to_ascii_lowercase().ends_with(".efu") && !arg.contains(['*', '?'])
}

/// `args` with the file lists they name (`-filelist`'s, a bare `.efu`)
/// made absolute against this process's folder: the goz-gui they are
/// handed to runs in another.
pub fn absolute_file_lists(args: &[String]) -> Vec<String> {
    let absolute = |arg: &String| {
        std::path::absolute(arg)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| arg.clone())
    };
    let mut out = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        i += 1;
        let Some(name) = switch(arg) else {
            out.push(if is_file_list_arg(arg) {
                absolute(arg)
            } else {
                arg.clone()
            });
            continue;
        };
        out.push(arg.clone());
        // The switches that take values, as `parse` reads them.
        let values = match name.as_str() {
            // The rest of the line is the link.
            "url" | "uri" => args.len() - i,
            "create-file-list" => 2,
            "s"
            | "search"
            | "p"
            | "path"
            | "filter"
            | "sort"
            | "instance"
            | "x"
            | "y"
            | "width"
            | "height"
            | "filelist"
            | "edit"
            | "wait-pid"
            | "create-file-list-include-only-files"
            | "create-file-list-exclude-files"
            | "create-file-list-include-only-folders"
            | "create-file-list-exclude-folders" => 1,
            _ => 0,
        };
        for value in args.iter().skip(i).take(values) {
            out.push(if name == "filelist" || name == "edit" {
                absolute(value)
            } else {
                value.clone()
            });
        }
        i += values;
    }
    out
}

/// The switch's name without its `-` or `/`, lower-cased; `None` for text.
fn switch(arg: &str) -> Option<String> {
    let rest = arg.strip_prefix('-').or_else(|| arg.strip_prefix('/'))?;
    // A lone "-" or "/" is text; so is a path such as /usr or -1.
    if rest.is_empty() || !rest.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    Some(rest.to_ascii_lowercase())
}

/// Reads `args` (without the program's own name). An unknown switch, or one
/// missing its value, is an error naming it.
pub fn parse(args: &[String]) -> Result<Launch, String> {
    let mut l = Launch::default();
    let mut text: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        i += 1;
        let Some(name) = switch(arg) else {
            // An Everything File List on its own opens as one (Everything
            // 1.5, 1419b).
            if is_file_list_arg(arg) && l.filelist.is_none() {
                l.filelist = Some(arg.clone());
            } else {
                text.push(arg);
            }
            continue;
        };
        // `needs` is what is said when the value is missing: its `{}` is
        // the switch.
        let mut value = |needs: &str| -> Result<String, String> {
            let v = args
                .get(i)
                .cloned()
                .ok_or_else(|| crate::text::fmt(needs, &[&arg]))?;
            i += 1;
            Ok(v)
        };
        match name.as_str() {
            "s" | "search" => l.search = Some(value("{} needs a search")?),
            "p" | "path" => l.path = Some(value("{} needs a folder")?),
            "filter" => {
                let v = value("{} needs a filter name")?;
                l.filter = Some(
                    Filter::from_title(&v)
                        .or_else(|| {
                            v.eq_ignore_ascii_case("everything")
                                .then_some(Filter::Everything)
                        })
                        .ok_or_else(|| crate::text::fmt("unknown filter: {}", &[&v]))?,
                );
            }
            "sort" => {
                let v = value("{} needs a sort name")?;
                l.sort = Some(
                    sort_by_name(&v).ok_or_else(|| crate::text::fmt("unknown sort: {}", &[&v]))?,
                );
            }
            "sort-ascending" => l.dir = Some(SortDir::Asc),
            "sort-descending" => l.dir = Some(SortDir::Desc),
            "case" => l.match_case = Some(true),
            "nocase" => l.match_case = Some(false),
            "matchpath" => l.match_path = Some(true),
            "nomatchpath" => l.match_path = Some(false),
            "startup" => l.startup = true,
            "toggle-window" => l.toggle_window = true,
            "exit" | "quit" => l.exit = true,
            "instance" => l.instance = Some(value("{} needs an instance name")?),
            "preview" => l.preview = Some(true),
            "no-preview" => l.preview = Some(false),
            "new-window" => l.new_window = Some(true),
            "no-new-window" => l.new_window = Some(false),
            "x" | "y" | "width" | "height" => {
                let v = value("{} needs a number of pixels")?;
                let n = v
                    .trim()
                    .parse::<i32>()
                    .ok()
                    .filter(|n| n.abs() <= 100_000)
                    .ok_or_else(|| {
                        crate::text::fmt("{} needs a number of pixels, not {}", &[&arg, &v])
                    })?;
                let size = matches!(name.as_str(), "width" | "height");
                if size && n <= 0 {
                    return Err(crate::text::fmt(
                        "{} needs a size above 0, not {}",
                        &[&arg, &v],
                    ));
                }
                match name.as_str() {
                    "x" => l.x = Some(n),
                    "y" => l.y = Some(n),
                    "width" => l.width = Some(n),
                    _ => l.height = Some(n),
                }
            }
            // A link Windows hands over as `-url "%1"`: all that follows
            // the switch is the link, so a link holding quotes and spaces
            // never becomes switches of its own.
            "filelist" => l.filelist = Some(value("{} needs a file list")?),
            "create-file-list" => {
                let file = value("{} needs a file name and a folder")?;
                let folders = value("{} needs a folder")?;
                l.create_file_list = Some((file, folders));
            }
            "create-file-list-no-subfolders" => l.create_options.subfolders = false,
            "create-file-list-no-folders" => l.create_options.folders = false,
            "create-file-list-no-files" => l.create_options.files = false,
            // W6: Everything's filters (a `;` list each; given twice, both).
            "create-file-list-include-only-files"
            | "create-file-list-exclude-files"
            | "create-file-list-include-only-folders"
            | "create-file-list-exclude-folders" => {
                let filter = value("{} needs a filter")?;
                let o = &mut l.create_options;
                let slot = match name.as_str() {
                    "create-file-list-include-only-files" => &mut o.include_only_files,
                    "create-file-list-exclude-files" => &mut o.exclude_files,
                    "create-file-list-include-only-folders" => &mut o.include_only_folders,
                    _ => &mut o.exclude_folders,
                };
                crate::filelist::create::add_filter(slot, &filter);
            }
            // W6: the File List Editor, with a list to edit or empty.
            "edit" => l.edit = Some(value("{} needs a file list")?),
            "filelist-editor" => l.filelist_editor = true,
            "install-efu-association" | "install-current-user-efu-association" => {
                l.efu_association = Some(true);
            }
            "uninstall-efu-association" | "uninstall-current-user-efu-association" => {
                l.efu_association = Some(false);
            }
            "wait-pid" => {
                let v = value("{} needs a process id")?;
                l.wait_pid =
                    Some(v.trim().parse().map_err(|_| {
                        crate::text::fmt("{} needs a process id, not {}", &[&arg, &v])
                    })?);
            }
            "url" | "uri" => {
                if i >= args.len() {
                    return Err(crate::text::fmt("{} needs a goz: link", &[&arg]));
                }
                let link = args[i..].join(" ");
                i = args.len();
                let u = crate::url::parse(&link)?;
                l.search = Some(u.search);
                l.match_case = u.match_case.or(l.match_case);
                l.match_path = u.match_path.or(l.match_path);
                l.filter = u.filter.or(l.filter);
                l.sort = u.sort.or(l.sort);
                l.dir = u.dir.or(l.dir);
            }
            _ => return Err(crate::text::fmt("unknown switch: {}", &[&arg])),
        }
    }
    if l.search.is_none() && !text.is_empty() {
        l.search = Some(text.join(" "));
    }
    Ok(l)
}

/// What a start says when its command line is wrong: `why` ([`parse`]'s
/// error), and where the switches are described.
pub fn start_error(why: &str) -> String {
    crate::text::fmt(
        "{}\n\nSee Help > Search Syntax and the README for goz-gui's switches.",
        &[&why],
    )
}

/// A sort by Everything's name for it (`Name`, `Path`, `Size`,
/// `Date Modified`, also written `date-modified` or `dm`), any case.
pub(crate) fn sort_by_name(name: &str) -> Option<SortKey> {
    let n = name.trim().to_ascii_lowercase().replace(['-', '_'], " ");
    match n.as_str() {
        "dm" | "date modified" | "datemodified" => Some(SortKey::DateModified),
        "name" => Some(SortKey::Name),
        "path" => Some(SortKey::Path),
        "size" => Some(SortKey::Size),
        _ => sort_key(name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(args: &[&str]) -> Result<Launch, String> {
        parse(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn file_list_switches() {
        let l = p(&["-filelist", r"C:\a b.efu"]).unwrap();
        assert_eq!(l.filelist.as_deref(), Some(r"C:\a b.efu"));
        assert!(l.search.is_none());
        let l = p(&[r"D:\lists\x.EFU"]).unwrap();
        assert_eq!(l.filelist.as_deref(), Some(r"D:\lists\x.EFU"));
        assert!(l.search.is_none(), "a bare .efu is no search");
        let l = p(&[
            "-create-file-list",
            "out.efu",
            r"C:\a;D:\b",
            "-create-file-list-no-subfolders",
            "-create-file-list-no-files",
        ])
        .unwrap();
        assert_eq!(
            l.create_file_list,
            Some(("out.efu".into(), r"C:\a;D:\b".into()))
        );
        assert!(!l.create_options.subfolders && !l.create_options.files);
        assert!(l.create_options.folders);
        assert!(p(&["-create-file-list", "out.efu"]).is_err());
        assert_eq!(
            p(&["-install-current-user-efu-association"])
                .unwrap()
                .efu_association,
            Some(true)
        );
        assert_eq!(
            p(&["/uninstall-efu-association"]).unwrap().efu_association,
            Some(false)
        );
        assert_eq!(p(&["-wait-pid", "1234"]).unwrap().wait_pid, Some(1234));
        // A pattern is a search, not a list.
        let l = p(&["*.efu"]).unwrap();
        assert!(l.filelist.is_none() && l.search.as_deref() == Some("*.efu"));
        // Lists named relatively are made absolute before a hand-over.
        let args: Vec<String> = ["-filelist", "a.efu", "b.EFU", "-s", "x.efu"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let abs = absolute_file_lists(&args);
        let here = std::env::current_dir().unwrap();
        assert_eq!(abs[1], here.join("a.efu").display().to_string());
        assert_eq!(abs[2], here.join("b.EFU").display().to_string());
        assert_eq!(abs[4], "x.efu", "a search stays as typed");
        assert!(p(&["-wait-pid", "x"]).is_err());
    }

    #[test]
    fn create_file_list_filters_and_the_editor() {
        // Everything's own example, and each filter switch.
        let l = p(&[
            "-create-file-list",
            "music.efu",
            r"D:\Music",
            "-create-file-list-include-only-files",
            "*.mp3;*.flac",
            "-create-file-list-exclude-folders",
            "cache",
            "-Create-File-List-Exclude-Folders",
            "tmp",
            "-create-file-list-include-only-folders",
            "a*",
            "-create-file-list-exclude-files",
            "regex:^x",
        ])
        .unwrap();
        let o = &l.create_options;
        assert_eq!(o.include_only_files.as_deref(), Some("*.mp3;*.flac"));
        assert_eq!(o.exclude_folders.as_deref(), Some("cache;tmp"));
        assert_eq!(o.include_only_folders.as_deref(), Some("a*"));
        assert_eq!(o.exclude_files.as_deref(), Some("regex:^x"));
        assert!(o.subfolders && o.files && o.folders);
        assert!(p(&["-create-file-list-exclude-files"]).is_err());
        // A filter that ends in .efu is a filter, not a list to open.
        let args: Vec<String> = ["-create-file-list-exclude-files", "*.efu", "-edit", "a.efu"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let abs = absolute_file_lists(&args);
        assert_eq!(abs[1], "*.efu");
        let here = std::env::current_dir().unwrap();
        assert_eq!(abs[3], here.join("a.efu").display().to_string());
        let l = p(&["-edit", r"C:\x.efu"]).unwrap();
        assert_eq!(l.edit.as_deref(), Some(r"C:\x.efu"));
        assert!(l.filelist.is_none() && l.search.is_none());
        assert!(p(&["-filelist-editor"]).unwrap().filelist_editor);
        assert!(p(&["-edit"]).is_err());
        // Alone, they ask for nothing of the window.
        assert!(p(&["-edit", "a.efu"]).unwrap().editor_only());
        assert!(
            p(&["-filelist-editor", "-instance", "x"])
                .unwrap()
                .editor_only()
        );
        assert!(!p(&["-filelist-editor", "-s", "x"]).unwrap().editor_only());
        assert!(!p(&["-edit", "a.efu", "-new-window"]).unwrap().editor_only());
        assert!(!p(&["x"]).unwrap().editor_only());
    }

    #[test]
    fn search_switches_and_bare_text() {
        assert_eq!(
            p(&["-s", "report.pdf"]).unwrap().search.as_deref(),
            Some("report.pdf")
        );
        assert_eq!(p(&["/SEARCH", "x"]).unwrap().search.as_deref(), Some("x"));
        assert_eq!(
            p(&["annual", "report"]).unwrap().search.as_deref(),
            Some("annual report")
        );
        // -s wins over bare text.
        assert_eq!(p(&["a", "-s", "b"]).unwrap().search.as_deref(), Some("b"));
        assert_eq!(p(&[]).unwrap(), Launch::default());
    }

    #[test]
    fn options_and_sorts() {
        let l = p(&[
            "-filter",
            "Audio",
            "-sort",
            "Size",
            "-sort-ascending",
            "-case",
            "-nomatchpath",
        ])
        .unwrap();
        assert_eq!(l.filter, Some(Filter::Audio));
        assert_eq!(l.sort, Some(SortKey::Size));
        assert_eq!(l.dir, Some(SortDir::Asc));
        assert_eq!(l.match_case, Some(true));
        assert_eq!(l.match_path, Some(false));
        assert_eq!(
            p(&["-sort", "date-modified"]).unwrap().sort,
            Some(SortKey::DateModified)
        );
        assert_eq!(
            p(&["-filter", "everything"]).unwrap().filter,
            Some(Filter::Everything)
        );
        assert!(l.changes_search());
    }

    #[test]
    fn process_switches() {
        let l = p(&["-startup", "-instance", "work"]).unwrap();
        assert!(l.startup && !l.exit && !l.changes_search());
        assert_eq!(l.instance.as_deref(), Some("work"));
        assert!(p(&["-exit"]).unwrap().exit);
        assert!(p(&["-toggle-window"]).unwrap().toggle_window);
        // Everything's pane switches.
        assert_eq!(p(&["-preview"]).unwrap().preview, Some(true));
        assert_eq!(p(&["/No-Preview"]).unwrap().preview, Some(false));
        assert!(!p(&["-preview"]).unwrap().changes_search());
        assert_eq!(p(&[]).unwrap().preview, None);
    }

    #[test]
    fn errors_name_the_switch() {
        assert_eq!(p(&["-s"]).unwrap_err(), "-s needs a search");
        assert_eq!(p(&["-bogus"]).unwrap_err(), "unknown switch: -bogus");
        assert!(p(&["-sort", "bogus"]).is_err());
        assert!(p(&["-filter", "bogus"]).is_err());
        assert_eq!(
            p(&["-x", "a"]).unwrap_err(),
            "-x needs a number of pixels, not a"
        );
        assert_eq!(
            p(&["-width", "0"]).unwrap_err(),
            "-width needs a size above 0, not 0"
        );
        assert_eq!(
            p(&["-wait-pid", "me"]).unwrap_err(),
            "-wait-pid needs a process id, not me"
        );
        assert_eq!(p(&["-url"]).unwrap_err(), "-url needs a goz: link");
    }

    #[test]
    fn a_start_says_where_the_switches_are_described() {
        assert_eq!(
            start_error("unknown switch: -bogus"),
            "unknown switch: -bogus\n\nSee Help > Search Syntax and the README for goz-gui's switches."
        );
    }

    #[test]
    fn a_new_window_and_its_place() {
        let l = p(&[
            "-new-window",
            "-x",
            "-1900",
            "-y",
            "40",
            "-width",
            "800",
            "-height",
            "600",
        ])
        .unwrap();
        assert!(l.new_window == Some(true) && l.places_window() && !l.changes_search());
        assert_eq!(l.place_over(None), Some((-1900, 40, 800, 600)));
        // Some of them: over the window's own place.
        let l = p(&["-x", "10", "-HEIGHT", "300"]).unwrap();
        assert_eq!(l.new_window, None);
        assert_eq!(l.place_over(None), None);
        assert_eq!(l.place_over(Some((1, 2, 3, 4))), Some((10, 2, 3, 300)));
        assert!(!Launch::default().places_window());
        // Not a number, or no size.
        assert!(p(&["-x", "left"]).is_err());
        assert!(p(&["-width", "0"]).is_err());
        assert!(p(&["-y"]).is_err());
    }

    #[test]
    fn a_goz_link_sets_the_search_and_its_options() {
        let l = p(&["-url", "goz:*.mp3%20live?case&filter=Audio&sort=size"]).unwrap();
        assert_eq!(l.search.as_deref(), Some("*.mp3 live"));
        assert_eq!(l.match_case, Some(true));
        assert_eq!(l.filter, Some(Filter::Audio));
        assert_eq!(l.sort, Some(SortKey::Size));
        assert!(l.changes_search());
        // Whatever follows is the link's, never a switch: a link broken up
        // at its quotes and spaces is searched for as it was.
        let l = p(&["-url", "goz:a", "-exit", "b"]).unwrap();
        assert!(!l.exit);
        assert_eq!(l.search.as_deref(), Some("a -exit b"));
        assert_eq!(p(&["-url"]).unwrap_err(), "-url needs a goz: link");
        assert!(p(&["-url", "goz:x?regex"]).unwrap_err().contains("regex"));
        // Switches before it still count.
        let l = p(&["-new-window", "/URI", "es:x"]).unwrap();
        assert_eq!((l.new_window, l.search.as_deref()), (Some(true), Some("x")));
    }

    #[test]
    fn new_window_switches() {
        assert_eq!(p(&["-new-window"]).unwrap().new_window, Some(true));
        assert_eq!(p(&["-no-new-window"]).unwrap().new_window, Some(false));
        assert_eq!(p(&["x"]).unwrap().new_window, None);
    }

    #[test]
    fn paths_and_negative_numbers_are_text() {
        assert_eq!(p(&["/", "-1"]).unwrap().search.as_deref(), Some("/ -1"));
    }

    #[test]
    fn folder_becomes_a_quoted_path_term() {
        let l = p(&["-path", r"C:\Users\me\"]).unwrap();
        assert_eq!(l.search_text().as_deref(), Some(r#""C:\Users\me\""#));
        let l = p(&["-p", r"D:\Docs", "-s", "invoice"]).unwrap();
        assert_eq!(l.search_text().as_deref(), Some(r#""D:\Docs\" invoice"#));
        assert_eq!(p(&["x"]).unwrap().search_text().as_deref(), Some("x"));
        assert_eq!(Launch::default().search_text(), None);
    }
}
