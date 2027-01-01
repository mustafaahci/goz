//! The text `--status` and `--volumes` print, built from the daemon's reply.

use goz_core::proto::{DaemonStatus, FatVolume, MemPair, VolumeChoice, VolumeStatus};
use std::fmt::Write;

/// The `--status` report: a line per volume, its health notes below it, and
/// the daemon's own memory.
pub(crate) fn render(s: &DaemonStatus) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "gozd status: {} volume(s)", s.volumes.len());
    for v in &s.volumes {
        volume(&mut out, v);
    }
    if s.process_private_bytes > 0 {
        let _ = writeln!(
            out,
            "  daemon: {:.1} MB private, {:.1} MB working set",
            s.process_private_bytes as f64 / 1e6,
            s.process_working_set as f64 / 1e6,
        );
    }
    out
}

/// The `--volumes` list: a line per volume.
pub(crate) fn fat_volumes(volumes: &[FatVolume]) -> String {
    let mut out = String::new();
    if volumes.is_empty() {
        out.push_str("no exFAT or FAT32 volumes\n");
    }
    for v in volumes {
        let mount = v.mounts.first().filter(|_| v.attached);
        let mount = mount.map_or("-", String::as_str);
        let kind = if v.removable { "removable" } else { "fixed" };
        let indexed = match (v.indexed, v.attached) {
            (true, true) => "indexed",
            (true, false) => "indexed once it is attached",
            (false, _) => "not indexed",
        };
        let why = match v.choice {
            VolumeChoice::Auto => "",
            VolumeChoice::Include => " (included)",
            VolumeChoice::Exclude => " (excluded)",
        };
        let (high, low) = (v.serial >> 16, v.serial & 0xFFFF);
        let _ = writeln!(
            out,
            "{mount:<8} {:<5}  {kind:<9}  {high:04X}-{low:04X}  {indexed}{why}  {}",
            v.filesystem, v.label
        );
        for folder in &v.only {
            let _ = writeln!(out, "           only {folder}");
        }
    }
    out
}

fn volume(out: &mut String, v: &VolumeStatus) {
    let mount = v.mounts.first().cloned().unwrap_or_else(|| v.guid.clone());
    let _ = writeln!(
        out,
        "  {mount:<8} {:>12} entries  phase={}{}",
        v.entries,
        v.phase, // user-facing Display, not Debug
        if v.metadata_pending {
            "  (metadata pending)"
        } else {
            ""
        }
    );
    // The journal's size is the replay horizon: everything older than what
    // it holds costs a full rescan on restart.
    if let Some(bytes) = v.journal_max_bytes {
        let _ = writeln!(out, "           journal max {} MiB", bytes / (1024 * 1024));
    }
    if let Some(w) = &v.walk {
        let paused = if w.paused { " (paused)" } else { "" };
        let read = match (w.of_folders, w.scanned_ft) {
            (0, Some(_)) => format!(
                "every folder read in {:.1} s, then followed by change notifications{}",
                w.scan_ms as f64 / 1e3,
                if w.paused {
                    "; reading them again is paused"
                } else {
                    ""
                }
            ),
            (0, None) => "reading every folder".to_string(),
            // The first read does not know how many there are.
            (of, None) => format!(
                "reading every folder{paused}: {} read, {of} found so far",
                w.read_folders
            ),
            (of, Some(_)) => format!(
                "reading every folder again{paused}: {} of {of}; results are as it was before",
                w.read_folders
            ),
        };
        let _ = writeln!(out, "           {}: {read}", v.filesystem);
        if w.pending_folders > 0 && w.of_folders == 0 {
            let _ = writeln!(
                out,
                "           {} folder(s) waiting to be read",
                w.pending_folders
            );
        }
        if w.unread_folders > 0 {
            let _ = writeln!(
                out,
                "           {} folder(s) could not be read; trying them again",
                w.unread_folders
            );
        }
        if w.changes_lost > 0 {
            let _ = writeln!(
                out,
                "           changes lost {} time(s); every folder is read again after each",
                w.changes_lost
            );
        }
    }
    // Orphans and a parent cycle make every query walk each candidate's
    // parent chain; a healthy volume has neither, so say when it does.
    if v.has_orphans {
        let _ = writeln!(
            out,
            "           orphans: entries without a full path (a parent never arrived, or its folder was removed first) sit under lost+found; queries pay a presentability walk"
        );
    }
    if v.has_parent_cycle {
        let _ = writeln!(
            out,
            "           parent cycle: entries without a full path (a record read while folders moved, or a missed one) sit in a loop of folders until a journal record breaks it; queries pay a presentability walk"
        );
    }
    if v.names_waiting > 0 {
        let _ = writeln!(
            out,
            "           {} name(s) waiting to join the sort order",
            v.names_waiting
        );
    }
    // Drift counters, shown only when non-zero. These are the only outward
    // sign that the index and the volume have diverged, so reporting them
    // nowhere made a drifting index indistinguishable from a healthy one.
    if v.link_reconciles_dropped > 0 {
        let _ = writeln!(
            out,
            "           {} hard-link change(s) not reconciled: some names may be stale",
            v.link_reconciles_dropped
        );
    }
    if v.stale_slots > 0 || v.delete_of_unknown > 0 || v.placeholders_created > 0 {
        let _ = writeln!(
            out,
            "           drift: {} stale slot(s), {} unknown delete(s), {} placeholder(s)",
            v.stale_slots, v.delete_of_unknown, v.placeholders_created
        );
    }
    // The optional columns switched on (`goz --config`): settled, or how far
    // their background build has come, and what each holds.
    for c in &v.columns {
        let state = if c.settled {
            "indexed".to_string()
        } else if c.of > 0 && c.built > 0 {
            format!("building {}%", (c.built.min(c.of) * 100) / c.of)
        } else {
            "waiting to build; read from disk meanwhile".to_string()
        };
        let _ = writeln!(
            out,
            "           {}: {state}, {:.1} MB",
            c.column,
            c.bytes as f64 / 1e6
        );
    }
    // Index memory, component by component. `alloc` differing from `used` is
    // capacity slack held by that component.
    if let Some(m) = &v.memory {
        let mb = |p: &MemPair| format!("{:.1}/{:.1}", p.used as f64 / 1e6, p.alloc as f64 / 1e6);
        let total_used = m.entries.used
            + m.arena_raw.used
            + m.arena_folded.used
            + m.frn_map.used
            + m.name_tables.used
            + m.dir_children.used;
        let total_alloc = m.entries.alloc
            + m.arena_raw.alloc
            + m.arena_folded.alloc
            + m.frn_map.alloc
            + m.name_tables.alloc
            + m.dir_children.alloc;
        let _ = writeln!(
            out,
            "           mem MB used/alloc: total {:.1}/{:.1}  entries {}  names {}  folded {}  frn[{}] {}  ntables {}  dirs {}",
            total_used as f64 / 1e6,
            total_alloc as f64 / 1e6,
            mb(&m.entries),
            mb(&m.arena_raw),
            mb(&m.arena_folded),
            m.frn_map_kind,
            mb(&m.frn_map),
            mb(&m.name_tables),
            mb(&m.dir_children),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use goz_core::proto::WalkInfo;
    use goz_core::types::VolumePhase;

    fn healthy() -> VolumeStatus {
        VolumeStatus {
            guid: r"\\?\Volume{0}\".into(),
            mounts: vec![r"C:\".into()],
            phase: VolumePhase::Live,
            entries: 1234,
            generation: 0,
            metadata_pending: false,
            journal_max_bytes: None,
            has_orphans: false,
            has_parent_cycle: false,
            names_waiting: 0,
            placeholders_created: 0,
            delete_of_unknown: 0,
            stale_slots: 0,
            link_reconciles_dropped: 0,
            memory: None,
            columns: Vec::new(),
            filesystem: "NTFS".into(),
            walk: None,
        }
    }

    fn report(volume: VolumeStatus) -> String {
        render(&DaemonStatus {
            volumes: vec![volume],
            volumes_incomplete: false,
            process_working_set: 0,
            process_private_bytes: 0,
        })
    }

    const ORPHANS: &str = "           orphans: entries without a full path (a parent never arrived, or its folder was removed first) sit under lost+found; queries pay a presentability walk\n";
    const CYCLE: &str = "           parent cycle: entries without a full path (a record read while folders moved, or a missed one) sit in a loop of folders until a journal record breaks it; queries pay a presentability walk\n";

    #[test]
    fn fat_volumes_are_listed_a_line_each() {
        let disk = FatVolume {
            serial: 0x1A2B_003C,
            filesystem: "exFAT".into(),
            label: "Photos".into(),
            mounts: vec![r"X:\".into()],
            attached: true,
            indexed: true,
            ..FatVolume::default()
        };
        let card = FatVolume {
            removable: true,
            attached: false,
            choice: VolumeChoice::Include,
            only: vec![r"DCIM\2026".into()],
            ..disk.clone()
        };
        assert_eq!(
            fat_volumes(&[disk, card]),
            "X:\\      exFAT  fixed      1A2B-003C  indexed  Photos\n\
             -        exFAT  removable  1A2B-003C  indexed once it is attached (included)  Photos\n           \
             only DCIM\\2026\n"
        );
    }

    /// A healthy volume is one line, as it was before the report moved here.
    #[test]
    fn a_healthy_volume_is_one_line() {
        let phase = VolumePhase::Live.to_string();
        let line = format!("  {:<8} {:>12} entries  phase={phase}\n", r"C:\", 1234);
        assert_eq!(
            report(healthy()),
            format!("gozd status: 1 volume(s)\n{line}")
        );
    }

    /// A volume without a journal says how it is followed, and what waits only
    /// when something does.
    #[test]
    fn a_walked_volume_says_how_it_is_followed() {
        let walked = |walk| {
            report(VolumeStatus {
                filesystem: "exFAT".into(),
                walk: Some(walk),
                ..healthy()
            })
        };
        let mut walk = WalkInfo {
            scanned_ft: Some(1),
            scan_ms: 1_250,
            ..WalkInfo::default()
        };
        let quiet = walked(walk);
        assert!(
            quiet.ends_with(
                "exFAT: every folder read in 1.2 s, then followed by change notifications\n"
            ),
            "{quiet}"
        );
        (walk.read_folders, walk.of_folders) = (7, 40);
        let again = walked(walk);
        assert!(again.contains("again: 7 of 40"), "{again}");
        walk.scanned_ft = None;
        let first = walked(walk);
        assert!(first.contains("7 read, 40 found so far"), "{first}");
        (walk.read_folders, walk.of_folders) = (0, 0);
        walk.scanned_ft = Some(1);
        (walk.pending_folders, walk.changes_lost) = (3, 2);
        walk.unread_folders = 1;
        let busy = walked(walk);
        assert!(busy.contains("3 folder(s) waiting"), "{busy}");
        assert!(busy.contains("1 folder(s) could not be read"), "{busy}");
        assert!(busy.contains("changes lost 2 time(s)"), "{busy}");
    }

    /// A parent cycle gets its own line, apart from orphans, below the
    /// volume's: either one sends every query down the slow path.
    #[test]
    fn a_parent_cycle_gets_its_own_line() {
        let cycle = report(VolumeStatus {
            has_parent_cycle: true,
            ..healthy()
        });
        assert!(cycle.ends_with(CYCLE), "{cycle}");
        assert!(!cycle.contains("orphans:"), "{cycle}");

        let both = report(VolumeStatus {
            has_orphans: true,
            has_parent_cycle: true,
            ..healthy()
        });
        assert!(both.ends_with(&format!("{ORPHANS}{CYCLE}")), "{both}");
        assert!(!report(healthy()).contains("parent cycle"));
    }
}
