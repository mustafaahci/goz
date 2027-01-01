//! exFAT and FAT32 volumes that are not attached, kept searchable from what was
//! saved of them while `search_offline_fat_volumes` is on.
//!
//! They are kept apart from the indexed volumes (see
//! [`VolumeRegistry::offline`]): only a query that asks for them sees them, and
//! nothing ever reads their paths from disk. Another disk may have the letter.

use std::sync::Arc;

use goz_winfs::VolumeInfo;

use crate::config::Selection;
use crate::saved_index::{Saved, Store};
use crate::volume_state::{VolumeRegistry, VolumeState};

/// Whether both are one volume, wherever it is mounted.
pub(crate) fn same(a: &VolumeInfo, b: &VolumeInfo) -> bool {
    (&a.guid_path, a.serial, &a.filesystem) == (&b.guid_path, b.serial, &b.filesystem)
}

/// Brings the volumes searched while not attached in step with what is saved:
/// loads those that are missing and lets go of those that came back, are not
/// selected any more, or were saved anew. Reads files: on a thread of its own.
pub(crate) fn refresh(
    registry: &VolumeRegistry,
    store: &Store,
    selected: &Selection,
    mut go_on: impl FnMut() -> bool,
) {
    let saved = if selected.offline {
        store.saved()
    } else {
        Vec::new()
    };
    let attached = registry.current();
    let wanted: Vec<Saved> = saved
        .into_iter()
        .filter(|s| selected.keeps(&s.volume, &s.only))
        .filter(|s| !attached.iter().any(|v| same(&v.as_found(), &s.volume)))
        .collect();
    let is = |v: &VolumeState, s: &Saved| {
        same(&v.as_found(), &s.volume) && v.walk.lock().saved_ft == Some(s.saved_ft)
    };
    registry.retain_offline(|v| wanted.iter().any(|s| is(v, s)));
    let kept = registry.offline();
    kept.iter().for_each(|v| crate::folder_sizes::sync(v));
    for s in &wanted {
        if kept.iter().any(|v| is(v, s)) {
            continue;
        }
        if let Some(state) = load(s, &mut go_on) {
            tracing::info!(volume = %state.mount_prefix(), label = %state.label, "volume is not attached; searchable as it was saved");
            registry.add_offline(Arc::new(state));
        }
    }
}

fn load(saved: &Saved, mut go_on: impl FnMut() -> bool) -> Option<VolumeState> {
    let state = VolumeState {
        only: saved.only.clone(),
        ..VolumeState::found_walked(&saved.volume)
    };
    let file = saved.place.lock(&mut go_on)?;
    let columns = crate::config::wanted_columns();
    let loaded = crate::walk_tail::load(&saved.place, &file, &state, 1, columns, go_on)?;
    Some(VolumeState::saved_offline(
        state,
        loaded,
        saved.place.clone(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use goz_core::index::{FrnMap, VolumeIndex, WALK_ROOT_FRN};

    /// A volume saved and gone is loaded, as it was; it goes when it is
    /// attached again, not selected any more, or forgotten.
    #[test]
    fn a_volume_that_went_away_stays_searchable_while_wanted() {
        let dir = std::env::temp_dir().join(format!("gozd-offline-{}", std::process::id()));
        let store = Store::new(Some(dir.join("index")), || true);
        let disk = VolumeInfo {
            guid_path: r"\\?\Volume{1}\".into(),
            mounts: vec![r"X:\".into()],
            is_fixed: true,
            filesystem: "exFAT".into(),
            serial: 7,
            label: "Photos".into(),
            ..VolumeInfo::default()
        };
        let was = VolumeState::found_walked(&disk);
        *was.index.write() = VolumeIndex::new(WALK_ROOT_FRN, FrnMap::sparse());
        let place = store.place(disk.clone(), 1 << 30).unwrap();
        let file = place.lock(|| true).unwrap();
        place.save(&file, &was, || true).unwrap();
        drop(file);

        let registry = VolumeRegistry::default();
        let on = Selection {
            fixed: true,
            offline: true,
            ..Selection::default()
        };
        let labels = |selected: &Selection| {
            refresh(&registry, &store, selected, || true);
            let now = registry.offline();
            now.iter().map(|v| v.label.clone()).collect::<Vec<_>>()
        };
        assert_eq!(labels(&on), ["Photos"]);
        let first = registry.offline()[0].clone();
        assert!(first.detached && registry.current().is_empty());
        assert_eq!(labels(&on), ["Photos"]);
        assert!(Arc::ptr_eq(&first, &registry.offline()[0]), "loaded once");

        registry.add(Arc::new(VolumeState::found_walked(&disk)));
        assert!(registry.offline().is_empty(), "attached again");
        assert!(labels(&on).is_empty());
        registry.remove(&disk.guid_path);
        assert_eq!(labels(&on), ["Photos"]);
        for off in [
            Selection {
                offline: false,
                ..on.clone()
            },
            Selection {
                fixed: false,
                ..on.clone()
            },
        ] {
            assert!(labels(&off).is_empty());
            assert_eq!(labels(&on), ["Photos"]);
        }
        store.forget_unless(|_| false);
        assert!(registry.offline().is_empty(), "forgotten at once");
        assert!(labels(&on).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
