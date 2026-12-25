# Building goz-gui

Back to the [README](../README.md). Testing and the test hooks are in [TESTING.md](TESTING.md).

## Requirements

- Windows 10 or 11, 64-bit.
- Rust 1.94 or newer with the MSVC toolchain (`x86_64-pc-windows-msvc`) and the Visual Studio Build Tools' C++ linker. [`rust-toolchain.toml`](../../../rust-toolchain.toml) selects the stable channel with rustfmt and clippy.
- A clone of the whole [goz](https://github.com/mustafaahci/goz) repository. goz-gui is a crate of its workspace and builds on two others, `goz-core` and `goz-winfs`, so it speaks exactly the protocol gozd speaks and reads searches with goz's own parser.

No resource compiler is needed: [`build.rs`](../build.rs) embeds the manifest (common controls v6, per-monitor DPI v2, UTF-8), the icon from `assets/goz.ico` and the version information through the linker. [`.cargo/config.toml`](../../../.cargo/config.toml) links the C runtime statically, so `goz-gui.exe` runs without `vcruntime140.dll`.

## Build

From the root of the repository:

```
cargo build --profile release-gui -p goz-gui
```

This produces `target\release-gui\goz-gui.exe`. It needs gozd running; see [goz's README](../../../README.md#install) for `gozd.exe install`. A plain `cargo build --release` builds goz and gozd only.

The `release-gui` profile uses fat LTO, one codegen unit, `panic = "abort"` and stripped symbols. It is separate from `release` because Cargo sets `panic` for a whole build and gozd must not abort. For quicker optimized builds while testing, `cargo build --profile fast-gui -p goz-gui` (thin LTO, parallel codegen) writes `target\fast-gui\goz-gui.exe`.

## The MSI installer

[`installer/goz.wxs`](../../../installer/goz.wxs) is a per-machine WiX v5 package with goz, gozd and goz-gui: it installs to `C:\Program Files\goz`, sets up the service, puts the folder on the PATH, adds a Start menu shortcut and an entry in Settings → Apps, and upgrades an older goz in place. To build it after the build above and a `cargo build --release`, install WiX 5 and its UI extension once:

```
dotnet tool install --global wix --version 5.0.2
wix extension add -g WixToolset.UI.wixext/5.0.2
```

then run [`installer/build-msi.ps1`](../../../installer/build-msi.ps1) (Windows PowerShell 5.1 or PowerShell 7):

```
./installer/build-msi.ps1 -Validate
```

It takes the version from the workspace's `Cargo.toml`, makes the license page from `LICENSE`, and writes `target\installer\goz-v<version>-x64.msi`; `-Validate` also runs Windows Installer's ICE validation.

[`installer/test-msi.ps1`](../../../installer/test-msi.ps1) installs, upgrades and uninstalls the package for real, starting from what 0.8.0 left. It is for a machine to throw away; the [Installer workflow](../../../.github/workflows/installer.yml) runs it on a GitHub runner.

goz-gui's own package, up to 0.8.0, was per user, and Windows Installer does not upgrade such a product from a per-machine package. The installed goz-gui removes it as the user when it starts: see [`src/old_install.rs`](../src/old_install.rs).

## Releases

goz-gui is released with goz, under the same version, by [`.github/workflows/release.yml`](../../../.github/workflows/release.yml) when a version tag is pushed:

1. Set the version in the workspace's [`Cargo.toml`](../../../Cargo.toml) and move the `[Unreleased]` notes in [`CHANGELOG.md`](../CHANGELOG.md) under a section for it.
2. Tag and push: `git tag v0.8.0 && git push origin v0.8.0`.

The workflow checks that the tag matches `Cargo.toml`, builds with `--locked`, and publishes one GitHub Release with `goz-vX.Y.Z-x64.msi`, goz's zip, `goz-gui-vX.Y.Z-windows-x86_64.zip` (the exe, `LICENSE`, `README.md` and `docs/`) and `SHA256SUMS.txt`. The release text is that version's section of `CHANGELOG.md` followed by GitHub's generated notes; a tag with a `-` (`v0.8.0-rc.1`) is marked as a pre-release.

Versions up to 0.2.0 were released from [mustafaahci/goz-gui](https://github.com/mustafaahci/goz-gui/releases); here their tags are `goz-gui-v0.1.0` and `goz-gui-v0.2.0`.
