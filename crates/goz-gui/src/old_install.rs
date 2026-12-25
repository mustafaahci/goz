//! Taking over from a goz-gui installed for one user only.
//!
//! Up to 0.8.0 goz-gui had an installer of its own, which put it in
//! `%LocalAppData%\Programs\goz-gui`. goz's installer puts it in
//! `Program Files\goz` with the service, for every user, and Windows
//! Installer does not upgrade from the one kind to the other: both stay
//! installed, and what the user turned on in Options > General goes on
//! starting the old one. So the installed goz-gui, as it starts, ends the
//! old one, points those things at itself and uninstalls it. None of that
//! needs an administrator, and the data folder is the same for both.
//!
//! It runs as the user, which the installer's own steps do not when an
//! administrator installs goz for someone else.

use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
use windows_sys::Win32::UI::Shell::FOLDERID_System;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

use crate::store::location;
use crate::win::reg::{self, Hive};
use crate::win::{msi, process, shell};

/// The old installer's upgrade code: every version of it had this one, and
/// goz's installer has another.
const OLD_UPGRADE_CODE: &str = "{CF932115-9EE1-4512-B348-409C45594208}";

/// Where the old installer noted its folder.
const OLD_KEY: &str = r"Software\goz-gui";
const OLD_FOLDER_VALUE: &str = "InstallFolder";

/// How long the old goz-gui gets to end. It may be asking about unsaved
/// changes or finishing a copy: then it is left alone until the next start.
const END_WAIT_MS: u32 = 10_000;

/// Replaces the user's old goz-gui with this one, if this is the installed
/// goz-gui and there is an old one. Runs before the instance is claimed:
/// the old goz-gui holds the same one, and would be handed this start.
pub fn take_over() {
    if !is_installed_copy() {
        return;
    }
    let products = msi::related_products(OLD_UPGRADE_CODE);
    if products.is_empty() {
        return;
    }
    let Some(folder) = reg::get_string(Hive::CurrentUser, OLD_KEY, Some(OLD_FOLDER_VALUE)) else {
        return;
    };
    let folder = PathBuf::from(folder);
    // Its settings are in its own folder, where this one does not look.
    if location::is_portable(&folder) {
        return;
    }
    let old = folder.join("goz-gui.exe");
    if !crate::instance::end_all_of(&old, END_WAIT_MS) {
        return;
    }
    crate::integration::repoint(&old);
    for product in &products {
        uninstall(product);
    }
}

/// Whether this exe is the one goz's installer put in `Program Files\goz`.
fn is_installed_copy() -> bool {
    let Ok(program_files) = goz_winfs::program_files_dir() else {
        return false;
    };
    std::env::current_exe()
        .is_ok_and(|exe| is_same_path(&exe, &program_files.join("goz").join("goz-gui.exe")))
}

/// Whether two paths name the same file, however each is written: Windows
/// gives a program the path it was started with, which may have short names
/// (`C:\Users\ANNABE~1`), and a shortcut's target with the long ones.
pub fn is_same_path(a: &Path, b: &Path) -> bool {
    a.as_os_str().eq_ignore_ascii_case(b)
        || match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
}

/// Starts the removal of the user's own `product` and does not wait for it:
/// one that fails is tried again at the next start.
fn uninstall(product: &str) {
    if location::dry_run_instead("uninstall", &[product.to_owned()]) {
        return;
    }
    let Some(system) = shell::known_folder(&FOLDERID_System) else {
        return;
    };
    let msiexec = PathBuf::from(std::ffi::OsString::from_wide(&system)).join("msiexec.exe");
    let line = format!("msiexec.exe /x {product} /qn /norestart");
    let _ = process::create(&msiexec, &line, SW_HIDE as u16, CREATE_NO_WINDOW, false);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_test_build_is_not_the_installed_copy() {
        assert!(!is_installed_copy());
    }

    #[test]
    fn paths_compare_without_case() {
        let a = Path::new(r"C:\Program Files\goz\goz-gui.exe");
        assert!(is_same_path(
            a,
            Path::new(r"c:\program files\GOZ\goz-gui.exe")
        ));
        assert!(!is_same_path(a, Path::new(r"C:\Program Files\goz\goz.exe")));
    }

    #[test]
    fn a_file_written_two_ways_is_the_same() {
        let exe = std::env::current_exe().unwrap();
        let folder = exe.parent().unwrap();
        let other = folder.join(".").join(exe.file_name().unwrap());
        assert_ne!(exe.as_os_str(), other.as_os_str());
        assert!(is_same_path(&exe, &other));
        assert!(!is_same_path(&exe, folder));
    }
}
