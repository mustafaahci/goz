# goz

[![CI](https://github.com/mustafaahci/goz/actions/workflows/ci.yml/badge.svg)](https://github.com/mustafaahci/goz/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Platform: Windows](https://img.shields.io/badge/platform-Windows-0078D6.svg)](#requirements)
[![Rust](https://img.shields.io/badge/rust-1.94%2B-orange.svg)](rust-toolchain.toml)

**goz** *(göz, pronounced /ɟøz/)* is an instant file-search engine for Windows NTFS, written in Rust: an open-source alternative to voidtools Everything.

It indexes every filename on your fixed NTFS volumes, and on exFAT and FAT32 ones if you [switch them on](docs/USAGE.md#exfat-and-fat32), keeps the index in sync as files change, and answers searches in milliseconds, from the command line, from the [desktop app](#desktop-app), or from your own programs over a named pipe.

## Features

- **Fast.** 3x to 9x faster than Everything 1.5 on the same machine and the same index ([benchmarks](docs/BENCHMARKS.md)).
- **Everything's search syntax.** Boolean operators, wildcards, `regex:`, `size:`, `dm:`, `ext:`, `content:`, folder relations such as `child:` and `ancestor:`, and more.
- **A drop-in for `es.exe`.** Accepts `es.exe`'s switches and returns its exit codes, with native `--json` output.
- **Always current.** Follows the NTFS change journal, sizes it to the volume, and picks up disks attached later.
- **Honest about its state.** Each volume reports whether it is in sync, indexing, rescanning or offline; results are flagged incomplete until every volume is indexed.

## Desktop app

**[goz-gui](crates/goz-gui/README.md)** is the desktop app for goz, with Everything 1.5's window, menus and keys: results as you type, tabs, sidebars, a preview pane and thumbnails.

<a href="crates/goz-gui/README.md">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="crates/goz-gui/docs/images/hero-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="crates/goz-gui/docs/images/hero-light.png">
    <img src="crates/goz-gui/docs/images/hero-light.png" alt="goz-gui showing search results as you type, with the Preview pane open" width="800">
  </picture>
</a>

goz's installer includes it ([Install](#install)); there is a portable `goz-gui` zip too. Its [README](crates/goz-gui/README.md) has the details.

## Requirements

- Windows 10 or 11, NTFS volumes (exFAT and FAT32 as an option)
- Administrator rights to install the service
- Rust 1.94 or newer, only to build from source

## Install

Download `goz-vX.Y.Z-x64.msi` from the [latest release](https://github.com/mustafaahci/goz/releases/latest) and open it. Windows asks for an administrator once; then the service is running, goz-gui is in the Start menu and `goz` works in a new terminal. A newer MSI upgrades an older one.

| Binary | Role |
| --- | --- |
| `gozd.exe` | The indexing service. Runs elevated, owns the index, serves queries. |
| `goz.exe` | The command-line client. Runs as you. |
| `goz-gui.exe` | The [desktop app](#desktop-app). Runs as you. |

The installer is not code-signed yet, so Windows may say "Windows protected your PC" when you open it: choose **More info → Run anyway**.

### Without the installer

`goz-vX.Y.Z-windows-x86_64.zip` in the same release has `goz.exe` and `gozd.exe`; `cargo build --release` builds them. From an elevated terminal, install gozd as an auto-start Windows service:

```
gozd install     # copy to C:\Program Files\goz, register and start
gozd status      # check its state
gozd uninstall   # stop and remove it
```

To upgrade, run `install` again from the new `gozd.exe`. To try goz without installing, run `gozd run --console` in an elevated terminal instead.

## Usage

```
goz report.pdf                          # search everywhere
goz -path C:\Users\me invoice -n 50     # within a folder, first 50 results
goz ext:pdf dm:lastmonth size:">1mb"    # by type, date and size
goz -argv "report|invoice !draft"       # OR and NOT
goz *.cs content:TODO                   # file content
goz --json kernel32.dll                 # machine-readable output
goz --status                            # index and service status
```

See the **[usage guide](docs/USAGE.md)** for every switch, the full search syntax, index options, content search and the protocol for programs. `goz --help` prints the same reference in short.

## Documentation

| Document | Contents |
| --- | --- |
| [Desktop app](crates/goz-gui/README.md) | goz-gui: features, keyboard shortcuts, installing and building it |
| [Usage guide](docs/USAGE.md) | Command line, running the service, search syntax, index options, content search, protocol |
| [Benchmarks](docs/BENCHMARKS.md) | Speed, memory and startup against Everything 1.5 and 1.4 |
| [Design](docs/DESIGN.md) | How the index is built, kept in sync and queried |
| [Security](docs/SECURITY.md) | Trust model and how to report a vulnerability |

## Security

gozd runs elevated and reads each volume's file table directly, which bypasses per-file permissions. Any local user can search the resulting index of names, sizes and dates (not file contents), the same trust model as Everything. See [SECURITY.md](docs/SECURITY.md).

## Contributing

Issues and pull requests are welcome.

## License

[MIT](LICENSE)
