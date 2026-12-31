//! `goz_core::notify` reads what `goz_winfs::DirWatch` hands out. Neither crate
//! knows the other, so the test is here.
#![cfg(windows)]

use std::fs;
use std::time::Duration;

use goz_core::notify::{Action, parse};
use goz_winfs::{DirWatch, WatchRead};

#[test]
fn the_parser_reads_what_windows_writes() {
    let dir = std::env::temp_dir().join(format!("goz-notify-{}", std::process::id()));
    fs::create_dir_all(dir.join("sub")).unwrap();
    let mut watch = DirWatch::open(dir.to_str().unwrap(), 64 * 1024).unwrap();

    let (old, new) = (
        dir.join("sub").join("çalışma.txt"),
        dir.join("sub").join("b"),
    );
    fs::write(&old, "x").unwrap();
    fs::rename(&old, &new).unwrap();
    fs::remove_file(&new).unwrap();

    let mut got = Vec::new();
    while !got.iter().any(|(action, _)| *action == Action::Removed) {
        match watch.poll(Duration::from_secs(5)).unwrap() {
            WatchRead::Changes(bytes) => {
                let changes = parse(bytes).unwrap();
                got.extend(changes.into_iter().map(|c| (c.action, c.path)));
            }
            other => panic!("{other:?} after {got:?}"),
        }
    }
    // The folder itself and the write are reported as modified, as often as
    // Windows likes.
    got.retain(|(action, _)| *action != Action::Modified);
    let want = [
        (Action::Added, "sub\\çalışma.txt"),
        (Action::RenamedOld, "sub\\çalışma.txt"),
        (Action::RenamedNew, "sub\\b"),
        (Action::Removed, "sub\\b"),
    ];
    assert_eq!(got, want.map(|(a, p)| (a, p.as_bytes().to_vec())));

    drop(watch);
    fs::remove_dir_all(&dir).unwrap();
}
