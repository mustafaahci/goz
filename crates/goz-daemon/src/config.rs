//! gozd's index options (Everything's Options > Indexes): kept in memory,
//! read at start, and written by gozd itself on each change, beside its log
//! in `%SystemRoot%\Logs\goz`, as `gozd.ini`: everyone may read it, and only
//! administrators and SYSTEM may change it (see
//! [`goz_winfs::write_admin_only`]). That folder, unlike `%ProgramData%`,
//! is one an ordinary user cannot create first and point elsewhere.
//!
//! The file is Everything's `key=0|1` lines under its key names. A key
//! missing, unknown or malformed keeps Everything's default. After them comes
//! a `volume=` line for each exFAT or FAT32 volume chosen by itself, in JSON.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use goz_core::index::Columns;

use goz_core::proto::{CONFIG_KEYS, ConfigChange, IndexConfig, RESCAN_HOURS_KEY, VolumeChoice};
use goz_winfs::VolumeInfo;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

/// The options, and the file they persist in.
pub(crate) struct ConfigStore {
    path: Option<PathBuf>,
    current: RwLock<Options>,
}

#[derive(Clone, Default)]
struct Options {
    config: IndexConfig,
    chosen: Vec<Chosen>,
}

/// An exFAT or FAT32 volume chosen, or not, whatever the options say of all.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Chosen {
    pub guid: String,
    pub serial: u32,
    pub filesystem: String,
    pub label: String,
    pub removable: bool,
    pub include: bool,
    /// The folders to index, as paths from the root; empty for all.
    pub only: Vec<String>,
}

impl Chosen {
    pub(crate) fn is(&self, vol: &VolumeInfo) -> bool {
        self.guid == vol.guid_path && self.serial == vol.serial && self.filesystem == vol.filesystem
    }

    /// The volume as it was when it was chosen, without its mounts.
    pub(crate) fn volume(&self) -> VolumeInfo {
        VolumeInfo {
            guid_path: self.guid.clone(),
            mounts: Vec::new(),
            is_fixed: !self.removable,
            is_removable: self.removable,
            filesystem: self.filesystem.clone(),
            serial: self.serial,
            label: self.label.clone(),
        }
    }
}

/// Which exFAT and FAT32 volumes are to be indexed.
#[derive(Clone, Debug, Default)]
pub(crate) struct Selection {
    pub fixed: bool,
    pub removable: bool,
    pub chosen: Vec<Chosen>,
    /// Whether they stay searchable while not attached.
    pub offline: bool,
}

impl Selection {
    pub(crate) fn choice(&self, vol: &VolumeInfo) -> VolumeChoice {
        match self.chosen.iter().find(|c| c.is(vol)) {
            None => VolumeChoice::Auto,
            Some(c) if c.include => VolumeChoice::Include,
            Some(_) => VolumeChoice::Exclude,
        }
    }

    /// The folders of `vol` to index; none for all.
    pub(crate) fn only(&self, vol: &VolumeInfo) -> &[String] {
        let chosen = self.chosen.iter().find(|c| c.is(vol));
        chosen.map_or(&[], |c| &c.only)
    }

    /// Whether `vol`, indexed for the folders `only`, is as it is wanted.
    pub(crate) fn keeps(&self, vol: &VolumeInfo, only: &[String]) -> bool {
        self.wants(vol) && self.only(vol) == only
    }

    pub(crate) fn wants(&self, vol: &VolumeInfo) -> bool {
        match self.choice(vol) {
            VolumeChoice::Include => true,
            VolumeChoice::Exclude => false,
            VolumeChoice::Auto if vol.is_removable => self.removable,
            VolumeChoice::Auto => self.fixed,
        }
    }
}

impl ConfigStore {
    /// The options in `path`, Everything's defaults where it says nothing or
    /// does not exist; `None` keeps them in memory alone.
    pub(crate) fn load(path: Option<PathBuf>) -> Self {
        let current = path
            .as_deref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map_or_else(Options::default, |text| parse(&text));
        Self {
            path,
            current: RwLock::new(current),
        }
    }

    pub(crate) fn get(&self) -> IndexConfig {
        self.current.read().config
    }

    pub(crate) fn selection(&self) -> Selection {
        let now = self.current.read();
        Selection {
            fixed: now.config.index_fat_volumes,
            removable: now.config.auto_include_removable_fat_volumes,
            chosen: now.chosen.clone(),
            offline: now.config.search_offline_fat_volumes && now.config.save_fat_index,
        }
    }

    /// Applies `change`, writes the file, and returns the options as they
    /// now are. The options change in memory only once the file holds them.
    pub(crate) fn set(&self, change: &ConfigChange) -> Result<IndexConfig, String> {
        self.change(|options| options.config = options.config.with(change))
            .map(|options| options.config)
    }

    /// Chooses `vol`, all of it or the folders `only`, or leaves it to the
    /// options again, as [`Self::set`].
    pub(crate) fn choose(
        &self,
        vol: &VolumeInfo,
        choice: VolumeChoice,
        only: Vec<String>,
    ) -> Result<(), String> {
        self.change(|options| {
            options.chosen.retain(|c| !c.is(vol));
            if choice != VolumeChoice::Auto {
                options.chosen.push(Chosen {
                    guid: vol.guid_path.clone(),
                    serial: vol.serial,
                    filesystem: vol.filesystem.clone(),
                    label: vol.label.clone(),
                    removable: vol.is_removable,
                    include: choice == VolumeChoice::Include,
                    only,
                });
            }
        })
        .map(drop)
    }

    fn change(&self, change: impl FnOnce(&mut Options)) -> Result<Options, String> {
        let mut current = self.current.write();
        let mut next = current.clone();
        change(&mut next);
        if let Some(path) = &self.path {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)
                    .map_err(|e| format!("creating {}: {e}", dir.display()))?;
            }
            goz_winfs::write_admin_only(path, render(&next).as_bytes())
                .map_err(|e| format!("writing {}: {e}", path.display()))?;
        }
        *current = next.clone();
        Ok(next)
    }
}

/// `%SystemRoot%\Logs\goz\gozd.ini`, beside the service's log.
pub(crate) fn default_path() -> Option<PathBuf> {
    let root = std::env::var_os("SystemRoot")?;
    Some(Path::new(&root).join("Logs").join("goz").join("gozd.ini"))
}

static STORE: OnceLock<ConfigStore> = OnceLock::new();

/// Loads the daemon's options from [`default_path`], once.
pub(crate) fn init() -> &'static ConfigStore {
    STORE.get_or_init(|| ConfigStore::load(default_path()))
}

/// The daemon's options: [`init`]'s, or Everything's defaults in a process
/// that never loaded them (a test, `gozd scan`).
pub(crate) fn current() -> IndexConfig {
    STORE
        .get()
        .map_or_else(IndexConfig::default, ConfigStore::get)
}

/// Which exFAT and FAT32 volumes the options choose.
pub(crate) fn selection() -> Selection {
    STORE
        .get()
        .map_or_else(Selection::default, ConfigStore::selection)
}

/// The folder the options are kept in; `None` in a process that never loaded
/// them, and has nothing of the daemon's to keep either.
pub(crate) fn dir() -> Option<&'static Path> {
    STORE.get()?.path.as_deref()?.parent()
}

/// The optional columns the options switch on.
pub(crate) fn wanted_columns() -> Columns {
    Columns::of_config(&current())
}

/// Reads Everything's `key=value` lines; a value is on unless it is `0`.
fn parse(text: &str) -> Options {
    let mut options = Options::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        if key == "volume" {
            options.chosen.extend(serde_json::from_str::<Chosen>(value));
        } else if key == RESCAN_HOURS_KEY {
            options.config.fat_rescan_hours = value.parse().unwrap_or(0);
        } else if let (Some(slot), true) = (options.config.slot(key), matches!(value, "0" | "1")) {
            *slot = value == "1";
        }
    }
    options
}

fn render(options: &Options) -> String {
    let mut out = String::from(
        "; gozd's index options, under Everything 1.5's names. Change them with\r\n\
         ; `goz --config set key=0|1` from an elevated prompt.\r\n[gozd]\r\n",
    );
    for key in CONFIG_KEYS {
        let on = options.config.get(key).unwrap_or(false);
        out.push_str(&format!("{key}={}\r\n", u8::from(on)));
    }
    let hours = options.config.fat_rescan_hours;
    out.push_str(&format!("{RESCAN_HOURS_KEY}={hours}\r\n"));
    for chosen in &options.chosen {
        let json = serde_json::to_string(chosen).unwrap_or_default();
        out.push_str(&format!("volume={json}\r\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_round_trip_through_the_file() {
        let dir = std::env::temp_dir().join(format!("gozd-config-{}", std::process::id()));
        let path = dir.join("gozd.ini");
        let _ = std::fs::remove_dir_all(&dir);
        let store = ConfigStore::load(Some(path.clone()));
        assert_eq!(
            store.get(),
            IndexConfig::default(),
            "no file: Everything's defaults"
        );
        let change = ConfigChange {
            index_attributes: Some(true),
            index_folder_size: Some(false),
            ..ConfigChange::default()
        };
        let now = store.set(&change).expect("written");
        assert!(now.index_attributes && !now.index_folder_size);
        let again = ConfigStore::load(Some(path.clone()));
        assert_eq!(again.get(), now);
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.contains("index_attributes=1\r\n"), "{text}");
        assert!(text.contains("index_folder_size=0\r\n"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bad_line_keeps_the_default() {
        let parsed = |text: &str| parse(text).config;
        let c =
            parsed("index_date_created=1\nfast_size_sort=0\nindex_attributes=yes\nnoise\nfoo=1");
        assert!(c.index_date_created && !c.fast_size_sort);
        assert!(!c.index_attributes);
        assert!(c.index_folder_size);
        let options = Options {
            config: c,
            ..Options::default()
        };
        assert_eq!(parsed(&render(&options)), c);
    }

    /// A volume's own choice wins over the options, for that volume alone: the
    /// one that has its GUID after a format, or the next card, is another.
    #[test]
    fn volumes_are_chosen_one_by_one() {
        let dir = std::env::temp_dir().join(format!("gozd-chosen-{}", std::process::id()));
        let path = dir.join("gozd.ini");
        let volume = |serial, is_removable| VolumeInfo {
            guid_path: "guid".into(),
            serial,
            is_removable,
            is_fixed: !is_removable,
            filesystem: "exFAT".into(),
            label: "a = b\r\nvolume={}".into(),
            ..VolumeInfo::default()
        };
        let (disk, card) = (volume(1, false), volume(2, true));
        let store = ConfigStore::load(Some(path.clone()));
        let wants = |store: &ConfigStore| [&disk, &card].map(|v| store.selection().wants(v));
        assert_eq!(wants(&store), [false, false]);
        store
            .choose(&card, VolumeChoice::Include, vec!["a = b".into()])
            .expect("written");
        assert_eq!(wants(&store), [false, true]);
        let on = ConfigChange {
            index_fat_volumes: Some(true),
            fat_rescan_hours: Some(24),
            ..ConfigChange::default()
        };
        store.set(&on).expect("written");
        store
            .choose(&disk, VolumeChoice::Exclude, Vec::new())
            .expect("written");
        assert_eq!(wants(&store), [false, true]);

        let again = ConfigStore::load(Some(path));
        assert_eq!(again.selection().chosen, store.selection().chosen);
        assert!(again.selection().keeps(&card, &["a = b".into()]));
        assert!(!again.selection().keeps(&card, &[]));
        assert_eq!(again.get(), store.get());
        assert_eq!(again.get().fat_rescan_hours, 24);
        for vol in [&disk, &card] {
            again
                .choose(vol, VolumeChoice::Auto, Vec::new())
                .expect("written");
        }
        assert_eq!(wants(&again), [true, false]);
        assert!(again.selection().chosen.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_store_in_memory_alone_changes() {
        let store = ConfigStore::load(None);
        let now = store
            .set(&ConfigChange {
                index_recent_changes: Some(true),
                ..ConfigChange::default()
            })
            .expect("set");
        assert!(now.index_recent_changes);
        assert_eq!(Columns::of_config(&now).iter().count(), 1);
    }
}
