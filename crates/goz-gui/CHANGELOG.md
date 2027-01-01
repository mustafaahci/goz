# Changelog

All notable changes to goz-gui are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.11.0] - 2027-01-01

### Added

- Sort by Type: click the Type column's header, press Ctrl+5, or use View → Sort By. Files are ordered by the names Windows gives them, in your language.
- A Kind column: Audio, Compressed, Document, Executable, Folder, Image or Video. Sorting by it puts all pictures together, whatever their extensions. Right-click the header to show it.
- View → Sort By also has Extension (Ctrl+4), and a bookmark and Home can sort by Extension, Type or Kind.

### Fixed

- In a long list, a selected file lost its selection and its preview again and again while files changed elsewhere on the disk, and the list slid by a row for every file added above. Both now stay in place.

## [0.10.1] - 2027-01-01

### Fixed

- Options → Indexes → FAT Volumes: applying any change on the page also set "Check all folders every" from 0 (only when needed) to 1, so every folder was read again each hour. If yours says 1 and you did not choose it, set it back to 0.
- The same page showed the settings from before Apply when its own refresh was under way, and the next Apply then put them back.
- The same page lost what was set but not applied yet when gozd did not answer once.
- Applying changes to gozd's settings and to several volumes asks for an administrator once, not once for each. When only some of them could be made, the status bar says which were not.
- Pausing an exFAT or FAT32 volume while none of its folders were being read kept later reads from starting without saying so. goz-gui now offers Pause only during a read, and the page and `goz --status` show a pause.
- Switching "Save the index" off and on again saves the index at once, not up to an hour later: a disk unplugged before that had no saved index.
- `goz --volumes only X: ""` is refused. An empty name chose the whole volume.
- A very large `fat_rescan_hours` made gozd read every folder without end.

### Changed

- On an SSD, reading every folder of an exFAT or FAT32 volume again, after a start or a rescan, takes about a quarter of the time: several folders are read at once, as in the first read. A disk that does not tell Windows it is an SSD is still read one folder at a time.

## [0.10.0] - 2027-01-01

### Added

- exFAT and FAT32 volumes, off by default: gozd reads every folder once, then follows changes as they happen, and saves the index so that a restart or a disk plugged in again answers at once. Options → Indexes → FAT Volumes, or `goz --config` and `goz --volumes`, choose which volumes (fixed, removable, single ones, or only some folders of one), rescan, pause or forget one, and set a rescan interval and low disk priority.
- Optional: files on exFAT and FAT32 disks that are not attached are found from the saved index, greyed and marked with the disk's name. The command line finds them with `--offline`.
- USB sticks and memory cards have their own switch, also off by default. They have not been tested on real hardware yet: if one does not show up or does not update, please open an issue.

## [0.9.0] - 2026-12-25

### Added

- One installer for all of goz: `goz-v0.9.0-x64.msi` installs goz-gui, the gozd service and the `goz` command for every user, and asks for an administrator. It replaces `goz-gui-v0.8.0-x64.msi`, which installed goz-gui alone.

### Changed

- The installed goz-gui is now in `C:\Program Files\goz`. When it first starts it closes and uninstalls a goz-gui that 0.8.0's installer or an older one put in the user's own folder. Settings are kept, and starting with Windows, the folder item, `goz:` links, `.efu` files and the Desktop shortcut go on working. A taskbar pin to the old goz-gui has to be made again.

## [0.8.0] - 2026-12-25

### Changed

- goz-gui now lives in [goz](https://github.com/mustafaahci/goz)'s repository and is released with it, under the same version, so 0.8.0 follows 0.2.0. The MSI upgrades an installed goz-gui in place as before.

## [0.2.0] - 2026-11-30

### Added

- Simplified Chinese (`zh-CN`) for the interface, with Options → General → Language (the system's language, English, or Chinese) applied at once: menus, dialogs, the status bar, the panes and Help → Search Syntax. Terms follow Everything 1.5's Chinese; settings values and the files goz-gui keeps stay English.

### Changed

- Every `unsafe` is now in `src/win`, a safe layer over the Win32 API, and the rest of the crate is `#![deny(unsafe_code)]`. Window, dialog and subclass procedures are Rust closures, control messages are typed, and handles, GDI objects, image lists and COM objects are owned. The rules and what the layer trusts are in [docs/WIN.md](docs/WIN.md).

### Fixed

- Another program could crash goz-gui by posting one of its internal messages with a made-up pointer: values sent between goz-gui's threads now travel as tickets the window claims by type, never as pointers.

## [0.1.0] - 2026-11-11

The first release: a native Windows front end for [goz](https://github.com/mustafaahci/goz), the instant NTFS file search engine, with the window, menus, keys and options of Everything 1.5.

### Requirements

- 64-bit Windows 10 or 11.
- gozd, goz's search service, installed and running. goz-gui works with gozd v0.6.0; [gozd v0.7.0 or newer](https://github.com/mustafaahci/goz/releases/latest) is needed for the newest features (see the last item below). goz-gui asks gozd what it supports and does without what it does not.

### Added

- A single exe in Rust on plain Win32 and the common controls: no UI framework, no web view, no runtime to install.
- Talks to gozd over its named pipe with goz's own protocol crates, after checking that the pipe belongs to the elevated service.
- Search as you type in goz's query syntax, in a virtual results list that stays fast and small with millions of matches; match case and match path, filters, sorting, search history, Advanced Search and a find bar.
- Live results: new, changed and deleted files show up without searching again.
- Tabs and multiple windows; details and thumbnail views; zoom; Name, Path, Size, Extension, Type and Date Modified columns.
- Folders, Filters, Bookmarks and Preview panes; bookmarks, run history and a taskbar jump list.
- Work on the results: open, Explorer's context menu, copy, cut and paste, delete, rename in place, Advanced Rename, Copy and Move to Folder, New Folder, Set File Time and Create Shortcut, with undo and redo.
- File lists: open, edit and create Everything file lists (`.efu`, CSV or plain text); export results as EFU, CSV or text.
- A background mode with a tray icon and global hotkeys, one instance per data folder, Everything's command-line switches and `goz:` links.
- Options on Everything's pages, including Start menu, desktop, Explorer and start-with-Windows integration for the current user, keyboard shortcuts, fonts and colours.
- Follows the system's light or dark theme and per-monitor DPI, and tells screen readers about the parts it draws itself.
- `content:` searches file contents, read by goz-gui under the user's own account.
- Settings in `%APPDATA%\goz-gui`, or beside the exe for portable use (a `goz-gui.ini` there with `app_data=0`).
- With gozd v0.7.0 or newer: live results from gozd's change notifications instead of polling; Date Created, Date Accessed, Attributes and Date Recently Changed columns and sorting by them; folder sizes; Options → Indexes; and Everything 1.5's search syntax (OR, NOT, groups, modifiers, macros), with `content:` terms anywhere in it.

[Unreleased]: https://github.com/mustafaahci/goz/compare/v0.11.0...HEAD
[0.11.0]: https://github.com/mustafaahci/goz/compare/v0.10.1...v0.11.0
[0.10.1]: https://github.com/mustafaahci/goz/compare/v0.10.0...v0.10.1
[0.10.0]: https://github.com/mustafaahci/goz/compare/v0.9.0...v0.10.0
[0.9.0]: https://github.com/mustafaahci/goz/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/mustafaahci/goz/compare/goz-gui-v0.2.0...v0.8.0
[0.2.0]: https://github.com/mustafaahci/goz/compare/goz-gui-v0.1.0...goz-gui-v0.2.0
[0.1.0]: https://github.com/mustafaahci/goz-gui/releases/tag/v0.1.0
