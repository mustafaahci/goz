//! The exFAT and FAT32 volumes as a client sees them, and its changes to them:
//! [`Request::Volumes`] and [`Request::ChangeVolume`].
//!
//! [`Request::Volumes`]: goz_core::proto::Request::Volumes
//! [`Request::ChangeVolume`]: goz_core::proto::Request::ChangeVolume

use goz_core::proto::{FatVolume, ProtoError, Response, VolumeChange};
use goz_winfs::VolumeInfo;

use crate::bootstrap;
use crate::config::{ConfigStore, Selection};

/// Every exFAT and FAT32 volume of `listed`, the machine's volumes now, then
/// those chosen that are not attached.
fn known(selected: &Selection, listed: &[VolumeInfo]) -> Vec<(VolumeInfo, bool)> {
    let attached = listed.iter().filter(|v| bootstrap::can_be_walked(v));
    let mut all: Vec<_> = attached.map(|v| (v.clone(), true)).collect();
    for chosen in &selected.chosen {
        if !all.iter().any(|(v, _)| chosen.is(v)) {
            all.push((chosen.volume(), false));
        }
    }
    all
}

/// Answers `Volumes`.
pub(crate) fn list(store: &ConfigStore, listed: &[VolumeInfo]) -> Response {
    let selected = store.selection();
    let volumes = known(&selected, listed)
        .into_iter()
        .map(|(v, attached)| FatVolume {
            choice: selected.choice(&v),
            indexed: selected.wants(&v),
            guid: v.guid_path,
            serial: v.serial,
            filesystem: v.filesystem,
            label: v.label,
            mounts: v.mounts,
            removable: v.is_removable,
            attached,
        })
        .collect();
    Response::Volumes { volumes }
}

/// Answers `ChangeVolume` of an administrator.
pub(crate) fn change(
    store: &ConfigStore,
    name: &str,
    change: VolumeChange,
    listed: &[VolumeInfo],
) -> Response {
    let result = find(known(&store.selection(), listed), name).and_then(|vol| match change {
        VolumeChange::Choose(choice) => {
            store
                .choose(&vol, choice)
                .map_err(|e| (ProtoError::Internal, e))?;
            tracing::info!(volume = %vol.guid_path, ?choice, "volume chosen");
            follow_selection(store);
            Ok(())
        }
    });
    match result {
        Ok(()) => list(store, listed),
        Err((code, message)) => Response::Error { code, message },
    }
}

/// Starts indexing what is selected now, lets go of the rest, and deletes what
/// is saved of it.
pub(crate) fn follow_selection(store: &ConfigStore) {
    crate::supervisor::list_volumes_now();
    let selected = store.selection();
    let saved = store.get().save_fat_index;
    crate::saved_index::store().forget_unless(|vol| saved && selected.wants(vol));
}

/// The one volume called `name`: a mount, a GUID path, a label, or the serial
/// number as `vol` prints it.
fn find(known: Vec<(VolumeInfo, bool)>, name: &str) -> Result<VolumeInfo, (ProtoError, String)> {
    let plain = |s: &str| s.trim_end_matches('\\').to_lowercase();
    let wanted = plain(name);
    let serial = |v: &VolumeInfo| format!("{:04x}-{:04x}", v.serial >> 16, v.serial & 0xFFFF);
    let called = |v: &VolumeInfo| {
        v.mounts.iter().any(|m| plain(m) == wanted)
            || plain(&v.guid_path) == wanted
            || plain(&v.label) == wanted
            || serial(v) == wanted
    };
    let bad = |message| Err((ProtoError::BadQuery, message));
    if wanted.is_empty() {
        return bad("no volume is named".into());
    }
    let mut found = known.into_iter().map(|(v, _)| v).filter(called);
    match (found.next(), found.next()) {
        (Some(vol), None) => Ok(vol),
        (None, _) => bad(format!("no exFAT or FAT32 volume is called {name}")),
        (Some(_), Some(_)) => bad(format!(
            "more than one volume is called {name}; give its serial number"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use goz_core::proto::VolumeChoice;

    fn volume(serial: u32, filesystem: &str, mount: &str, is_removable: bool) -> VolumeInfo {
        VolumeInfo {
            guid_path: format!(r"\\?\Volume{{{mount}}}\"),
            mounts: vec![mount.into()],
            is_fixed: !is_removable,
            is_removable,
            filesystem: filesystem.into(),
            serial,
            label: "Photos".into(),
        }
    }

    /// A volume is changed by any of its names, and one that is not attached
    /// stays in the list while it is chosen.
    #[test]
    fn volumes_are_listed_and_changed() {
        let store = ConfigStore::load(None);
        let listed = [
            volume(1, "NTFS", r"C:\", false),
            volume(0x1a2b_3c4d, "exFAT", r"X:\", false),
            volume(5, "FAT32", r"F:\", true),
        ];
        let Response::Volumes { volumes } = list(&store, &listed) else {
            panic!("expected the volumes")
        };
        let seen: Vec<_> = volumes.iter().map(|v| (v.serial, v.indexed)).collect();
        assert_eq!(seen, [(0x1a2b_3c4d, false), (5, false)]);

        let choose = |name: &str, choice, listed: &[VolumeInfo]| {
            change(&store, name, VolumeChange::Choose(choice), listed)
        };
        for name in ["x:", r"X:\", "1A2B-3C4D", r"\\?\volume{x:\}"] {
            let Response::Volumes { volumes } = choose(name, VolumeChoice::Include, &listed) else {
                panic!("{name} names the volume")
            };
            assert!(volumes[0].indexed && !volumes[1].indexed, "{name}");
            choose(name, VolumeChoice::Auto, &listed);
            assert!(store.selection().chosen.is_empty());
        }
        for name in ["photos", "C:", "Q:", ""] {
            let reply = choose(name, VolumeChoice::Include, &listed);
            assert!(matches!(reply, Response::Error { .. }), "{name}");
        }

        choose("F:", VolumeChoice::Exclude, &listed);
        let Response::Volumes { volumes } = list(&store, &listed[..2]) else {
            panic!("expected the volumes")
        };
        assert!(volumes[0].attached && !volumes[1].attached);
        assert_eq!(
            (volumes[1].serial, volumes[1].choice),
            (5, VolumeChoice::Exclude)
        );
        choose("0000-0005", VolumeChoice::Auto, &listed[..2]);
        assert!(store.selection().chosen.is_empty());
    }
}
