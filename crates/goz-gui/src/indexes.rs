//! Wave 9: gozd's index settings, as Options > Indexes shows them, under
//! Everything's key names and with Everything's defaults.
//!
//! The settings are gozd's, not goz-gui's: one index serves every user of
//! the computer, so gozd keeps them, and only an elevated administrator
//! may change them (wave 9 spec, protocol item 4: `GetConfig`,
//! `SetConfig`). The page reads and writes them through an
//! [`IndexSettings`], on a thread of its own (a call may ask gozd).
//!
//! [`source`] gives the gozd-backed [`GozdConfig`] when gozd lists the
//! "config" feature (W9 stream B2): `GetConfig` reads the settings, and a
//! change goes to gozd as `SetConfig` when goz-gui runs as an elevated
//! administrator, else through one elevated `goz.exe` (one UAC prompt,
//! however much is changed: see [`Batch`]), and is read back. A gozd without the feature
//! (v0.6.0) gets [`NoConfig`], which says why the settings cannot be shown,
//! and the page shows them as unavailable rather than pretend to read or
//! save them.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};

use crate::win;
use goz_core::proto::{
    ConfigChange, FatVolume, RESCAN_HOURS_KEY, VolumeChange, VolumeChoice, VolumeStatus, WalkInfo,
    feature,
};

/// The settings that are on or off, as gozd's options name them: Everything's
/// names, then goz's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    IndexRecentChanges,
    FastSizeSort,
    IndexFolderSize,
    IndexDateCreated,
    FastDateCreatedSort,
    FastDateModifiedSort,
    IndexDateAccessed,
    FastDateAccessedSort,
    IndexAttributes,
    FastAttributesSort,
    FastExtensionSort,
    IndexFatVolumes,
    IndexRemovableFatVolumes,
    SaveFatIndex,
    SearchOfflineFatVolumes,
    FatLowPriority,
}

const KEYS: usize = Key::ALL.len();

impl Key {
    pub const ALL: [Key; 16] = [
        Key::IndexRecentChanges,
        Key::FastSizeSort,
        Key::IndexFolderSize,
        Key::IndexDateCreated,
        Key::FastDateCreatedSort,
        Key::FastDateModifiedSort,
        Key::IndexDateAccessed,
        Key::FastDateAccessedSort,
        Key::IndexAttributes,
        Key::FastAttributesSort,
        Key::FastExtensionSort,
        Key::IndexFatVolumes,
        Key::IndexRemovableFatVolumes,
        Key::SaveFatIndex,
        Key::SearchOfflineFatVolumes,
        Key::FatLowPriority,
    ];

    /// Everything's name for it (its INI key, gozd's `Config` field).
    pub fn name(self) -> &'static str {
        match self {
            Key::IndexRecentChanges => "index_recent_changes",
            Key::FastSizeSort => "fast_size_sort",
            Key::IndexFolderSize => "index_folder_size",
            Key::IndexDateCreated => "index_date_created",
            Key::FastDateCreatedSort => "fast_date_created_sort",
            Key::FastDateModifiedSort => "fast_date_modified_sort",
            Key::IndexDateAccessed => "index_date_accessed",
            Key::FastDateAccessedSort => "fast_date_accessed_sort",
            Key::IndexAttributes => "index_attributes",
            Key::FastAttributesSort => "fast_attributes_sort",
            Key::FastExtensionSort => "fast_extension_sort",
            Key::IndexFatVolumes => "index_fat_volumes",
            Key::IndexRemovableFatVolumes => "auto_include_removable_fat_volumes",
            Key::SaveFatIndex => "save_fat_index",
            Key::SearchOfflineFatVolumes => "search_offline_fat_volumes",
            Key::FatLowPriority => "fat_low_priority",
        }
    }

    /// Everything's default (`generated_full_ini_1424b.ini`), or gozd's.
    pub fn default_value(self) -> bool {
        matches!(
            self,
            Key::FastSizeSort
                | Key::IndexFolderSize
                | Key::FastDateModifiedSort
                | Key::SaveFatIndex
                | Key::FatLowPriority
        )
    }

    /// The setting a fast sort needs on (Everything greys "Fast date created
    /// sort" while "Index date created" is off); a volume that is not attached
    /// is searched as it was saved.
    pub fn needs(self) -> Option<Key> {
        match self {
            Key::FastDateCreatedSort => Some(Key::IndexDateCreated),
            Key::FastDateAccessedSort => Some(Key::IndexDateAccessed),
            Key::FastAttributesSort => Some(Key::IndexAttributes),
            Key::SearchOfflineFatVolumes => Some(Key::SaveFatIndex),
            _ => None,
        }
    }

    fn at(self) -> usize {
        Key::ALL.iter().position(|&k| k == self).unwrap_or(0)
    }

    pub fn named(name: &str) -> Option<Key> {
        Key::ALL.into_iter().find(|k| k.name() == name)
    }
}

/// gozd's index settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexConfig {
    on: [bool; KEYS],
    /// How often every folder of an exFAT or FAT32 volume is read again; 0
    /// for never.
    pub rescan_hours: u32,
}

impl Default for IndexConfig {
    /// Everything's defaults.
    fn default() -> IndexConfig {
        IndexConfig {
            on: Key::ALL.map(Key::default_value),
            rescan_hours: 0,
        }
    }
}

impl IndexConfig {
    pub fn get(&self, key: Key) -> bool {
        self.on[key.at()]
    }

    pub fn set(&mut self, key: Key, on: bool) {
        self.on[key.at()] = on;
    }

    /// From gozd's answer, by Everything's names; a name missing keeps
    /// Everything's default, an unknown one is left out.
    pub fn from_pairs<'a>(pairs: impl IntoIterator<Item = (&'a str, bool)>) -> IndexConfig {
        let mut c = IndexConfig::default();
        for (name, on) in pairs {
            if let Some(k) = Key::named(name) {
                c.set(k, on);
            }
        }
        c
    }

    /// What changes `self` into `new`.
    pub fn change_to(&self, new: &IndexConfig) -> IndexChange {
        IndexChange {
            on: Key::ALL.map(|k| (self.get(k) != new.get(k)).then_some(new.get(k))),
            rescan_hours: (self.rescan_hours != new.rescan_hours).then_some(new.rescan_hours),
        }
    }
}

/// A change to gozd's settings: each setting to set, or `None` to keep.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IndexChange {
    on: [Option<bool>; KEYS],
    rescan_hours: Option<u32>,
}

impl IndexChange {
    pub fn is_empty(&self) -> bool {
        self.on.iter().all(Option::is_none) && self.rescan_hours.is_none()
    }

    /// How many settings it changes.
    fn len(&self) -> usize {
        self.pairs().len() + usize::from(self.rescan_hours.is_some())
    }

    /// Those of them, by gozd's names, that `now` does not have so.
    fn missed(&self, now: &IndexConfig) -> Vec<&'static str> {
        let pairs = self.pairs().into_iter();
        let mut missed: Vec<_> = pairs
            .filter(|&(name, on)| Key::named(name).is_some_and(|k| now.get(k) != on))
            .map(|(name, _)| name)
            .collect();
        if self.rescan_hours.is_some_and(|h| now.rescan_hours != h) {
            missed.push(RESCAN_HOURS_KEY);
        }
        missed
    }

    /// What it turns on and off, by gozd's names.
    pub fn pairs(&self) -> Vec<(&'static str, bool)> {
        Key::ALL
            .into_iter()
            .filter_map(|k| Some((k.name(), self.on[k.at()]?)))
            .collect()
    }

    /// gozd's `SetConfig` for it.
    pub fn to_gozd(self) -> ConfigChange {
        let mut c = ConfigChange {
            fat_rescan_hours: self.rescan_hours,
            ..ConfigChange::default()
        };
        for (name, on) in self.pairs() {
            if let Some(slot) = c.slot(name) {
                *slot = Some(on);
            }
        }
        c
    }

    /// The arguments of `goz.exe` that make it: `--config set KEY=0|1 ...`.
    pub fn goz_args(&self) -> String {
        let mut out = String::from("--config set");
        for (name, on) in self.pairs() {
            out.push_str(&format!(" {name}={}", u8::from(on)));
        }
        if let Some(hours) = self.rescan_hours {
            out.push_str(&format!(" {RESCAN_HOURS_KEY}={hours}"));
        }
        out
    }
}

/// What one Apply, or one button, changes of gozd's.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Changes {
    pub config: IndexChange,
    /// Volumes by [`Volume::name`], and what to do to each.
    pub volumes: Vec<(String, VolumeChange)>,
}

/// One request of gozd.
enum Step<'a> {
    Config(&'a IndexChange),
    Volume(&'a str, &'a VolumeChange),
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.config.is_empty() && self.volumes.is_empty()
    }

    fn add(&mut self, other: Changes) {
        for (slot, new) in self.config.on.iter_mut().zip(other.config.on) {
            *slot = new.or(*slot);
        }
        self.config.rescan_hours = other.config.rescan_hours.or(self.config.rescan_hours);
        self.volumes.extend(other.volumes);
    }

    /// The requests in the order to make them. gozd deletes the saved index of
    /// a volume no longer wanted, so one that is wanted before and after must
    /// be so in between: volumes chosen come before the options, and those left
    /// to the options after.
    fn steps(&self) -> Vec<Step<'_>> {
        let chosen = |c: &VolumeChange| {
            let left = [VolumeChoice::Auto, VolumeChoice::Exclude].map(VolumeChange::Choose);
            !left.contains(c)
        };
        let of = |first: bool| {
            let volumes = self.volumes.iter().filter(move |(_, c)| chosen(c) == first);
            volumes.map(|(name, c)| Step::Volume(name, c))
        };
        let config = (!self.config.is_empty()).then_some(Step::Config(&self.config));
        of(true).chain(config).chain(of(false)).collect()
    }

    /// Makes them as the administrator this process is, up to one that fails.
    fn make(&self) -> Result<(), String> {
        for step in self.steps() {
            match step {
                Step::Config(change) => drop(crate::client::set_config(change.to_gozd())?),
                Step::Volume(name, change) => {
                    drop(crate::client::change_volume(
                        name.to_owned(),
                        change.clone(),
                    )?);
                }
            }
        }
        Ok(())
    }

    /// The arguments of `goz.exe` that make them, up to one that fails.
    /// `--changes` only for several: a goz.exe before 0.10.1 refuses it.
    fn goz_args(&self) -> Result<String, String> {
        /// Windows takes 32,767 UTF-16 units, the program's path included.
        const MOST: usize = 30_000;
        let args: Vec<_> = self
            .steps()
            .iter()
            .map(Step::goz_args)
            .collect::<Result<_, _>>()?;
        let several = if args.len() > 1 { "--changes " } else { "" };
        let args = format!("-argv {several}{}", args.join(" "));
        if args.encode_utf16().count() > MOST {
            return Err(crate::text::tr("the folders are too many for one command").into());
        }
        Ok(args)
    }

    /// The status bar's words, for how making them ended and what gozd said
    /// `before` and `after`. A failure says nothing of what was made until
    /// then, or whether only the answer was lost.
    fn outcome(
        &self,
        made: Result<(), String>,
        before: Result<(IndexConfig, Vec<Volume>), String>,
        after: Result<(IndexConfig, Vec<Volume>), String>,
    ) -> String {
        let not =
            |why: &str| crate::text::fmt("gozd's index settings were not changed: {}", &[&why]);
        let why = match (made, &after) {
            (Ok(()), Ok((config, _))) => match self.config.missed(config) {
                missed if missed.is_empty() => return self.done().into(),
                missed => crate::text::fmt("gozd kept {} as it was", &[&missed.join(", ")]),
            },
            (Ok(()), Err(why)) => return not(why),
            (Err(why), _) => why,
        };
        let (Ok((_, before)), Ok((config, after))) = (before, after) else {
            return not(&why);
        };
        let mut kept: Vec<&str> = self.config.missed(&config);
        let settings = |volumes: &[Volume], name: &str| {
            let volume = volumes.iter().find(|v| v.name() == name)?;
            Some((volume.fat.choice, volume.fat.only.clone()))
        };
        for (name, change) in &self.volumes {
            let set = matches!(change, VolumeChange::Choose(_) | VolumeChange::Only(_));
            if !set || settings(&before, name) == settings(&after, name) {
                kept.push(name);
            }
        }
        let all = self.config.len() + self.volumes.len();
        match kept.len() {
            0 => self.done().into(),
            n if n == all => not(&why),
            _ => crate::text::fmt(
                "Some of gozd's index settings were changed, but not {}: {}",
                &[&kept.join(", "), &why],
            ),
        }
    }

    fn done(&self) -> &'static str {
        let done = match &*self.volumes {
            [(_, VolumeChange::Rescan)] => "Every folder is read again",
            [(_, VolumeChange::Pause)] => "Reading every folder waits until it is resumed",
            [(_, VolumeChange::Resume)] => "Reading every folder goes on",
            [(_, VolumeChange::Forget)] => "What was saved of the volume is deleted",
            _ => "gozd's index settings were changed",
        };
        crate::text::tr(done)
    }
}

impl Step<'_> {
    fn goz_args(&self) -> Result<String, String> {
        match self {
            Step::Config(change) => Ok(change.goz_args()),
            Step::Volume(name, change) => volume_args(name, change),
        }
    }
}

/// The changes of every page of one Apply, made together so that Windows asks
/// for an administrator once. Each page adds its own ([`add`]) and waits for
/// the words on all of them on a thread of its own ([`Batch::make`]).
#[derive(Default)]
pub struct Batch {
    changes: Mutex<Changes>,
    /// No page adds any more.
    whole: Mutex<bool>,
    became_whole: Condvar,
    said: OnceLock<String>,
}

thread_local! {
    /// The batch of the Apply under way on this thread.
    static APPLYING: RefCell<Option<Arc<Batch>>> = const { RefCell::new(None) };
}

/// An Apply under way: what is added until it is dropped is made together.
pub struct Applying(Arc<Batch>);

pub fn applying() -> Applying {
    let batch = Arc::<Batch>::default();
    APPLYING.set(Some(batch.clone()));
    Applying(batch)
}

impl Drop for Applying {
    fn drop(&mut self) {
        APPLYING.take();
        self.0.end();
    }
}

/// Adds `changes` to the Apply under way, or to a batch of their own.
pub fn add(changes: Changes) -> Arc<Batch> {
    let under_way = APPLYING.with_borrow(Clone::clone);
    let alone = under_way.is_none();
    let batch = under_way.unwrap_or_default();
    let mut all = batch.changes.lock().unwrap_or_else(PoisonError::into_inner);
    all.add(changes);
    drop(all);
    if alone {
        batch.end();
    }
    batch
}

impl Batch {
    fn end(&self) {
        *self.whole.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.became_whole.notify_all();
    }

    /// Once no page adds any more, has `source` make the changes, unless
    /// another page did; the status bar's words on them.
    pub fn make(&self, source: &dyn IndexSettings) -> String {
        let whole = self.whole.lock().unwrap_or_else(PoisonError::into_inner);
        let waited = self.became_whole.wait_while(whole, |whole| !*whole);
        drop(waited.unwrap_or_else(PoisonError::into_inner));
        let all = || {
            self.changes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        };
        self.said.get_or_init(|| source.change(&all())).clone()
    }
}

/// An exFAT or FAT32 volume, and how its index stands while it is indexed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Volume {
    pub fat: FatVolume,
    pub status: Option<VolumeStatus>,
}

impl Volume {
    /// What tells it from every other (two cards can share the GUID).
    pub fn id(&self) -> (&str, u32) {
        (&self.fat.guid, self.fat.serial)
    }

    /// What to call it in a request: where it is, or its serial number, as
    /// another volume may be there now.
    pub fn name(&self) -> String {
        match self.fat.mounts.first().filter(|_| self.fat.attached) {
            Some(mount) => mount.trim_end_matches('\\').to_owned(),
            None => format!(
                "{:04X}-{:04X}",
                self.fat.serial >> 16,
                self.fat.serial & 0xFFFF
            ),
        }
    }
}

/// How far the read of every folder is, while there is one.
pub fn progress(walk: &WalkInfo) -> Option<String> {
    if walk.of_folders == 0 {
        return None;
    }
    let text = match (walk.paused, walk.scanned_ft) {
        (true, _) => "Paused, {} of {} folders read",
        // The first read does not know how many there are.
        (false, None) => "Reading folders: {}, {} found",
        (false, Some(_)) => "Checking folders: {} of {}",
    };
    let [read, of] = [walk.read_folders, walk.of_folders].map(crate::format::grouped);
    Some(crate::text::fmt(text, &[&read, &of]))
}

/// The arguments of `goz.exe` that make `change` to the volume called `name`.
/// They are to be read as most programs read theirs (`-argv`), so quotes
/// around a name hold whatever a path may have in it.
fn volume_args(name: &str, change: &VolumeChange) -> Result<String, String> {
    let (what, folders) = match change {
        VolumeChange::Choose(VolumeChoice::Include) => ("include", &[][..]),
        VolumeChange::Choose(VolumeChoice::Exclude) => ("exclude", &[][..]),
        VolumeChange::Choose(VolumeChoice::Auto) => ("auto", &[][..]),
        VolumeChange::Only(folders) if folders.is_empty() => ("include", &[][..]),
        VolumeChange::Only(folders) => ("only", &folders[..]),
        VolumeChange::Rescan => ("rescan", &[][..]),
        VolumeChange::Pause => ("pause", &[][..]),
        VolumeChange::Resume => ("resume", &[][..]),
        VolumeChange::Forget => ("forget", &[][..]),
    };
    let mut out = format!("--volumes {what}");
    for arg in std::iter::once(name).chain(folders.iter().map(String::as_str)) {
        // No path has a quote, and one at the end would be taken for an
        // escape: this runs as administrator.
        let arg = arg.trim_end_matches(['\\', '/']);
        if arg.is_empty() || arg.contains(|c: char| c == '"' || c.is_control()) {
            return Err(crate::text::fmt("{} is not a folder", &[&arg]));
        }
        out.push_str(&format!(" \"{arg}\""));
    }
    Ok(out)
}

/// Where Options > Indexes and its pages read and write gozd's settings. All
/// calls run on a thread of their own, never the window's.
pub trait IndexSettings: Send + Sync {
    /// The settings now, or why they cannot be had.
    fn get(&self) -> Result<IndexConfig, String>;

    /// The exFAT and FAT32 volumes, or why they cannot be had.
    fn volumes(&self) -> Result<Vec<Volume>, String>;

    /// Makes `changes`; the status bar's words on what was changed, and why
    /// what was not (gozd's "needs administrator").
    fn change(&self, changes: &Changes) -> String;
}

/// A gozd that cannot report or change its settings: gozd 0.6 and older,
/// which do not list the "config" feature.
pub struct NoConfig;

impl NoConfig {
    fn reason() -> String {
        match crate::client::server() {
            Some((server, _)) => crate::text::fmt(
                "{} cannot report or change its index settings: that takes a gozd that lists the \"config\" feature (goz 0.7).",
                &[&server],
            ),
            None => crate::text::tr(
                "gozd has not answered goz-gui yet, so its index settings cannot be shown.",
            )
            .into(),
        }
    }
}

impl IndexSettings for NoConfig {
    fn get(&self) -> Result<IndexConfig, String> {
        Err(NoConfig::reason())
    }

    fn volumes(&self) -> Result<Vec<Volume>, String> {
        Err(NoConfig::reason())
    }

    fn change(&self, _changes: &Changes) -> String {
        NoConfig::reason()
    }
}

/// gozd's settings over `GetConfig` and `SetConfig` (a gozd that lists
/// "config").
pub struct GozdConfig;

impl IndexSettings for GozdConfig {
    fn get(&self) -> Result<IndexConfig, String> {
        let c = crate::client::get_config()?;
        Ok(IndexConfig {
            rescan_hours: c.fat_rescan_hours,
            ..IndexConfig::from_pairs(c.entries())
        })
    }

    fn volumes(&self) -> Result<Vec<Volume>, String> {
        let mut status = crate::client::index_status()?.volumes;
        let with_status = |fat: FatVolume| Volume {
            status: status
                .iter()
                .position(|s| fat.attached && s.guid == fat.guid && s.walk.is_some())
                .map(|i| status.swap_remove(i)),
            fat,
        };
        let volumes = crate::client::fat_volumes()?;
        Ok(volumes.into_iter().map(with_status).collect())
    }

    fn change(&self, changes: &Changes) -> String {
        if changes.is_empty() {
            return crate::text::tr("gozd's index settings are as they were").into();
        }
        let now = || {
            let volumes = match &*changes.volumes {
                [] => Vec::new(),
                _ => self.volumes()?,
            };
            Ok::<_, String>((self.get()?, volumes))
        };
        let before = now();
        let made = if is_elevated() {
            changes.make()
        } else {
            changes.goz_args().and_then(|args| run_goz(&args))
        };
        changes.outcome(made, before, now())
    }
}

fn is_elevated() -> bool {
    goz_winfs::current_process_is_elevated_admin().unwrap_or(false)
}

/// gozd takes changes from an elevated administrator only: one elevated
/// goz.exe asks the user once.
fn run_goz(args: &str) -> Result<(), String> {
    let goz = goz_exe().ok_or(crate::text::tr(
        "goz.exe was not found beside gozd.exe or on the PATH, and goz-gui is not \
         running as administrator",
    ))?;
    run_elevated(&goz, args)
}

/// The settings' source for the gozd running: gozd's own when it lists
/// "config", else [`NoConfig`].
pub fn source() -> Arc<dyn IndexSettings> {
    if crate::client::has_feature(feature::CONFIG) {
        Arc::new(GozdConfig)
    } else {
        Arc::new(NoConfig)
    }
}

/// goz.exe: `GOZ_GUI_GOZ_EXE` (tests), else beside the goz service's
/// gozd.exe (the build gozd runs), else on the PATH.
fn goz_exe() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("GOZ_GUI_GOZ_EXE") {
        return Some(PathBuf::from(p));
    }
    let beside = service_binary()
        .and_then(|bin| Some(bin.parent()?.join("goz.exe")))
        .filter(|p| p.is_file());
    beside.or_else(|| {
        std::env::var_os("PATH").and_then(|path| {
            std::env::split_paths(&path)
                .map(|dir| dir.join("goz.exe"))
                .find(|p| p.is_file())
        })
    })
}

/// The goz service's program, from its configuration.
fn service_binary() -> Option<PathBuf> {
    use crate::win::process::ServiceHandle;
    use windows_sys::Win32::System::Services::{SC_MANAGER_CONNECT, SERVICE_QUERY_CONFIG};
    // Each handle is closed as it drops: the service's, then the manager's.
    let scm = ServiceHandle::manager(SC_MANAGER_CONNECT)?;
    let svc = scm.service(goz_core::proto::SERVICE_NAME, SERVICE_QUERY_CONFIG)?;
    let text = svc.binary_path()?;
    Some(PathBuf::from(program_of(&text)))
}

/// The program of a service's command line: quoted, or up to `.exe`.
fn program_of(command: &str) -> &str {
    let c = command.trim();
    if let Some(rest) = c.strip_prefix('"') {
        return rest.split('"').next().unwrap_or(rest);
    }
    match c.to_ascii_lowercase().find(".exe") {
        Some(i) => &c[..i + 4],
        None => c.split(' ').next().unwrap_or(c),
    }
}

/// Runs `exe args` as administrator (Windows asks the user), hidden, and
/// waits for it: an error when the prompt was refused or it failed.
fn run_elevated(exe: &Path, args: &str) -> Result<(), String> {
    use crate::win::com::Apartment;
    use crate::win::shell::Execute;
    use windows_sys::Win32::Foundation::ERROR_CANCELLED;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;
    let shown = format!("{} {args}", exe.display());
    if crate::store::location::dry_run_instead("config-set", &[shown]) {
        return Err(crate::text::tr("a dry run: goz.exe was not run").into());
    }
    let file: Vec<u16> = exe.to_string_lossy().encode_utf16().collect();
    // COM for this thread (the page's own), for the rest of its life.
    let _com = Apartment::sta();
    let ran = win::shell::execute(&Execute {
        owner: core::ptr::null_mut(),
        verb: Some("runas"),
        file: &file,
        params: Some(args),
        dir: None,
        show: SW_HIDE,
        process: true,
    });
    let process = match ran {
        Ok(process) => process,
        Err(err) => {
            return Err(if err == ERROR_CANCELLED {
                crate::text::tr("the administrator prompt was cancelled").into()
            } else {
                crate::text::fmt(
                    "{} could not be run as administrator: {}",
                    &[
                        &exe.display(),
                        &std::io::Error::from_raw_os_error(err as i32),
                    ],
                )
            });
        }
    };
    let Some(process) = process else {
        return Ok(());
    };
    // The process handle is closed as it drops, once waited on.
    let done = process.wait(60_000);
    let code = process.exit_code().unwrap_or(1);
    match (done, code) {
        (false, _) => Err(crate::text::tr("goz.exe did not finish in a minute").into()),
        (true, 0) => Ok(()),
        (true, c) => Err(crate::text::fmt("goz.exe ended with code {}", &[&c])),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everythings_names_and_defaults() {
        let d = IndexConfig::default();
        let on: Vec<&str> = Key::ALL
            .into_iter()
            .filter(|&k| d.get(k))
            .map(Key::name)
            .collect();
        assert_eq!(
            on,
            [
                "fast_size_sort",
                "index_folder_size",
                "fast_date_modified_sort",
                "save_fat_index",
                "fat_low_priority"
            ]
        );
        for k in Key::ALL {
            assert_eq!(Key::named(k.name()), Some(k));
        }
        assert_eq!(Key::FastAttributesSort.needs(), Some(Key::IndexAttributes));
        assert_eq!(Key::FastSizeSort.needs(), None);
    }

    #[test]
    fn a_change_sets_only_what_differs() {
        let old = IndexConfig::from_pairs([("index_attributes", true), ("bogus", true)]);
        assert!(old.get(Key::IndexAttributes) && old.get(Key::IndexFolderSize));
        let mut new = old;
        assert!(old.change_to(&new).is_empty());
        new.set(Key::IndexAttributes, false);
        new.set(Key::FastExtensionSort, true);
        let change = old.change_to(&new);
        assert_eq!(
            change.pairs(),
            [("index_attributes", false), ("fast_extension_sort", true)]
        );
    }

    /// goz.exe reads back what it is given, whatever a folder is called.
    #[test]
    fn a_volumes_change_survives_the_command_line() {
        use goz_core::escompat::{Command, VolumesCommand, parse_command_line};
        let read = |args: &str| {
            let line = format!(r#""C:\Program Files\goz\goz.exe" -argv {args}"#);
            match parse_command_line(&line) {
                Ok(Command::Run(plan)) => plan.volumes,
                other => panic!("{line}: {other:?}"),
            }
        };
        let only =
            |folders: &[&str]| VolumeChange::Only(folders.iter().map(|&f| f.to_owned()).collect());
        for change in [
            VolumeChange::Choose(VolumeChoice::Include),
            VolumeChange::Choose(VolumeChoice::Exclude),
            VolumeChange::Choose(VolumeChoice::Auto),
            VolumeChange::Rescan,
            VolumeChange::Pause,
            VolumeChange::Resume,
            VolumeChange::Forget,
            only(&[
                "Photos",
                r"My docs\2026 é",
                "-n",
                "--config set x=1",
                "a=b, c",
            ]),
        ] {
            let want = VolumesCommand::Change {
                volume: "X:".into(),
                change: change.clone(),
            };
            assert_eq!(read(&volume_args("X:", &change).unwrap()), Some(want));
        }
        assert_eq!(
            volume_args("X:", &only(&[r"a b\"])).unwrap(),
            r#"--volumes only "X:" "a b""#
        );
        assert!(
            volume_args("X:", &only(&[]))
                .unwrap()
                .ends_with(r#"include "X:""#)
        );
        for bad in [r#"a" --volumes forget "X:"#, "a\nb", r"\"] {
            assert!(volume_args("X:", &only(&[bad])).is_err(), "{bad}");
        }
    }

    /// Several changes are one run of goz.exe, in an order in which no volume
    /// is unwanted between two requests that want it.
    #[test]
    fn several_changes_are_one_command() {
        use goz_core::escompat::{Command, GozdChange, parse_command_line};
        let old = IndexConfig::default();
        let mut new = old;
        new.set(Key::IndexFatVolumes, true);
        let config = old.change_to(&new);
        let choose = VolumeChange::Choose;
        let only = VolumeChange::Only(vec!["--config".into(), "a b".into()]);
        let mut all = Changes {
            config,
            volumes: Vec::new(),
        };
        assert_eq!(
            all.goz_args().unwrap(),
            "-argv --config set index_fat_volumes=1"
        );
        all.volumes = vec![
            ("X:".into(), choose(VolumeChoice::Auto)),
            ("Y:".into(), only.clone()),
            ("Z:".into(), choose(VolumeChoice::Exclude)),
        ];
        let line = format!("goz.exe {}", all.goz_args().unwrap());
        let Ok(Command::Run(plan)) = parse_command_line(&line) else {
            panic!("refused: {line}");
        };
        let volume = |volume: &str, change| GozdChange::Volume {
            volume: volume.into(),
            change,
        };
        assert_eq!(
            plan.changes,
            [
                volume("Y:", only),
                GozdChange::Config(config.to_gozd()),
                volume("X:", choose(VolumeChoice::Auto)),
                volume("Z:", choose(VolumeChoice::Exclude)),
            ]
        );
        let long = VolumeChange::Only(vec!["x".repeat(200); 200]);
        all.volumes.push(("V:".into(), long));
        assert!(all.goz_args().is_err());
    }

    /// The words are true of what gozd has, however the run ended.
    #[test]
    fn a_change_made_in_part_says_what_was_not() {
        let old = IndexConfig::default();
        let mut new = old;
        new.set(Key::FatLowPriority, false);
        new.rescan_hours = 24;
        let include = VolumeChange::Choose(VolumeChoice::Include);
        let all = Changes {
            config: old.change_to(&new),
            volumes: vec![("X:".into(), include.clone()), ("Y:".into(), include)],
        };
        let volumes = |choices: [VolumeChoice; 2]| -> Vec<Volume> {
            let volume = |(mount, choice): (&str, _)| Volume {
                fat: FatVolume {
                    mounts: vec![mount.into()],
                    attached: true,
                    choice,
                    ..FatVolume::default()
                },
                status: None,
            };
            [r"X:\", r"Y:\"]
                .into_iter()
                .zip(choices)
                .map(volume)
                .collect()
        };
        use VolumeChoice::{Auto, Include};
        let before = || Ok((old, volumes([Auto, Auto])));
        let failed = || Err("cancelled".to_owned());
        let said = |made, after| all.outcome(made, before(), after);
        assert_eq!(
            said(Ok(()), Ok((new, volumes([Include, Include])))),
            "gozd's index settings were changed"
        );
        assert_eq!(
            said(failed(), before()),
            "gozd's index settings were not changed: cancelled"
        );
        assert_eq!(
            said(failed(), Ok((old, volumes([Include, Auto])))),
            "Some of gozd's index settings were changed, but not fat_low_priority, \
             fat_rescan_hours, Y:: cancelled"
        );
        // Only the answer was lost.
        assert_eq!(
            said(failed(), Ok((new, volumes([Include, Include])))),
            "gozd's index settings were changed"
        );
        assert_eq!(
            said(Ok(()), before()),
            "gozd's index settings were not changed: \
             gozd kept fat_low_priority, fat_rescan_hours as it was"
        );
    }

    /// The pages of one Apply ask once, for all of them, when the last has
    /// added its changes; a button's change is made by itself.
    #[test]
    fn one_apply_is_one_change() {
        #[derive(Default)]
        struct Asked(Mutex<Vec<Changes>>);
        impl IndexSettings for Asked {
            fn get(&self) -> Result<IndexConfig, String> {
                Err(String::new())
            }
            fn volumes(&self) -> Result<Vec<Volume>, String> {
                Err(String::new())
            }
            fn change(&self, changes: &Changes) -> String {
                self.0.lock().unwrap().push(changes.clone());
                "said".into()
            }
        }
        let asked = Asked::default();
        let of_key = |key| {
            let old = IndexConfig::default();
            let mut new = old;
            new.set(key, !old.get(key));
            old.change_to(&new)
        };
        let (one, two) = (Key::IndexAttributes, Key::SaveFatIndex);
        let volume = vec![("X:".to_owned(), VolumeChange::Rescan)];
        std::thread::scope(|scope| {
            let apply = applying();
            for changes in [
                Changes {
                    config: of_key(one),
                    ..Changes::default()
                },
                Changes {
                    config: of_key(two),
                    volumes: volume.clone(),
                },
            ] {
                let batch = add(changes);
                let asked = &asked;
                scope.spawn(move || assert_eq!(batch.make(asked), "said"));
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert!(asked.0.lock().unwrap().is_empty(), "not whole yet");
            drop(apply);
        });
        let alone = Changes {
            volumes: volume.clone(),
            ..Changes::default()
        };
        add(alone.clone()).make(&asked);
        let asked = asked.0.into_inner().unwrap();
        let mut both = of_key(one);
        both.on[two.at()] = of_key(two).on[two.at()];
        let both = Changes {
            config: both,
            volumes: volume,
        };
        assert_eq!(asked, [both, alone]);
    }

    #[test]
    fn an_old_gozd_says_why() {
        // A gozd that lists no "config" (v0.6.0): the page says why.
        let s: Arc<dyn IndexSettings> = Arc::new(NoConfig);
        assert!(s.get().is_err());
        assert!(s.volumes().is_err());
    }

    #[test]
    fn the_source_follows_the_config_feature() {
        // No gozd greeted in the test: no "config", the old gozd's source.
        if !crate::client::has_feature("config") {
            assert!(source().get().is_err());
        }
    }

    #[test]
    fn a_change_goes_to_gozd_and_to_goz_exe_in_everythings_names() {
        let old = IndexConfig::default();
        let mut new = old;
        new.set(Key::IndexAttributes, true);
        new.set(Key::FastSizeSort, false);
        new.rescan_hours = 24;
        let change = old.change_to(&new);
        let c = change.to_gozd();
        assert_eq!(c.index_attributes, Some(true));
        assert_eq!(c.fast_size_sort, Some(false));
        assert_eq!(c.index_date_created, None);
        assert_eq!(
            change.goz_args(),
            "--config set fast_size_sort=0 index_attributes=1 fat_rescan_hours=24"
        );
        // gozd's answer reads back by the same names.
        let now = goz_core::proto::IndexConfig::default().with(&c);
        assert_eq!(now.fat_rescan_hours, 24);
        let back = IndexConfig::from_pairs(now.entries());
        assert_eq!(new.change_to(&back).pairs(), []);
    }

    #[test]
    fn a_services_program_is_read_from_its_command_line() {
        assert_eq!(
            program_of(r#""C:\Program Files\goz\gozd.exe" run"#),
            r"C:\Program Files\goz\gozd.exe"
        );
        assert_eq!(program_of(r"C:\goz\gozd.exe run"), r"C:\goz\gozd.exe");
        assert_eq!(program_of(r"C:\goz\gozd"), r"C:\goz\gozd");
    }
}
