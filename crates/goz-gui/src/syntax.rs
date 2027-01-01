//! Help > Search Syntax: what the search box accepts, in a resizable window
//! of its own whose text can be selected and copied.
//!
//! The list of search terms is goz's own help text (goz-core renders it from
//! the same tables its tests run through the parser), so it describes
//! exactly what the parser goz-gui is built with accepts: Everything 1.5's
//! syntax, which gozd 0.7 reads, and which goz-gui reads itself for an open
//! file list. goz-gui adds what its menus do to a search; a gozd that does
//! not read the new syntax yet (`client::boolean_syntax`) gets lines
//! saying what its searches of the index refuse.

use std::cell::{Cell, RefCell};

use goz_core::escompat::{HelpScreen, help};
use windows_sys::Win32::Foundation::{HWND, LRESULT};
use windows_sys::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DC_BRUSH, DEFAULT_CHARSET, FF_MODERN, FIXED_PITCH,
    FW_NORMAL, HDC, LOGFONTW, OUT_DEFAULT_PRECIS,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_CONTROL, VK_ESCAPE};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::paint::fill;
use crate::places::{self, Which};
use crate::theme::{self, Palette};
use crate::win::class::{self, Create, create_plain, id_menu};
use crate::win::gdi::{self, Paint};
use crate::win::{self, Msg, edit, subclass, sys};
use crate::window::app_icon;

const CLASS: &str = "goz-gui-syntax";
const ID_TEXT: usize = 1;

/// The text box's subclass (Esc, Ctrl+A).
static TEXT_KEYS: subclass::Key = subclass::Key::new("search syntax text box keys");

thread_local! {
    /// The window while it is open; one at a time.
    static OPEN: Cell<HWND> = const { Cell::new(core::ptr::null_mut()) };
    static FONT: RefCell<Option<gdi::Owned>> = const { RefCell::new(None) };
    static DARK: Cell<bool> = const { Cell::new(false) };
}

/// goz-gui's own rows: what to type or choose, and what it does, a line of
/// text each.
///
/// W9: goz's own table above is the new query language's (goz-gui is built
/// with goz-core's parser, which reads it all); a gozd that does not read
/// it yet (v0.6.0) gets these lines too, as its searches of the index
/// refuse what it lacks.
const OLDER_GOZD: &[(&str, &[&str])] = &[
    (
        "|  !  < >",
        &[
            "This gozd refuses OR, NOT, groups, modifiers",
            "and the newer functions in a search of its",
            "index; quote | ! < > to search for them as",
            "text, as in \"a|b\". An open file list reads",
            "them all; a newer gozd (goz 0.7) does too",
        ],
    ),
    (
        "content:",
        &[
            "With this gozd, only content terms joined",
            "to the search with spaces (AND)",
        ],
    ),
];
const IN_GOZ_GUI: &[(&str, &[&str])] = &[
    (
        "File > Open File List...",
        &[
            "Searches the list instead of the index, with",
            "the syntax above but child:, descendant:,",
            "sibling: and their kin, the counts of related",
            "entries and total-child-size: (a list has no",
            "folder tree); dc: and attrib: read the list's",
            "Date Created and Attributes",
        ],
    ),
    (
        "content:abc",
        &[
            "Read by goz-gui under your account, not by",
            "gozd; up to 3 content terms in any place of",
            "the search (in an OR, after !), Esc stops it",
        ],
    ),
    ("Search > Match Case", &["Matches case, as case: does"]),
    (
        "Search > Match Path",
        &["Matches full paths, as matchpath: does"],
    ),
    (
        "Search > Audio, ...",
        &[
            "Only files with the filter's extensions, as",
            "ext: does; Folder keeps only folders. The",
            "filter and the search text must both match",
        ],
    ),
    (
        "Ctrl+1 to 6",
        &[
            "Sort by name, path, size, extension, type",
            "or date modified; the same key again",
            "reverses the order",
        ],
    ),
    (
        "filelist:a.txt;b.txt",
        &[
            "Items of those whole names, or full paths",
            "with a \\ (* and ? too). In an open file",
            "list; from gozd's index with a gozd that",
            "reads OR",
        ],
    ),
    (
        "filelist0:",
        &[
            "The names in file list slot 0 (to 9): File |",
            "Set File List Slot N (a key in Options >",
            "Keyboard) puts the selected results there",
        ],
    ),
    (
        "Ctrl+click filelist0:",
        &[
            "Edits the slot; also F2 with the caret in",
            "it, or the right-click menu's Edit File",
            "List Slot...",
        ],
    ),
    (
        "parent-filelist0:",
        &[
            "Items in a folder of slot 0 (by full path",
            "or name); ancestor-filelist0: anywhere",
            "under one",
        ],
    ),
    (
        "child-filelist0:",
        &[
            "Folders holding an item of slot 0;",
            "descendant-filelist0: folders above one;",
            "sibling-filelist0: items beside one",
        ],
    ),
    (
        "size-filelist0:",
        &[
            "Files of a slot item's size; name- and",
            "stem-filelist0: of a slot item's name or",
            "stem",
        ],
    ),
    (
        "exists-in-filelist0:$stem:.srt",
        &[
            "Items whose name, made so, is in slot 0",
            "($name:, $stem:, $extension:, $path:,",
            "$full-path:, $parent-name:); in an open",
            "file list",
        ],
    ),
    ("save-filelist0:", &["Puts the search's results in slot 0"]),
    (
        "a save-filelist1: new-search: b",
        &[
            "Runs a, puts its results in slot 1, then",
            "runs b as a new search (b may read",
            "filelist1:); not updated live (F5 is)",
        ],
    ),
    (
        "include-file-list:\"C:\\l.efu\"",
        &[
            "Items a list on the disk names (an EFU or",
            "CSV's Filename, or a name a line);",
            "Ctrl+click it to pick the file",
        ],
    ),
    (
        "open-filelist:\"C:\\l.efu\"",
        &[
            "Searches that file list instead, for this",
            "search; Ctrl+click it to pick the file",
        ],
    ),
    (
        "filelist-filename:l.efu",
        &[
            "Rows of an open file list of that name",
            "(nothing of gozd's index is in one)",
        ],
    ),
];

/// The window's text, lines ending in `\n`, as gozd's syntax is now.
pub fn text() -> String {
    let boolean = crate::client::boolean_syntax();
    if crate::text::is_zh() {
        zh_text(boolean)
    } else {
        text_for(boolean)
    }
}

/// The window's text; `boolean`: gozd reads OR, NOT and groups.
pub fn text_for(boolean: bool) -> String {
    let full = help(HelpScreen::Full);
    let terms = section(&full, "Search text").unwrap_or(&full);
    let column = text_column(terms);
    let mut out = String::from(
        "Search syntax\n\
         \n\
         goz-gui searches as you type. Separate words with spaces to find\n\
         names that contain all of them, in any order.\n\
         \n",
    );
    out.push_str(terms);
    let mut tables = Vec::new();
    if !boolean {
        tables.push(("This gozd", OLDER_GOZD));
    }
    tables.push(("In goz-gui", IN_GOZ_GUI));
    for (title, rows) in tables {
        out.push('\n');
        out.push_str(title);
        out.push('\n');
        for (usage, lines) in rows {
            // A usage wider than its column has a line of its own.
            let own_line = usage.chars().count() + 1 > column.saturating_sub(2);
            if own_line {
                out.push_str(&format!("  {usage}\n"));
            }
            for (i, line) in lines.iter().enumerate() {
                let usage = if i == 0 && !own_line { *usage } else { "" };
                out.push_str(&format!("  {usage:<width$}{line}\n", width = column - 2));
            }
        }
    }
    out
}

/// The lines of `help` from the line `title` to the next blank line.
fn section<'a>(help: &'a str, title: &str) -> Option<&'a str> {
    let start = help.find(&format!("\n{title}\n"))? + 1;
    let rest = &help[start..];
    let end = rest.find("\n\n").map_or(rest.len(), |i| i + 1);
    Some(&rest[..end])
}

/// Where the text of goz's table starts, so goz-gui's rows line up with it.
fn text_column(table: &str) -> usize {
    let column = table.lines().nth(1).and_then(|row| {
        let usage = row.len() - row.trim_start().len();
        let gap = usage + row[usage..].find("  ")?;
        Some(gap + row[gap..].len() - row[gap..].trim_start().len())
    });
    column.unwrap_or(26).max(24)
}

const ZH_HEAD: &str = "搜索语法\n\
     \n\
     goz-gui 会在你输入时搜索。用空格分隔词语，以查找名称中包含\n\
     所有这些词（顺序不限）的项目。\n\
     \n";

/// goz's search text table in Chinese: the usage stays as it is typed.
const ZH_SEARCH_TEXT: &[(&str, &str)] = &[
    ("report", "名称中包含 report"),
    ("report pdf", "名称同时包含这两个词，顺序不限：AND"),
    (
        "report|pdf",
        "名称包含其中任一单词：OR，其优先级高于 AND，因此 a b|c 表示 a and (b or c)",
    ),
    (
        "!draft",
        "名称不含 draft：NOT，仅在词项开头生效（wow!.txt 是一个名称）",
    ),
    ("<a b>|c", "分组：a 和 b，或 c；!<a|b> 表示两者都不是"),
    ("and:, or:, not:", "以单词形式表示的运算符，如 a or: b"),
    (
        "\"report pdf\"",
        "名称包含该精确短语；引号内的 | ! < > 作为文本",
    ),
    (
        "*.cs",
        "匹配通配符的完整名称：* 匹配任意长度的字符，? 匹配一个字符",
    ),
    (
        r"src\*.rs",
        r"带 \ 时，通配符匹配完整路径的结尾，* 和 ? 不跨文件夹：名为 src 的文件夹中直接包含的 .rs 文件",
    ),
    (
        r"src\**\*.rs",
        r"** 可跨文件夹：src 下任意文件夹中的 .rs 文件",
    ),
    (r"docs\api", r"包含 docs\api 的完整路径"),
    (r"C:\repo\", "该文件夹下的所有内容"),
    (r"\", "仅文件夹"),
    ("d:", "D: 驱动器上的所有内容"),
    (
        "ext:cs;txt",
        "扩展名为 cs 或 txt 的文件；任何函数都接受以 ; 分隔的列表",
    ),
    (
        "size:>1mb",
        "大于 1 MB；也可用 size:<=4kb、size:1kb..2mb、size:empty 或 size:huge；size:1kb 表示 1024 到 2047 字节",
    ),
    (
        "dm:today",
        "今天修改；也可用 dm:lastweek（最近 7 天）、dm:prevweek、dm:2024-05、dm:<30days（较新）、dm:2024-01-01..2024-03-31 或 dm:unknown",
    ),
    (
        "dc:2020, da:today, rc:today",
        "创建、访问或最近更改的时间，读取方式与 dm: 相同；除非 goz --config 对其建立索引，否则从磁盘读取；rc: 需要 index_recent_changes，与 Everything 相同",
    ),
    (
        "attrib:rh, attrib:0x200",
        "具有所列出全部属性的条目：A C D E H I L M N O P R S T U V X，或一个数字；除非已索引，否则从磁盘读取；es 的 /ah 和 /a-h 会添加 attrib:H 和 !attrib:H",
    ),
    ("len:>40", "名称长度超过 40 个字符"),
    (
        r"parent:C:\src",
        r"直接位于 C:\src 中的条目；ancestor:C:\src 是其下的所有内容",
    ),
    (
        "depth:2, empty:",
        r"上方有 2 个文件夹的条目，如 C:\a\b（parent-count:）；不包含任何内容的文件夹；也可用 child-count:、child-file-count:、child-folder-count:",
    ),
    (
        "child:*.mp3",
        "包含如此命名条目的文件夹（child-file:、child-folder:）；descendant: 任意深度；sibling: 同一文件夹中的另一个条目；ancestor-name: 上方的文件夹；parent-child:、parent-sibling:、ancestor-child:、ancestor-sibling: 分别表示该文件夹、其上级文件夹、更上级文件夹、再上级文件夹中的条目",
    ),
    (
        "descendant-count:>99, sibling-count:0",
        "其下具有该数量条目的文件夹；所在文件夹中具有该数量其他条目的条目；也可用 descendant-file-count:、sibling-folder-count: 等",
    ),
    (
        "child-file-size:>1gb, childdm:today",
        "包含该大小文件的文件夹，或包含该时间修改条目的文件夹（childfiledm:、childfolderdm:）；total-child-size: 会对文件求和",
    ),
    ("path:TEXT", "包含 TEXT 的完整路径；nopath: 仅测试名称"),
    (
        "name:, stem:, location:",
        "名称、不含扩展名的名称，或其所在文件夹路径中的文本；也可用 full-path:、parent-name:、extension:",
    ),
    (
        "file:, folder:, dir:",
        "仅文件或仅文件夹；file:TEXT 还要求名称中包含 TEXT",
    ),
    (
        "audio:, doc:, exe:",
        "Everything 按扩展名进行的筛选，image:、video: 和 zip: 同理",
    ),
    (
        "case:TEXT",
        "对此词项匹配大小写；单独的 case: 作用于整个搜索",
    ),
    (
        "diacritics:TEXT",
        "对此词项匹配变音符号：diacritics:cafe 找不到带变音符号的名称，而单独的 cafe 可以找到",
    ),
    (
        "regex:TEXT",
        r"TEXT 是正则表达式，直到下一个空格；| 和 ; 属于它自身；使用 path: 或包含 \\ 时作用于完整路径；regex*: 接受搜索的其余部分",
    ),
    (
        "ww:TEXT",
        "将 TEXT 作为完整单词；prefix: 和 suffix: 作用于单词的开头或结尾",
    ),
    (
        "startwith:, endwith:",
        "名称以该文本开头或结尾；whole: 表示完整名称",
    ),
    ("nopunc:, nows:", "跳过名称中的标点或空白"),
    ("matchpath:", "将所有搜索文本与完整路径匹配，如同 -p"),
    (
        "content:TEXT",
        "内容包含 TEXT 的文件，由 goz 在你的账户下读取，方式与 Everything 相同：纯文本按其字节顺序标记读取为 UTF-16、UTF-8 或 ANSI；其他文件按字节读取。修饰符会生效；* ? ; 作为文本。utf8content:、utf16content:、utf16becontent:、ansicontent: 读取指定编码。每个候选文件都会被读取，因此请添加其他词项。一次搜索最多 3 个；进度显示在 stderr；Ctrl+C 停止",
    ),
];

const ZH_OLDER_GOZD: &[(&str, &str)] = &[
    (
        "|  !  < >",
        "此 gozd 在搜索其索引时会拒绝 OR、NOT、分组、修饰符和较新的函数；要按文本搜索这些符号，请给 | ! < > 加引号，如 \"a|b\"。打开的文件列表可以全部读取；较新的 gozd（goz 0.7）也可以",
    ),
    (
        "content:",
        "使用此 gozd 时，只能以空格（AND）连接到搜索的内容词项",
    ),
];

const ZH_IN_GOZ_GUI: &[(&str, &str)] = &[
    (
        "文件 > 打开文件列表...",
        "改为搜索文件列表而不是索引，可使用上面的语法，但 child:、descendant:、sibling: 及其同类、相关条目的计数和 total-child-size: 除外（文件列表没有文件夹树）；dc: 和 attrib: 读取列表的创建日期和属性",
    ),
    (
        "content:abc",
        "由 goz-gui 在你的账户下读取，而不是 gozd；搜索中任意位置最多 3 个内容词项（OR 中、! 之后也可以），按 Esc 停止",
    ),
    ("搜索 > 匹配大小写", "匹配大小写，如同 case:"),
    ("搜索 > 匹配路径", "匹配完整路径，如同 matchpath:"),
    (
        "搜索 > 音频等",
        "仅显示具有该筛选器扩展名的文件，如同 ext:；“文件夹”仅保留文件夹。筛选器和搜索文本必须同时匹配",
    ),
    (
        "Ctrl+1 to 6",
        "按名称、路径、大小、扩展名、类型或修改日期排序；再次按同一键会反转顺序",
    ),
    (
        "filelist:a.txt;b.txt",
        "这些完整名称或完整路径的条目（带 \\ 时也可用 * 和 ?）。在打开的文件列表中可用；从 gozd 的索引中使用需要 gozd 支持 OR",
    ),
    (
        "filelist0:",
        "文件列表槽 0（到 9）中的名称：文件 | 设置文件列表槽 N（Options > Keyboard 中的按键）会将选中的结果放入其中",
    ),
    (
        "Ctrl+click filelist0:",
        "编辑该槽；也可将光标置于其中按 F2，或使用右键菜单的“编辑文件列表槽...”",
    ),
    (
        "parent-filelist0:",
        "槽 0 中某个文件夹内的条目（按完整路径或名称）；ancestor-filelist0: 表示其下任意位置",
    ),
    (
        "child-filelist0:",
        "包含槽 0 中某个条目的文件夹；descendant-filelist0: 表示其上方的文件夹；sibling-filelist0: 表示其旁边的条目",
    ),
    (
        "size-filelist0:",
        "与槽中条目大小相同的文件；name- 和 stem-filelist0: 表示与槽中条目名称或词干相同的文件",
    ),
    (
        "exists-in-filelist0:$stem:.srt",
        "名称经此构造后位于槽 0 中的条目（$name:、$stem:、$extension:、$path:、$full-path:、$parent-name:）；在打开的文件列表中可用",
    ),
    ("save-filelist0:", "将搜索的结果放入槽 0"),
    (
        "a save-filelist1: new-search: b",
        "先运行 a，将其结果放入槽 1，然后将 b 作为新搜索运行（b 可以读取 filelist1:）；不会实时更新（F5 会）",
    ),
    (
        "include-file-list:\"C:\\l.efu\"",
        "磁盘上某个列表（EFU 或 CSV 的 Filename，或一行中的名称）所命名的条目；按住 Ctrl 单击可选择文件",
    ),
    (
        "open-filelist:\"C:\\l.efu\"",
        "改为搜索该文件列表，仅用于本次搜索；按住 Ctrl 单击可选择文件",
    ),
    (
        "filelist-filename:l.efu",
        "具有该名称的打开文件列表中的行（其中不含 gozd 索引的任何内容）",
    ),
];

/// The display column where the Chinese help's text starts.
const ZH_COLUMN: usize = 26;

/// The Chinese help: a display column of `column`, goz's rows at the left.
fn zh_text(boolean: bool) -> String {
    let mut out = String::from(ZH_HEAD);
    for (usage, text) in ZH_SEARCH_TEXT {
        push_row(&mut out, usage, text, ZH_COLUMN);
    }
    let mut tables: Vec<(&str, &[(&str, &str)])> = Vec::new();
    if !boolean {
        tables.push(("此 gozd", ZH_OLDER_GOZD));
    }
    tables.push(("在 goz-gui 中", ZH_IN_GOZ_GUI));
    for (title, rows) in tables {
        out.push('\n');
        out.push_str(title);
        out.push('\n');
        for (usage, text) in rows {
            push_row(&mut out, usage, text, ZH_COLUMN);
        }
    }
    out
}

/// One table row: `usage` in the left column when it fits, its text
/// wrapped at the right of it; a wide usage has a line of its own.
fn push_row(out: &mut String, usage: &str, text: &str, column: usize) {
    let own_line = columns(usage) + 1 > column - 2;
    if own_line {
        out.push_str("  ");
        out.push_str(usage);
        out.push('\n');
    }
    for (i, line) in wrap_text(text, 78 - column).iter().enumerate() {
        out.push_str("  ");
        if i == 0 && !own_line {
            out.push_str(usage);
            for _ in columns(usage)..column - 2 {
                out.push(' ');
            }
        } else {
            for _ in 0..column - 2 {
                out.push(' ');
            }
        }
        out.push_str(line);
        out.push('\n');
    }
}

/// How many columns `text` takes in the help's monospaced font: a wide
/// (CJK) character takes two.
fn columns(text: &str) -> usize {
    text.chars().map(char_columns).sum()
}

/// How many columns `c` takes: two for a wide (CJK) character, else one.
fn char_columns(c: char) -> usize {
    match c as u32 {
        0x1100..=0x115f
        | 0x2e80..=0xa4cf
        | 0xac00..=0xd7a3
        | 0xf900..=0xfaff
        | 0xfe30..=0xfe4f
        | 0xff00..=0xff60
        | 0xffe0..=0xffe6
        | 0x1f300..=0x1f64f
        | 0x1f900..=0x1f9ff
        | 0x20000..=0x3fffd => 2,
        _ => 1,
    }
}

/// Punctuation that opens: a line does not end with it.
const OPENING: &str = "（「『“‘《〈【〔［｛";

/// Punctuation that closes: a line does not start with it.
const CLOSING: &str = "）」』”’》〉】〕］｝，。；：！？、％";

/// Whether a line may break between `before` and `after`, which `space`
/// says one or more spaces separate. A line breaks at a space or next to a
/// wide character, never inside a run of ASCII (a term such as
/// `dm:2024-01-01..2024-03-31` or a path), before closing punctuation or
/// after opening punctuation.
fn may_break(before: char, after: char, space: bool) -> bool {
    if OPENING.contains(before) || CLOSING.contains(after) {
        return false;
    }
    space || char_columns(before) == 2 || char_columns(after) == 2
}

/// `text` cut where a line may break: each piece with the number of spaces
/// before it, which a line that starts with the piece leaves out.
fn pieces(text: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut gap = 0;
    let mut spaces = 0;
    let mut prev = None;
    for (i, c) in text.char_indices() {
        if c == ' ' {
            spaces += 1;
            continue;
        }
        match prev {
            Some(p) if may_break(p, c, spaces > 0) => {
                out.push((gap, &text[start..i - spaces]));
                (start, gap) = (i, spaces);
            }
            Some(_) => {}
            None => (start, gap) = (i, spaces),
        }
        spaces = 0;
        prev = Some(c);
    }
    if prev.is_some() {
        out.push((gap, &text[start..text.len() - spaces]));
    }
    out
}

/// `text` broken to at most `width` columns where a line may break (see
/// `may_break`); only a piece wider than a whole line is broken where the
/// line ends.
fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut used = 0;
    for (gap, piece) in pieces(text) {
        if used > 0 && used + gap + columns(piece) > width {
            lines.push(core::mem::take(&mut line));
            used = 0;
        }
        if used > 0 {
            for _ in 0..gap {
                line.push(' ');
            }
            used += gap;
        }
        for c in piece.chars() {
            let w = char_columns(c);
            if used > 0 && used + w > width {
                lines.push(core::mem::take(&mut line));
                used = 0;
            }
            line.push(c);
            used += w;
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// Shows the window, or brings it forward when it is open.
pub fn show(owner: HWND, dark: bool) {
    let open = OPEN.get();
    if !open.is_null() {
        win::show(open, SW_RESTORE);
        win::set_foreground(open);
        return;
    }
    DARK.set(dark);
    // The class stays registered once the window closes, and its icons
    // with it; loading new ones for a registration that would fail leaks
    // them, two icons per opening.
    if !win::class::is_registered(CLASS) {
        let icons = [
            app_icon(sys::metric(SM_CXICON)),
            app_icon(sys::metric(SM_CXSMICON)),
        ];
        let handle = |i: &Option<win::icon::Icon>| {
            i.as_ref()
                .map_or(core::ptr::null_mut(), win::icon::Icon::handle)
        };
        let c = class::Class {
            cursor: sys::system_cursor(IDC_ARROW),
            icon: handle(&icons[0]),
            icon_small: handle(&icons[1]),
            ..class::Class::new(CLASS)
        };
        if !c.register() {
            // Given to no class: destroyed as they drop.
            return;
        }
        // Kept by the class for the process.
        for icon in icons.into_iter().flatten() {
            icon.leak();
        }
    }
    // Centred on the main window, at its scale; then where it was last
    // (`places`).
    let dpi = crate::custom::window_dpi(owner) as i32;
    let (w, h) = (720 * dpi / 96, 600 * dpi / 96);
    let rc = win::window_rect(owner);
    let x = rc.left + (rc.right - rc.left - w) / 2;
    let y = rc.top + (rc.bottom - rc.top - h) / 2;
    let hwnd = class::create(
        &Create {
            ex_style: 0,
            class: CLASS,
            title: crate::text::tr("Search Syntax - goz"),
            style: WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            rect: (x, y, w, h),
            parent: owner,
            menu: core::ptr::null_mut(),
        },
        wndproc,
    );
    if hwnd.is_null() {
        return;
    }
    let style = WS_CHILD
        | WS_VISIBLE
        | WS_VSCROLL
        | WS_HSCROLL
        | (ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL | ES_AUTOHSCROLL | ES_NOHIDESEL) as u32;
    let text_box = create_plain(&Create {
        ex_style: 0,
        class: "EDIT",
        title: "",
        style,
        rect: (0, 0, 0, 0),
        parent: hwnd,
        menu: id_menu(ID_TEXT),
    });
    subclass::set(text_box, &TEXT_KEYS, text_proc);
    OPEN.set(hwnd);
    apply_fonts(hwnd);
    win::set_text(text_box, &text().replace('\n', "\r\n"));
    edit::set_sel(text_box, 0, 0);
    apply_theme(dark);
    places::restore(
        hwnd,
        Which::SearchSyntax,
        core::ptr::null_mut(),
        (w / 3, h / 4),
    );
    layout(hwnd);
    // Shown already when it opens maximized.
    if !win::is_visible(hwnd) {
        win::show(hwnd, SW_SHOWNORMAL);
    }
    win::set_focus(text_box);
}

/// Shows the text as gozd's syntax is now, if the window is open.
pub fn refresh() {
    let hwnd = OPEN.get();
    if hwnd.is_null() {
        return;
    }
    win::set_text(text_box(hwnd), &text().replace('\n', "\r\n"));
}

/// Keeps where the window is, if it is open (the settings are about to be
/// written).
pub fn keep_place() {
    let hwnd = OPEN.get();
    if !hwnd.is_null() {
        places::keep(hwnd, Which::SearchSyntax, core::ptr::null_mut());
    }
}

/// Follows the main window's theme while the window is open.
pub fn apply_theme(dark: bool) {
    let hwnd = OPEN.get();
    if hwnd.is_null() {
        return;
    }
    DARK.set(dark);
    let edit = text_box(hwnd);
    theme::set_titlebar(hwnd, dark);
    theme::allow(edit, dark);
    theme::set_class(
        edit,
        Some(if dark {
            "DarkMode_Explorer"
        } else {
            "Explorer"
        }),
    );
    win::invalidate(hwnd, None, true);
    win::invalidate(edit, None, true);
}

fn text_box(hwnd: HWND) -> HWND {
    win::dlg::item(hwnd, ID_TEXT as u16)
}

/// The interface's language changed: the window, while it is open, says the
/// new language's text.
pub fn relanguage() {
    let hwnd = OPEN.get();
    if hwnd.is_null() {
        return;
    }
    let box_ = text_box(hwnd);
    if box_.is_null() {
        return;
    }
    win::set_text(hwnd, crate::text::tr("Search Syntax - goz"));
    win::set_text(box_, &text().replace('\n', "\r\n"));
    // The face follows the language (a monospaced Chinese face).
    apply_fonts(hwnd);
    edit::set_sel(box_, 0, 0);
    win::invalidate(hwnd, None, true);
}

fn scale(hwnd: HWND, v: i32) -> i32 {
    v * crate::custom::window_dpi(hwnd) as i32 / 96
}

/// A monospaced font at the window's DPI, so goz's two columns line up.
fn apply_fonts(hwnd: HWND) {
    let text = text_box(hwnd);
    let mut lf = LOGFONTW {
        lfHeight: -scale(hwnd, 13),
        lfWeight: FW_NORMAL as i32,
        lfCharSet: DEFAULT_CHARSET,
        lfOutPrecision: OUT_DEFAULT_PRECIS,
        lfClipPrecision: CLIP_DEFAULT_PRECIS,
        lfQuality: CLEARTYPE_QUALITY,
        lfPitchAndFamily: FIXED_PITCH | FF_MODERN,
        ..Default::default()
    };
    let face = if crate::text::is_zh() {
        "NSimSun"
    } else {
        "Consolas"
    };
    for (to, from) in lf.lfFaceName.iter_mut().zip(face.encode_utf16()) {
        *to = from;
    }
    // A font owned here; the old one is deleted (as it drops) once the
    // text box has the new one.
    let font = gdi::create_font(&lf);
    win::set_font(
        text,
        font.as_ref().map_or(core::ptr::null_mut(), gdi::Owned::get),
        true,
    );
    let margin = scale(hwnd, 6) as u16;
    edit::set_margins(text, EC_LEFTMARGIN | EC_RIGHTMARGIN, margin, margin);
    let old = FONT.replace(font);
    drop(old);
}

fn layout(hwnd: HWND) {
    let rc = win::client_rect(hwnd);
    let inset = scale(hwnd, 6);
    win::move_window(
        text_box(hwnd),
        inset,
        inset,
        (rc.right - 2 * inset).max(0),
        (rc.bottom - 2 * inset).max(0),
        true,
    );
}

fn wndproc(m: &Msg) -> LRESULT {
    let hwnd = m.hwnd;
    match m.id {
        WM_SIZE => {
            layout(hwnd);
            0
        }
        WM_PAINT => {
            let p = Paint::begin(hwnd);
            fill(p.hdc(), &p.area(), Palette::new(DARK.get()).bg);
            0
        }
        WM_ERASEBKGND => 1,
        // A read-only text box asks for the static colours.
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT => {
            let pal = Palette::new(DARK.get());
            let hdc = m.w as HDC;
            gdi::set_text_color(hdc, pal.fg);
            gdi::set_bk_color(hdc, pal.bg);
            gdi::set_dc_brush_color(hdc, pal.bg);
            gdi::stock_object(DC_BRUSH) as LRESULT
        }
        WM_SETFOCUS => {
            win::set_focus(text_box(hwnd));
            0
        }
        WM_DPICHANGED => {
            if let Some(rc) = m.dpi_rect() {
                win::set_pos(
                    hwnd,
                    core::ptr::null_mut(),
                    (rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top),
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            apply_fonts(hwnd);
            layout(hwnd);
            0
        }
        WM_DESTROY => {
            places::keep(hwnd, Which::SearchSyntax, core::ptr::null_mut());
            OPEN.set(core::ptr::null_mut());
            // Deleted as it drops, the text box gone with the window.
            let font = FONT.take();
            drop(font);
            0
        }
        _ => m.def(),
    }
}

/// The text box's subclass: Esc closes the window, and Ctrl+A selects all
/// the text, which a multi-line text box does not do by itself.
fn text_proc(m: &Msg) -> LRESULT {
    match m.id {
        WM_KEYDOWN if m.w == usize::from(VK_ESCAPE) => {
            win::post_close(win::parent(m.hwnd));
            return 0;
        }
        WM_KEYDOWN if m.w == usize::from(b'A') && sys::key_down(VK_CONTROL) => {
            edit::select_all(m.hwnd);
            return 0;
        }
        // Esc and Ctrl+A as characters, handled above.
        WM_CHAR if m.w == 0x1b || m.w == 0x01 => return 0,
        _ => {}
    }
    m.def()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_terms_are_gozs() {
        let full = help(HelpScreen::Full);
        let terms = section(&full, "Search text").expect("goz's help has the section");
        assert!(terms.starts_with("Search text\n"));
        assert!(terms.ends_with('\n') && !terms.ends_with("\n\n"));
        for term in [
            "ext:cs;txt",
            "size:>1mb",
            "dm:today",
            "folder:",
            "matchpath:",
        ] {
            assert!(terms.contains(term), "{term}");
        }
        for boolean in [false, true] {
            let text = text_for(boolean);
            assert!(text.contains(terms));
            // goz's help wraps at 79 columns; goz-gui's own lines do too.
            assert!(
                text.lines().all(|l| l.chars().count() <= 79),
                "{boolean}: {text}"
            );
        }
    }

    #[test]
    fn the_new_syntax_is_listed_and_an_older_gozd_says_what_it_lacks() {
        // goz's own table is the new query language's, whatever the gozd.
        for boolean in [false, true] {
            let text = text_for(boolean);
            for usage in ["report|pdf", "!draft", "<a b>|c", "ww:TEXT", "len:>40"] {
                assert!(text.contains(usage), "{boolean}: {usage}");
            }
            assert!(text.contains("File > Open File List..."));
        }
        let old = text_for(false);
        assert!(old.contains("This gozd refuses OR, NOT, groups"));
        let new = text_for(true);
        assert!(!new.contains("This gozd"));
    }

    #[test]
    fn the_chinese_help_fits_and_lists_the_syntax() {
        for boolean in [false, true] {
            let text = zh_text(boolean);
            for usage in ["report|pdf", "!draft", "<a b>|c", "ww:TEXT", "len:>40"] {
                assert!(text.contains(usage), "{boolean}: {usage}");
            }
            assert!(text.contains("文件 > 打开文件列表..."));
            assert!(
                text.lines().all(|l| columns(l) <= 78),
                "{boolean}: a line is too wide"
            );
        }
        assert!(zh_text(false).contains("此 gozd"));
        assert!(!zh_text(true).contains("此 gozd"));
    }

    #[test]
    fn the_quoted_example_is_searchable() {
        // goz-core's parser, goz-gui's for open file lists, reads both; in
        // quotes the | is text.
        assert!(goz_core::query::parse_query("\"a|b\"").is_ok());
        assert!(goz_core::query::parse_query("a|b").is_ok());
    }

    /// The runs of ASCII in `text` that are not spaces: terms, paths and
    /// numbers.
    fn ascii_tokens(text: &str) -> Vec<&str> {
        text.split(|c: char| c == ' ' || !c.is_ascii())
            .filter(|t| !t.is_empty())
            .collect()
    }

    #[test]
    fn the_chinese_help_breaks_no_term_across_lines() {
        let width = 78 - ZH_COLUMN;
        let tables = [ZH_SEARCH_TEXT, ZH_OLDER_GOZD, ZH_IN_GOZ_GUI];
        for (_, text) in tables.into_iter().flatten() {
            let lines = wrap_text(text, width);
            for token in ascii_tokens(text) {
                assert!(
                    lines.iter().any(|l| l.contains(token)),
                    "{token:?} is split: {lines:#?}"
                );
            }
            // Only the spaces where a line breaks are left out.
            assert_eq!(lines.concat().replace(' ', ""), text.replace(' ', ""));
            for line in &lines {
                assert!(columns(line) <= width, "too wide: {line}");
                assert!(!line.starts_with(' ') && !line.ends_with(' '), "{line:?}");
                let first = line.chars().next().expect("a line has text");
                let last = line.chars().last().expect("a line has text");
                assert!(!CLOSING.contains(first), "starts with {first}: {line}");
                assert!(!OPENING.contains(last), "ends with {last}: {line}");
            }
        }
        let text = zh_text(false);
        for term in ["dm:2024-01-01..2024-03-31", "ancestor-filelist0:"] {
            assert!(text.lines().any(|l| l.contains(term)), "{term}");
        }
    }

    #[test]
    fn a_chinese_line_breaks_between_characters_but_keeps_punctuation() {
        // Closing punctuation goes down with the character before it.
        assert_eq!(wrap_text("一二三四。五", 8), ["一二三", "四。五"]);
        // Opening punctuation goes down with the character after it.
        assert_eq!(wrap_text("一二三（四）", 8), ["一二三", "（四）"]);
        // A term that fits on a line goes down whole.
        assert_eq!(
            wrap_text("一二 dm:2024-01-01..2024-03-31", 28),
            ["一二", "dm:2024-01-01..2024-03-31"]
        );
        assert_eq!(wrap_text("见 C:\\a（b）", 8), ["见 C:\\a", "（b）"]);
    }

    #[test]
    fn only_a_term_wider_than_a_line_is_broken_inside() {
        assert_eq!(wrap_text("见 abcdefghij", 6), ["见", "abcdef", "ghij"]);
        assert_eq!(wrap_text("", 6), [""]);
    }
}
