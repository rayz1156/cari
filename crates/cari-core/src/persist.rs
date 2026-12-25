//! Saving a `VolumeIndex` to disk and loading it back.
//!
//! File layout: the magic `CARIIDX\0`, a `u32` LE version, then an lz4_flex
//! frame (with content size and checksum) holding the postcard encoding of a
//! `Snapshot`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};

use lz4_flex::frame::{FrameDecoder, FrameEncoder, FrameInfo};
use serde::{Deserialize, Serialize};

use crate::index::VolumeIndex;
use crate::model::{Entry, NO_PARENT, UsnState, VolumeInfo, flags};

const MAGIC: &[u8; 8] = b"CARIIDX\0";
const VERSION: u32 = 1;
/// Largest decompressed payload `load` accepts, so a damaged or hostile file
/// cannot make it allocate without bound. Also keeps arena offsets in `u32`.
const MAX_PAYLOAD: u64 = u32::MAX as u64;

#[derive(thiserror::Error, Debug)]
pub enum PersistError {
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("not a Cari index file")]
    BadMagic,
    #[error("unsupported index version {found}")]
    Version { found: u32 },
    #[error("corrupt index: {0}")]
    Corrupt(String),
}

/// The persisted payload; everything else in a `VolumeIndex` is derived.
#[derive(Serialize, Deserialize)]
struct Snapshot<'a> {
    info: Cow<'a, VolumeInfo>,
    usn: Option<UsnState>,
    names: Cow<'a, str>,
    lowers: Cow<'a, str>,
    entries: Cow<'a, [Entry]>,
    root: Option<u32>,
    /// `(slot, recorded parent FRN)` of every live orphan. An orphan with a
    /// missing parent has no other record of which directory it waits for.
    orphans: Vec<(u32, u64)>,
}

/// One lock per index file: two saves of the same file (a live save and a
/// load's save, say) would otherwise write the same `.tmp` at once.
fn path_lock(path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let locks = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut locks = locks.lock().unwrap_or_else(PoisonError::into_inner);
    Arc::clone(locks.entry(path.to_path_buf()).or_default())
}

fn write_payload(payload: &[u8], path: &Path) -> io::Result<()> {
    let lock = path_lock(path);
    let _held = lock.lock().unwrap_or_else(PoisonError::into_inner);
    let tmp = tmp_path(path);
    let done = write_synced(payload, &tmp).and_then(|()| fs::rename(&tmp, path));
    if done.is_err() {
        let _ = fs::remove_file(&tmp); // best effort; report the first error
    }
    done
}

/// The temporary file a save of `path` writes before renaming it into
/// place: named after this process and a counter, so two processes (the
/// indexer and the command line) or two saves never share one.
fn tmp_path(path: &Path) -> PathBuf {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    path.with_extension(format!("{}-{n}.tmp", std::process::id()))
}

/// Age at which a temporary file is stale even though a process has its id:
/// no save takes this long, so the id has been reused.
pub const STALE_TMP_AGE: Duration = Duration::from_secs(3600);

/// The process id in a name [`tmp_path`] gives an index file's temporary
/// file, `index-XXXXXXXX.<pid>-<n>.tmp`; `None` for any other name.
fn tmp_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("index-")?.strip_suffix(".tmp")?;
    let (serial, writer) = rest.split_once('.')?;
    let (pid, n) = writer.split_once('-')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let serial_ok = serial.len() == 8 && serial.bytes().all(|b| b.is_ascii_hexdigit());
    (serial_ok && digits(pid) && digits(n))
        .then(|| pid.parse().ok())
        .flatten()
}

/// A plain file: not a folder, a link or any other reparse point.
fn is_plain_file(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    meta.is_file()
}

/// Removes the temporary files that interrupted saves of other processes
/// left in `dir`: those whose process is gone (`is_alive` says so), and
/// those older than [`STALE_TMP_AGE`] at `now`. This process's own files are
/// never touched, nor is anything but a plain file. Returns how many were
/// removed; a file that cannot be read or removed is left for next time.
pub fn remove_stale_tmp(dir: &Path, is_alive: &dyn Fn(u32) -> bool, now: SystemTime) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let own = std::process::id();
    entries
        .flatten()
        .filter(|e| {
            let Some(pid) = e.file_name().to_str().and_then(tmp_pid) else {
                return false;
            };
            // Of the entry itself: a link is not followed.
            let Ok(meta) = e.metadata() else {
                return false;
            };
            let old = || {
                meta.modified()
                    .is_ok_and(|at| now.duration_since(at).is_ok_and(|age| age > STALE_TMP_AGE))
            };
            pid != own
                && is_plain_file(&meta)
                && (!is_alive(pid) || old())
                && fs::remove_file(e.path()).is_ok()
        })
        .count()
}

/// Creates `path` as a new file. A file, link or junction left at `path` is
/// removed first (a link itself, never its target), and the file is then
/// created only if nothing is there, without following a reparse point: a
/// freshly created file has exactly one name, so a planted hard link or
/// symbolic link cannot redirect the write.
fn create_fresh(path: &Path) -> io::Result<File> {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(_) => {
            let _ = fs::remove_dir(path); // a directory link
        }
    }
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options.open(path)
}

fn write_synced(payload: &[u8], path: &Path) -> io::Result<()> {
    let mut file = create_fresh(path)?;
    file.write_all(MAGIC)?;
    file.write_all(&VERSION.to_le_bytes())?;
    let frame = FrameInfo::new()
        .content_size(Some(payload.len() as u64))
        .content_checksum(true);
    let mut encoder = FrameEncoder::with_frame_info(frame, file);
    encoder.write_all(payload)?;
    let mut file = encoder.finish()?;
    file.flush()?;
    file.sync_all()
}

fn write_file(snap: &Snapshot, path: &Path) -> io::Result<()> {
    let payload = postcard::to_allocvec(snap).map_err(io::Error::other)?;
    if payload.len() as u64 > MAX_PAYLOAD {
        return Err(io::Error::other("index too large to save"));
    }
    write_payload(&payload, path)
}

/// Whether more than 10% of `ix`'s slots are tombstones.
fn worth_compacting(ix: &VolumeIndex) -> bool {
    let slots = ix.slots() as usize;
    (slots - ix.live_len()) * 10 > slots
}

/// Write `ix` to `path`, atomically replacing any earlier file. If more than
/// 10% of the slots are tombstones, a compacted copy is written instead.
pub fn save(ix: &VolumeIndex, path: &Path) -> io::Result<()> {
    if worth_compacting(ix) {
        save_owned(ix.clone(), path)
    } else {
        write_index(ix, path)
    }
}

/// Like [`save`], for an index the caller no longer needs (such as a copy
/// taken under a lock): it is compacted in place, so no second copy is made.
pub fn save_owned(mut ix: VolumeIndex, path: &Path) -> io::Result<()> {
    if worth_compacting(&ix) {
        ix.compact();
    }
    write_index(&ix, path)
}

fn write_index(ix: &VolumeIndex, path: &Path) -> io::Result<()> {
    let snap = Snapshot {
        info: Cow::Borrowed(ix.info()),
        usn: ix.usn.clone(),
        names: Cow::Borrowed(ix.name_arena()),
        lowers: Cow::Borrowed(ix.lower_arena()),
        entries: Cow::Borrowed(ix.entries()),
        root: ix.root_slot(),
        orphans: ix.orphan_links(),
    };
    write_file(&snap, path)
}

fn corrupt(why: impl Into<String>) -> PersistError {
    PersistError::Corrupt(why.into())
}

/// Read an index written by `save`. Never panics, whatever the file holds.
pub fn load(path: &Path) -> Result<VolumeIndex, PersistError> {
    let file = fs::read(path)?;
    let Some((magic, rest)) = file.split_first_chunk::<8>() else {
        return Err(if MAGIC.starts_with(&file) {
            corrupt("truncated header")
        } else {
            PersistError::BadMagic
        });
    };
    if magic != MAGIC {
        return Err(PersistError::BadMagic);
    }
    let Some((version, compressed)) = rest.split_first_chunk::<4>() else {
        return Err(corrupt("truncated header"));
    };
    let found = u32::from_le_bytes(*version);
    if found != VERSION {
        return Err(PersistError::Version { found });
    }
    let payload = decompress(compressed)?;
    drop(file); // lower the peak memory while the index is built
    decode(&payload)
}

/// Compressed input that fails, instead of reporting end of file, when read
/// past its end. `FrameDecoder` accepts an end of file between blocks, which
/// would let a truncated frame pass with its checksum never verified; a
/// complete frame is never read past its end.
struct Frame<'a>(&'a [u8]);

impl Read for Frame<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.0.is_empty() && !buf.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated"));
        }
        self.0.read(buf)
    }
}

fn decompress(compressed: &[u8]) -> Result<Vec<u8>, PersistError> {
    let mut frame = Frame(compressed);
    let mut payload = Vec::new();
    FrameDecoder::new(&mut frame)
        .take(MAX_PAYLOAD + 1)
        .read_to_end(&mut payload)
        .map_err(|e| corrupt(format!("decompression failed: {e}")))?;
    if payload.len() as u64 > MAX_PAYLOAD {
        return Err(corrupt("payload too large"));
    }
    if !frame.0.is_empty() {
        return Err(corrupt("data after the compressed frame"));
    }
    Ok(payload)
}

fn decode(payload: &[u8]) -> Result<VolumeIndex, PersistError> {
    let (snap, rest): (Snapshot, _) =
        postcard::take_from_bytes(payload).map_err(|e| corrupt(format!("bad payload: {e}")))?;
    if !rest.is_empty() {
        return Err(corrupt("data after payload"));
    }
    validate(&snap).map_err(corrupt)?;
    let mut entries = snap.entries.into_owned();
    entries.shrink_to_fit();
    Ok(VolumeIndex::from_parts(
        snap.info.into_owned(),
        snap.usn,
        entries,
        snap.names.into_owned(),
        snap.lowers.into_owned(),
        snap.root,
        &snap.orphans,
    ))
}

/// Check everything `VolumeIndex` and `search` rely on to stay in bounds.
/// (The arenas are already known to be UTF-8.)
fn validate(snap: &Snapshot) -> Result<(), &'static str> {
    let entries = &snap.entries[..];
    // `FrnTable` reserves the two highest slot numbers.
    if entries.len() >= (u32::MAX - 1) as usize {
        return Err("too many entries");
    }
    let in_arena = |arena: &str, off: u32, len: u32| {
        // `str::get` also rejects ranges that split a character.
        off.checked_add(len)
            .is_some_and(|end| arena.get(off as usize..end as usize).is_some())
    };
    // The search prefilter needs the lowercased names in slot order.
    let mut lower_end = 0;
    for e in entries {
        if !in_arena(&snap.names, e.name_off, e.name_len) {
            return Err("name out of bounds");
        }
        if !in_arena(&snap.lowers, e.lower_off, e.lower_len) {
            return Err("lowercase name out of bounds");
        }
        if e.lower_off < lower_end {
            return Err("lowercase names out of order");
        }
        lower_end = e.lower_off + e.lower_len;
        if e.parent != NO_PARENT && e.parent as usize >= entries.len() {
            return Err("parent out of range");
        }
    }
    if let Some(root) = snap.root {
        let e = entries.get(root as usize).ok_or("root out of range")?;
        if e.frn != snap.info.root_frn || e.parent != NO_PARENT {
            return Err("bad root entry");
        }
    }
    let mut next_slot = 0;
    for &(slot, parent_frn) in &snap.orphans {
        let e = entries.get(slot as usize).ok_or("orphan out of range")?;
        if slot < next_slot {
            return Err("orphans out of order");
        }
        next_slot = slot + 1;
        if e.flags & (flags::DELETED | flags::ORPHAN) != flags::ORPHAN {
            return Err("listed orphan is not one");
        }
        if e.parent != NO_PARENT && entries[e.parent as usize].frn != parent_frn {
            return Err("orphan parent mismatch");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FsKind, NO_PARENT, RawEntry, flags};

    #[test]
    fn each_save_has_a_temporary_file_of_its_own() {
        let path = Path::new(r"C:\data\index-0000ABCD.bin");
        let (a, b) = (tmp_path(path), tmp_path(path));
        assert_ne!(a, b);
        let name = a.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with(&format!("index-0000ABCD.{}-", std::process::id())),
            "{name}"
        );
        assert!(name.ends_with(".tmp"), "{name}");
        assert_eq!(a.parent(), path.parent());
    }
    use crate::query::parse;
    use crate::search::{SearchOptions, search};

    fn raw(frn: u64, parent: u64, name: &str, is_dir: bool) -> RawEntry {
        RawEntry {
            frn,
            parent_frn: parent,
            name: name.into(),
            is_dir,
            size: 1,
            mtime: 2,
            ctime: 3,
            attrs: 0,
        }
    }

    fn sample() -> VolumeIndex {
        let info = VolumeInfo {
            serial: 7,
            root: "C:\\".into(),
            fs: FsKind::Ntfs,
            root_frn: 5,
        };
        VolumeIndex::build(
            info,
            vec![
                raw(5, 5, ".", true),
                raw(30, 5, "Éa", true),
                raw(31, 30, "b.txt", false),
                raw(90, 77, "lost", true),
                raw(91, 90, "kid.txt", false),
            ],
        )
    }

    fn snapshot(ix: &VolumeIndex) -> Snapshot<'static> {
        Snapshot {
            info: Cow::Owned(ix.info().clone()),
            usn: None,
            names: Cow::Owned(ix.name_arena().to_string()),
            lowers: Cow::Owned(ix.lower_arena().to_string()),
            entries: Cow::Owned(ix.entries().to_vec()),
            root: ix.root_slot(),
            orphans: ix.orphan_links(),
        }
    }

    struct Temp(std::path::PathBuf);
    impl Temp {
        fn new(tag: &str) -> Temp {
            let p = std::env::temp_dir().join(format!("cari-unit-{tag}-{}", std::process::id()));
            std::fs::create_dir_all(&p).unwrap();
            Temp(p)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_hard_link_at_the_tmp_path_is_not_written_through() {
        let dir = Temp::new("tmplink");
        let path = dir.0.join("ix.bin");
        let victim = dir.0.join("victim.txt");
        std::fs::write(&victim, b"keep me").unwrap();
        std::fs::hard_link(&victim, path.with_extension("tmp")).unwrap();
        save(&sample(), &path).unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep me");
        assert!(load(&path).is_ok());
    }

    fn set_age(path: &Path, age: Duration) {
        let f = File::options().write(true).open(path).unwrap();
        f.set_modified(SystemTime::now() - age).unwrap();
    }

    #[test]
    fn stale_tmp_of_a_dead_process_is_removed() {
        let dir = Temp::new("stale");
        let own = std::process::id();
        let live = own.wrapping_add(4);
        let file = |name: String| {
            let p = dir.0.join(name);
            fs::write(&p, b"x").unwrap();
            p
        };
        let dead = file("index-0000ABCD.4000000-1.tmp".into());
        let mine = file(format!("index-0000ABCD.{own}-1.tmp"));
        let fresh = file(format!("index-0000ABCD.{live}-1.tmp"));
        let old = file(format!("index-0000ABCD.{live}-2.tmp"));
        let bin = file("index-0000ABCD.bin".into());
        set_age(&old, Duration::from_secs(2 * 3600));
        // Age alone never removes this process's own file.
        set_age(&mine, Duration::from_secs(2 * 3600));
        let n = remove_stale_tmp(&dir.0, &|p| p == live, SystemTime::now());
        assert_eq!(n, 2);
        assert!(!dead.exists() && !old.exists());
        assert!(mine.exists() && fresh.exists() && bin.exists());
    }

    #[test]
    fn stale_tmp_ignores_other_names() {
        let dir = Temp::new("stale-names");
        let names = [
            "notes.tmp",
            "index-zz.tmp",
            "index-0000ABCD.tmp",
            "index-0000ABCD.4000000.tmp",
            "index-0000ABCD.4000000-x.tmp",
            "index-0000ABCD.+4000000-1.tmp",
            "index-0000ABC.4000000-1.tmp",
            "index-0000ABCG.4000000-1.tmp",
            "index-0000ABCD.4000000-1.bak",
        ];
        for name in names {
            fs::write(dir.0.join(name), b"x").unwrap();
        }
        // A folder is left alone, however it is named.
        fs::create_dir(dir.0.join("index-0000ABCD.4000000-9.tmp")).unwrap();
        assert_eq!(remove_stale_tmp(&dir.0, &|_| false, SystemTime::now()), 0);
        for name in names {
            assert!(dir.0.join(name).exists(), "{name}");
        }
        let missing = dir.0.join("tiada");
        assert_eq!(remove_stale_tmp(&missing, &|_| false, SystemTime::now()), 0);
    }

    #[test]
    fn invalid_references_are_corrupt() {
        let dir = Temp::new("refs");
        let path = dir.0.join("ix.bin");
        let ix = sample();
        type Damage = fn(&mut Snapshot<'static>);
        let cases: [(&str, Damage); 14] = [
            ("name past arena", |s| s.entries.to_mut()[1].name_len = 1000),
            ("name offset overflow", |s| {
                s.entries.to_mut()[1].name_off = u32::MAX
            }),
            ("name splits a char", |s| s.entries.to_mut()[1].name_len = 1),
            ("lower past arena", |s| {
                s.entries.to_mut()[4].lower_len = 1000
            }),
            ("lower splits a char", |s| {
                s.entries.to_mut()[1].lower_len = 1
            }),
            ("lower out of slot order", |s| {
                s.entries.to_mut()[2].lower_off = 0
            }),
            ("parent out of range", |s| s.entries.to_mut()[2].parent = 99),
            ("root out of range", |s| s.root = Some(99)),
            ("root has another frn", |s| s.root = Some(1)),
            ("root has a parent", |s| s.entries.to_mut()[0].parent = 1),
            ("orphan slot out of range", |s| s.orphans[0].0 = 99),
            ("orphan slot not an orphan", |s| s.orphans[0].0 = 1),
            ("orphan slot deleted", |s| {
                s.entries.to_mut()[3].flags |= flags::DELETED
            }),
            ("orphan key disagrees", |s| {
                let i = s.orphans.iter().position(|o| o.0 == 4).unwrap();
                s.orphans[i].1 = 12345;
            }),
        ];
        assert_eq!(ix.entry(3).parent, NO_PARENT);
        write_file(&snapshot(&ix), &path).unwrap();
        assert!(load(&path).is_ok(), "the undamaged snapshot loads");
        for (what, damage) in cases {
            let mut s = snapshot(&ix);
            damage(&mut s);
            write_file(&s, &path).unwrap();
            assert!(
                matches!(load(&path), Err(PersistError::Corrupt(_))),
                "{what}"
            );
        }
    }

    /// Damage behind the checksum: flip payload bytes and decode. Any outcome
    /// but a panic (or a hang) is fine, and whatever loads must work.
    #[test]
    fn damaged_payload_never_panics() {
        let good = postcard::to_allocvec(&snapshot(&sample())).unwrap();
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move |n: usize| {
            seed ^= seed >> 12;
            seed ^= seed << 25;
            seed ^= seed >> 27;
            (seed.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % n
        };
        let mut loaded = 0;
        for _ in 0..3000 {
            let mut bytes = good.clone();
            for _ in 0..1 + next(3) {
                let at = next(bytes.len());
                // Small values keep many references in range.
                bytes[at] = if next(2) == 0 {
                    next(8) as u8
                } else {
                    next(256) as u8
                };
            }
            let Ok(mut ix) = decode(&bytes) else { continue };
            loaded += 1;
            for i in 0..ix.slots() {
                let _ = (ix.full_path(i), ix.name(i), ix.lower_name(i));
            }
            let q = parse("t|a", chrono::Local::now()).unwrap();
            search(&[&ix], &q, &SearchOptions::default());
            ix.insert(raw(77, 5, "new", true));
            ix.remove_frn(30);
            ix.remove_frn(5);
            ix.compact();
            search(&[&ix], &q, &SearchOptions::default());
        }
        assert!(loaded > 0, "the loop never exercised a loaded index");
    }
}
