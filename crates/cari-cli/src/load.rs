//! Loading every volume's index: from its saved file, caught up through the
//! USN journal, or rebuilt by a scan or a folder walk.
//!
//! | Volume | Saved index | Action | Result |
//! |---|---|---|---|
//! | NTFS, elevated | same journal, position still held | load, apply the journal, save if anything changed | `Fast` |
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
//! The hidden-path bitsets are not computed here: they are a snapshot of the
//! index, so the caller builds them after loading, from
//! [`LoadedVolume::index`].

use std::io;
use std::path::{Path, PathBuf};

use cari_core::VolumeIndex;
use cari_core::model::{FsKind, Meta, RawEntry, UsnState, VolumeInfo};
use cari_core::persist;
use cari_ntfs::journal::{self, UsnError};
use cari_ntfs::usn::{PendingRenames, UsnRecord, apply_usn};
use cari_ntfs::volume::{NtfsVolume, VolumeDesc, list_volumes};
use rayon::prelude::*;

use crate::paths;

/// Frn of the root of a walked volume (`cari_fallback::walk`).
const WALK_ROOT_FRN: u64 = 1;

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
    /// Saving the index failed. The index is still usable; the next run
    /// rebuilds it.
    pub save_error: Option<io::Error>,
}

#[derive(thiserror::Error, Debug)]
pub enum LoadError {
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("scanning the volume failed: {0}")]
    Scan(String),
    #[error("the volume root cannot be read: {0}")]
    RootUnreadable(io::Error),
}

/// What the fast path needs from an NTFS volume. Implemented by
/// [`NtfsVolume`]; tests use a fake.
pub trait VolumeSource: Sync {
    fn info(&self) -> VolumeInfo;
    /// Every entry, from the `$MFT`.
    fn scan(&self) -> Result<Vec<RawEntry>, String>;
    /// Every entry, names and parents only, when [`VolumeSource::scan`]
    /// fails.
    fn enumerate(&self) -> Result<Vec<RawEntry>, String>;
    fn journal(&self) -> Result<UsnState, UsnError>;
    fn read(&self, from: UsnState) -> Result<(UsnState, Vec<UsnRecord>), UsnError>;
    fn stat(&self, frn: u64) -> Option<Meta>;
}

impl VolumeSource for NtfsVolume {
    fn info(&self) -> VolumeInfo {
        NtfsVolume::info(self)
    }

    fn scan(&self) -> Result<Vec<RawEntry>, String> {
        self.scan_mft(&|_, _| {}).map_err(|e| e.to_string())
    }

    fn enumerate(&self) -> Result<Vec<RawEntry>, String> {
        self.enum_usn_data().map_err(|e| e.to_string())
    }

    fn journal(&self) -> Result<UsnState, UsnError> {
        journal::query(self)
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

/// Loads every mounted volume in parallel. A volume that fails is reported
/// with its root and does not stop the others.
pub fn load_all(force_rescan: bool) -> (Vec<LoadedVolume>, Vec<(String, LoadError)>) {
    match paths::data_dir() {
        Ok(dir) => load_all_in(&dir, force_rescan),
        Err(e) => (Vec::new(), vec![("data folder".to_string(), e.into())]),
    }
}

/// [`load_all`] with index files in `data_dir`.
pub fn load_all_in(
    data_dir: &Path,
    force_rescan: bool,
) -> (Vec<LoadedVolume>, Vec<(String, LoadError)>) {
    let volumes = match list_volumes() {
        Ok(v) => v,
        Err(e) => return (Vec::new(), vec![("volumes".to_string(), e.into())]),
    };
    let elevated = cari_win::is_elevated();
    let results: Vec<(String, Result<LoadedVolume, LoadError>)> = volumes
        .par_iter()
        .map(|d| {
            let r = load_volume_in(d, data_dir, elevated, force_rescan);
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

fn load_volume_in(
    desc: &VolumeDesc,
    data_dir: &Path,
    elevated: bool,
    force_rescan: bool,
) -> Result<LoadedVolume, LoadError> {
    let path = paths::index_path_in(data_dir, desc.serial);
    if elevated && desc.fs_name.eq_ignore_ascii_case("NTFS") {
        // A folder-only mount is opened through its GUID path.
        let root = volume_root(desc);
        let open_root = if is_drive_root(&root) {
            root
        } else {
            desc.guid_path.clone()
        };
        // A volume that cannot be opened raw (locked, or access refused)
        // still gets the walk.
        if let Ok(vol) = NtfsVolume::open(&open_root) {
            return load_fast_with(&vol, &path, force_rescan);
        }
    }
    let info = walk_info(desc);
    let root = PathBuf::from(&info.root);
    load_slow_with(info, &path, force_rescan, &|| walk_root(&root))
}

/// `cari_fallback::walk`, but an error when the root itself cannot be
/// listed (the walk then returns the root alone, as it does for an empty
/// volume).
fn walk_root(root: &Path) -> io::Result<Vec<RawEntry>> {
    let entries = cari_fallback::walk(root, &[]);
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

/// Fast path: catch up a saved index, or rescan.
fn load_fast_with(
    src: &dyn VolumeSource,
    path: &Path,
    force_rescan: bool,
) -> Result<LoadedVolume, LoadError> {
    if !force_rescan
        && let Ok(mut ix) = persist::load(path)
        && ix.info() == &src.info()
        && let Ok(changed) = catch_up(src, &mut ix)
    {
        let save_error = if changed {
            persist::save(&ix, path).err()
        } else {
            None
        };
        return Ok(LoadedVolume {
            index: ix,
            mode: Mode::Fast,
            stale: false,
            save_error,
        });
    }
    rescan(src, path)
}

/// Applies the journal records written since `ix.usn` and moves `ix.usn`
/// on. Returns whether any record was applied.
///
/// Reads stop at the journal's end as it was when catching up began, so a
/// volume that never stops changing cannot keep this going; later changes
/// wait for the next catch-up.
fn catch_up(src: &dyn VolumeSource, ix: &mut VolumeIndex) -> Result<bool, UsnError> {
    let mut state = ix.usn.clone().ok_or(UsnError::NotActive)?;
    let end = src.journal()?;
    if end.journal_id != state.journal_id {
        return Err(UsnError::Reset);
    }
    let mut pending = PendingRenames::default();
    let mut applied = false;
    while state.next_usn < end.next_usn {
        let (next, records) = src.read(state.clone())?;
        if next.journal_id != state.journal_id {
            return Err(UsnError::Reset);
        }
        if !records.is_empty() {
            apply_usn(ix, &records, &mut |frn| src.stat(frn), &mut pending);
            applied = true;
        }
        let moved = next.next_usn > state.next_usn;
        state = next;
        if records.is_empty() || !moved {
            break;
        }
    }
    ix.usn = Some(state);
    Ok(applied)
}

/// A full scan. The journal position is read first; see the module docs.
/// Without a journal the index has no position and the next run rescans.
fn rescan(src: &dyn VolumeSource, path: &Path) -> Result<LoadedVolume, LoadError> {
    let usn = src.journal().ok();
    let raws = match src.scan() {
        Ok(raws) => raws,
        Err(_) => {
            let mut raws = src.enumerate().map_err(LoadError::Scan)?;
            fill_meta(src, &mut raws);
            raws
        }
    };
    let mut ix = VolumeIndex::build(src.info(), raws);
    ix.usn = usn;
    let save_error = persist::save(&ix, path).err();
    Ok(LoadedVolume {
        index: ix,
        mode: Mode::Fast,
        stale: false,
        save_error,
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
fn load_slow_with(
    info: VolumeInfo,
    path: &Path,
    force_rescan: bool,
    walk: &dyn Fn() -> io::Result<Vec<RawEntry>>,
) -> Result<LoadedVolume, LoadError> {
    // The file is named after the serial; the root must match too, or its
    // paths would point at another drive letter.
    let saved = persist::load(path)
        .ok()
        .filter(|ix| ix.info().serial == info.serial && ix.info().root == info.root);
    let stale = |index| LoadedVolume {
        index,
        mode: Mode::Slow,
        stale: true,
        save_error: None,
    };
    if !force_rescan && let Some(ix) = saved {
        return Ok(stale(ix));
    }
    let raws = match walk() {
        Ok(raws) => raws,
        // Never replace a good index with an empty one.
        Err(e) => return saved.map(stale).ok_or(LoadError::RootUnreadable(e)),
    };
    let ix = VolumeIndex::build(info, raws);
    let save_error = persist::save(&ix, path).err();
    Ok(LoadedVolume {
        index: ix,
        mode: Mode::Slow,
        stale: false,
        save_error,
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
    use std::time::{Duration, SystemTime};

    use super::*;

    const FILE_CREATE: u32 = 0x100;
    const CLOSE: u32 = 0x8000_0000;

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
        scanned: AtomicBool,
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
                scanned: AtomicBool::new(false),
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

        fn scan(&self) -> Result<Vec<RawEntry>, String> {
            assert!(!self.forbid_scan, "scan must not be called");
            self.scanned.store(true, Ordering::SeqCst);
            self.mft.clone().ok_or_else(|| "bad $MFT".to_string())
        }

        fn enumerate(&self) -> Result<Vec<RawEntry>, String> {
            assert!(!self.forbid_scan, "enumerate must not be called");
            self.scanned.store(true, Ordering::SeqCst);
            Ok(self.enumerated.clone())
        }

        fn journal(&self) -> Result<UsnState, UsnError> {
            Ok(if self.scanned() {
                self.journal_after.clone()
            } else {
                self.journal_before.clone()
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

    fn searchable(ix: &VolumeIndex, frn: u64) -> bool {
        ix.find(frn).iter().any(|&s| ix.is_searchable(s))
    }

    fn mtime(path: &Path) -> SystemTime {
        std::fs::metadata(path).unwrap().modified().unwrap()
    }

    // ------------------------------------------------------------ fast path

    #[test]
    fn catch_up_applies_changes() {
        let t = Temp::new("catch-up");
        save_index(&t.index(), usn(1, 100));
        let mut fake = Fake::new()
            .journal_at(usn(1, 200))
            .then_read(Ok((usn(1, 200), vec![create(50, 30, "baru.txt", 150)])));
        fake.forbid_scan = true;

        let v = load_fast_with(&fake, &t.index(), false).unwrap();
        assert_eq!(v.mode, Mode::Fast);
        assert!(!v.stale);
        assert!(searchable(&v.index, 50));
        assert_eq!(v.index.usn, Some(usn(1, 200)));
        // Saved with the change and the new position.
        let saved = persist::load(&t.index()).unwrap();
        assert!(searchable(&saved, 50));
        assert_eq!(saved.usn, Some(usn(1, 200)));
    }

    #[test]
    fn journal_reset_triggers_rescan() {
        let t = Temp::new("reset");
        save_index(&t.index(), usn(1, 100));
        let mut fake = Fake::new().journal_at(usn(2, 300));
        fake.mft = Some([base_entries(), vec![raw(60, 30, "segar.txt", false, 5)]].concat());

        let v = load_fast_with(&fake, &t.index(), false).unwrap();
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

        let v = load_fast_with(&fake, &t.index(), false).unwrap();
        assert!(fake.scanned());
        assert!(!v.stale);
        assert_eq!(v.index.usn, Some(usn(1, 900)));
    }

    #[test]
    fn corrupt_index_file_triggers_rescan() {
        let t = Temp::new("corrupt");
        std::fs::write(t.index(), b"this is not an index at all").unwrap();
        let fake = Fake::new();

        let v = load_fast_with(&fake, &t.index(), false).unwrap();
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

        let v = load_fast_with(&fake, &t.index(), false).unwrap();
        assert!(fake.scanned());
        assert_eq!(v.index.usn, Some(usn(7, 10)));
        assert_eq!(persist::load(&t.index()).unwrap().usn, Some(usn(7, 10)));
    }

    #[test]
    fn force_rescan_ignores_a_good_index() {
        let t = Temp::new("force");
        save_index(&t.index(), usn(1, 100));
        let fake = Fake::new().journal_at(usn(1, 100));

        let v = load_fast_with(&fake, &t.index(), true).unwrap();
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

        let v = load_fast_with(&fake, &t.index(), false).unwrap();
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

        let v = load_fast_with(&fake, &t.index(), false).unwrap();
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

        let v = load_fast_with(&fake, &t.index(), false).unwrap();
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
    fn walked_volume_info() {
        let info = walk_info(&desc(&["D:\\"], "exFAT"));
        assert_eq!(info.root, "D:\\");
        assert_eq!(info.root_frn, 1);
        assert_eq!(info.fs, FsKind::Other("exFAT".into()));
        assert_eq!(info.serial, 0xC0FFEE);
        assert_eq!(walk_info(&desc(&["C:\\"], "NTFS")).fs, FsKind::Ntfs);
    }
}
