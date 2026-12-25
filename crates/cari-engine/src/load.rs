//! Loading every volume's index: from its saved file, caught up through the
//! USN journal, or rebuilt by a scan or a folder walk.
//!
//! | Volume | Saved index | Action | Result |
//! |---|---|---|---|
//! | NTFS, elevated | same journal, position still held | load, apply the journal, save after a large catch-up | `Fast` |
//! | NTFS, elevated | anything else, or `force_rescan` | journal position, then `$MFT` scan (USN enumeration + stat if that fails), save | `Fast` |
//! | other, or not elevated | present (same serial and root) | load | `Slow`, stale |
//! | other, or not elevated | absent, or `force_rescan` | walk the folders, save | `Slow` |
//!
//! **Order on a rescan.** The journal position is read *before* the scan and
//! stored with its result. A change made while the scan runs may or may not
//! be in the scan, but it is always after that position, so the next
//! catch-up replays it; applying a journal record twice is harmless
//! (`apply_usn` is idempotent). Taking the position after the scan would
//! lose such changes for good.
//!
//! **Saving after a catch-up.** Rewriting a large index costs seconds, so a
//! catch-up saves only when it applied at least [`SAVE_AFTER_RECORDS`]
//! records, or when the saved position is so far behind that the journal
//! might discard it before the next run (more than half the journal's
//! maximum size). Otherwise the next run replays the same records again.
//! Rescans and walks always save.
//!
//! The hidden-path bitsets are not computed here: they are a snapshot of the
//! index, so the caller builds them after loading, from
//! [`LoadedVolume::index`].

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{PoisonError, RwLock};
use std::time::SystemTime;

use cari_core::VolumeIndex;
use cari_core::model::{FsKind, Meta, RawEntry, UsnState, VolumeInfo};
use cari_core::persist;
use cari_ntfs::journal::{self, JournalState, UsnError};
use cari_ntfs::usn::{PendingRenames, UsnRecord, apply_usn};
use cari_ntfs::volume::{NtfsVolume, VolumeDesc, list_volumes};
use rayon::prelude::*;

pub use cari_core::i18n::LoadWarning;

use crate::paths;
use crate::settings::Settings;

/// Frn of the root of a walked volume (`cari_fallback::walk`).
const WALK_ROOT_FRN: u64 = 1;
/// A catch-up that applied this many records saves the index.
pub const SAVE_AFTER_RECORDS: usize = 5_000;
/// Distance treated as "half the journal" when its size is unknown.
const UNKNOWN_HALF_JOURNAL: u64 = 16 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Read from the `$MFT` and kept current by the USN journal.
    Fast,
    /// Built by walking the folders; may be out of date.
    Slow,
}

pub struct LoadedVolume {
    pub index: VolumeIndex,
    pub mode: Mode,
    /// The index was loaded as saved, without catching up: changes since it
    /// was saved are missing.
    pub stale: bool,
    /// Saving the index failed. The index in memory is complete; the file
    /// keeps its previous contents (or is absent), so the next run catches
    /// up from the older file or rescans.
    pub save_error: Option<io::Error>,
    /// Problems that did not stop loading but degrade it, for the user: the
    /// journal could not be read (every run will rescan), the volume could
    /// not be opened for the fast path (it was walked instead), or the root
    /// could not be listed (the saved index was kept).
    pub warnings: Vec<LoadWarning>,
    /// The index file this index was read from, or saved to; `None` when
    /// neither (not saved, or the save failed).
    pub index_file: Option<PathBuf>,
    /// Read from another folder's index file (`also_read`: the elevated
    /// indexer's protected folder). It holds what that indexer read from
    /// the `$MFT`, so it must never be saved to this folder, which the user
    /// can write: only a walk that replaces it may be ([`Volume::borrowed`]).
    ///
    /// [`Volume::borrowed`]: crate::service::Volume::borrowed
    pub borrowed: bool,
}

#[derive(thiserror::Error, Debug)]
pub enum LoadError {
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("scanning the volume failed: {0}")]
    Scan(String),
    #[error("the volume root cannot be read: {0}")]
    RootUnreadable(io::Error),
    /// Given up on request ([`load_root_with`]'s `cancel`).
    #[error("cancelled")]
    Cancelled,
}

/// How a load may be stopped and whether it saves what it built.
#[derive(Clone, Copy)]
struct Ctl<'a> {
    /// Set: stop as soon as possible, save nothing, return
    /// [`LoadError::Cancelled`].
    cancel: &'a AtomicBool,
    /// Write the index file (a live rescan saves after its swap instead).
    save: bool,
    /// Another folder whose index files may be read, never written: the
    /// newer of the two saved indexes is used on the slow path.
    also_read: Option<&'a Path>,
}

static NEVER: AtomicBool = AtomicBool::new(false);

impl Ctl<'_> {
    const PLAIN: Ctl<'static> = Ctl {
        cancel: &NEVER,
        save: true,
        also_read: None,
    };

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// `path` when a save just written there succeeded.
    fn saved_to(&self, path: &Path, save_error: &Option<io::Error>) -> Option<PathBuf> {
        (self.save && !self.cancelled() && save_error.is_none()).then(|| path.to_path_buf())
    }

    /// Saves `ix` unless told not to; `None` when not saved or saved.
    fn save(&self, ix: &VolumeIndex, path: &Path) -> Option<io::Error> {
        if self.save && !self.cancelled() {
            persist::save(ix, path).err()
        } else {
            None
        }
    }
}

/// What the fast path needs from an NTFS volume. Implemented by
/// [`NtfsVolume`]; tests use a fake.
pub trait VolumeSource: Sync {
    fn info(&self) -> VolumeInfo;
    /// Every entry, from the `$MFT`; an error once `cancel` is set.
    fn scan(&self, cancel: &AtomicBool) -> Result<Vec<RawEntry>, String>;
    /// Every entry, names and parents only, when [`VolumeSource::scan`]
    /// fails.
    fn enumerate(&self) -> Result<Vec<RawEntry>, String>;
    fn journal(&self) -> Result<JournalState, UsnError>;
    fn read(&self, from: UsnState) -> Result<(UsnState, Vec<UsnRecord>), UsnError>;
    fn stat(&self, frn: u64) -> Option<Meta>;
}

impl VolumeSource for NtfsVolume {
    fn info(&self) -> VolumeInfo {
        NtfsVolume::info(self)
    }

    fn scan(&self, cancel: &AtomicBool) -> Result<Vec<RawEntry>, String> {
        self.scan_mft_cancellable(&|_, _| {}, cancel)
            .map(|(entries, _)| entries)
            .map_err(|e| e.to_string())
    }

    fn enumerate(&self) -> Result<Vec<RawEntry>, String> {
        self.enum_usn_data().map_err(|e| e.to_string())
    }

    fn journal(&self) -> Result<JournalState, UsnError> {
        journal::query_state(self)
    }

    fn read(&self, from: UsnState) -> Result<(UsnState, Vec<UsnRecord>), UsnError> {
        journal::read(self, from, false)
    }

    fn stat(&self, frn: u64) -> Option<Meta> {
        self.stat_by_frn(frn)
    }
}

/// Loads one volume; see the module table. Index files live in
/// [`paths::data_dir`].
pub fn load_volume(
    desc: &VolumeDesc,
    elevated: bool,
    force_rescan: bool,
) -> Result<LoadedVolume, LoadError> {
    load_volume_in(desc, &paths::data_dir()?, elevated, force_rescan)
}

/// Test-only override of the volumes: folders separated as in `PATH`. When
/// set, [`load_all`] indexes these folders instead of the mounted volumes,
/// always by walking them (slow mode), so tests never touch a real volume.
/// Empty entries are ignored; set but naming no folder, it loads nothing and
/// reports an error, never the real volumes. It is not a user setting.
pub const ROOTS_ENV: &str = "CARI_ROOTS";

/// Volumes and folders the user left out of the index (`settings.toml`),
/// for the whole process. Set by the indexer from its settings; nothing is
/// excluded until then.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Exclusions {
    /// Roots as volumes are indexed under (`D:\`); case and a missing
    /// trailing backslash are ignored.
    pub volumes: Vec<String>,
    /// Folders left out of walks, with everything below them (whole
    /// components, ignoring case).
    pub folders: Vec<PathBuf>,
}

static EXCLUSIONS: RwLock<Exclusions> = RwLock::new(Exclusions {
    volumes: Vec::new(),
    folders: Vec::new(),
});

/// Replaces the exclusions used by later loads, walks and volume polls.
pub fn set_exclusions(e: Exclusions) {
    *EXCLUSIONS.write().unwrap_or_else(PoisonError::into_inner) = e;
}

/// The excluded folders, for a walk.
pub fn excluded_folders() -> Vec<PathBuf> {
    EXCLUSIONS
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .folders
        .clone()
}

/// Whether the volume indexed under `root` is excluded.
pub fn is_volume_excluded(root: &str) -> bool {
    let key = |r: &str| r.trim().trim_end_matches('\\').to_lowercase();
    let root = key(root);
    EXCLUSIONS
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .volumes
        .iter()
        .any(|v| key(v) == root)
}

/// Whether `path` is `base` or lies below it: whole components, ignoring
/// case and trailing backslashes (`C:\data` is not below `C:\dat`).
pub fn path_at_or_under(path: &str, base: &str) -> bool {
    let p = path.trim_end_matches('\\').to_lowercase();
    let b = base.trim_end_matches('\\').to_lowercase();
    p == b
        || p.strip_prefix(&b)
            .is_some_and(|rest| rest.starts_with('\\'))
}

/// Whether `path` is an excluded folder or lies below one.
pub fn is_path_excluded(path: &Path) -> bool {
    let path = path.to_string_lossy();
    EXCLUSIONS
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .folders
        .iter()
        .any(|f| path_at_or_under(&path, &f.to_string_lossy()))
}

/// Reads the settings in `data_dir` and makes their exclusions the
/// process's (every role calls this before loading: indexer, UI local
/// mode, command line). Returns the settings and the warning of an
/// unusable file (the defaults are used then).
pub fn apply_settings(data_dir: &Path) -> (Settings, Option<String>) {
    apply_settings_for(data_dir, false)
}

/// [`apply_settings`], with the file read safely when `elevated`
/// ([`Settings::load_for`]).
pub fn apply_settings_for(data_dir: &Path, elevated: bool) -> (Settings, Option<String>) {
    let (settings, warning) = Settings::load_for(data_dir, elevated);
    set_exclusions(exclusions_of(&settings));
    (settings, warning)
}

/// The exclusions of `s`. Folders are resolved to their full long names
/// (an 8.3 or relative path would otherwise match nothing); one that does
/// not exist is kept as an absolute path.
pub fn exclusions_of(s: &Settings) -> Exclusions {
    let folders = s
        .excluded_folder_paths()
        .iter()
        .filter_map(|p| resolve_folder(p))
        .collect();
    let volumes = s
        .excluded_volumes
        .iter()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .collect();
    Exclusions { volumes, folders }
}

fn resolve_folder(p: &Path) -> Option<PathBuf> {
    match std::fs::canonicalize(p) {
        Ok(full) => Some(strip_verbatim(&full)),
        Err(_) => std::path::absolute(p).ok(),
    }
}

/// `\\?\C:\x` → `C:\x`, `\\?\UNC\srv\share` → `\\srv\share`.
fn strip_verbatim(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p.to_path_buf()
    }
}

/// Loads every mounted volume in parallel, or the folders in
/// [`ROOTS_ENV`] when it is set, less the excluded ones
/// ([`set_exclusions`]). A volume that fails is reported with its root and
/// does not stop the others.
pub fn load_all(force_rescan: bool) -> (Vec<LoadedVolume>, Vec<(String, LoadError)>) {
    let dir = match paths::data_dir() {
        Ok(dir) => dir,
        Err(e) => return (Vec::new(), vec![("data folder".to_string(), e.into())]),
    };
    load_all_with(&dir, std::env::var_os(ROOTS_ENV), force_rescan)
}

/// [`load_all`] with index files in `data_dir` and `roots_env` as the value
/// of [`ROOTS_ENV`].
fn load_all_with(
    data_dir: &Path,
    roots_env: Option<OsString>,
    force_rescan: bool,
) -> (Vec<LoadedVolume>, Vec<(String, LoadError)>) {
    match roots_env {
        Some(env) => load_roots_in(data_dir, &roots_from(&env), force_rescan),
        None => load_all_in(data_dir, force_rescan),
    }
}

/// [`load_all`] with index files in `data_dir`, giving up with
/// [`LoadError::Cancelled`] (saving nothing) once `cancel` is set, and
/// writing index files only when `save` (the indexer's reindex leaves the
/// writing to the live saver, so one writer owns the files).
pub fn load_all_at(
    data_dir: &Path,
    force_rescan: bool,
    cancel: &AtomicBool,
    save: bool,
) -> (Vec<LoadedVolume>, Vec<(String, LoadError)>) {
    load_all_ctl(
        data_dir,
        force_rescan,
        Ctl {
            cancel,
            save,
            also_read: None,
        },
    )
}

/// [`load_all`] with index files in `data_dir` that also reads those in
/// `also_read` (never writing there): where a volume is loaded from its
/// saved index as it is (slow mode), the newer of the two files is used.
/// The unelevated command line passes the elevated indexer's folder, whose
/// files it may read, while that indexer is not running.
/// `cancel` stops it as [`load_all_at`]'s does.
///
/// Both first remove the temporary files that interrupted saves left in
/// `data_dir` (never in `also_read`). An elevated caller passes only its
/// protected folder.
pub fn load_all_also_reading(
    data_dir: &Path,
    also_read: &Path,
    force_rescan: bool,
    cancel: &AtomicBool,
) -> (Vec<LoadedVolume>, Vec<(String, LoadError)>) {
    load_all_ctl(
        data_dir,
        force_rescan,
        Ctl {
            cancel,
            save: true,
            also_read: Some(also_read),
        },
    )
}

fn load_all_ctl(
    data_dir: &Path,
    force_rescan: bool,
    ctl: Ctl,
) -> (Vec<LoadedVolume>, Vec<(String, LoadError)>) {
    persist::remove_stale_tmp(data_dir, &cari_win::process_alive, SystemTime::now());
    match std::env::var_os(ROOTS_ENV) {
        Some(env) => load_roots_ctl(data_dir, &roots_from(&env), force_rescan, ctl),
        None => match list_volumes() {
            Ok(v) => load_each(data_dir, &v, cari_win::is_elevated(), force_rescan, ctl),
            Err(e) => (Vec::new(), vec![("volumes".to_string(), e.into())]),
        },
    }
}

/// The folders named in a [`ROOTS_ENV`] value, without empty or blank
/// entries (`"X;"` splits into `X` and an empty path, which would resolve
/// to the current drive's root).
fn roots_from(env: &OsStr) -> Vec<PathBuf> {
    std::env::split_paths(env)
        .filter(|p| !p.to_string_lossy().trim().is_empty())
        .collect()
}

/// [`load_all`] with index files in `data_dir`, for the mounted volumes.
pub fn load_all_in(
    data_dir: &Path,
    force_rescan: bool,
) -> (Vec<LoadedVolume>, Vec<(String, LoadError)>) {
    let volumes = match list_volumes() {
        Ok(v) => v,
        Err(e) => return (Vec::new(), vec![("volumes".to_string(), e.into())]),
    };
    load_each(
        data_dir,
        &volumes,
        cari_win::is_elevated(),
        force_rescan,
        Ctl::PLAIN,
    )
}

/// Loads the one volume indexed under `root` (as [`LoadedVolume::index`]
/// records it), with index files in `data_dir`: the mounted volume with
/// that root, fast when this process is elevated, or else the folder `root`
/// walked as a volume, as for [`ROOTS_ENV`] (always so when that variable
/// is set). Used for a volume plugged in while running, and to rebuild one
/// whose journal broke (`force_rescan`).
pub fn load_root_in(
    data_dir: &Path,
    root: &str,
    force_rescan: bool,
) -> Result<LoadedVolume, LoadError> {
    load_root_with(data_dir, root, force_rescan, &NEVER, true)
}

/// [`load_root_in`] that gives up with [`LoadError::Cancelled`] (and saves
/// nothing) once `cancel` is set, and writes the index file only when
/// `save` (a live rescan saves after swapping the result in).
pub fn load_root_with(
    data_dir: &Path,
    root: &str,
    force_rescan: bool,
    cancel: &AtomicBool,
    save: bool,
) -> Result<LoadedVolume, LoadError> {
    let ctl = Ctl {
        cancel,
        save,
        also_read: None,
    };
    if std::env::var_os(ROOTS_ENV).is_none()
        && let Some(desc) = mounted(root)
    {
        return load_volume_ctl(&desc, data_dir, cari_win::is_elevated(), force_rescan, ctl);
    }
    let desc = folder_desc(Path::new(root))?;
    load_volume_ctl(&desc, data_dir, false, force_rescan, ctl)
}

/// The mounted volume indexed under `root`, if any.
fn mounted(root: &str) -> Option<VolumeDesc> {
    list_volumes()
        .ok()?
        .into_iter()
        .find(|d| volume_root(d).eq_ignore_ascii_case(root))
}

/// The roots volumes are indexed under: those of the mounted volumes, or
/// the folders in [`ROOTS_ENV`] when it is set (never the real volumes
/// then), less the excluded ones ([`set_exclusions`]).
pub fn mounted_roots() -> io::Result<Vec<String>> {
    if let Some(env) = std::env::var_os(ROOTS_ENV) {
        return roots_from(&env)
            .iter()
            .map(|r| folder_desc(r).map(|d| volume_root(&d)))
            .filter(|r| !r.as_ref().is_ok_and(|r| is_volume_excluded(r)))
            .collect();
    }
    Ok(list_volumes()?
        .iter()
        .map(volume_root)
        .filter(|r| !is_volume_excluded(r))
        .collect())
}

/// What to pass to `NtfsVolume::open` for the volume indexed under `root`:
/// the root itself for a drive letter, else the volume's GUID path (a
/// folder mount point cannot be opened as a volume).
pub fn ntfs_open_root(root: &str) -> String {
    if is_drive_root(root) {
        return root.to_string();
    }
    mounted(root).map_or_else(|| root.to_string(), |d| d.guid_path)
}

/// [`load_all`] with index files in `data_dir`, for `roots` walked as if
/// each were a volume (see [`ROOTS_ENV`]).
pub fn load_roots_in(
    data_dir: &Path,
    roots: &[PathBuf],
    force_rescan: bool,
) -> (Vec<LoadedVolume>, Vec<(String, LoadError)>) {
    load_roots_ctl(data_dir, roots, force_rescan, Ctl::PLAIN)
}

fn load_roots_ctl(
    data_dir: &Path,
    roots: &[PathBuf],
    force_rescan: bool,
    ctl: Ctl,
) -> (Vec<LoadedVolume>, Vec<(String, LoadError)>) {
    if roots.is_empty() {
        let e = io::Error::new(io::ErrorKind::InvalidInput, "names no folder");
        return (Vec::new(), vec![(ROOTS_ENV.to_string(), e.into())]);
    }
    let mut volumes = Vec::new();
    let mut bad = Vec::new();
    for r in roots {
        match folder_desc(r) {
            Ok(d) => volumes.push(d),
            Err(e) => bad.push((r.display().to_string(), e.into())),
        }
    }
    let (loaded, mut errors) = load_each(data_dir, &volumes, false, force_rescan, ctl);
    errors.append(&mut bad);
    (loaded, errors)
}

fn load_each(
    data_dir: &Path,
    volumes: &[VolumeDesc],
    elevated: bool,
    force_rescan: bool,
    ctl: Ctl,
) -> (Vec<LoadedVolume>, Vec<(String, LoadError)>) {
    let results: Vec<(String, Result<LoadedVolume, LoadError>)> = volumes
        .par_iter()
        .filter(|d| !is_volume_excluded(&volume_root(d)))
        .map(|d| {
            let r = load_volume_ctl(d, data_dir, elevated, force_rescan, ctl);
            (volume_root(d), r)
        })
        .collect();
    let mut loaded = Vec::new();
    let mut errors = Vec::new();
    for (root, r) in results {
        match r {
            Ok(v) => loaded.push(v),
            Err(e) => errors.push((root, e)),
        }
    }
    (loaded, errors)
}

/// A folder described as a volume: its absolute path with a trailing
/// backslash is the root, and the serial (which names the index file) is a
/// hash of that path, ignoring case. An error when the path cannot be made
/// absolute (an empty path, for one).
fn folder_desc(folder: &Path) -> io::Result<VolumeDesc> {
    if folder.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty folder path",
        ));
    }
    let mut root = std::path::absolute(folder)?.display().to_string();
    if !root.ends_with('\\') {
        root.push('\\');
    }
    // FNV-1a, 32 bits: stable across runs and builds.
    let serial = root.to_lowercase().bytes().fold(0x811C_9DC5_u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    });
    Ok(VolumeDesc {
        guid_path: root.clone(),
        mount_points: vec![root],
        serial,
        fs_name: "folder".into(),
        removable: false,
    })
}

fn load_volume_in(
    desc: &VolumeDesc,
    data_dir: &Path,
    elevated: bool,
    force_rescan: bool,
) -> Result<LoadedVolume, LoadError> {
    load_volume_ctl(desc, data_dir, elevated, force_rescan, Ctl::PLAIN)
}

fn load_volume_ctl(
    desc: &VolumeDesc,
    data_dir: &Path,
    elevated: bool,
    force_rescan: bool,
    ctl: Ctl,
) -> Result<LoadedVolume, LoadError> {
    let open =
        |root: &str| -> io::Result<Box<dyn VolumeSource>> { Ok(Box::new(NtfsVolume::open(root)?)) };
    let walk = |root: &Path| walk_root(root, ctl.cancel);
    load_volume_with_ctl(desc, data_dir, elevated, force_rescan, &open, &walk, ctl)
}

/// [`load_volume_in`] with the volume opener and the walker passed in.
#[cfg(test)]
fn load_volume_with(
    desc: &VolumeDesc,
    data_dir: &Path,
    elevated: bool,
    force_rescan: bool,
    open: &dyn Fn(&str) -> io::Result<Box<dyn VolumeSource>>,
    walk: &dyn Fn(&Path) -> io::Result<Vec<RawEntry>>,
) -> Result<LoadedVolume, LoadError> {
    load_volume_with_ctl(
        desc,
        data_dir,
        elevated,
        force_rescan,
        open,
        walk,
        Ctl::PLAIN,
    )
}

fn load_volume_with_ctl(
    desc: &VolumeDesc,
    data_dir: &Path,
    elevated: bool,
    force_rescan: bool,
    open: &dyn Fn(&str) -> io::Result<Box<dyn VolumeSource>>,
    walk: &dyn Fn(&Path) -> io::Result<Vec<RawEntry>>,
    ctl: Ctl,
) -> Result<LoadedVolume, LoadError> {
    let path = paths::index_path_in(data_dir, desc.serial);
    let root = volume_root(desc);
    let mut warnings = Vec::new();
    if elevated && desc.fs_name.eq_ignore_ascii_case("NTFS") {
        // A folder-only mount is opened through its GUID path, but its index
        // records the mount point, as a walked one would.
        let open_root = if is_drive_root(&root) {
            root.clone()
        } else {
            desc.guid_path.clone()
        };
        match open(&open_root) {
            Ok(vol) => {
                let mut info = vol.info();
                info.root = root;
                return load_fast_ctl(vol.as_ref(), info, &path, force_rescan, ctl);
            }
            // Locked, or access refused: the walk still works.
            Err(e) => warnings.push(LoadWarning::FastModeUnavailable {
                detail: e.to_string(),
            }),
        }
    }
    let info = walk_info(desc);
    let walk_from = PathBuf::from(&info.root);
    let mut loaded = load_slow_ctl(info, &path, force_rescan, &|| walk(&walk_from), ctl)?;
    warnings.append(&mut loaded.warnings);
    loaded.warnings = warnings;
    Ok(loaded)
}

/// `cari_fallback::walk`, but an error when the root itself cannot be
/// listed (the walk then returns the root alone, as it does for an empty
/// volume).
fn walk_root(root: &Path, cancel: &AtomicBool) -> io::Result<Vec<RawEntry>> {
    let entries = cari_fallback::walk_cancellable(root, &excluded_folders(), cancel);
    if entries.len() > 1 {
        return Ok(entries);
    }
    match std::fs::read_dir(root)?.next() {
        None => Ok(entries),
        Some(_) => Err(io::Error::other("the root could not be listed")),
    }
}

fn is_drive_root(root: &str) -> bool {
    let b = root.as_bytes();
    b.len() == 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\'
}

/// Fast path: catch up a saved index, or rescan. `info` is what the index
/// records about the volume (its root may differ from `src.info()`).
#[cfg(test)]
fn load_fast_with(
    src: &dyn VolumeSource,
    info: VolumeInfo,
    path: &Path,
    force_rescan: bool,
) -> Result<LoadedVolume, LoadError> {
    load_fast_ctl(src, info, path, force_rescan, Ctl::PLAIN)
}

fn load_fast_ctl(
    src: &dyn VolumeSource,
    info: VolumeInfo,
    path: &Path,
    force_rescan: bool,
    ctl: Ctl,
) -> Result<LoadedVolume, LoadError> {
    if !force_rescan
        && let Ok(mut ix) = persist::load(path)
        && ix.info() == &info
        && let Ok(save) = catch_up(src, &mut ix)
    {
        if ctl.cancelled() {
            return Err(LoadError::Cancelled);
        }
        let save_error = if save { ctl.save(&ix, path) } else { None };
        return Ok(LoadedVolume {
            index: ix,
            mode: Mode::Fast,
            stale: false,
            save_error,
            warnings: Vec::new(),
            index_file: Some(path.to_path_buf()),
            borrowed: false,
        });
    }
    rescan(src, info, path, ctl)
}

/// Applies the journal records written since `ix.usn` and moves `ix.usn`
/// on. Returns whether the index should be saved (see the module docs).
///
/// Reads stop at the journal's end as it was when catching up began, so a
/// volume that never stops changing cannot keep this going; later changes
/// wait for the next catch-up.
fn catch_up(src: &dyn VolumeSource, ix: &mut VolumeIndex) -> Result<bool, UsnError> {
    let saved = ix.usn.clone().ok_or(UsnError::NotActive)?;
    let end = src.journal()?;
    if end.journal_id != saved.journal_id {
        return Err(UsnError::Reset);
    }
    // Reading from below the oldest record silently starts at the oldest:
    // the records in between are lost.
    if saved.next_usn < end.first_usn {
        return Err(UsnError::Truncated);
    }
    let mut state = saved.clone();
    let mut pending = PendingRenames::default();
    let mut applied = 0;
    while state.next_usn < end.next_usn {
        let (next, records) = src.read(state.clone())?;
        if next.journal_id != state.journal_id {
            return Err(UsnError::Reset);
        }
        if !records.is_empty() {
            apply_usn(ix, &records, &mut |frn| src.stat(frn), &mut pending);
            applied += records.len();
        }
        let moved = next.next_usn > state.next_usn;
        state = next;
        if records.is_empty() || !moved {
            break;
        }
    }
    ix.usn = Some(state);
    let half_journal = end.max_size.map_or(UNKNOWN_HALF_JOURNAL, |m| m / 2);
    let behind = u64::try_from(end.next_usn.saturating_sub(saved.next_usn)).unwrap_or(0);
    Ok(applied >= SAVE_AFTER_RECORDS || behind > half_journal)
}

/// A full scan. The journal position is read first; see the module docs.
/// Without a journal the index has no position, the next run rescans, and a
/// warning says why.
fn rescan(
    src: &dyn VolumeSource,
    info: VolumeInfo,
    path: &Path,
    ctl: Ctl,
) -> Result<LoadedVolume, LoadError> {
    let mut warnings = Vec::new();
    let usn = match src.journal() {
        Ok(j) => Some(j.position()),
        Err(e) => {
            warnings.push(LoadWarning::JournalUnavailable {
                detail: e.to_string(),
            });
            None
        }
    };
    let raws = match src.scan(ctl.cancel) {
        Ok(raws) => raws,
        // Enumerating would do the work the caller just gave up on.
        Err(_) if ctl.cancelled() => return Err(LoadError::Cancelled),
        Err(_) => {
            let mut raws = src.enumerate().map_err(LoadError::Scan)?;
            fill_meta(src, &mut raws);
            raws
        }
    };
    if ctl.cancelled() {
        return Err(LoadError::Cancelled);
    }
    let mut ix = VolumeIndex::build(info, raws);
    ix.usn = usn;
    let save_error = ctl.save(&ix, path);
    Ok(LoadedVolume {
        index_file: ctl.saved_to(path, &save_error),
        borrowed: false,
        index: ix,
        mode: Mode::Fast,
        stale: false,
        save_error,
        warnings,
    })
}

/// Sizes and times for entries that came without them, read in parallel.
/// An entry that cannot be read keeps zeros.
fn fill_meta(src: &dyn VolumeSource, raws: &mut [RawEntry]) {
    raws.par_iter_mut().for_each(|r| {
        if let Some(m) = src.stat(r.frn) {
            r.size = m.size;
            r.mtime = m.mtime;
            r.ctime = m.ctime;
            r.attrs = m.attrs;
            r.is_dir = m.is_dir;
        }
    });
}

/// Slow path: the saved index as it is, or a fresh walk. `walk` returns an
/// error when the root cannot be listed.
#[cfg(test)]
fn load_slow_with(
    info: VolumeInfo,
    path: &Path,
    force_rescan: bool,
    walk: &dyn Fn() -> io::Result<Vec<RawEntry>>,
) -> Result<LoadedVolume, LoadError> {
    load_slow_ctl(info, path, force_rescan, walk, Ctl::PLAIN)
}

fn load_slow_ctl(
    info: VolumeInfo,
    path: &Path,
    force_rescan: bool,
    walk: &dyn Fn() -> io::Result<Vec<RawEntry>>,
    ctl: Ctl,
) -> Result<LoadedVolume, LoadError> {
    let saved = saved_index(&info, path, ctl.also_read);
    let stale = |(index, file): (VolumeIndex, PathBuf), warnings| LoadedVolume {
        index,
        mode: Mode::Slow,
        stale: true,
        save_error: None,
        warnings,
        borrowed: file.as_path() != path,
        index_file: Some(file),
    };
    if !force_rescan && let Some(found) = saved {
        return Ok(stale(found, Vec::new()));
    }
    let walked = walk();
    if ctl.cancelled() {
        return Err(LoadError::Cancelled);
    }
    let raws = match walked {
        Ok(raws) => raws,
        // Never replace a good index with an empty one.
        Err(e) => {
            let warning = LoadWarning::RootUnreadable {
                detail: e.to_string(),
            };
            return saved
                .map(|found| stale(found, vec![warning]))
                .ok_or(LoadError::RootUnreadable(e));
        }
    };
    let ix = VolumeIndex::build(info, raws);
    let save_error = ctl.save(&ix, path);
    Ok(LoadedVolume {
        index_file: ctl.saved_to(path, &save_error),
        borrowed: false,
        index: ix,
        mode: Mode::Slow,
        stale: false,
        save_error,
        warnings: Vec::new(),
    })
}

/// The saved index of the volume `info` describes: the file at `path`, or
/// the file of the same name in `also_read`, the newer first. The file is
/// named after the serial; the root must match too, or its paths would
/// point at another drive letter. A file that does not load or match gives
/// way to the other. Returns the index and the file it was read from.
fn saved_index(
    info: &VolumeInfo,
    path: &Path,
    also_read: Option<&Path>,
) -> Option<(VolumeIndex, PathBuf)> {
    let mut files = vec![path.to_path_buf()];
    if let (Some(dir), Some(name)) = (also_read, path.file_name()) {
        files.push(dir.join(name));
    }
    let modified = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    // Newest first; a file whose time is unknown last.
    files.sort_by_key(|p| std::cmp::Reverse(modified(p)));
    files.into_iter().find_map(|p| {
        persist::load(&p)
            .ok()
            .filter(|ix| ix.info().serial == info.serial && ix.info().root == info.root)
            .map(|ix| (ix, p))
    })
}

/// The root a volume is indexed under: its first drive letter, else its
/// first mount point.
fn volume_root(desc: &VolumeDesc) -> String {
    desc.mount_points
        .iter()
        .find(|m| is_drive_root(m))
        .or(desc.mount_points.first())
        .cloned()
        .unwrap_or_else(|| desc.guid_path.clone())
}

/// What a walked volume's index records about it.
fn walk_info(desc: &VolumeDesc) -> VolumeInfo {
    let fs = if desc.fs_name.eq_ignore_ascii_case("NTFS") {
        FsKind::Ntfs
    } else {
        FsKind::Other(desc.fs_name.clone())
    };
    VolumeInfo {
        serial: desc.serial,
        root: volume_root(desc),
        fs,
        root_frn: WALK_ROOT_FRN,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;

    const FILE_CREATE: u32 = 0x100;
    const CLOSE: u32 = 0x8000_0000;

    #[test]
    fn path_at_or_under_is_component_aware() {
        assert!(path_at_or_under(r"C:\data", r"C:\data"));
        assert!(path_at_or_under(r"c:\DATA\x\y.txt", r"C:\data\"));
        assert!(path_at_or_under(r"C:\x", r"C:\"));
        assert!(!path_at_or_under(r"C:\database", r"C:\data"));
        assert!(!path_at_or_under(r"C:\dat", r"C:\data"));
        assert!(!path_at_or_under(r"D:\data", r"C:\data"));
    }

    #[test]
    fn exclusions_of_settings() {
        let s = Settings {
            excluded_volumes: vec![" E:\\ ".into(), "  ".into()],
            excluded_folders: vec![r"C:\no\such\cari-folder".into(), String::new()],
            ..Settings::default()
        };
        let e = exclusions_of(&s);
        assert_eq!(e.volumes, vec![r"E:\".to_string()]);
        assert_eq!(e.folders, vec![PathBuf::from(r"C:\no\such\cari-folder")]);
        // An existing folder gets its full long name, no `\\?\`.
        let tmp = std::env::temp_dir();
        let e = exclusions_of(&Settings {
            excluded_folders: vec![tmp.display().to_string()],
            ..Settings::default()
        });
        assert!(!e.folders[0].to_string_lossy().starts_with(r"\\?\"));
        assert!(e.folders[0].is_absolute());
        assert_eq!(
            strip_verbatim(Path::new(r"\\?\UNC\s\h\d")),
            PathBuf::from(r"\\s\h\d")
        );
    }

    /// A unique temp directory, removed on drop.
    struct Temp(PathBuf);

    impl Temp {
        fn new(tag: &str) -> Temp {
            let p = std::env::temp_dir().join(format!("cari-load-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Temp(p)
        }

        fn index(&self) -> PathBuf {
            paths::index_path_in(&self.0, 0xC0FFEE)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn ntfs_info() -> VolumeInfo {
        VolumeInfo {
            serial: 0xC0FFEE,
            root: "C:\\".into(),
            fs: FsKind::Ntfs,
            root_frn: 5,
        }
    }

    fn raw(frn: u64, parent: u64, name: &str, is_dir: bool, size: u64) -> RawEntry {
        RawEntry {
            frn,
            parent_frn: parent,
            name: name.into(),
            is_dir,
            size,
            mtime: 1,
            ctime: 1,
            attrs: 0,
        }
    }

    fn base_entries() -> Vec<RawEntry> {
        vec![
            raw(5, 5, ".", true, 0),
            raw(30, 5, "Dokumen", true, 0),
            raw(40, 30, "lama.txt", false, 10),
        ]
    }

    fn usn(journal_id: u64, next_usn: i64) -> UsnState {
        UsnState {
            journal_id,
            next_usn,
        }
    }

    fn create(frn: u64, parent: u64, name: &str, at: i64) -> UsnRecord {
        UsnRecord {
            frn,
            parent_frn: parent,
            usn: at,
            reason: FILE_CREATE | CLOSE,
            attrs: 0x20,
            name: name.into(),
            timestamp: 7,
        }
    }

    /// Saves an index of `base_entries` positioned at `state`.
    fn save_index(path: &Path, state: UsnState) {
        let mut ix = VolumeIndex::build(ntfs_info(), base_entries());
        ix.usn = Some(state);
        persist::save(&ix, path).unwrap();
    }

    type ReadResult = Result<(UsnState, Vec<UsnRecord>), UsnError>;

    /// A scripted volume. `scan` and `enumerate` panic when `forbid_scan`.
    struct Fake {
        info: VolumeInfo,
        /// `None`: the `$MFT` scan fails.
        mft: Option<Vec<RawEntry>>,
        enumerated: Vec<RawEntry>,
        forbid_scan: bool,
        /// Journal state before and after the scan ran.
        journal_before: UsnState,
        journal_after: UsnState,
        first_usn: i64,
        max_size: Option<u64>,
        journal_fails: bool,
        scanned: AtomicBool,
        /// The `$MFT` scan is cancelled while it runs.
        cancel_in_scan: bool,
        enumerate_called: AtomicBool,
        /// Popped in order; when empty, `endless` decides.
        reads: Mutex<VecDeque<ReadResult>>,
        /// Each extra read returns one record and moves 10 USNs on.
        endless: bool,
        read_calls: AtomicUsize,
        stats: HashMap<u64, Meta>,
    }

    impl Fake {
        fn new() -> Fake {
            Fake {
                info: ntfs_info(),
                mft: Some(base_entries()),
                enumerated: Vec::new(),
                forbid_scan: false,
                journal_before: usn(1, 100),
                journal_after: usn(1, 100),
                first_usn: 0,
                max_size: Some(32 << 20),
                journal_fails: false,
                scanned: AtomicBool::new(false),
                cancel_in_scan: false,
                enumerate_called: AtomicBool::new(false),
                reads: Mutex::new(VecDeque::new()),
                endless: false,
                read_calls: AtomicUsize::new(0),
                stats: HashMap::new(),
            }
        }

        fn journal_at(mut self, state: UsnState) -> Fake {
            self.journal_before = state.clone();
            self.journal_after = state;
            self
        }

        fn then_read(self, r: ReadResult) -> Fake {
            self.reads.lock().unwrap().push_back(r);
            self
        }

        fn scanned(&self) -> bool {
            self.scanned.load(Ordering::SeqCst)
        }
    }

    impl VolumeSource for Fake {
        fn info(&self) -> VolumeInfo {
            self.info.clone()
        }

        fn scan(&self, cancel: &AtomicBool) -> Result<Vec<RawEntry>, String> {
            assert!(!self.forbid_scan, "scan must not be called");
            self.scanned.store(true, Ordering::SeqCst);
            if self.cancel_in_scan {
                cancel.store(true, Ordering::SeqCst);
                return Err("cancelled".to_string());
            }
            self.mft.clone().ok_or_else(|| "bad $MFT".to_string())
        }

        fn enumerate(&self) -> Result<Vec<RawEntry>, String> {
            assert!(!self.forbid_scan, "enumerate must not be called");
            self.enumerate_called.store(true, Ordering::SeqCst);
            self.scanned.store(true, Ordering::SeqCst);
            Ok(self.enumerated.clone())
        }

        fn journal(&self) -> Result<JournalState, UsnError> {
            if self.journal_fails {
                return Err(UsnError::Io(io::Error::from(
                    io::ErrorKind::PermissionDenied,
                )));
            }
            let at = if self.scanned() {
                &self.journal_after
            } else {
                &self.journal_before
            };
            Ok(JournalState {
                journal_id: at.journal_id,
                first_usn: self.first_usn,
                next_usn: at.next_usn,
                max_size: self.max_size,
            })
        }

        fn read(&self, from: UsnState) -> ReadResult {
            self.read_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(r) = self.reads.lock().unwrap().pop_front() {
                return r;
            }
            if self.endless {
                let at = from.next_usn;
                let n = self.read_calls.load(Ordering::SeqCst) as u64;
                let rec = create(1000 + n, 30, &format!("sibuk{n}.tmp"), at);
                return Ok((usn(from.journal_id, at + 10), vec![rec]));
            }
            Ok((from, Vec::new()))
        }

        fn stat(&self, frn: u64) -> Option<Meta> {
            self.stats.get(&frn).cloned()
        }
    }

    fn fast(fake: &Fake, path: &Path, force_rescan: bool) -> Result<LoadedVolume, LoadError> {
        load_fast_with(fake, fake.info(), path, force_rescan)
    }

    fn searchable(ix: &VolumeIndex, frn: u64) -> bool {
        ix.find(frn).iter().any(|&s| ix.is_searchable(s))
    }

    fn mtime(path: &Path) -> SystemTime {
        std::fs::metadata(path).unwrap().modified().unwrap()
    }

    // ------------------------------------------------------------ fast path

    #[test]
    fn a_cancelled_scan_does_not_fall_back_to_enumeration() {
        let t = Temp::new("cancel-scan");
        let mut fake = Fake::new();
        fake.cancel_in_scan = true;
        let cancel = AtomicBool::new(false);
        let ctl = Ctl {
            cancel: &cancel,
            save: true,
            also_read: None,
        };
        let r = load_fast_ctl(&fake, fake.info(), &t.index(), true, ctl);
        assert!(matches!(r, Err(LoadError::Cancelled)));
        assert!(!fake.enumerate_called.load(Ordering::SeqCst));
        assert!(!t.index().exists());
    }

    #[test]
    fn catch_up_applies_changes() {
        let t = Temp::new("catch-up");
        save_index(&t.index(), usn(1, 100));
        let mut fake = Fake::new()
            .journal_at(usn(1, 200))
            .then_read(Ok((usn(1, 200), vec![create(50, 30, "baru.txt", 150)])));
        fake.forbid_scan = true;

        let v = fast(&fake, &t.index(), false).unwrap();
        assert_eq!(v.mode, Mode::Fast);
        assert!(!v.stale);
        assert!(searchable(&v.index, 50));
        assert_eq!(v.index.usn, Some(usn(1, 200)));
        assert!(v.save_error.is_none());
        // One record is too few to rewrite the file; the next run replays it.
        let saved = persist::load(&t.index()).unwrap();
        assert!(!searchable(&saved, 50));
        assert_eq!(saved.usn, Some(usn(1, 100)));
    }

    #[test]
    fn large_catch_up_saves() {
        let t = Temp::new("catch-up-large");
        save_index(&t.index(), usn(1, 100));
        let records: Vec<UsnRecord> = (0..SAVE_AFTER_RECORDS as u64)
            .map(|i| create(10_000 + i, 30, &format!("f{i}.txt"), 101 + i as i64))
            .collect();
        let mut fake = Fake::new()
            .journal_at(usn(1, 20_000))
            .then_read(Ok((usn(1, 20_000), records)));
        fake.forbid_scan = true;

        let v = fast(&fake, &t.index(), false).unwrap();
        assert!(!v.stale);
        let saved = persist::load(&t.index()).unwrap();
        assert!(searchable(&saved, 10_000));
        assert_eq!(saved.usn, Some(usn(1, 20_000)));
    }

    #[test]
    fn catch_up_far_behind_saves() {
        let t = Temp::new("catch-up-behind");
        save_index(&t.index(), usn(1, 100));
        // 100 → 200 is more than half of a 100-byte journal.
        let mut fake = Fake::new()
            .journal_at(usn(1, 200))
            .then_read(Ok((usn(1, 200), vec![create(50, 30, "baru.txt", 150)])));
        fake.max_size = Some(100);
        fake.forbid_scan = true;

        fast(&fake, &t.index(), false).unwrap();
        let saved = persist::load(&t.index()).unwrap();
        assert!(searchable(&saved, 50));
        assert_eq!(saved.usn, Some(usn(1, 200)));
    }

    #[test]
    fn position_below_first_usn_rescans() {
        for saved_at in [0, 50] {
            let t = Temp::new(&format!("below-first-{saved_at}"));
            save_index(&t.index(), usn(1, saved_at));
            let mut fake = Fake::new().journal_at(usn(1, 300));
            fake.first_usn = 100;

            let v = fast(&fake, &t.index(), false).unwrap();
            assert!(fake.scanned(), "saved at {saved_at}");
            assert_eq!(fake.read_calls.load(Ordering::SeqCst), 0);
            assert_eq!(v.index.usn, Some(usn(1, 300)));
        }
    }

    #[test]
    fn journal_failure_still_indexes_and_warns() {
        let t = Temp::new("journal-fails");
        let mut fake = Fake::new();
        fake.journal_fails = true;

        let v = fast(&fake, &t.index(), false).unwrap();
        assert!(fake.scanned());
        assert_eq!(v.mode, Mode::Fast);
        assert!(searchable(&v.index, 40));
        assert_eq!(v.index.usn, None);
        assert!(
            v.warnings
                .iter()
                .any(|w| matches!(w, LoadWarning::JournalUnavailable { .. })),
            "{:?}",
            v.warnings
        );
    }

    #[test]
    fn index_without_position_rescans() {
        let t = Temp::new("no-position");
        let ix = VolumeIndex::build(ntfs_info(), base_entries());
        persist::save(&ix, &t.index()).unwrap();
        let fake = Fake::new();

        let v = fast(&fake, &t.index(), false).unwrap();
        assert!(fake.scanned());
        assert_eq!(fake.read_calls.load(Ordering::SeqCst), 0);
        assert_eq!(v.index.usn, Some(usn(1, 100)));
    }

    #[test]
    fn save_failure_is_reported_not_fatal() {
        let t = Temp::new("save-fails");
        let path = t.0.join("no-such-folder").join("index-00C0FFEE.bin");
        let fake = Fake::new();

        let v = fast(&fake, &path, false).unwrap();
        assert!(v.save_error.is_some());
        assert!(searchable(&v.index, 40));
    }

    #[test]
    fn journal_reset_triggers_rescan() {
        let t = Temp::new("reset");
        save_index(&t.index(), usn(1, 100));
        let mut fake = Fake::new().journal_at(usn(2, 300));
        fake.mft = Some([base_entries(), vec![raw(60, 30, "segar.txt", false, 5)]].concat());

        let v = fast(&fake, &t.index(), false).unwrap();
        assert!(fake.scanned());
        assert_eq!(v.mode, Mode::Fast);
        assert!(!v.stale);
        assert!(searchable(&v.index, 60));
        assert_eq!(v.index.usn, Some(usn(2, 300)));
        assert_eq!(persist::load(&t.index()).unwrap().usn, Some(usn(2, 300)));
    }

    #[test]
    fn truncated_triggers_rescan() {
        let t = Temp::new("truncated");
        save_index(&t.index(), usn(1, 100));
        let fake = Fake::new()
            .journal_at(usn(1, 900))
            .then_read(Err(UsnError::Truncated));

        let v = fast(&fake, &t.index(), false).unwrap();
        assert!(fake.scanned());
        assert!(!v.stale);
        assert_eq!(v.index.usn, Some(usn(1, 900)));
    }

    #[test]
    fn corrupt_index_file_triggers_rescan() {
        let t = Temp::new("corrupt");
        std::fs::write(t.index(), b"this is not an index at all").unwrap();
        let fake = Fake::new();

        let v = fast(&fake, &t.index(), false).unwrap();
        assert!(fake.scanned());
        assert_eq!(v.mode, Mode::Fast);
        assert!(!v.stale);
        assert!(searchable(&v.index, 40));
        // The garbage was replaced by a good index.
        assert!(persist::load(&t.index()).is_ok());
    }

    #[test]
    fn journal_state_is_taken_before_scan() {
        let t = Temp::new("before-scan");
        let mut fake = Fake::new();
        fake.journal_before = usn(7, 10);
        // Files changed while the scan ran moved the journal on.
        fake.journal_after = usn(7, 99);

        let v = fast(&fake, &t.index(), false).unwrap();
        assert!(fake.scanned());
        assert_eq!(v.index.usn, Some(usn(7, 10)));
        assert_eq!(persist::load(&t.index()).unwrap().usn, Some(usn(7, 10)));
    }

    #[test]
    fn force_rescan_ignores_a_good_index() {
        let t = Temp::new("force");
        save_index(&t.index(), usn(1, 100));
        let fake = Fake::new().journal_at(usn(1, 100));

        let v = fast(&fake, &t.index(), true).unwrap();
        assert!(fake.scanned());
        assert_eq!(fake.read_calls.load(Ordering::SeqCst), 0);
        assert!(!v.stale);
    }

    #[test]
    fn catch_up_without_records_keeps_the_file() {
        let t = Temp::new("no-records");
        save_index(&t.index(), usn(1, 100));
        let before = mtime(&t.index());
        std::thread::sleep(Duration::from_millis(50));
        // The journal moved (records of no interest were filtered) but
        // returns nothing to apply.
        let mut fake = Fake::new()
            .journal_at(usn(1, 150))
            .then_read(Ok((usn(1, 150), Vec::new())));
        fake.forbid_scan = true;

        let v = fast(&fake, &t.index(), false).unwrap();
        assert_eq!(v.mode, Mode::Fast);
        assert!(!v.stale);
        assert_eq!(mtime(&t.index()), before, "index file was rewritten");
    }

    #[test]
    fn catch_up_stops_at_the_journal_end_seen_at_start() {
        let t = Temp::new("busy");
        save_index(&t.index(), usn(1, 100));
        let mut fake = Fake::new().journal_at(usn(1, 200));
        fake.forbid_scan = true;
        fake.endless = true;

        let v = fast(&fake, &t.index(), false).unwrap();
        // 100 → 200 in steps of 10.
        assert_eq!(fake.read_calls.load(Ordering::SeqCst), 10);
        assert_eq!(v.index.usn, Some(usn(1, 200)));
    }

    #[test]
    fn mft_failure_falls_back_to_enumeration_and_stat() {
        let t = Temp::new("enum");
        let mut fake = Fake::new();
        fake.mft = None;
        fake.enumerated = vec![
            raw(5, 5, ".", true, 0),
            raw(30, 5, "Dokumen", true, 0),
            raw(40, 30, "lama.txt", false, 0),
        ];
        fake.stats.insert(
            40,
            Meta {
                size: 1234,
                mtime: 55,
                ctime: 44,
                attrs: 0x20,
                is_dir: false,
            },
        );

        let v = fast(&fake, &t.index(), false).unwrap();
        assert_eq!(v.mode, Mode::Fast);
        let slot = v.index.find(40)[0];
        let e = v.index.entry(slot);
        assert_eq!((e.size, e.mtime, e.ctime), (1234, 55, 44));
        assert_eq!(v.index.usn, Some(usn(1, 100)));
    }

    // ------------------------------------------------------------ slow path

    fn walked_info() -> VolumeInfo {
        VolumeInfo {
            serial: 0xC0FFEE,
            root: "C:\\".into(),
            fs: FsKind::Ntfs,
            root_frn: WALK_ROOT_FRN,
        }
    }

    fn walked() -> Vec<RawEntry> {
        vec![raw(1, 1, ".", true, 0), raw(2, 1, "jalan.txt", false, 3)]
    }

    fn no_walk() -> io::Result<Vec<RawEntry>> {
        panic!("walk must not be called")
    }

    #[test]
    fn not_elevated_with_saved_index_is_slow_and_stale() {
        let t = Temp::new("slow-saved");
        // Saved by an earlier elevated run.
        save_index(&t.index(), usn(1, 100));

        let v = load_slow_with(walked_info(), &t.index(), false, &no_walk).unwrap();
        assert_eq!(v.mode, Mode::Slow);
        assert!(v.stale);
        assert!(searchable(&v.index, 40));
    }

    #[test]
    fn cancelled_walk_saves_nothing_and_is_an_error() {
        let t = Temp::new("slow-cancel");
        let cancel = AtomicBool::new(false);
        let ctl = Ctl {
            cancel: &cancel,
            save: true,
            also_read: None,
        };
        let r = load_slow_ctl(
            walked_info(),
            &t.index(),
            true,
            &|| {
                cancel.store(true, Ordering::Relaxed);
                Ok(walked())
            },
            ctl,
        );
        assert!(matches!(r, Err(LoadError::Cancelled)), "{:?}", r.err());
        assert!(!t.index().exists());
    }

    #[test]
    fn a_load_told_not_to_save_writes_no_file() {
        let t = Temp::new("slow-nosave");
        let ctl = Ctl {
            cancel: &NEVER,
            save: false,
            also_read: None,
        };
        let v = load_slow_ctl(walked_info(), &t.index(), true, &|| Ok(walked()), ctl).unwrap();
        assert!(searchable(&v.index, 2));
        assert!(v.save_error.is_none());
        assert!(!t.index().exists());
        assert_eq!(v.index_file, None);
    }

    #[test]
    fn not_elevated_without_index_walks() {
        let t = Temp::new("slow-walk");

        let v = load_slow_with(walked_info(), &t.index(), false, &|| Ok(walked())).unwrap();
        assert_eq!(v.mode, Mode::Slow);
        assert!(!v.stale);
        assert!(searchable(&v.index, 2));
        assert_eq!(v.index.info().root_frn, WALK_ROOT_FRN);
        assert_eq!(v.index.usn, None);
        assert!(searchable(&persist::load(&t.index()).unwrap(), 2));
    }

    #[test]
    fn slow_force_rescan_walks_despite_a_saved_index() {
        let t = Temp::new("slow-force");
        save_index(&t.index(), usn(1, 100));

        let v = load_slow_with(walked_info(), &t.index(), true, &|| Ok(walked())).unwrap();
        assert!(!v.stale);
        assert!(searchable(&v.index, 2));
        assert!(v.index.find(40).is_empty());
    }

    #[test]
    fn unreadable_root_keeps_the_saved_index() {
        let t = Temp::new("slow-unreadable");
        save_index(&t.index(), usn(1, 100));
        let before = mtime(&t.index());
        std::thread::sleep(Duration::from_millis(50));

        let v = load_slow_with(walked_info(), &t.index(), true, &|| {
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        })
        .unwrap();
        assert_eq!(v.mode, Mode::Slow);
        assert!(v.stale);
        assert!(searchable(&v.index, 40));
        assert_eq!(mtime(&t.index()), before, "saved index was overwritten");
    }

    #[test]
    fn unreadable_root_without_saved_index_is_an_error() {
        let t = Temp::new("slow-unreadable-none");
        let r = load_slow_with(walked_info(), &t.index(), false, &|| {
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        });
        assert!(matches!(r, Err(LoadError::RootUnreadable(_))));
        assert!(!t.index().exists());
    }

    /// A slow load that also reads the index files in `other`.
    fn slow_also_reading(
        path: &Path,
        other: &Path,
        walk: &dyn Fn() -> io::Result<Vec<RawEntry>>,
    ) -> Result<LoadedVolume, LoadError> {
        let ctl = Ctl {
            cancel: &NEVER,
            save: true,
            also_read: Some(other),
        };
        load_slow_ctl(walked_info(), path, false, walk, ctl)
    }

    /// Saves an index holding `base_entries` plus file `frn` named `name`.
    fn save_index_with(path: &Path, frn: u64, name: &str) {
        let mut entries = base_entries();
        entries.push(raw(frn, 30, name, false, 1));
        persist::save(&VolumeIndex::build(ntfs_info(), entries), path).unwrap();
    }

    #[test]
    fn the_newer_of_the_two_saved_indexes_is_used() {
        let own = Temp::new("slow-also-own");
        let other = Temp::new("slow-also-other");
        save_index_with(&own.index(), 50, "milik-sendiri.txt");
        std::thread::sleep(Duration::from_millis(50));
        save_index_with(&other.index(), 60, "milik-pengindeks.txt");

        let v = slow_also_reading(&own.index(), &other.0, &no_walk).unwrap();
        assert!(v.stale);
        assert!(searchable(&v.index, 60) && !searchable(&v.index, 50));
        assert_eq!(v.index_file, Some(other.index()));
        assert!(v.borrowed, "read from the other folder: never saved here");

        // Now the own file is the newer one.
        std::thread::sleep(Duration::from_millis(50));
        save_index_with(&own.index(), 50, "milik-sendiri.txt");
        let v = slow_also_reading(&own.index(), &other.0, &no_walk).unwrap();
        assert!(searchable(&v.index, 50) && !searchable(&v.index, 60));
        assert_eq!(v.index_file, Some(own.index()));
        assert!(!v.borrowed);
        // Reading never writes the other folder's file.
        assert!(persist::load(&other.index()).is_ok());
    }

    #[test]
    fn an_unusable_newer_index_falls_back_to_the_older() {
        let own = Temp::new("slow-also-bad-own");
        let other = Temp::new("slow-also-bad-other");
        save_index_with(&own.index(), 50, "milik-sendiri.txt");
        std::thread::sleep(Duration::from_millis(50));
        std::fs::write(other.index(), b"not an index").unwrap();

        let v = slow_also_reading(&own.index(), &other.0, &no_walk).unwrap();
        assert!(searchable(&v.index, 50));
        assert_eq!(v.index_file, Some(own.index()));

        // Only the other folder has one: it is used, and nothing is walked.
        let empty = Temp::new("slow-also-none");
        save_index_with(&other.index(), 60, "milik-pengindeks.txt");
        let v = slow_also_reading(&empty.index(), &other.0, &no_walk).unwrap();
        assert!(v.stale && searchable(&v.index, 60));
        assert!(!empty.index().exists());
        assert_eq!(v.index_file, Some(other.index()));

        // A fresh walk records the file it saved; one told not to save, none.
        let walked_dir = Temp::new("slow-also-walk");
        let v = slow_also_reading(&walked_dir.index(), &walked_dir.0.join("none"), &|| {
            Ok(walked())
        })
        .unwrap();
        assert_eq!(v.index_file, Some(walked_dir.index()));
    }

    #[test]
    fn saved_index_of_another_root_is_not_used() {
        let t = Temp::new("slow-other-root");
        save_index(&t.index(), usn(1, 100));
        let mut info = walked_info();
        info.root = "E:\\".into();

        let v = load_slow_with(info, &t.index(), false, &|| Ok(walked())).unwrap();
        assert!(!v.stale);
        assert_eq!(v.index.info().root, "E:\\");
    }

    // ------------------------------------------------------------ volumes

    fn desc(mount_points: &[&str], fs_name: &str) -> VolumeDesc {
        VolumeDesc {
            guid_path: r"\\?\Volume{1234}\".into(),
            mount_points: mount_points.iter().map(|m| m.to_string()).collect(),
            serial: 0xC0FFEE,
            fs_name: fs_name.into(),
            removable: false,
        }
    }

    #[test]
    fn root_is_the_first_drive_letter() {
        assert_eq!(
            volume_root(&desc(&[r"C:\mnt\usb\", "F:\\", "G:\\"], "NTFS")),
            "F:\\"
        );
        assert_eq!(
            volume_root(&desc(&[r"C:\mnt\usb\"], "NTFS")),
            r"C:\mnt\usb\"
        );
    }

    #[test]
    fn folder_root_ends_in_a_backslash_and_its_serial_ignores_case() {
        let a = folder_desc(Path::new(r"C:\Data\Uji")).unwrap();
        assert_eq!(volume_root(&a), r"C:\Data\Uji\");
        assert_eq!(a.fs_name, "folder");
        let b = folder_desc(Path::new(r"c:\data\uji\")).unwrap();
        assert_eq!(a.serial, b.serial);
        assert_ne!(
            a.serial,
            folder_desc(Path::new(r"C:\Data\Lain")).unwrap().serial
        );
    }

    #[test]
    fn empty_roots_entries_are_dropped() {
        let t = Temp::new("roots-empty-entries");
        let tmp = t.0.display().to_string();
        for env in [
            format!("{tmp};"),
            format!(";{tmp}"),
            format!("{tmp};;{tmp}"),
        ] {
            let roots = roots_from(std::ffi::OsStr::new(&env));
            assert!(!roots.is_empty(), "{env}");
            assert!(roots.iter().all(|r| *r == t.0), "{env}: {roots:?}");
        }
        assert!(roots_from(std::ffi::OsStr::new("")).is_empty());
        assert!(roots_from(std::ffi::OsStr::new(";;")).is_empty());
    }

    #[test]
    fn trailing_separator_walks_only_the_given_folder() {
        let t = Temp::new("roots-trailing");
        let tree = t.0.join("pokok");
        std::fs::create_dir_all(&tree).unwrap();
        let data = t.0.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let env = format!("{};", tree.display());

        let (loaded, errors) = load_all_with(&data, Some(env.into()), false);
        assert!(errors.is_empty(), "{errors:?}");
        let roots: Vec<&str> = loaded
            .iter()
            .map(|v| v.index.info().root.as_str())
            .collect();
        assert_eq!(roots, [format!("{}\\", tree.display())]);
    }

    #[test]
    fn set_but_empty_roots_load_nothing_and_never_the_real_volumes() {
        let t = Temp::new("roots-blank");
        for env in ["", ";", " ;;"] {
            let (loaded, errors) = load_all_with(&t.0, Some(env.into()), false);
            // The real volumes would load at least the system drive.
            assert!(loaded.is_empty(), "{env:?}");
            assert_eq!(errors.len(), 1, "{env:?}");
            assert_eq!(errors[0].0, ROOTS_ENV);
        }
        // No index file was written for any volume.
        assert_eq!(std::fs::read_dir(&t.0).unwrap().count(), 0);
    }

    #[test]
    fn folder_desc_refuses_an_empty_path() {
        assert!(folder_desc(Path::new("")).is_err());
    }

    #[test]
    fn roots_are_walked_even_when_ntfs() {
        let t = Temp::new("roots");
        let tree = t.0.join("pokok");
        std::fs::create_dir_all(tree.join("Dokumen")).unwrap();
        std::fs::write(tree.join("Dokumen").join("nota.txt"), b"x").unwrap();
        let data = t.0.join("data");
        std::fs::create_dir_all(&data).unwrap();

        let (loaded, errors) = load_roots_in(&data, &[tree.clone(), t.0.join("tiada")], false);
        assert_eq!(loaded.len(), 1);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].0.ends_with("tiada\\"), "{}", errors[0].0);
        let v = &loaded[0];
        assert_eq!(v.mode, Mode::Slow);
        assert_eq!(v.index.info().root, format!("{}\\", tree.display()));
        let paths: Vec<String> = v.index.iter_live().map(|s| v.index.full_path(s)).collect();
        let want = tree.join("Dokumen").join("nota.txt").display().to_string();
        assert!(paths.contains(&want), "{paths:?}");
    }

    #[test]
    fn walked_volume_info() {
        let info = walk_info(&desc(&["D:\\"], "exFAT"));
        assert_eq!(info.root, "D:\\");
        assert_eq!(info.root_frn, 1);
        assert_eq!(info.fs, FsKind::Other("exFAT".into()));
        assert_eq!(info.serial, 0xC0FFEE);
        assert_eq!(walk_info(&desc(&["C:\\"], "NTFS")).fs, FsKind::Ntfs);
    }

    /// `load_volume_with`, recording which roots were opened and walked.
    fn route(
        d: &VolumeDesc,
        dir: &Path,
        elevated: bool,
        open_ok: bool,
    ) -> (Result<LoadedVolume, LoadError>, Vec<String>, Vec<String>) {
        let opened = Mutex::new(Vec::new());
        let walked_roots = Mutex::new(Vec::new());
        let open = |root: &str| -> io::Result<Box<dyn VolumeSource>> {
            opened.lock().unwrap().push(root.to_string());
            if !open_ok {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
            let mut fake = Fake::new();
            fake.info.root = root.to_string();
            Ok(Box::new(fake))
        };
        let walk = |root: &Path| -> io::Result<Vec<RawEntry>> {
            walked_roots
                .lock()
                .unwrap()
                .push(root.display().to_string());
            Ok(walked())
        };
        let r = load_volume_with(d, dir, elevated, false, &open, &walk);
        (
            r,
            opened.into_inner().unwrap(),
            walked_roots.into_inner().unwrap(),
        )
    }

    #[test]
    fn elevated_ntfs_takes_the_fast_path() {
        let t = Temp::new("route-fast");
        let (r, opened, walked) = route(&desc(&["C:\\"], "NTFS"), &t.0, true, true);
        assert_eq!(r.unwrap().mode, Mode::Fast);
        assert_eq!(opened, ["C:\\"]);
        assert!(walked.is_empty());
    }

    #[test]
    fn not_elevated_or_not_ntfs_walks() {
        let t = Temp::new("route-slow");
        let (r, opened, walked) = route(&desc(&["C:\\"], "NTFS"), &t.0, false, true);
        assert_eq!(r.unwrap().mode, Mode::Slow);
        assert!(opened.is_empty());
        assert_eq!(walked, ["C:\\"]);

        let t = Temp::new("route-fat");
        let (r, opened, _) = route(&desc(&["G:\\"], "FAT32"), &t.0, true, true);
        let v = r.unwrap();
        assert_eq!(v.mode, Mode::Slow);
        assert_eq!(v.index.info().fs, FsKind::Other("FAT32".into()));
        assert!(opened.is_empty());
    }

    #[test]
    fn open_failure_walks_with_a_warning() {
        let t = Temp::new("route-open-fails");
        let (r, opened, walked) = route(&desc(&["C:\\"], "NTFS"), &t.0, true, false);
        let v = r.unwrap();
        assert_eq!(v.mode, Mode::Slow);
        assert_eq!(opened.len(), 1);
        assert_eq!(walked.len(), 1);
        assert!(
            v.warnings
                .iter()
                .any(|w| matches!(w, LoadWarning::FastModeUnavailable { .. })),
            "{:?}",
            v.warnings
        );
    }

    #[test]
    fn folder_mount_is_opened_by_guid_but_indexed_by_mount_point() {
        let t = Temp::new("route-folder");
        let d = desc(&[r"C:\mnt\usb\"], "NTFS");
        let (r, opened, _) = route(&d, &t.0, true, true);
        let v = r.unwrap();
        assert_eq!(v.mode, Mode::Fast);
        assert_eq!(opened, [d.guid_path.as_str()]);
        assert_eq!(v.index.info().root, r"C:\mnt\usb\");
    }
}
