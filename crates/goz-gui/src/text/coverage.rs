//! The dictionary checked against the source that shows its strings.
//!
//! [`the_dictionary_covers_the_interface`] reads goz-gui's own source (each
//! `.rs` file under `src`, without the code only tests build) and finds
//! each English string that reaches a place that translates it, a *sink*:
//!
//! - `tr("...")`, `fmt("...", ...)` and `menu_label(lang, "...")`;
//! - a menu item, `Cmd(id, "...")`, `Radio(id, "...")`, `Sub("...", menu)`
//!   or `Greyed("...")`, whose key is its label before the tab;
//! - a message box, `msgbox::show(owner, "text", "title", style)`;
//! - a dialog's title, `Template::new("...", ...)`, and its labels' and
//!   buttons' text, `.control(Class::Static, "...", ...)` (not a text box's
//!   or a list's, `Class::Edit`, `Class::Named(...)`);
//! - a function or closure that hands one of its parameters to a sink,
//!   which the scan finds itself: `warn(dlg, "Title", "text")`, Options'
//!   `rows.check(ID, "&Label")`, `plural(n, "bookmark", "bookmarks")`;
//!   also one that loops over a parameter into a sink, as the list views'
//!   `columns(list, &COLUMNS)` does with their titles, and Options'
//!   `fill_combo(page, ID, &LABELS, now)`, which another file calls by the
//!   name its `use` brings in;
//! - a table that a `for` or a `map` hands a sink from: `for (id, label) in
//!   [(OK, "OK"), ...] { ... tr(label) ... }`, also over a `const` table of
//!   the file (`for (id, text, top) in BUTTONS`), `enumerate`d or `zip`ped;
//! - a method or a field a sink is given: `tr(item.label())` takes what
//!   each `fn label(self)` returns; `tr(ask.title)` each `title: "..."` a
//!   struct literal sets, and each argument of a function that sets the
//!   field from a parameter (Options > Keyboard's commands, `c("key",
//!   "Bookmarks | Add to Bookmarks...", id)`).
//!
//! A sink's argument is a string when it is a literal, a `const` of the
//! file that is one, an `if` or `match` whose branches are those, a `let`
//! of the function that is one of those, or a row of a `const` table of the
//! file (`TITLES[i]`).
//!
//! The test then checks that (a) the dictionary has each of those strings,
//! (b) each of the dictionary's keys is looked up by a string of the
//! source (a menu label's by the text before its tab), and (c) each
//! `fmt("...", &[a, b])` is given as many values as its template has `{}`s.
//!
//! The scan is a rough reading of Rust, not a parser: a tokenizer that
//! knows strings, chars and comments, and a few patterns over its tokens.
//! A string that reaches the screen by a way the patterns do not follow (a
//! `format!`, a tuple a `match` returns, a file dialog's types) is not
//! checked by (a); (b) still sees it.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};

use super::placeholders;
use super::zh_cn::ENTRIES;

/// Strings a sink is given that stay as they are in every language. (A
/// string with no ASCII letter, `"..."` or `"{} ({})"`, needs no entry.)
const UNTRANSLATED: &[&str] = &[
    // The programs' names, as message boxes' titles.
    "goz",
    "goz-gui",
    // A language's name is written in that language (Options > General).
    "English",
    // `GOZ_GUI_TEST_PANES`' panes, there only to test the docks.
    "Test Pane 1",
    "Test Pane 2",
    "Test Pane 3",
    "Test Pane 4",
];

/// Keys no literal of the source has whole, because the code puts them
/// together as it runs. (None now: Options > Keyboard's "Bookmarks | Add to
/// Bookmarks..." names are written whole in `crate::keymap`.)
const COMPOSED: &[&str] = &[];

/// The files the scan does not read: the dictionary, and this file (whose
/// strings are its own patterns and tests).
const SKIPPED: &[&str] = &["src/text/zh_cn.rs", "src/text/coverage.rs"];

// ---------------------------------------------------------------------------
// Tokens

/// A token of Rust source, as much of one as the scan needs.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Tok {
    /// A name or a keyword: `tr`, `fn`, `Class`.
    Ident(String),
    /// A string literal, plain or raw: its text, the escapes read.
    Str(String),
    /// One character of punctuation: `(`, `:`, `&`, `|` (`::` is two).
    Punct(char),
    /// Anything else: a number, a char, a lifetime, a byte string.
    Other,
}

/// A token and the line it starts on.
#[derive(Clone, Debug)]
struct Token {
    tok: Tok,
    line: usize,
}

/// The tokens of `src`, without its comments and white space.
fn tokenize(src: &str) -> Vec<Token> {
    // As rustc reads it: a CRLF checkout's lines end in LF.
    let s: Vec<char> = src.replace("\r\n", "\n").chars().collect();
    let next = |i: usize| s.get(i + 1).copied().unwrap_or('\0');
    let mut out = Vec::new();
    let mut i = 0;
    let mut line = 1;
    while i < s.len() {
        let c = s[i];
        let first = line;
        let tok = if c == '\n' {
            line += 1;
            i += 1;
            continue;
        } else if c.is_whitespace() {
            i += 1;
            continue;
        } else if c == '/' && next(i) == '/' {
            while i < s.len() && s[i] != '\n' {
                i += 1;
            }
            continue;
        } else if c == '/' && next(i) == '*' {
            i = block_comment(&s, i, &mut line);
            continue;
        } else if c == '"' {
            let (text, end) = string(&s, i + 1, &mut line);
            i = end;
            Tok::Str(text)
        } else if c == '\'' {
            i = char_or_lifetime(&s, i);
            Tok::Other
        } else if c.is_ascii_digit() {
            i = word_end(&s, i);
            Tok::Other
        } else if c.is_alphabetic() || c == '_' {
            let end = word_end(&s, i);
            let word: String = s[i..end].iter().collect();
            i = end;
            prefixed(&s, &mut i, &mut line, word)
        } else {
            i += 1;
            Tok::Punct(c)
        };
        out.push(Token { tok, line: first });
    }
    out
}

/// The index after the word (a name, a keyword or a number) at `i`.
fn word_end(s: &[char], mut i: usize) -> usize {
    while i < s.len() && (s[i].is_alphanumeric() || s[i] == '_') {
        i += 1;
    }
    i
}

/// The index after the block comment at `i` (which may hold others).
fn block_comment(s: &[char], mut i: usize, line: &mut usize) -> usize {
    let mut depth = 0;
    while i < s.len() {
        if s[i] == '/' && s.get(i + 1) == Some(&'*') {
            depth += 1;
            i += 2;
        } else if s[i] == '*' && s.get(i + 1) == Some(&'/') {
            depth -= 1;
            i += 2;
            if depth == 0 {
                break;
            }
        } else {
            if s[i] == '\n' {
                *line += 1;
            }
            i += 1;
        }
    }
    i
}

/// A plain string's text, its escapes read, from `i` just after its
/// opening `"`; and the index after its closing one.
fn string(s: &[char], mut i: usize, line: &mut usize) -> (String, usize) {
    let mut text = String::new();
    while i < s.len() {
        let c = s[i];
        i += 1;
        match c {
            '"' => break,
            '\n' => {
                *line += 1;
                text.push('\n');
            }
            '\\' => {
                let e = s.get(i).copied().unwrap_or('\0');
                i += 1;
                match e {
                    'n' => text.push('\n'),
                    'r' => text.push('\r'),
                    't' => text.push('\t'),
                    '0' => text.push('\0'),
                    'x' => {
                        let hex: String = s[i.min(s.len())..(i + 2).min(s.len())].iter().collect();
                        i += 2;
                        text.extend(u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32));
                    }
                    'u' => {
                        // `\u{2014}`: the digits between the braces.
                        let close = s[i..]
                            .iter()
                            .position(|&c| c == '}')
                            .map_or(s.len(), |p| i + p);
                        let hex: String = s[(i + 1).min(close)..close]
                            .iter()
                            .filter(|&&c| c != '_')
                            .collect();
                        i = close + 1;
                        text.extend(u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32));
                    }
                    '\n' => {
                        // A line continued: the break and the white space
                        // that starts the next line are not in the text.
                        *line += 1;
                        while i < s.len() && s[i].is_whitespace() {
                            if s[i] == '\n' {
                                *line += 1;
                            }
                            i += 1;
                        }
                    }
                    // `\\`, `\"` and `\'`.
                    other => text.push(other),
                }
            }
            c => text.push(c),
        }
    }
    (text, i)
}

/// A raw string's text from `i` just after its opening `"`, closed by a
/// `"` and `hashes` `#`s; and the index after those.
fn raw_string(s: &[char], mut i: usize, hashes: usize, line: &mut usize) -> (String, usize) {
    let mut text = String::new();
    while i < s.len() {
        if s[i] == '"' && s[i + 1..].iter().take_while(|&&c| c == '#').count() >= hashes {
            return (text, i + 1 + hashes);
        }
        if s[i] == '\n' {
            *line += 1;
        }
        text.push(s[i]);
        i += 1;
    }
    (text, i)
}

/// The index after the char (`'a'`, `'\n'`, `'\''`) or the lifetime (`'a`,
/// `'static`) that starts at `i`.
fn char_or_lifetime(s: &[char], i: usize) -> usize {
    match (s.get(i + 1), s.get(i + 2)) {
        (Some('\\'), _) => {
            // An escape: the closing quote comes after the escaped character.
            let from = (i + 3).min(s.len());
            s[from..]
                .iter()
                .position(|&c| c == '\'')
                .map_or(s.len(), |p| from + p + 1)
        }
        (Some(_), Some('\'')) => i + 3,
        _ => word_end(s, i + 1),
    }
}

/// The token that starts with the word `word`, `i` just after it: the word
/// itself, or the literal it is the prefix of. That is a raw string
/// (`r"..."`, `r#"..."#`), a byte or C string (`b"..."`, `br"..."`,
/// `c"..."`), a byte (`b'x'`), or a raw identifier (`r#type`).
fn prefixed(s: &[char], i: &mut usize, line: &mut usize, word: String) -> Tok {
    let next = s.get(*i).copied().unwrap_or('\0');
    if matches!(word.as_str(), "r" | "br" | "cr") && (next == '"' || next == '#') {
        let hashes = s[*i..].iter().take_while(|&&c| c == '#').count();
        if s.get(*i + hashes) == Some(&'"') {
            let (text, end) = raw_string(s, *i + hashes + 1, hashes, line);
            *i = end;
            return if word == "r" {
                Tok::Str(text)
            } else {
                Tok::Other
            };
        }
        if word == "r" && hashes == 1 {
            let end = word_end(s, *i + 1);
            let name = s[*i + 1..end].iter().collect();
            *i = end;
            return Tok::Ident(name);
        }
    }
    if matches!(word.as_str(), "b" | "c") && next == '"' {
        let (_, end) = string(s, *i + 1, line);
        *i = end;
        return Tok::Other;
    }
    if word == "b" && next == '\'' {
        *i = char_or_lifetime(s, *i);
        return Tok::Other;
    }
    Tok::Ident(word)
}

/// The punctuation `t[k]` is, if it is one.
fn punct(t: &[Token], k: usize) -> Option<char> {
    match t.get(k)?.tok {
        Tok::Punct(c) => Some(c),
        _ => None,
    }
}

/// The name `t[k]` is, if it is one.
fn ident(t: &[Token], k: usize) -> Option<&str> {
    match &t.get(k)?.tok {
        Tok::Ident(name) => Some(name),
        _ => None,
    }
}

/// The text of the string `t[k]` is, if it is one.
fn text(t: &[Token], k: usize) -> Option<&str> {
    match &t.get(k)?.tok {
        Tok::Str(text) => Some(text),
        _ => None,
    }
}

/// The index of the bracket that closes the one at `open` (`(`, `[` or
/// `{`); the end of `t` when none does.
fn close(t: &[Token], open: usize) -> usize {
    let mut depth = 0usize;
    for k in open..t.len() {
        match punct(t, k) {
            Some('(' | '[' | '{') => depth += 1,
            Some(')' | ']' | '}') => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return k;
                }
            }
            _ => {}
        }
    }
    t.len()
}

/// The index of the bracket that opens the one that closes at `end`.
fn open_of(t: &[Token], end: usize) -> Option<usize> {
    let mut depth = 0usize;
    for k in (0..=end).rev() {
        match punct(t, k) {
            Some(')' | ']' | '}') => depth += 1,
            Some('(' | '[' | '{') => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(k);
                }
            }
            _ => {}
        }
    }
    None
}

/// What is between the bracket at `open` and the one that closes it,
/// split at the commas there: a call's arguments, an array's elements, a
/// tuple's fields. A comma in brackets within, or between a closure's
/// `|...|`, does not split it.
fn items(t: &[Token], open: usize) -> Vec<Range<usize>> {
    let end = close(t, open);
    let mut out = Vec::new();
    let mut start = open + 1;
    let mut k = start;
    while k < end {
        match punct(t, k) {
            Some('(' | '[' | '{') => k = close(t, k) + 1,
            // A closure's parameters (a `|` that starts an argument; one
            // within it is an `or`).
            Some('|') if k == start || (k == start + 1 && ident(t, start) == Some("move")) => {
                k += 1;
                while k < end && punct(t, k) != Some('|') {
                    k = if matches!(punct(t, k), Some('(' | '[')) {
                        close(t, k) + 1
                    } else {
                        k + 1
                    };
                }
                k += 1;
            }
            Some(',') => {
                out.push(start..k);
                start = k + 1;
                k += 1;
            }
            _ => k += 1,
        }
    }
    if start < end {
        out.push(start..end);
    }
    out
}

/// `r` without the `&`s and `*`s before what it names.
fn bare(t: &[Token], mut r: Range<usize>) -> Range<usize> {
    while r.start < r.end && matches!(punct(t, r.start), Some('&' | '*')) {
        r.start += 1;
    }
    if r.start < r.end && ident(t, r.start) == Some("mut") {
        r.start += 1;
    }
    r
}

/// The single name `r` is (after its `&`s), if it is one.
fn name_in(t: &[Token], r: Range<usize>) -> Option<&str> {
    let r = bare(t, r);
    if r.len() == 1 {
        ident(t, r.start)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Files

/// A source file of the crate, read.
struct File {
    /// Its path from the crate's folder, with `/`s: `src/menu.rs`.
    name: String,
    /// The module it is, as another file names it: `menu` for both
    /// `src/menu.rs` and `src/menu/mod.rs`.
    module: String,
    tokens: Vec<Token>,
    /// Its `const` strings, by name: `const TITLE: &str = "Set File Time";`.
    consts: HashMap<String, (String, usize)>,
    /// The names each of its `use`s has: `use crate::options::{Rows,
    /// fill_combo};` has `crate`, `options`, `Rows` and `fill_combo`.
    uses: Vec<HashSet<String>>,
}

impl File {
    /// The file `name` (`src/menu.rs`), whose text is `src`; and the names
    /// of the modules it leaves to tests that are files of their own.
    fn new(name: &str, src: &str) -> (File, Vec<String>) {
        let (tokens, test_modules) = without_tests(tokenize(src));
        let stem = name
            .rsplit('/')
            .next()
            .unwrap_or(name)
            .trim_end_matches(".rs");
        let module = if stem == "mod" {
            name.rsplit('/').nth(1).unwrap_or(stem)
        } else {
            stem
        };
        let mut file = File {
            name: name.to_owned(),
            module: module.to_owned(),
            tokens,
            consts: HashMap::new(),
            uses: Vec::new(),
        };
        file.consts = file.const_strings();
        file.uses = file.use_names();
        (file, test_modules)
    }

    /// The names of each of the file's `use`s.
    fn use_names(&self) -> Vec<HashSet<String>> {
        let t = &self.tokens;
        (0..t.len())
            .filter(|&k| ident(t, k) == Some("use"))
            .map(|k| {
                (k + 1..t.len())
                    .take_while(|&j| punct(t, j) != Some(';'))
                    .filter_map(|j| ident(t, j))
                    .map(str::to_owned)
                    .collect()
            })
            .collect()
    }

    /// Whether a `use` of the file brings in `name` of `module`: `use
    /// crate::options::{Rows, fill_combo};` brings in `fill_combo` of
    /// `options`, which the file then calls by its name alone.
    fn imports(&self, module: &str, name: &str) -> bool {
        self.uses
            .iter()
            .any(|names| names.contains(module) && names.contains(name))
    }

    /// The file's `const NAME: &str = "...";`s.
    fn const_strings(&self) -> HashMap<String, (String, usize)> {
        let t = &self.tokens;
        let mut out = HashMap::new();
        for k in 0..t.len() {
            if !matches!(ident(t, k), Some("const" | "static")) {
                continue;
            }
            let (Some(name), Some(at)) = (ident(t, k + 1), const_value(t, k)) else {
                continue;
            };
            if let (Some(s), Some(';')) = (text(t, at), punct(t, at + 1)) {
                out.insert(name.to_owned(), (s.to_owned(), t[at].line));
            }
        }
        out
    }

    /// The string `tokens[k]` is, with its line: a literal, or the name of
    /// one of the file's `const` strings.
    fn string_at(&self, k: usize) -> Option<(&str, usize)> {
        if let Some(s) = text(&self.tokens, k) {
            return Some((s, self.tokens[k].line));
        }
        let (s, line) = self.consts.get(ident(&self.tokens, k)?)?;
        Some((s, *line))
    }

    /// The elements of the array `const NAME` (or `static`) holds.
    fn table(&self, name: &str) -> Option<Vec<Range<usize>>> {
        let t = &self.tokens;
        let k = (0..t.len()).find(|&k| {
            matches!(ident(t, k), Some("const" | "static")) && ident(t, k + 1) == Some(name)
        })?;
        let mut open = const_value(t, k)?;
        while punct(t, open) == Some('&') {
            open += 1;
        }
        (punct(t, open) == Some('[')).then(|| items(t, open))
    }
}

/// The folder the modules of the file `name` are in: `src/win` for
/// `src/win.rs` and `src/win/mod.rs`, `src` for `src/main.rs`.
fn module_dir(name: &str) -> String {
    let (dir, file) = name.rsplit_once('/').unwrap_or(("", name));
    match file {
        "mod.rs" | "main.rs" | "lib.rs" => dir.to_owned(),
        _ => name.trim_end_matches(".rs").to_owned(),
    }
}

/// Whether the file `caller` can call what the file `home` does not make
/// `pub`: `home` itself and the modules under it can, as
/// `src/window/commands.rs` calls a method `src/window.rs` keeps to itself.
fn sees_private_of(caller: &str, home: &str) -> bool {
    caller == home || caller.starts_with(&format!("{}/", module_dir(home)))
}

/// Where the value of the `const` or `static` at `t[k]` starts: after its
/// `=` (the `;` of an array's type, `[&str; 9]`, is not its end).
fn const_value(t: &[Token], k: usize) -> Option<usize> {
    let mut j = k + 1;
    while j < t.len() {
        match punct(t, j) {
            Some('(' | '[') => j = close(t, j) + 1,
            Some('=') => return Some(j + 1),
            Some(';' | '{') => return None,
            _ => j += 1,
        }
    }
    None
}

/// The crate's source files, without [`SKIPPED`] and the code only tests
/// build.
fn source() -> Vec<File> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut paths = Vec::new();
    walk(&root.join("src"), &mut paths);
    paths.sort();
    let mut files = Vec::new();
    let mut test_files = Vec::new();
    for path in paths {
        let name = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        if SKIPPED.contains(&name.as_str()) {
            continue;
        }
        let src = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{name}: {e}"));
        let (file, test_modules) = File::new(&name, &src);
        // `#[cfg(test)] mod tests;`: the module's file is test code too.
        let dir = module_dir(&file.name);
        test_files.extend(test_modules.iter().map(|m| format!("{dir}/{m}")));
        files.push(file);
    }
    files.retain(|f| {
        !test_files
            .iter()
            .any(|m| f.name == format!("{m}.rs") || f.name.starts_with(&format!("{m}/")))
    });
    files
}

/// Adds the `.rs` files in `dir` and its folders to `out`.
fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
    for entry in entries {
        let path = entry.expect("a folder's entry").path();
        if path.is_dir() {
            walk(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// `tokens` without the code that only tests build: each `#[cfg(test)]`
/// and the item after it. Also the names of the modules left out so that
/// are files of their own (`#[cfg(test)] mod tests;`).
fn without_tests(tokens: Vec<Token>) -> (Vec<Token>, Vec<String>) {
    let t = &tokens;
    let mut kept = Vec::with_capacity(t.len());
    let mut modules = Vec::new();
    let mut k = 0;
    while k < t.len() {
        let cfg_test = punct(t, k) == Some('#')
            && punct(t, k + 1) == Some('[')
            && ident(t, k + 2) == Some("cfg")
            && punct(t, k + 3) == Some('(')
            && ident(t, k + 4) == Some("test")
            && punct(t, k + 5) == Some(')')
            && punct(t, k + 6) == Some(']');
        if !cfg_test {
            kept.push(t[k].clone());
            k += 1;
            continue;
        }
        // The item's other attributes, then the item.
        let mut j = k + 7;
        while punct(t, j) == Some('#') && punct(t, j + 1) == Some('[') {
            j = close(t, j + 1) + 1;
        }
        if ident(t, j) == Some("mod") && punct(t, j + 2) == Some(';') {
            modules.extend(ident(t, j + 1).map(str::to_owned));
        }
        k = tested_end(t, j);
    }
    (kept, modules)
}

/// The index after what a `#[cfg(test)]` at `k` leaves to tests: an item
/// as [`item_end`] has it, or a field or a struct literal's field, `asks:
/// AtomicU64,`, up to its `,` (the last, with none, up to the `}` that
/// closes its struct, which stays).
fn tested_end(t: &[Token], mut k: usize) -> usize {
    while k < t.len() {
        match punct(t, k) {
            Some('(' | '[') => k = close(t, k) + 1,
            Some('{') => return close(t, k) + 1,
            Some(';' | ',') => return k + 1,
            Some('}') => return k,
            _ => k += 1,
        }
    }
    k
}

/// The index after the item that starts at `k`: after its `;`, or after
/// its body's closing `}`.
fn item_end(t: &[Token], mut k: usize) -> usize {
    while k < t.len() {
        match punct(t, k) {
            Some('(' | '[') => k = close(t, k) + 1,
            Some('{') => return close(t, k) + 1,
            Some(';') => return k + 1,
            _ => k += 1,
        }
    }
    k
}

// ---------------------------------------------------------------------------
// Sinks

/// How a sink is called: what goes before its name.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Called {
    /// `name(...)` with any path or none: `tr`, `crate::text::tr`, `Cmd`,
    /// `menu::Item::Cmd`.
    Anyhow,
    /// A function of a module: `name(...)` in `file`, or `module::name(...)`
    /// from anywhere.
    Module { module: String, file: String },
    /// A type's own function: `Type::name(...)` or `Self::name(...)`.
    Assoc(String),
    /// A method: `x.name(...)`.
    Method,
    /// A closure: `name(...)` after `let name = |...| ...;` in `file` (or
    /// `let mut name`, `move |...|`).
    Closure(String),
}

/// What a sink takes at one of its arguments.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Takes {
    /// The text it translates.
    Text,
    /// A table whose rows hold the text it translates, at this place in
    /// each (see [`place_of`]): `fn columns(list: HWND, cols: &[(&str,
    /// i32)])` that loops over `cols` into `tr(title)` takes `Rows([0])`.
    Rows(Vec<usize>),
}

/// A call that translates some of its arguments.
#[derive(Clone, Debug)]
struct Sink {
    name: String,
    called: Called,
    /// When the function is not `pub`: the file it is in, which it can be
    /// called from, as from the modules under it (see [`sees_private_of`]).
    private_to: Option<String>,
    /// What it takes, by the argument's place (`self` not counted).
    args: BTreeSet<(usize, Takes)>,
    /// Its text is a menu item's label, whose key is the text before the
    /// tab (the shortcut after it stays as it is).
    menu: bool,
}

impl Sink {
    fn new(name: &str, called: Called, args: &[usize]) -> Sink {
        Sink {
            name: name.to_owned(),
            called,
            private_to: None,
            args: args.iter().map(|&a| (a, Takes::Text)).collect(),
            menu: false,
        }
    }

    fn menu(mut self) -> Sink {
        self.menu = true;
        self
    }

    /// Whether the name at `t[k]` in `file` is a call to this sink.
    fn is_called_at(&self, file: &File, k: usize) -> bool {
        let t = &file.tokens;
        if self
            .private_to
            .as_ref()
            .is_some_and(|home| !sees_private_of(&file.name, home))
        {
            return false;
        }
        let method = punct(t, k.wrapping_sub(1)) == Some('.');
        let path = (k >= 3 && punct(t, k - 1) == Some(':') && punct(t, k - 2) == Some(':'))
            .then(|| ident(t, k - 3))
            .flatten();
        if matches!(ident(t, k.wrapping_sub(1)), Some("fn" | "struct" | "enum")) {
            return false;
        }
        match &self.called {
            Called::Anyhow => !method,
            Called::Module { module, file: home } => match path {
                Some(p) => p == module,
                None => !method && (*home == file.name || file.imports(module, &self.name)),
            },
            Called::Assoc(owner) => path.is_some_and(|p| p == owner || p == "Self"),
            Called::Method => method,
            Called::Closure(home) => !method && path.is_none() && *home == file.name,
        }
    }
}

/// The sinks by name.
type Sinks = HashMap<String, Vec<Sink>>;

/// The sinks the code has by design, which the others are found from.
fn base_sinks() -> Sinks {
    let msgbox = Called::Module {
        module: "msgbox".into(),
        file: "src/msgbox.rs".into(),
    };
    let sinks = [
        Sink::new("tr", Called::Anyhow, &[0]),
        Sink::new("fmt", Called::Anyhow, &[0]),
        Sink::new("menu_label", Called::Anyhow, &[1]).menu(),
        Sink::new("Cmd", Called::Anyhow, &[1]).menu(),
        Sink::new("Radio", Called::Anyhow, &[1]).menu(),
        Sink::new("Sub", Called::Anyhow, &[0]).menu(),
        Sink::new("Greyed", Called::Anyhow, &[0]).menu(),
        Sink::new("show", msgbox, &[1, 2]),
        Sink::new("new", Called::Assoc("Template".into()), &[0]),
        // Only for a label or a button: see `translates`.
        Sink::new("control", Called::Method, &[1]),
    ];
    let mut out = Sinks::new();
    for sink in sinks {
        out.entry(sink.name.clone()).or_default().push(sink);
    }
    out
}

/// Whether a call to `sink` with `args` translates them: a dialog control's
/// text is translated for a label or a button, not for a text box or a
/// list (`Class::Edit`, `Class::Named(...)`), whose text is the user's.
fn translates(t: &[Token], sink: &Sink, args: &[Range<usize>]) -> bool {
    if sink.name != "control" {
        return true;
    }
    let Some(class) = args.first() else {
        return false;
    };
    !(ident(t, class.start) == Some("Class")
        && matches!(ident(t, class.start + 3), Some("Edit" | "Named")))
}

/// A call to a sink in a file: the sink, and the call's arguments.
struct Call<'s> {
    sink: &'s Sink,
    args: Vec<Range<usize>>,
}

impl Call<'_> {
    /// The arguments that are the sink's text.
    fn texts(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        self.sink.args.iter().filter_map(|(at, takes)| match takes {
            Takes::Text => self.args.get(*at).cloned(),
            Takes::Rows(_) => None,
        })
    }
}

/// The calls to `sinks` within `range` of `file`.
fn calls<'s>(file: &File, range: Range<usize>, sinks: &'s Sinks) -> Vec<Call<'s>> {
    let t = &file.tokens;
    let mut out = Vec::new();
    for k in range {
        let Some(name) = ident(t, k) else { continue };
        if punct(t, k + 1) != Some('(') {
            continue;
        }
        let Some(candidates) = sinks.get(name) else {
            continue;
        };
        let mut args = None;
        for sink in candidates.iter().filter(|s| s.is_called_at(file, k)) {
            let args = args.get_or_insert_with(|| items(t, k + 1));
            if translates(t, sink, args) {
                out.push(Call {
                    sink,
                    args: args.clone(),
                });
            }
        }
    }
    out
}

/// The strings the expression `r` of `file` can be, each with its line:
/// the literal it is (`"Text"`, `&"Text"`), the `const` string of the file
/// it names, or each branch's of an `if` or `match` whose branches are
/// those (`if redo { "&Redo {}" } else { "&Undo {}" }`). A name that is
/// none of the file's `const`s is followed to its `let` in the same
/// function: `let what = match act { ... }; ... fmt(what, ...)`. So is a
/// row of a `const` table of the file, `TITLES[i]`.
fn strings_of(file: &File, r: Range<usize>) -> Vec<(&str, usize)> {
    let t = &file.tokens;
    let r = bare(t, r);
    let strings = branch_strings(file, r.clone());
    if !strings.is_empty() {
        return strings;
    }
    let Some(name) = ident(t, r.start) else {
        return strings;
    };
    if r.len() == 1 {
        // Back to the `let`, but not past the function's `fn`.
        let at = (0..r.start)
            .rev()
            .take_while(|&k| ident(t, k) != Some("fn"))
            .find(|&k| {
                ident(t, k) == Some("let")
                    && ident(t, k + 1) == Some(name)
                    && punct(t, k + 2) == Some('=')
            });
        return at.map_or_else(Vec::new, |k| {
            branch_strings(file, k + 3..statement_end(t, k + 3))
        });
    }
    let indexed = punct(t, r.start + 1) == Some('[') && close(t, r.start + 1) + 1 == r.end;
    match file.table(name) {
        Some(rows) if indexed => rows
            .into_iter()
            .flat_map(|row| branch_strings(file, row))
            .collect(),
        _ => strings,
    }
}

/// The strings of [`strings_of`]'s first kinds: a literal, a `const`, an
/// `if` or `match` of those.
fn branch_strings(file: &File, r: Range<usize>) -> Vec<(&str, usize)> {
    let t = &file.tokens;
    let r = bare(t, r);
    if r.len() == 1 {
        return file.string_at(r.start).into_iter().collect();
    }
    if !matches!(ident(t, r.start), Some("if" | "match")) {
        return Vec::new();
    }
    r.filter(|&k| returned(t, k))
        .filter_map(|k| file.string_at(k))
        .collect()
}

/// The names the expression `r` can be: the one it is (`&text`), or each
/// branch's of an `if` or `match` whose branches are names (`if n == 1 {
/// one } else { many }`).
fn names_in(t: &[Token], r: Range<usize>) -> Vec<&str> {
    if let Some(name) = name_in(t, r.clone()) {
        return vec![name];
    }
    let r = bare(t, r);
    if !matches!(ident(t, r.start), Some("if" | "match")) {
        return Vec::new();
    }
    r.filter(|&k| returned(t, k))
        .filter_map(|k| ident(t, k))
        .collect()
}

/// The index of the `;` that ends the statement at `k` (or of the bracket
/// that closes the block it is the last of).
fn statement_end(t: &[Token], mut k: usize) -> usize {
    while k < t.len() {
        match punct(t, k) {
            Some('(' | '[' | '{') => k = close(t, k) + 1,
            Some(';' | ')' | ']' | '}') => return k,
            _ => k += 1,
        }
    }
    k
}

/// Whether `t[k]` is the whole of a branch, a block or a `match` arm: `{
/// "Text" }`, `=> "Text",`; also `Some("Text")` as one.
fn returned(t: &[Token], k: usize) -> bool {
    let (before, after) = (punct(t, k.wrapping_sub(1)), punct(t, k + 1));
    let some =
        before == Some('(') && after == Some(')') && ident(t, k.wrapping_sub(2)) == Some("Some");
    if some {
        return returned(t, k - 2) || ident(t, k.wrapping_sub(3)) == Some("return");
    }
    let block = before == Some('{') && after == Some('}');
    let arm = before == Some('>')
        && punct(t, k.wrapping_sub(2)) == Some('=')
        && matches!(after, Some(',' | '}'));
    let early = ident(t, k.wrapping_sub(1)) == Some("return") && after == Some(';');
    block || arm || early
}

// ---------------------------------------------------------------------------
// Tables

/// A loop over a table: `for PATTERN in TABLE { BODY }`, or
/// `TABLE.map(|PATTERN| BODY)`.
struct Loop {
    pattern: Range<usize>,
    /// The table expression's last token.
    table_end: usize,
    body: Range<usize>,
}

/// The loops within `range` of `t`.
fn loops(t: &[Token], range: Range<usize>) -> Vec<Loop> {
    let mut out = Vec::new();
    for k in range {
        if ident(t, k) == Some("for") {
            // `for` ... `in`, not `impl Trait for Type {`.
            let Some(in_at) = (k + 1..t.len())
                .find(|&j| ident(t, j) == Some("in") || matches!(punct(t, j), Some('{' | ';')))
            else {
                continue;
            };
            if ident(t, in_at) != Some("in") {
                continue;
            }
            let mut open = in_at + 1;
            while open < t.len() && punct(t, open) != Some('{') {
                open = if matches!(punct(t, open), Some('(' | '[')) {
                    close(t, open) + 1
                } else {
                    open + 1
                };
            }
            out.push(Loop {
                pattern: k + 1..in_at,
                table_end: open - 1,
                body: open + 1..close(t, open),
            });
        } else if punct(t, k) == Some('.')
            && ident(t, k + 1) == Some("map")
            && punct(t, k + 2) == Some('(')
            && punct(t, k + 3) == Some('|')
        {
            let Some(bar) = (k + 4..t.len()).find(|&j| punct(t, j) == Some('|')) else {
                continue;
            };
            out.push(Loop {
                pattern: k + 4..bar,
                table_end: k.wrapping_sub(1),
                body: bar + 1..close(t, k + 2),
            });
        }
    }
    out
}

/// The table a loop is over, as the code names it.
enum Table<'f> {
    /// An array written there: its `[`.
    Array(usize),
    /// A name: a `const` of the file, or a parameter.
    Named(&'f str),
}

/// The table whose expression ends at `t[last]`, and where in the loop's
/// pattern its row is: `[1]` for `.enumerate()`'s `(i, row)` and for
/// `a.zip(TABLE)`'s `(a, row)` (none for the pattern itself).
fn table_at(t: &[Token], mut last: usize) -> Option<(Table<'_>, Vec<usize>)> {
    let mut steps = Vec::new();
    // The methods after the table, back to front: `.iter()`,
    // `.into_iter()`, `.enumerate()`, `.zip(TABLE)`.
    while punct(t, last) == Some(')') {
        let open = open_of(t, last)?;
        let method = ident(t, open.wrapping_sub(1))?;
        if punct(t, open.wrapping_sub(2)) != Some('.') {
            return None;
        }
        match method {
            "enumerate" => steps.push(1),
            "zip" => {
                steps.push(1);
                let arg = items(t, open).first()?.clone();
                let (table, inner) = table_at(t, arg.end - 1)?;
                steps.extend(inner);
                return Some((table, steps));
            }
            _ => {}
        }
        last = open - 3;
    }
    if punct(t, last) == Some(']') {
        let open = open_of(t, last)?;
        // An index, `COMMANDS[i]`, is not a table.
        if ident(t, open.wrapping_sub(1)).is_some() || punct(t, open.wrapping_sub(1)) == Some(')') {
            return None;
        }
        return Some((Table::Array(open), steps));
    }
    Some((Table::Named(ident(t, last)?), steps))
}

/// The pattern within `pattern` that `steps` lead to (see [`table_at`]).
fn row_pattern(t: &[Token], mut pattern: Range<usize>, steps: &[usize]) -> Option<Range<usize>> {
    for &step in steps {
        let p = bare(t, pattern);
        if punct(t, p.start) != Some('(') {
            return None;
        }
        pattern = items(t, p.start).get(step)?.clone();
    }
    Some(pattern)
}

/// Where in a row the name `name` of the pattern `pattern` is: the places
/// of the tuples on the way to it (none for the whole row).
fn place_of(t: &[Token], pattern: Range<usize>, name: &str) -> Option<Vec<usize>> {
    let p = bare(t, pattern);
    if p.len() == 1 {
        return (ident(t, p.start) == Some(name)).then(Vec::new);
    }
    if punct(t, p.start) != Some('(') || close(t, p.start) + 1 != p.end {
        return None;
    }
    items(t, p.start)
        .into_iter()
        .enumerate()
        .find_map(|(i, part)| {
            let mut place = place_of(t, part, name)?;
            place.insert(0, i);
            Some(place)
        })
}

/// The part of `row` at `place` (see [`place_of`]).
fn cell(t: &[Token], row: Range<usize>, place: &[usize]) -> Option<Range<usize>> {
    let Some((&first, rest)) = place.split_first() else {
        return Some(row);
    };
    let row = bare(t, row);
    if punct(t, row.start) != Some('(') {
        return None;
    }
    cell(t, items(t, row.start).get(first)?.clone(), rest)
}

/// What a loop hands a sink from each row of its table: the place in the
/// row, and whether it is a menu label.
fn handed(file: &File, l: &Loop, steps: &[usize], sinks: &Sinks) -> Vec<(Vec<usize>, bool)> {
    let t = &file.tokens;
    let Some(pattern) = row_pattern(t, l.pattern.clone(), steps) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for call in calls(file, l.body.clone(), sinks) {
        for arg in call.texts() {
            for name in names_in(t, arg) {
                let place = place_of(t, pattern.clone(), name);
                out.extend(place.map(|p| (p, call.sink.menu)));
            }
        }
    }
    out
}

/// The strings at `place` of each of `rows`.
fn row_strings<'f>(
    file: &'f File,
    rows: &[Range<usize>],
    place: &[usize],
    menu: bool,
) -> Vec<Found<'f>> {
    let t = &file.tokens;
    rows.iter()
        .filter_map(|row| cell(t, row.clone(), place))
        .flat_map(|c| strings_of(file, c))
        .map(|(text, line)| Found { text, line, menu })
        .collect()
}

/// The rows of `table` in `file`, when the file has them.
fn rows<'f>(file: &File, table: &Table<'f>) -> Option<Vec<Range<usize>>> {
    match *table {
        Table::Array(open) => Some(items(&file.tokens, open)),
        Table::Named(name) => file.table(name),
    }
}

// ---------------------------------------------------------------------------
// Sinks found in the code: functions and closures that hand a parameter on

/// A function or closure of a file: how it is called, its parameters'
/// names (by place, `self` not counted; `None` for one that is not a name),
/// and its body.
struct Function {
    name: String,
    called: Called,
    private_to: Option<String>,
    params: Vec<Option<String>>,
    /// Which of the parameters are strings (`&str`, `&'static str`).
    texts: Vec<bool>,
    body: Range<usize>,
}

impl Function {
    /// The place of the parameter named `name`.
    fn param(&self, name: &str) -> Option<usize> {
        self.params.iter().position(|p| p.as_deref() == Some(name))
    }
}

/// The functions and closures `file` defines.
fn functions(file: &File) -> Vec<Function> {
    let t = &file.tokens;
    let impls = impls(t);
    let mut out = Vec::new();
    for k in 0..t.len() {
        if ident(t, k) == Some("fn") {
            out.extend(function_at(file, &impls, k));
        } else if ident(t, k) == Some("let") {
            out.extend(closure_at(file, k));
        }
    }
    out
}

/// The `impl` blocks of `t`: the tokens of each and the type it is for.
fn impls(t: &[Token]) -> Vec<(Range<usize>, String)> {
    let mut out = Vec::new();
    for k in 0..t.len() {
        if ident(t, k) != Some("impl") {
            continue;
        }
        let Some(open) = (k..t.len()).find(|&j| matches!(punct(t, j), Some('{' | ';'))) else {
            continue;
        };
        // `impl<'a> Rows<'a>`, `impl Trait for Type`: the type's name is
        // the first after `for`, else the first after the generics.
        let head: Vec<&str> = (k + 1..open).filter_map(|j| ident(t, j)).collect();
        let ty = match head.iter().position(|&w| w == "for") {
            Some(at) => head.get(at + 1).copied(),
            None => {
                let mut j = k + 1;
                if punct(t, j) == Some('<') {
                    let mut depth = 0;
                    while j < open {
                        depth += match punct(t, j) {
                            Some('<') => 1,
                            Some('>') => -1,
                            _ => 0,
                        };
                        j += 1;
                        if depth == 0 {
                            break;
                        }
                    }
                }
                (j..open).find_map(|j| ident(t, j))
            }
        };
        if let (Some(ty), Some('{')) = (ty, punct(t, open)) {
            out.push((open..close(t, open), ty.to_owned()));
        }
    }
    out
}

/// The function whose `fn` is at `k`, if it has a body.
fn function_at(file: &File, impls: &[(Range<usize>, String)], k: usize) -> Option<Function> {
    let t = &file.tokens;
    let name = ident(t, k + 1)?;
    let open = (k + 2..t.len()).find(|&j| matches!(punct(t, j), Some('(' | '{' | ';')))?;
    if punct(t, open) != Some('(') {
        return None;
    }
    let mut params = Vec::new();
    let mut texts = Vec::new();
    let mut method = false;
    for p in items(t, open) {
        let p = bare(t, p);
        // `self`, `&mut self`, `&'a self`, `self: &Rc<Self>`.
        let lifetime = t.get(p.start).is_some_and(|token| token.tok == Tok::Other);
        if ident(t, p.start + usize::from(lifetime)) == Some("self") {
            method = true;
            continue;
        }
        // `text: &str`: a name, and a type that is a string.
        let named = punct(t, p.start + 1) == Some(':');
        params.push(ident(t, p.start).filter(|_| named).map(str::to_owned));
        texts.push(named && p.clone().any(|j| ident(t, j) == Some("str")));
    }
    // The body: the first `{` after the parameters that is not in brackets.
    let mut j = close(t, open) + 1;
    while j < t.len() {
        match punct(t, j) {
            Some('(' | '[') => j = close(t, j) + 1,
            Some('{') => break,
            Some(';') => return None,
            _ => j += 1,
        }
    }
    let body = j + 1..close(t, j);
    let public = {
        let mut b = k;
        while matches!(
            ident(t, b.wrapping_sub(1)),
            Some("const" | "unsafe" | "async")
        ) {
            b -= 1;
        }
        ident(t, b.wrapping_sub(1)) == Some("pub")
            || (punct(t, b.wrapping_sub(1)) == Some(')')
                && open_of(t, b - 1).is_some_and(|o| ident(t, o.wrapping_sub(1)) == Some("pub")))
    };
    let owner = impls
        .iter()
        .find(|(r, _)| r.contains(&k))
        .map(|(_, ty)| ty.clone());
    let called = match (method, owner) {
        (true, _) => Called::Method,
        (false, Some(ty)) => Called::Assoc(ty),
        (false, None) => Called::Module {
            module: file.module.clone(),
            file: file.name.clone(),
        },
    };
    Some(Function {
        name: name.to_owned(),
        called,
        private_to: (!public).then(|| file.name.clone()),
        params,
        texts,
        body,
    })
}

/// The closure `let name = |...| ...;` whose `let` is at `k`, if it is
/// one; also `let mut name = ...` and `... = move |...| ...`.
fn closure_at(file: &File, k: usize) -> Option<Function> {
    let t = &file.tokens;
    let at = k + 1 + usize::from(ident(t, k + 1) == Some("mut"));
    let name = ident(t, at)?;
    if punct(t, at + 1) != Some('=') {
        return None;
    }
    let bar = at + 2 + usize::from(ident(t, at + 2) == Some("move"));
    if punct(t, bar) != Some('|') {
        return None;
    }
    let end = (bar + 1..t.len()).find(|&j| punct(t, j) == Some('|'))?;
    // Its parameters, `id: u16, text`: a closure's often have no type, so
    // each name may be a string.
    let mut params = Vec::new();
    let mut start = bar + 1;
    for j in bar + 1..=end {
        if j == end || punct(t, j) == Some(',') {
            if start < j {
                params.push(name_in(t, start..start + 1).map(str::to_owned));
            }
            start = j + 1;
        }
    }
    Some(Function {
        name: name.to_owned(),
        called: Called::Closure(file.name.clone()),
        private_to: Some(file.name.clone()),
        texts: vec![true; params.len()],
        params,
        body: end + 1..item_end(t, end + 1),
    })
}

/// What a function hands a sink from its parameters: each parameter's
/// place and what of it, with whether it is a menu label.
fn hands_on(file: &File, f: &Function, sinks: &Sinks) -> Vec<(usize, Takes, bool)> {
    let t = &file.tokens;
    let mut out = Vec::new();
    // `warn(dlg, title, text)` calling `msgbox::show(dlg, text, title, ...)`.
    for call in calls(file, f.body.clone(), sinks) {
        for arg in call.texts() {
            for p in names_in(t, arg)
                .into_iter()
                .filter_map(|name| f.param(name))
            {
                if f.texts[p] {
                    out.push((p, Takes::Text, call.sink.menu));
                }
            }
        }
    }
    // `columns(list, cols)` looping over `cols` into `tr(title)`.
    for l in loops(t, f.body.clone()) {
        let Some((Table::Named(name), steps)) = table_at(t, l.table_end) else {
            continue;
        };
        let Some(p) = f.param(name) else { continue };
        for (place, menu) in handed(file, &l, &steps, sinks) {
            out.push((p, Takes::Rows(place), menu));
        }
    }
    out
}

/// Adds to `sinks` each function and closure of `files` that hands one of
/// its parameters to a sink, at that parameter: `fn warn(dlg: HWND, title:
/// &str, text: &str)` whose body calls `msgbox::show(dlg, text, title,
/// ...)` is a sink of `title` and `text`. Repeated until no more are found,
/// for the wrappers of wrappers.
fn add_wrappers(files: &[File], sinks: &mut Sinks) {
    let functions: Vec<(&File, Function)> = files
        .iter()
        .flat_map(|file| functions(file).into_iter().map(move |f| (file, f)))
        .collect();
    // The code's own sinks stay as they are (`Template::control` translates
    // its text only for a label, which its base sink knows).
    let base: HashSet<String> = sinks.keys().cloned().collect();
    loop {
        let mut found = Vec::new();
        for (file, f) in &functions {
            if !base.contains(&f.name) {
                found.extend(hands_on(file, f, sinks).into_iter().map(|h| (f, h)));
            }
        }
        let mut grew = false;
        for (f, (p, takes, menu)) in found {
            let list = sinks.entry(f.name.clone()).or_default();
            let at = list
                .iter()
                .position(|s| s.called == f.called && s.private_to == f.private_to)
                .unwrap_or_else(|| {
                    list.push(Sink {
                        name: f.name.clone(),
                        called: f.called.clone(),
                        private_to: f.private_to.clone(),
                        args: BTreeSet::new(),
                        menu,
                    });
                    list.len() - 1
                });
            grew |= list[at].args.insert((p, takes));
        }
        if !grew {
            break;
        }
    }
}

// ---------------------------------------------------------------------------
// Getters and fields

/// What a sink is given that the scan follows to where its text is
/// written: a method's result (`tr(item.label())`), or a field
/// (`tr(ask.title)`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Via {
    Getter(String),
    Field(String),
}

/// What the expression `r` is, if it is a getter's result or a field.
fn via(t: &[Token], r: Range<usize>) -> Option<Via> {
    let r = bare(t, r);
    let n = r.end;
    if n >= r.start + 4
        && punct(t, n - 1) == Some(')')
        && punct(t, n - 2) == Some('(')
        && punct(t, n - 4) == Some('.')
    {
        return Some(Via::Getter(ident(t, n - 3)?.to_owned()));
    }
    if n >= r.start + 3 && punct(t, n - 2) == Some('.') {
        return Some(Via::Field(ident(t, n - 1)?.to_owned()));
    }
    None
}

/// The strings `file` gives `via`: what each method of that name with no
/// parameters returns (`fn label(self) -> &'static str { match self { ...
/// => "Text", ... } }`), or each field of that name a struct literal sets
/// (`Ask { title: "Text", ... }`). (A field set from a parameter is a sink
/// of its own: see [`add_setters`].)
fn via_strings<'f>(file: &'f File, via: &Via, menu: bool) -> Vec<Found<'f>> {
    let t = &file.tokens;
    let found = |k: usize| {
        file.string_at(k)
            .map(|(text, line)| Found { text, line, menu })
    };
    match via {
        Via::Getter(name) => functions(file)
            .into_iter()
            .filter(|f| f.name == *name && f.called == Called::Method && f.params.is_empty())
            .flat_map(|f| f.body.filter(|&k| returned(t, k)).filter_map(found))
            // A name written as code (`index_recent_changes`) is a key of a
            // file, which some other `fn name(self)` returns.
            .filter(|f| !is_code_name(f.text))
            .collect(),
        Via::Field(name) => (0..t.len())
            .filter(|&k| {
                ident(t, k) == Some(name)
                    && matches!(punct(t, k.wrapping_sub(1)), Some('{' | ','))
                    && punct(t, k + 1) == Some(':')
                    && matches!(punct(t, k + 3), Some(',' | '}'))
            })
            .filter_map(|k| found(k + 2))
            .collect(),
    }
}

/// Adds to `sinks` each function that sets a field of `vias` from one of
/// its parameters, at that parameter: `const fn c(key: &'static str, label:
/// &'static str, cmd: u16) -> Command { Command { key, label, cmd } }`,
/// when a sink is given `COMMANDS[i].label`.
fn add_setters(files: &[File], vias: &HashSet<(Via, bool)>, sinks: &mut Sinks) {
    for file in files {
        let t = &file.tokens;
        for f in functions(file) {
            for (via, menu) in vias {
                let Via::Field(name) = via else { continue };
                let Some(p) = f.body.clone().find_map(|k| set_from(t, &f, k, name)) else {
                    continue;
                };
                sinks.entry(f.name.clone()).or_default().push(Sink {
                    name: f.name.clone(),
                    called: f.called.clone(),
                    private_to: f.private_to.clone(),
                    args: [(p, Takes::Text)].into(),
                    menu: *menu,
                });
            }
        }
    }
}

/// Whether `s` is written as a name in code is: lower case words joined by
/// `_`s, as settings' keys are.
fn is_code_name(s: &str) -> bool {
    s.contains('_')
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// The parameter of `f` that the struct literal's field `name` at `t[k]`
/// is set from: `Command { key, label }` or `Command { label: label }`.
fn set_from(t: &[Token], f: &Function, k: usize, name: &str) -> Option<usize> {
    if ident(t, k) != Some(name) || !matches!(punct(t, k.wrapping_sub(1)), Some('{' | ',')) {
        return None;
    }
    let from = match punct(t, k + 1) {
        Some(',' | '}') => name,
        Some(':') if matches!(punct(t, k + 3), Some(',' | '}')) => ident(t, k + 2)?,
        _ => return None,
    };
    f.param(from).filter(|&p| f.texts[p])
}

// ---------------------------------------------------------------------------
// The scan

/// A string found at a sink.
struct Found<'f> {
    text: &'f str,
    line: usize,
    menu: bool,
}

impl Found<'_> {
    /// The dictionary's key for it.
    fn key(&self) -> &str {
        if self.menu {
            self.text.split('\t').next().unwrap_or(self.text)
        } else {
            self.text
        }
    }
}

/// A `fmt` given a different number of values than its template has
/// places.
struct Miscount {
    at: String,
    template: String,
    places: usize,
    given: usize,
}

/// What the scan finds in the source.
#[derive(Default)]
struct Scan {
    /// Each string a sink is given: its key, and its file and line.
    shown: Vec<(String, String, usize)>,
    /// Each string the source has, whole and before its tab.
    literals: HashSet<String>,
    /// Each menu label with its shortcut, `"&Open\tCtrl+O"`, as a menu
    /// sink is given it.
    menu_labels: HashSet<String>,
    miscounts: Vec<Miscount>,
}

impl Scan {
    fn of(files: &[File]) -> Scan {
        let mut sinks = base_sinks();
        add_wrappers(files, &mut sinks);
        // What the sinks are given through a getter or a field.
        let mut vias = HashSet::new();
        for file in files {
            for call in calls(file, 0..file.tokens.len(), &sinks) {
                for arg in call.texts() {
                    if strings_of(file, arg.clone()).is_empty() {
                        vias.extend(via(&file.tokens, arg).map(|v| (v, call.sink.menu)));
                    }
                }
            }
        }
        add_setters(files, &vias, &mut sinks);
        let mut scan = Scan::default();
        for file in files {
            let t = &file.tokens;
            for s in (0..t.len()).filter_map(|k| text(t, k)) {
                scan.literals.insert(s.to_owned());
                if let Some((label, _)) = s.split_once('\t') {
                    scan.literals.insert(label.to_owned());
                }
            }
            let mut found = Vec::new();
            for call in calls(file, 0..t.len(), &sinks) {
                let menu = call.sink.menu;
                for (at, takes) in &call.sink.args {
                    let Some(arg) = call.args.get(*at) else {
                        continue;
                    };
                    match takes {
                        Takes::Text => found.extend(
                            strings_of(file, arg.clone())
                                .into_iter()
                                .map(|(text, line)| Found { text, line, menu }),
                        ),
                        Takes::Rows(place) => {
                            let table =
                                table_at(t, arg.end - 1).and_then(|(table, _)| rows(file, &table));
                            found.extend(row_strings(
                                file,
                                &table.unwrap_or_default(),
                                place,
                                menu,
                            ));
                        }
                    }
                }
                if call.sink.name == "fmt" {
                    scan.count(file, &call.args);
                }
            }
            for l in loops(t, 0..t.len()) {
                let Some((table, steps)) = table_at(t, l.table_end) else {
                    continue;
                };
                let Some(rows) = rows(file, &table) else {
                    continue;
                };
                for (place, menu) in handed(file, &l, &steps, &sinks) {
                    found.extend(row_strings(file, &rows, &place, menu));
                }
            }
            for (v, menu) in &vias {
                found.extend(via_strings(file, v, *menu));
            }
            scan.menu_labels.extend(
                found
                    .iter()
                    .filter(|f| f.menu && f.text.contains('\t'))
                    .map(|f| f.text.to_owned()),
            );
            scan.shown.extend(
                found
                    .iter()
                    .map(|f| (f.key().to_owned(), file.name.clone(), f.line)),
            );
        }
        scan.shown
            .sort_by(|a, b| (&a.1, a.2, &a.0).cmp(&(&b.1, b.2, &b.0)));
        scan.shown.dedup();
        scan
    }

    /// Checks a `fmt` call whose values are an array, `&[a, b]`: as many as
    /// its template's places.
    fn count(&mut self, file: &File, args: &[Range<usize>]) {
        let t = &file.tokens;
        let (Some(template), Some(values)) = (args.first(), args.get(1)) else {
            return;
        };
        let values = bare(t, values.clone());
        if punct(t, values.start) != Some('[') || close(t, values.start) + 1 != values.end {
            return;
        }
        let given = items(t, values.start).len();
        for (s, line) in strings_of(file, template.clone()) {
            let places = placeholders(s).len();
            if places != given {
                self.miscounts.push(Miscount {
                    at: format!("{}:{}", file.name, line),
                    template: s.to_owned(),
                    places,
                    given,
                });
            }
        }
    }

    /// The strings a sink is given that the dictionary does not have, each
    /// with where: `src/menu.rs:12`.
    fn missing(&self) -> Vec<(&str, String)> {
        let keys: HashSet<&str> = ENTRIES.iter().map(|&(en, _)| en).collect();
        self.shown
            .iter()
            .filter(|(key, ..)| key.bytes().any(|b| b.is_ascii_alphabetic()))
            .filter(|(key, ..)| {
                !keys.contains(key.as_str()) && !UNTRANSLATED.contains(&key.as_str())
            })
            .map(|(key, file, line)| (key.as_str(), format!("{file}:{line}")))
            .collect()
    }

    /// The dictionary's keys no string of the source is looked up by,
    /// each with why: the source does not have it, or has it only as a menu
    /// label with its shortcut (whose key is the text before the tab).
    fn dead(&self) -> Vec<(&'static str, &'static str)> {
        let shown: HashSet<&str> = self.shown.iter().map(|(key, ..)| key.as_str()).collect();
        ENTRIES
            .iter()
            .map(|&(en, _)| en)
            .filter(|en| !COMPOSED.contains(en))
            .filter_map(|en| {
                if !self.literals.contains(en) {
                    Some((en, "not in the source"))
                } else if self.menu_labels.contains(en) && !shown.contains(en) {
                    Some((en, "a menu label: the key is the text before the tab"))
                } else {
                    None
                }
            })
            .collect()
    }
}

#[test]
fn the_dictionary_covers_the_interface() {
    let scan = Scan::of(&source());
    let mut report = String::new();
    let missing = scan.missing();
    if !missing.is_empty() {
        report += &format!(
            "{} strings reach the screen with no translation:\n",
            missing.len()
        );
        for (key, at) in &missing {
            report += &format!("  {at}: {key:?}\n");
        }
    }
    let dead = scan.dead();
    if !dead.is_empty() {
        report += &format!("{} keys no string of the source looks up:\n", dead.len());
        for (key, why) in &dead {
            report += &format!("  src/text/zh_cn.rs: {key:?} ({why})\n");
        }
    }
    if !scan.miscounts.is_empty() {
        report += &format!(
            "{} fmt calls are given another number of values than their places:\n",
            scan.miscounts.len()
        );
        for m in &scan.miscounts {
            report += &format!(
                "  {}: {:?} has {} places, given {}\n",
                m.at, m.template, m.places, m.given
            );
        }
    }
    assert!(report.is_empty(), "{report}");
}

// ---------------------------------------------------------------------------
// The scan's own tests, on code written for them

/// The keys the scan finds in the file `src/demo.rs` that holds `src`, by
/// line (and those of a line in order).
fn keys_in(src: &str) -> Vec<String> {
    let (file, _) = File::new("src/demo.rs", src);
    Scan::of(&[file])
        .shown
        .into_iter()
        .map(|(key, ..)| key)
        .collect()
}

#[test]
fn a_string_is_read_with_its_escapes_and_its_line() {
    let t = tokenize(
        r#"x("a\"b\n\t\\ \u{2014}", r"raw\n", 'c', '\'', '"', b"bytes", "two \
                   lines") // "a comment"
        /* "a /* nested */ comment" */ fn f<'a>(s: &'a str) {}"#,
    );
    let strings: Vec<&str> = (0..t.len()).filter_map(|k| text(&t, k)).collect();
    assert_eq!(strings, ["a\"b\n\t\\ \u{2014}", "raw\\n", "two lines"]);
    let f = t.iter().find(|token| token.tok == Tok::Ident("f".into()));
    assert_eq!(f.map(|token| token.line), Some(3));
}

#[test]
fn the_code_only_tests_build_is_not_read() {
    let (file, modules) = File::new(
        "src/demo.rs",
        "fn a() { tr(\"Shown\"); }\n\
         #[cfg(test)]\nmod tests { fn b() { tr(\"Tested\"); } }\n\
         #[cfg(test)]\nmod more_tests;\n",
    );
    let t = &file.tokens;
    let strings: Vec<&str> = (0..t.len()).filter_map(|k| text(t, k)).collect();
    assert_eq!(strings, ["Shown"]);
    assert_eq!(modules, ["more_tests"]);
}

#[test]
fn a_field_only_tests_have_is_left_out_alone() {
    let (file, _) = File::new(
        "src/demo.rs",
        "struct Run {\n\
             #[cfg(test)]\n\
             asks: AtomicU64,\n\
             seen: u64,\n\
             #[cfg(test)]\n\
             last: u64\n\
         }\n\
         fn new() -> Run {\n\
             Run { #[cfg(test)] asks: AtomicU64::new(0), seen: 0 }\n\
         }\n\
         fn f() { tr(\"Shown\"); }\n",
    );
    let t = &file.tokens;
    let strings: Vec<&str> = (0..t.len()).filter_map(|k| text(t, k)).collect();
    assert_eq!(strings, ["Shown"]);
    assert!(t.iter().any(|token| token.tok == Tok::Ident("seen".into())));
}

#[test]
fn the_scan_follows_text_to_its_sinks() {
    let keys = keys_in(
        r#"
        fn warn(dlg: HWND, title: &str, text: &str) {
            msgbox::show(dlg, text, title, MB_OK);
        }
        const BUTTONS: [(u16, &str); 2] = [(OK, "OK"), (APPLY, "&Apply")];
        const TITLE: &str = "Set File Time";
        fn page(t: &mut Template, redo: bool) {
            warn(dlg, "A Title", "A text");
            for (id, label) in BUTTONS {
                t.control(Class::Button, label, id, 0, 0, (0, 0, 0, 0));
            }
            t.control(Class::Edit, "typed", ID, 0, 0, (0, 0, 0, 0));
            Template::new(TITLE, 0, 1, 1);
            add(&[Cmd(ID, "&Open\tCtrl+O")]);
            tr(if redo { "&Redo" } else { "&Undo" });
            let what = match act {
                Act::Open => "Opened {}",
                Act::Cut => "Cut {}",
            };
            fmt(what, &[&name]);
            plain("not shown");
        }
        "#,
    );
    let mut keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "&Apply",
            "&Open",
            "&Redo",
            "&Undo",
            "A Title",
            "A text",
            "Cut {}",
            "OK",
            "Opened {}",
            "Set File Time",
        ]
    );
}

#[test]
fn the_scan_follows_a_table_into_a_function_and_a_zip() {
    let keys = keys_in(
        r#"
        fn columns(list: HWND, cols: &[(&str, i32)]) {
            for (i, &(title, width)) in cols.iter().enumerate() {
                insert(list, i, width, tr(title));
            }
        }
        const COLUMNS: [(&str, i32); 2] = [("Date", 128), ("Action", 96)];
        const TITLES: [&str; 2] = ["&File", "&Edit"];
        fn bar(list: HWND, menus: [HMENU; 2]) {
            columns(list, &COLUMNS);
            for (menu, title) in menus.into_iter().zip(TITLES) {
                append(bar, &Sub(title, menu));
            }
        }
        "#,
    );
    assert_eq!(keys, ["Action", "Date", "&Edit", "&File"]);
}

#[test]
fn the_scan_follows_a_getter_and_a_field() {
    let keys = keys_in(
        r#"
        struct Command { key: &'static str, label: &'static str }
        const fn c(key: &'static str, label: &'static str) -> Command {
            Command { key, label }
        }
        const COMMANDS: &[Command] = &[c("edit_copy_keys", "Edit | Copy")];
        impl Item {
            fn label(self) -> &'static str {
                match self {
                    Item::Menu => "Menu",
                    Item::Pane => "Pane",
                }
            }
        }
        fn display(i: usize, item: Item, ask: &Ask) {
            tr(COMMANDS[i].label);
            tr(item.label());
            tr(ask.title);
        }
        fn ask() -> Ask {
            Ask { title: "Export Bookmarks", kinds: &[] }
        }
        "#,
    );
    assert_eq!(keys, ["Edit | Copy", "Menu", "Pane", "Export Bookmarks"]);
}

#[test]
fn a_fmt_given_another_number_of_values_is_found() {
    let (file, _) = File::new(
        "src/demo.rs",
        "fn f() {\n\
             fmt(\"{} of {}\", &[&a, &f(b, c)]);\n\
             fmt(\"{} of {}\", &[&a]);\n\
         }\n",
    );
    let scan = Scan::of(&[file]);
    let found: Vec<_> = scan
        .miscounts
        .iter()
        .map(|m| (m.at.as_str(), m.places, m.given))
        .collect();
    assert_eq!(found, [("src/demo.rs:3", 2, 1)]);
}

#[test]
fn a_menu_label_is_looked_up_without_its_shortcut() {
    let (file, _) = File::new("src/demo.rs", r#"fn f() { Cmd(ID, "&Open\tCtrl+O"); }"#);
    let scan = Scan::of(&[file]);
    assert_eq!(scan.shown, [("&Open".into(), "src/demo.rs".into(), 1)]);
    assert!(scan.menu_labels.contains("&Open\tCtrl+O"));
}

#[test]
fn the_scan_follows_a_function_another_file_imports() {
    let (options, _) = File::new(
        "src/options.rs",
        r#"
        pub fn fill_combo<T: Copy>(page: HWND, id: u16, items: &[(T, &str)], current: T) {
            for (_, label) in items {
                combo::add(list, crate::text::tr(label));
            }
        }
        fn hidden(text: &str) {
            tr(text);
        }
        "#,
    );
    let (page, _) = File::new(
        "src/window/opts/search.rs",
        r#"
        use crate::options::{Rows, fill_combo, hidden};
        const LABELS: [(Act, &str); 2] = [(Act::Top, "Select the top result"), (Act::No, "Do nothing")];
        fn fill(page: HWND) {
            fill_combo(page, ENTER, &LABELS, Act::Top);
            hidden("not a sink here");
        }
        "#,
    );
    let (other, _) = File::new(
        "src/other.rs",
        r#"
        fn fill(page: HWND) {
            fill_combo(page, ENTER, &[(1, "not this one")], 1);
        }
        "#,
    );
    let keys: Vec<String> = Scan::of(&[options, page, other])
        .shown
        .into_iter()
        .map(|(key, ..)| key)
        .collect();
    assert_eq!(keys, ["Do nothing", "Select the top result"]);
}

#[test]
fn the_scan_follows_a_closure_that_is_mut_or_move() {
    let keys = keys_in(
        r#"
        fn parse(args: &[String]) -> Result<(), String> {
            let mut value = |needs: &str| -> Result<String, String> {
                args.get(i).cloned().ok_or_else(|| fmt(needs, &[&arg]))
            };
            let say = move |what: &str| tr(what);
            value("{} needs a search")?;
            say("Done");
        }
        "#,
    );
    assert_eq!(keys, ["{} needs a search", "Done"]);
}

#[test]
fn the_scan_follows_a_private_function_into_the_modules_under_it() {
    let (window, _) = File::new(
        "src/window.rs",
        r#"
        impl App {
            fn message_box(&self, text: &str, title: &str) {
                msgbox::show(self.hwnd, text, title, MB_OK);
            }
        }
        "#,
    );
    let (commands, _) = File::new(
        "src/window/commands.rs",
        r#"fn about(app: &App) { app.message_box(&text, "About goz-gui"); }"#,
    );
    let (other, _) = File::new(
        "src/other.rs",
        r#"fn f(app: &App) { app.message_box(&text, "not this one"); }"#,
    );
    let keys: Vec<String> = Scan::of(&[window, commands, other])
        .shown
        .into_iter()
        .map(|(key, ..)| key)
        .collect();
    assert_eq!(keys, ["About goz-gui"]);
}
