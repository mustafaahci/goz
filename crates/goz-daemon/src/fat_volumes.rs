//! The exFAT and FAT32 volumes as a client sees them, and its changes to them:
//! [`Request::Volumes`] and [`Request::ChangeVolume`].
//!
//! [`Request::Volumes`]: goz_core::proto::Request::Volumes
//! [`Request::ChangeVolume`]: goz_core::proto::Request::ChangeVolume

use std::sync::atomic::Ordering;

use goz_core::proto::{FatVolume, ProtoError, Response, VolumeChange, VolumeChoice};
use goz_winfs::VolumeInfo;

use crate::bootstrap;
use crate::config::ConfigStore;
use crate::offline::same;
use crate::saved_index::{Saved, Store};
use crate::volume_state::{VolumeKind, VolumeSet};

/// What the two requests are answered from.
pub(crate) struct FatVolumes<'a> {
    pub config: &'a ConfigStore,
    pub store: &'a Store,
    /// The volumes indexed.
    pub indexed: &'a VolumeSet,
    /// The machine's volumes now.
    pub listed: &'a [VolumeInfo],
}

type Refusal = (ProtoError, String);

impl FatVolumes<'_> {
    /// Answers `Volumes`.
    pub(crate) fn list(&self) -> Response {
        Response::Volumes {
            volumes: self.all().into_iter().map(|(_, v)| v).collect(),
        }
    }

    /// Every exFAT and FAT32 volume there is, then those saved or chosen that
    /// are not attached.
    fn all(&self) -> Vec<(VolumeInfo, FatVolume)> {
        let selected = self.config.selection();
        let attached = self.listed.iter().filter(|v| bootstrap::can_be_walked(v));
        let mut all: Vec<_> = attached.map(|v| (v.clone(), true, None)).collect();
        for Saved {
            volume, saved_ft, ..
        } in self.store.saved()
        {
            match all.iter_mut().find(|(v, ..)| same(v, &volume)) {
                Some((.., saved)) => *saved = Some(saved_ft),
                None => all.push((volume, false, Some(saved_ft))),
            }
        }
        for chosen in &selected.chosen {
            if !all.iter().any(|(v, ..)| chosen.is(v)) {
                all.push((chosen.volume(), false, None));
            }
        }
        let described = |(v, attached, saved_ft): (VolumeInfo, _, _)| {
            let shown = FatVolume {
                guid: v.guid_path.clone(),
                serial: v.serial,
                filesystem: v.filesystem.clone(),
                label: v.label.clone(),
                mounts: v.mounts.clone(),
                removable: v.is_removable,
                attached,
                choice: selected.choice(&v),
                only: selected.only(&v).to_vec(),
                indexed: selected.wants(&v),
                saved_ft,
            };
            (v, shown)
        };
        all.into_iter().map(described).collect()
    }

    /// Answers `ChangeVolume` of an administrator.
    pub(crate) fn change(&self, name: &str, change: VolumeChange) -> Response {
        match self.changed(name, change) {
            Ok(()) => self.list(),
            Err((code, message)) => Response::Error { code, message },
        }
    }

    fn changed(&self, name: &str, change: VolumeChange) -> Result<(), Refusal> {
        let (vol, shown) = find(self.all(), name)?;
        let state = self
            .indexed
            .iter()
            .find(|v| v.kind == VolumeKind::Walked && same(&v.as_found(), &vol));
        tracing::info!(volume = %vol.guid_path, ?change, "volume changed");
        match (change, state) {
            (VolumeChange::Choose(choice), _) => self.choose(&vol, choice, Vec::new())?,
            (VolumeChange::Only(folders), _) => {
                let only = folders_of(&vol, &folders)?;
                self.choose(&vol, VolumeChoice::Include, only)?;
            }
            (VolumeChange::Forget, state) => {
                if !shown.attached {
                    self.choose(&vol, VolumeChoice::Auto, Vec::new())?;
                }
                self.store.forget_unless(|v| !same(v, &vol));
                crate::supervisor::list_volumes_now();
                if let Some(state) = state {
                    state.rescan_asked.store(true, Ordering::Release);
                }
            }
            (_, None) => {
                let message = format!("{name} is not indexed now");
                return Err((ProtoError::BadQuery, message));
            }
            (VolumeChange::Rescan, Some(state)) => {
                state.paused.store(false, Ordering::Relaxed);
                state.rescan_asked.store(true, Ordering::Release);
            }
            (VolumeChange::Pause, Some(state)) => state.paused.store(true, Ordering::Relaxed),
            (VolumeChange::Resume, Some(state)) => state.paused.store(false, Ordering::Relaxed),
        }
        Ok(())
    }

    fn choose(
        &self,
        vol: &VolumeInfo,
        choice: VolumeChoice,
        only: Vec<String>,
    ) -> Result<(), Refusal> {
        let chosen = self.config.choose(vol, choice, only);
        chosen.map_err(|e| (ProtoError::Internal, e))?;
        follow_selection(self.config, self.store);
        Ok(())
    }
}

/// Starts indexing what is selected now, lets go of the rest, and deletes what
/// is saved of it.
pub(crate) fn follow_selection(config: &ConfigStore, store: &Store) {
    crate::supervisor::list_volumes_now();
    let selected = config.selection();
    let saved = config.get().save_fat_index;
    store.forget_unless(|vol| saved && selected.wants(vol));
}

/// `given` as paths from the root of `vol`, each once; none when its root is
/// among them.
fn folders_of(vol: &VolumeInfo, given: &[String]) -> Result<Vec<String>, Refusal> {
    let mut folders = Vec::new();
    for path in given {
        // Not the root: an empty name would widen the choice to everything.
        if path.trim().is_empty() {
            let message = format!("\"{path}\" is not a folder of this volume");
            return Err((ProtoError::BadQuery, message));
        }
        let plain = path.replace('/', r"\");
        let roots = vol.mounts.iter().chain([&vol.guid_path]);
        let below = roots
            .filter_map(|root| {
                let root = root.trim_end_matches('\\');
                let (start, rest) = plain.split_at_checked(root.len())?;
                let is =
                    start.eq_ignore_ascii_case(root) && (rest.is_empty() || rest.starts_with('\\'));
                is.then_some(rest)
            })
            .next()
            .unwrap_or(&plain);
        let folder = below.trim_matches('\\');
        if folder.is_empty() {
            return Ok(Vec::new());
        }
        let is_name = |name: &str| {
            !matches!(name, "" | "." | "..")
                && !name.contains(|c: char| c.is_control() || r#":*?"<>|"#.contains(c))
        };
        if !folder.split('\\').all(is_name) {
            let message = format!("{path} is not a folder of this volume");
            return Err((ProtoError::BadQuery, message));
        }
        folders.push(folder.to_owned());
    }
    folders.sort();
    folders.dedup();
    Ok(folders)
}

/// The one volume called `name`: a mount, a GUID path, a label, or the serial
/// number as `vol` prints it. One that is attached comes before one that is
/// not, whose mount another may have now.
fn find(all: Vec<(VolumeInfo, FatVolume)>, name: &str) -> Result<(VolumeInfo, FatVolume), Refusal> {
    let plain = |s: &str| s.trim_end_matches('\\').to_lowercase();
    let wanted = plain(name);
    let called = |v: &VolumeInfo| {
        let serial = format!("{:04x}-{:04x}", v.serial >> 16, v.serial & 0xFFFF);
        let mut names = v.mounts.iter().chain([&v.guid_path, &v.label, &serial]);
        !wanted.is_empty() && names.any(|n| plain(n) == wanted)
    };
    let mut found: Vec<_> = all.into_iter().filter(|(v, _)| called(v)).collect();
    if found.iter().any(|(_, shown)| shown.attached) {
        found.retain(|(_, shown)| shown.attached);
    }
    let refused = |message| Err((ProtoError::BadQuery, message));
    match (found.pop(), found.is_empty()) {
        (Some(one), true) => Ok(one),
        (None, _) => refused(format!("no exFAT or FAT32 volume is called {name}")),
        _ => refused(format!(
            "more than one volume is called {name}; give its serial number"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::volume_state::VolumeState;
    use std::sync::Arc;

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

    fn shown(reply: Response) -> Vec<FatVolume> {
        match reply {
            Response::Volumes { volumes } => volumes,
            other => panic!("expected the volumes, got {other:?}"),
        }
    }

    /// A volume is changed by any of its names, and one that is not attached
    /// stays in the list while it is chosen.
    #[test]
    fn volumes_are_listed_and_changed() {
        let config = ConfigStore::load(None);
        let store = Store::new(None, || true);
        let disks = [
            volume(1, "NTFS", r"C:\", false),
            volume(0x1a2b_3c4d, "exFAT", r"X:\", false),
            volume(5, "FAT32", r"F:\", true),
        ];
        let none = VolumeSet::default();
        let with = |listed| FatVolumes {
            config: &config,
            store: &store,
            indexed: &none,
            listed,
        };
        let all = with(&disks);
        let seen: Vec<_> = shown(all.list())
            .iter()
            .map(|v| (v.serial, v.indexed))
            .collect();
        assert_eq!(seen, [(0x1a2b_3c4d, false), (5, false)]);

        use VolumeChange::Choose;
        for name in ["x:", r"X:\", "1A2B-3C4D", r"\\?\volume{x:\}"] {
            let volumes = shown(all.change(name, Choose(VolumeChoice::Include)));
            assert!(volumes[0].indexed && !volumes[1].indexed, "{name}");
            all.change(name, Choose(VolumeChoice::Auto));
            assert!(config.selection().chosen.is_empty());
        }
        for name in ["photos", "C:", "Q:", ""] {
            let reply = all.change(name, Choose(VolumeChoice::Include));
            assert!(matches!(reply, Response::Error { .. }), "{name}");
        }

        all.change("F:", Choose(VolumeChoice::Exclude));
        let without = with(&disks[..2]);
        let volumes = shown(without.list());
        assert!(volumes[0].attached && !volumes[1].attached);
        assert_eq!(
            (volumes[1].serial, volumes[1].choice),
            (5, VolumeChoice::Exclude)
        );
        assert_eq!(
            shown(without.change("photos", VolumeChange::Forget)).len(),
            2
        );
        assert_eq!(
            shown(without.change("0000-0005", VolumeChange::Forget)).len(),
            1
        );
    }

    /// Folders are taken by their full path or from the volume's root.
    #[test]
    fn only_some_folders_are_chosen() {
        let config = ConfigStore::load(None);
        let store = Store::new(None, || true);
        let disks = [volume(7, "exFAT", r"X:\", false)];
        let all = FatVolumes {
            config: &config,
            store: &store,
            indexed: &VolumeSet::default(),
            listed: &disks,
        };
        let only = |folders: &[&str]| {
            let folders = folders.iter().map(|&f| f.to_owned()).collect();
            all.change("X:", VolumeChange::Only(folders))
        };
        for (given, want) in [
            (&[r"x:\b\", "a/c", r"\b"][..], &[r"a\c", "b"][..]),
            (&[r"\\?\Volume{X:\}\b"], &["b"]),
            (&["b", r"X:\"], &[]),
        ] {
            let volume = &shown(only(given))[0];
            assert!(volume.indexed);
            assert_eq!(volume.only, want);
        }
        only(&["b"]);
        for bad in [r"Y:\b", r"a\..\b", r"a\\b", "a*", r"\\server\x:y", "", " "] {
            assert!(matches!(only(&["b", bad]), Response::Error { .. }), "{bad}");
        }
        assert_eq!(shown(all.list())[0].only, ["b"]);
        all.change("X:", VolumeChange::Choose(VolumeChoice::Include));
        assert!(shown(all.list())[0].only.is_empty());
    }

    /// Only a volume that is indexed can be read again, or its reading stopped.
    #[test]
    fn an_indexed_volume_is_rescanned_and_paused() {
        let config = ConfigStore::load(None);
        let store = Store::new(None, || true);
        let disks = [
            volume(7, "exFAT", r"X:\", false),
            volume(8, "exFAT", r"Y:\", false),
        ];
        let state = Arc::new(VolumeState::found_walked(&disks[0]));
        let indexed = Arc::new(vec![state.clone()]);
        let all = FatVolumes {
            config: &config,
            store: &store,
            indexed: &indexed,
            listed: &disks,
        };
        let flags = || {
            let asked = state.rescan_asked.swap(false, Ordering::AcqRel);
            (asked, state.paused.load(Ordering::Relaxed))
        };
        for (change, want) in [
            (VolumeChange::Pause, (false, true)),
            (VolumeChange::Resume, (false, false)),
            (VolumeChange::Pause, (false, true)),
            (VolumeChange::Rescan, (true, false)),
            (VolumeChange::Forget, (true, false)),
        ] {
            shown(all.change("X:", change.clone()));
            assert_eq!(flags(), want, "{change:?}");
            if change != VolumeChange::Forget {
                let reply = all.change("Y:", change.clone());
                assert!(matches!(reply, Response::Error { .. }), "{change:?}");
            }
        }
    }
}
