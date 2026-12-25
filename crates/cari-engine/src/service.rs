//! The search service shared by the indexer, the UI's slow mode and the
//! command line: the loaded volumes, searches with per-client privacy
//! masks, paging of results, and status.
//!
//! **Volumes.** The set of volumes changes only through
//! [`Service::set_volumes`] (reindex), [`Service::add_volume`] and
//! [`Service::remove_volume`] (hotplug); each change makes a new set, and a
//! set already handed out stays as it was. Each volume sits behind its own
//! `RwLock` and has an [`Volume::id`] that no other volume of the service
//! ever has, so a live thread can tell its volume from one loaded later at
//! the same root. Every change to an index — live updates (Task 6), compaction,
//! anything else — goes through [`Service::modify`], which gives the volume
//! a new generation before releasing the write lock, so no search sees a
//! changed index with an old generation. Generations are unique across the
//! service, so a mask is never reused for a different index state, even
//! across `set_volumes`.
//!
//! **Privacy.** Unless the request has `show_all`, each volume is searched
//! with the client's [`PrivacyMasks`] mask, and every row sent is checked
//! again against the same rules by its full path, which catches folders
//! moved into hidden ones since the mask was computed. A row failing that
//! check is dropped and `total` goes down by one (once per row). The
//! machine reads behind a mask happen before any volume lock is taken.
//!
//! **Paging.** The full, sorted result of a connection's latest search is
//! kept, one per (client SID, [`ConnId`]); [`Service::page`] serves later
//! rows from it, by position in that result. A page skips positions whose
//! rows the client may not see and stops early once its paths reach
//! [`PAGE_BYTES`], so clients ask for the next page at the response's
//! `next_offset`, never at `offset + rows.len()`. The server calls
//! [`Service::close`] when a connection ends.
//!
//! **Errors.** A query that does not parse gives `Error` with the parse
//! message in the request's language. A cancelled search, or a page of a
//! search that is no longer kept, gives `Error` with an empty message: not
//! something to show, the client searches again.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard};
use std::time::{Instant, SystemTime};

use cari_core::fuzzy::{suggest, suggestion_term};
use cari_core::query;
use cari_core::search::{Hit, SearchOptions, search};
use cari_core::{FsKind, VolumeIndex};
use cari_ipc::proto::{HitRow, Response, SearchReq, VolumeStatus};
use cari_win::HiddenPaths;
use fixedbitset::FixedBitSet;

use crate::load::{LoadWarning, LoadedVolume, Mode};
use crate::paths;
use crate::privacy::{Mask, PrivacyMasks};

/// Most "did you mean" names sent.
const MAX_SUGGESTIONS: usize = 5;
/// Most rows in one response, whatever the request asks for.
pub const MAX_PAGE: u32 = 5_000;
/// A page stops adding rows once their paths reach this many bytes, well
/// under the 64 MiB response limit.
pub const PAGE_BYTES: usize = 32 << 20;

/// One loaded volume.
pub struct Volume {
    /// Private, so that the index object can only be replaced through
    /// [`Volume::replace_index`], which also renames it (`index_id`).
    index: VolumeIndex,
    pub mode: Mode,
    /// The index may be missing recent changes.
    pub stale: bool,
    /// Kept current by a live thread.
    pub live: bool,
    pub warnings: Vec<LoadWarning>,
    /// Changes whenever the index does; see the module notes.
    pub generation: u64,
    /// Names the index object: new when the index is replaced (loaded,
    /// swapped in), kept while [`Service::modify`] edits it in place. A
    /// privacy mask is extended, not recomputed, only within one.
    index_id: u64,
    /// Unique in the service, never reused.
    pub id: u64,
    /// Changed since it was last saved. Writers set it under the write
    /// lock; the saver clears it under a read lock while it writes the file.
    pub dirty: AtomicBool,
    /// Loaded from another folder's index file
    /// ([`LoadedVolume::borrowed`]): never saved until a walk replaces the
    /// index ([`Service::swap_index`]).
    pub borrowed: bool,
}

/// Names index objects; see [`Volume::index_id`]. Process-wide, so no two
/// volumes of any service share one.
static INDEX_IDS: AtomicU64 = AtomicU64::new(1);

impl Volume {
    /// A volume holding `index`, with a fresh index id and generation 0,
    /// not stale, not live, clean, without warnings.
    pub fn new(index: VolumeIndex, mode: Mode, id: u64) -> Volume {
        Volume {
            index,
            mode,
            stale: false,
            live: false,
            warnings: Vec::new(),
            generation: 0,
            index_id: INDEX_IDS.fetch_add(1, Ordering::Relaxed),
            id,
            dirty: AtomicBool::new(false),
            borrowed: false,
        }
    }

    pub fn index(&self) -> &VolumeIndex {
        &self.index
    }

    /// The index, to edit in place (keeps its id; see the module notes on
    /// [`Service::modify`]).
    pub fn index_mut(&mut self) -> &mut VolumeIndex {
        &mut self.index
    }

    /// Puts `index` in place of the current one, under a new index id, so
    /// that no mask of the old index is taken as current for it. Returns
    /// the old index.
    pub fn replace_index(&mut self, index: VolumeIndex) -> VolumeIndex {
        self.index_id = INDEX_IDS.fetch_add(1, Ordering::Relaxed);
        std::mem::replace(&mut self.index, index)
    }

    /// Names the index object: changes with [`Volume::replace_index`] (and
    /// differs between volumes), not with edits through
    /// [`Volume::index_mut`].
    pub fn index_id(&self) -> u64 {
        self.index_id
    }
}

/// One client connection, numbered by the pipe server (or the UI's local
/// backend), so that two connections of the same user keep separate
/// results.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ConnId(pub u64);

/// The volumes, as one set.
type VolumeSet = Arc<[Arc<RwLock<Volume>>]>;

/// A connection's latest search, for paging.
struct Kept {
    seq: u64,
    /// Every hit, sorted.
    hits: Arc<Vec<Hit>>,
    /// Matches, less rows the privacy check dropped.
    total: u64,
    /// Positions in `hits` already dropped and counted.
    dropped: HashSet<u32>,
    show_all: bool,
    /// The set `hits` refer to.
    set: VolumeSet,
}

pub struct Service {
    volumes: RwLock<VolumeSet>,
    data_dir: PathBuf,
    masks: PrivacyMasks,
    /// Latest search per (client SID uppercased, connection).
    kept: Mutex<HashMap<(String, ConnId), Kept>>,
    generations: AtomicU64,
    ids: AtomicU64,
    /// [`PAGE_BYTES`]; smaller in tests.
    page_bytes: usize,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn read<T>(l: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    l.read().unwrap_or_else(PoisonError::into_inner)
}

/// A page of rows.
struct Page {
    rows: Vec<HitRow>,
    /// Positions newly found hidden.
    newly_dropped: u64,
    /// Position after the last one covered.
    next: usize,
}

/// What a page of rows needs from a search.
struct Rows<'a> {
    guards: &'a [RwLockReadGuard<'a, Volume>],
    /// One per volume; `None` with `show_all`.
    masks: Option<&'a [Arc<Mask>]>,
    page_bytes: usize,
}

impl Rows<'_> {
    /// The row of `hit`, or `None` if the client may not see it (any more).
    fn row(&self, hit: Hit) -> Option<HitRow> {
        let v = self.guards.get(usize::from(hit.vol))?;
        let ix = &v.index;
        if hit.idx >= ix.slots() || !ix.is_searchable(hit.idx) {
            return None;
        }
        let mask = self.masks.map(|m| &m[usize::from(hit.vol)]);
        if let Some(m) = mask
            && masked(&m.bits, hit.idx)
        {
            return None;
        }
        let path = ix.full_path(hit.idx);
        if mask.is_some_and(|m| m.rules.hides(&path)) {
            return None;
        }
        let e = ix.entry(hit.idx);
        Some(HitRow {
            name_start: path.rfind('\\').map_or(0, |i| i + 1) as u32,
            path,
            size: e.size,
            mtime: e.mtime,
            ctime: e.ctime,
            is_dir: e.flags & cari_core::model::flags::DIR != 0,
            stale: v.stale,
        })
    }

    /// Rows for `hits[start..end]`, stopping before a row that would take
    /// the paths past `page_bytes` (a page always gets its first row).
    /// Positions that give no row are added to `dropped`.
    fn page(&self, hits: &[Hit], start: usize, end: usize, dropped: &mut HashSet<u32>) -> Page {
        let mut rows = Vec::with_capacity(end.saturating_sub(start));
        let mut newly_dropped = 0;
        let mut bytes = 0usize;
        for (pos, &hit) in hits.iter().enumerate().take(end).skip(start) {
            match self.row(hit) {
                Some(r) => {
                    if !rows.is_empty() && bytes + r.path.len() > self.page_bytes {
                        return Page {
                            rows,
                            newly_dropped,
                            next: pos,
                        };
                    }
                    bytes += r.path.len();
                    rows.push(r);
                }
                None => newly_dropped += u64::from(dropped.insert(pos as u32)),
            }
        }
        Page {
            rows,
            newly_dropped,
            next: end.max(start),
        }
    }
}

/// Gives a new index room to grow by an eighth (at least [`HEADROOM_MIN`]
/// entries) while nobody holds it: growing past its capacity under the
/// write lock would copy every entry there (a quarter second at 2 million).
fn reserve_headroom(ix: &mut VolumeIndex) {
    let want = (ix.slots() as usize / 8).max(HEADROOM_MIN);
    if ix.spare_capacity() < want {
        ix.reserve(want);
    }
}

/// Least room [`reserve_headroom`] leaves.
const HEADROOM_MIN: usize = 4_096;

fn masked(bits: &FixedBitSet, idx: u32) -> bool {
    idx as usize >= bits.len() || bits.contains(idx as usize)
}

/// Comparison form of a volume root: lowercase, without trailing
/// backslashes.
fn root_key(root: &str) -> String {
    root.trim_end_matches('\\').to_lowercase()
}

/// A position as sent to the client.
fn pos32(pos: usize) -> u32 {
    u32::try_from(pos).unwrap_or(u32::MAX)
}

impl Service {
    pub fn new(volumes: Vec<LoadedVolume>, data_dir: PathBuf) -> Arc<Service> {
        Self::with_privacy(volumes, data_dir, PrivacyMasks::new())
    }

    /// A service whose masks are `masks` (tests give them fake folders).
    pub fn with_privacy(
        volumes: Vec<LoadedVolume>,
        data_dir: PathBuf,
        masks: PrivacyMasks,
    ) -> Arc<Service> {
        Arc::new(Self::build(volumes, data_dir, masks, PAGE_BYTES))
    }

    fn build(
        volumes: Vec<LoadedVolume>,
        data_dir: PathBuf,
        masks: PrivacyMasks,
        page_bytes: usize,
    ) -> Service {
        let svc = Service {
            volumes: RwLock::new(Arc::from(Vec::new())),
            data_dir,
            masks,
            kept: Mutex::new(HashMap::new()),
            generations: AtomicU64::new(0),
            ids: AtomicU64::new(0),
            page_bytes,
        };
        svc.set_volumes(volumes);
        svc
    }

    /// The current set of volumes, to read. Change an index only through
    /// [`Service::modify`]. A later [`Service::set_volumes`] does not change
    /// a set already returned.
    pub fn volumes(&self) -> Arc<[Arc<RwLock<Volume>>]> {
        Arc::clone(&read(&self.volumes))
    }

    /// The clients' privacy masks, for diagnostics.
    pub fn masks(&self) -> &PrivacyMasks {
        &self.masks
    }

    /// The folder holding the index files.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    fn volume(&self, mut l: LoadedVolume) -> Arc<RwLock<Volume>> {
        reserve_headroom(&mut l.index);
        let warnings = warnings_of(&mut l);
        let generation = self.next_generation();
        let mut v = Volume::new(
            l.index,
            l.mode,
            self.ids.fetch_add(1, Ordering::Relaxed) + 1,
        );
        v.stale = l.stale;
        v.borrowed = l.borrowed;
        v.warnings = warnings;
        v.generation = generation;
        Arc::new(RwLock::new(v))
    }

    /// Replaces the set with `edit` applied to the current one. Kept
    /// results and masks of the old set are forgotten (masks are filed by
    /// position in the set).
    fn edit_set<R>(&self, edit: impl FnOnce(&mut Vec<Arc<RwLock<Volume>>>) -> R) -> R {
        let mut current = self.volumes.write().unwrap_or_else(PoisonError::into_inner);
        let mut set: Vec<Arc<RwLock<Volume>>> = current.iter().cloned().collect();
        let r = edit(&mut set);
        *current = Arc::from(set);
        drop(current);
        self.masks.clear();
        lock(&self.kept).clear();
        r
    }

    /// Replaces every volume (reindex).
    pub fn set_volumes(&self, v: Vec<LoadedVolume>) {
        let fresh: Vec<_> = v.into_iter().map(|l| self.volume(l)).collect();
        self.edit_set(|set| *set = fresh);
    }

    /// Adds a volume (plugged in) and returns its [`Volume::id`]. `None`,
    /// and nothing changed, when the service already has a volume at the
    /// same root (a reindex may have loaded it meanwhile): a root is never
    /// in the set twice.
    pub fn add_volume(&self, v: LoadedVolume) -> Option<u64> {
        let key = root_key(&v.index.info().root);
        let has_root = |set: &[Arc<RwLock<Volume>>]| {
            set.iter()
                .any(|v| root_key(&read(v).index.info().root) == key)
        };
        if has_root(&self.volumes()) {
            return None;
        }
        let vol = self.volume(v);
        let id = read(&vol).id;
        // Checked again under the set's lock, against a concurrent change.
        self.edit_set(|set| {
            if has_root(set) {
                return None;
            }
            set.push(vol);
            Some(id)
        })
    }

    /// Replaces the index of the volume with [`Volume::id`] `id` by `l` (a
    /// rescan or walk finished in the background), keeping its id and live
    /// flag. The volume is put in a new set, so kept results (which point
    /// into the old index) and masks are forgotten; the client searches
    /// again. The new index is marked [`Volume::dirty`]: it is not saved
    /// yet. Returns whether there was such a volume.
    pub fn swap_index(&self, id: u64, mut l: LoadedVolume) -> bool {
        reserve_headroom(&mut l.index);
        let warnings = warnings_of(&mut l);
        let generation = self.next_generation();
        self.edit_set(|set| {
            let Some(pos) = set.iter().position(|v| read(v).id == id) else {
                return false;
            };
            let live = read(&set[pos]).live;
            let mut v = Volume::new(l.index, l.mode, id);
            v.stale = l.stale;
            v.borrowed = l.borrowed;
            v.live = live;
            v.warnings = warnings;
            v.generation = generation;
            v.dirty = AtomicBool::new(true);
            set[pos] = Arc::new(RwLock::new(v));
            true
        })
    }

    /// Whether `set` is still the current set of volumes.
    fn is_current_set(&self, set: &VolumeSet) -> bool {
        Arc::ptr_eq(set, &read(&self.volumes))
    }

    /// Removes the volume with [`Volume::id`] `id` (unplugged). Returns
    /// whether there was one.
    pub fn remove_volume(&self, id: u64) -> bool {
        self.edit_set(|set| {
            let before = set.len();
            set.retain(|v| read(v).id != id);
            set.len() != before
        })
    }

    /// A generation no volume has had.
    fn next_generation(&self) -> u64 {
        self.generations.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Runs `f` on volume `vol` under its write lock and gives the volume a
    /// new generation before the lock is released. The only way to change
    /// an index: live writers and compaction must use it. `None` if there
    /// is no volume `vol` (`f` is not run).
    pub fn modify<R>(&self, vol: usize, f: impl FnOnce(&mut Volume) -> R) -> Option<R> {
        let set = self.volumes();
        let mut v = set
            .get(vol)?
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let r = f(&mut v);
        v.generation = self.next_generation();
        Some(r)
    }

    /// Ends connection `conn`: its kept results are dropped.
    pub fn close(&self, conn: ConnId) {
        lock(&self.kept).retain(|(_, c), _| *c != conn);
    }

    /// The folders behind each volume's mask for `sid`, read from the
    /// machine before any volume lock is taken; `None` where the mask is
    /// already current.
    fn prepare(&self, sid: &str, set: &VolumeSet) -> Vec<Option<HiddenPaths>> {
        set.iter()
            .enumerate()
            .map(|(i, v)| {
                let (root, generation) = {
                    let v = read(v);
                    (v.index.info().root.clone(), v.generation)
                };
                (!self.masks.is_current(sid, i, generation))
                    .then(|| self.masks.hidden_paths(&root, sid))
            })
            .collect()
    }

    /// The masks of `guards` for `sid`; `paths` from [`Service::prepare`].
    /// A volume changed since `prepare` reuses its folders, which depend on
    /// the machine, not the index; one whose mask was current then but is
    /// not now reads them under the lock (rare).
    fn masks_of(
        &self,
        sid: &str,
        guards: &[RwLockReadGuard<Volume>],
        paths: &[Option<HiddenPaths>],
    ) -> Vec<Arc<Mask>> {
        guards
            .iter()
            .enumerate()
            .map(|(i, g)| {
                self.masks
                    .mask(sid, i, g, paths.get(i).and_then(Option::as_ref))
            })
            .collect()
    }

    /// Runs `req` for connection `conn` of client `client_sid` and returns
    /// its first page, or `Error` (see the module notes). Stops early when
    /// `cancel` is set.
    pub fn search(
        &self,
        client_sid: &str,
        conn: ConnId,
        req: &SearchReq,
        cancel: &AtomicBool,
    ) -> Response {
        let started = Instant::now();
        let gone = || Response::Error {
            seq: req.seq,
            message: String::new(),
        };
        let q = match query::parse(&req.query, chrono::Local::now()) {
            Ok(q) => q,
            Err(e) => {
                return Response::Error {
                    seq: req.seq,
                    message: e.message(req.lang),
                };
            }
        };
        let set = self.volumes();
        let paths = if req.show_all {
            Vec::new()
        } else {
            self.prepare(client_sid, &set)
        };
        let guards: Vec<RwLockReadGuard<Volume>> = set.iter().map(|v| read(v)).collect();
        let masks = (!req.show_all).then(|| self.masks_of(client_sid, &guards, &paths));
        let hidden: Vec<Option<&FixedBitSet>> = match &masks {
            Some(m) => m.iter().map(|m| Some(&*m.bits)).collect(),
            None => Vec::new(),
        };
        let indexes: Vec<&VolumeIndex> = guards.iter().map(|g| &g.index).collect();
        let opts = SearchOptions {
            limit: usize::MAX,
            sort: req.sort,
            descending: req.descending,
            show_system: req.show_system,
            hidden: hidden.clone(),
            cancel: Some(cancel),
        };
        let result = search(&indexes, &q, &opts);
        if result.cancelled || cancel.load(Ordering::Relaxed) {
            return gone();
        }

        let rows_of = Rows {
            guards: &guards,
            masks: masks.as_deref(),
            page_bytes: self.page_bytes,
        };
        let end = result.hits.len().min(req.page.min(MAX_PAGE) as usize);
        let mut dropped = HashSet::new();
        let page = rows_of.page(&result.hits, 0, end, &mut dropped);
        let total = (result.total as u64).saturating_sub(page.newly_dropped);
        let suggestions = match suggestion_term(&q) {
            Some(term) if total == 0 => {
                suggest(&indexes, &term, MAX_SUGGESTIONS, &hidden, req.show_system)
            }
            _ => Vec::new(),
        };
        let indexed = indexes.iter().map(|ix| ix.live_len() as u64).sum();
        let stale = guards.iter().any(|g| g.stale);
        drop(guards);

        let mut kept = lock(&self.kept);
        // A newer search may have started while this one ran; or the set
        // changed (its kept results were cleared after the change, so ours
        // would point into a set already replaced).
        if cancel.load(Ordering::Relaxed) || !self.is_current_set(&set) {
            return gone();
        }
        kept.insert(
            (client_sid.to_ascii_uppercase(), conn),
            Kept {
                seq: req.seq,
                hits: Arc::new(result.hits),
                total,
                dropped,
                show_all: req.show_all,
                set,
            },
        );
        Response::Results {
            seq: req.seq,
            offset: 0,
            next_offset: pos32(page.next),
            total,
            rows: page.rows,
            suggestions,
            elapsed_ms: elapsed_ms(started),
            indexed,
            stale,
        }
    }

    /// Rows from position `offset`, at most `count` (and [`MAX_PAGE`]) of
    /// them, of the latest search of connection `conn` of `client_sid`,
    /// which must be search `seq`.
    pub fn page(
        &self,
        client_sid: &str,
        conn: ConnId,
        seq: u64,
        offset: u32,
        count: u32,
    ) -> Response {
        let started = Instant::now();
        let gone = || Response::Error {
            seq,
            message: String::new(),
        };
        let key = (client_sid.to_ascii_uppercase(), conn);
        let (hits, set, show_all) = match lock(&self.kept).get(&key) {
            Some(k) if k.seq == seq => (Arc::clone(&k.hits), Arc::clone(&k.set), k.show_all),
            _ => return gone(),
        };
        let paths = if show_all {
            Vec::new()
        } else {
            self.prepare(client_sid, &set)
        };
        let guards: Vec<RwLockReadGuard<Volume>> = set.iter().map(|v| read(v)).collect();
        let masks = (!show_all).then(|| self.masks_of(client_sid, &guards, &paths));
        let rows_of = Rows {
            guards: &guards,
            masks: masks.as_deref(),
            page_bytes: self.page_bytes,
        };
        let start = (offset as usize).min(hits.len());
        let end = start
            .saturating_add(count.min(MAX_PAGE) as usize)
            .min(hits.len());
        let mut dropped = HashSet::new();
        let page = rows_of.page(&hits, start, end, &mut dropped);
        let indexed = guards.iter().map(|g| g.index.live_len() as u64).sum();
        let stale = guards.iter().any(|g| g.stale);
        drop(guards);

        let total = {
            let mut kept = lock(&self.kept);
            match kept.get_mut(&key) {
                Some(k) if k.seq == seq => {
                    let newly = dropped.into_iter().filter(|&p| k.dropped.insert(p)).count();
                    k.total = k.total.saturating_sub(newly as u64);
                    k.total
                }
                // Replaced meanwhile: these rows belong to a search the
                // client no longer wants.
                _ => return gone(),
            }
        };
        Response::Results {
            seq,
            offset,
            next_offset: pos32(page.next),
            total,
            rows: page.rows,
            suggestions: Vec::new(),
            elapsed_ms: elapsed_ms(started),
            indexed,
            stale,
        }
    }

    /// One line per volume.
    pub fn status(&self) -> Response {
        let set = self.volumes();
        let volumes = set
            .iter()
            .map(|v| {
                let v = read(v);
                let info = v.index.info();
                let index_file = paths::index_path_in(&self.data_dir, info.serial);
                let index_age_s = std::fs::metadata(index_file)
                    .and_then(|m| m.modified())
                    .ok()
                    .map(|t| {
                        SystemTime::now()
                            .duration_since(t)
                            .unwrap_or_default()
                            .as_secs()
                    });
                VolumeStatus {
                    root: info.root.clone(),
                    fs: match &info.fs {
                        FsKind::Ntfs => "NTFS".to_string(),
                        FsKind::Other(name) => name.clone(),
                    },
                    entries: v.index.live_len() as u64,
                    fast: v.mode == Mode::Fast,
                    stale: v.stale,
                    index_age_s,
                    live: v.live,
                    warnings: v.warnings.clone(),
                }
            })
            .collect();
        Response::Status { volumes }
    }
}

/// A loaded volume's warnings, with its save error as one more.
fn warnings_of(l: &mut LoadedVolume) -> Vec<LoadWarning> {
    let mut warnings = std::mem::take(&mut l.warnings);
    if let Some(e) = &l.save_error {
        warnings.push(LoadWarning::SaveFailed {
            detail: e.to_string(),
        });
    }
    warnings
}

fn elapsed_ms(started: Instant) -> u32 {
    u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Barrier};
    use std::time::Duration;

    use cari_core::query::parse;
    use cari_core::{FsKind, RawEntry, VolumeIndex, VolumeInfo};
    use cari_ipc::proto::{HitRow, Lang, Response, SearchReq, SortKey};

    use super::*;
    use crate::load::{LoadedVolume, Mode, load_roots_in};

    /// A client that owns none of the fixture's recycle bins.
    const SID: &str = "S-1-5-21-9-9-9-500";
    /// The owner of the fixture's recycle bin.
    const BIN_SID: &str = "S-1-5-21-1-2-3-1001";
    /// The connection of most tests.
    const C: ConnId = ConnId(1);

    /// Marks volume 0 as changed, as a writer using `modify` would.
    fn bump(svc: &Service) {
        svc.modify(0, |_| ()).unwrap();
    }

    /// A unique temp directory, removed on drop.
    struct Temp(PathBuf);

    impl Temp {
        fn new(tag: &str) -> Temp {
            let p = std::env::temp_dir().join(format!("cari-svc-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Temp(p)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn touch(root: &Path, rel: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"x").unwrap();
    }

    /// The privacy fixture: another user's recycle bin holding `rahsia.txt`.
    fn bin(root: &Path) {
        touch(root, &format!(r"$Recycle.Bin\{BIN_SID}\rahsia.txt"));
    }

    /// A service over `root` walked as one volume, after `build` fills it.
    struct Fixture {
        svc: Arc<Service>,
        _root: Temp,
        _data: Temp,
    }

    fn fixture(tag: &str, build: impl FnOnce(&Path)) -> Fixture {
        fixture_with(tag, PrivacyMasks::new(), PAGE_BYTES, build)
    }

    fn fixture_with(
        tag: &str,
        masks: PrivacyMasks,
        page_bytes: usize,
        build: impl FnOnce(&Path),
    ) -> Fixture {
        let root = Temp::new(&format!("{tag}-root"));
        build(&root.0);
        let data = Temp::new(&format!("{tag}-data"));
        let (vols, errors) = load_roots_in(&data.0, std::slice::from_ref(&root.0), false);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(vols.len(), 1);
        Fixture {
            svc: Arc::new(Service::build(vols, data.0.clone(), masks, page_bytes)),
            _root: root,
            _data: data,
        }
    }

    /// A service over one built volume of `files` files named `f<i>.txt`
    /// in the root, which is the temp folder `root`.
    fn synthetic(root: &Temp, data: &Temp, files: u64) -> Arc<Service> {
        let info = VolumeInfo {
            serial: 0xCA9CE1,
            root: format!("{}\\", root.0.display()),
            fs: FsKind::Other("FAT32".into()),
            root_frn: 1,
        };
        let mut raws = vec![RawEntry {
            is_dir: true,
            ..file(1, 1, ".")
        }];
        raws.extend((0..files).map(|i| file(10 + i, 1, &format!("f{i}.txt"))));
        let lv = LoadedVolume {
            index: VolumeIndex::build(info, raws),
            mode: Mode::Slow,
            stale: false,
            save_error: None,
            warnings: Vec::new(),
            index_file: None,
            borrowed: false,
        };
        Service::new(vec![lv], data.0.clone())
    }

    fn req(seq: u64, query: &str, page: u32) -> SearchReq {
        SearchReq {
            seq,
            query: query.to_string(),
            page,
            sort: SortKey::Name,
            descending: false,
            show_all: false,
            show_system: false,
            lang: Lang::En,
        }
    }

    struct Found {
        seq: u64,
        offset: u32,
        next_offset: u32,
        total: u64,
        rows: Vec<HitRow>,
        suggestions: Vec<String>,
    }

    fn found(r: Response) -> Found {
        match r {
            Response::Results {
                seq,
                offset,
                next_offset,
                total,
                rows,
                suggestions,
                ..
            } => Found {
                seq,
                offset,
                next_offset,
                total,
                rows,
                suggestions,
            },
            other => panic!("expected Results, got {other:?}"),
        }
    }

    fn error(r: Response) -> (u64, String) {
        match r {
            Response::Error { seq, message } => (seq, message),
            other => panic!("expected Error, got {other:?}"),
        }
    }

    fn search(svc: &Service, sid: &str, r: &SearchReq) -> Response {
        svc.search(sid, C, r, &AtomicBool::new(false))
    }

    fn names(rows: &[HitRow]) -> Vec<&str> {
        rows.iter()
            .map(|r| &r.path[r.name_start as usize..])
            .collect()
    }

    /// The live slot whose full path ends with `suffix`, and its frn.
    fn slot_of(svc: &Service, suffix: &str) -> (u32, u64) {
        let set = svc.volumes();
        let v = set[0].read().unwrap();
        let ix = &v.index;
        let slot = ix
            .iter_live()
            .find(|&s| ix.full_path(s).ends_with(suffix))
            .unwrap_or_else(|| panic!("no entry ends with {suffix}"));
        (slot, ix.entry(slot).frn)
    }

    fn file(frn: u64, parent_frn: u64, name: &str) -> RawEntry {
        RawEntry {
            frn,
            parent_frn,
            name: name.to_string(),
            is_dir: false,
            size: 1,
            mtime: 1,
            ctime: 1,
            attrs: 0,
        }
    }

    fn hundreds(root: &Path) {
        for i in 0..250 {
            touch(root, &format!(r"Dokumen\fail{i:04}.txt"));
        }
    }

    #[test]
    fn add_volume_refuses_a_root_already_present() {
        let f = fixture("dup-root", hundreds);
        let root = f._root.0.clone();
        let (mut again, errors) = load_roots_in(&f._data.0, std::slice::from_ref(&root), false);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(f.svc.add_volume(again.pop().unwrap()), None);
        assert_eq!(f.svc.volumes().len(), 1);
        assert_eq!(root_key(r"C:\Data\"), root_key(r"c:\data"));
        // A new root is added.
        let other_root = Temp::new("dup-root-other");
        touch(&other_root.0, "x.txt");
        let (mut fresh, _) = load_roots_in(&f._data.0, std::slice::from_ref(&other_root.0), false);
        assert!(f.svc.add_volume(fresh.pop().unwrap()).is_some());
        assert_eq!(f.svc.volumes().len(), 2);
    }

    #[test]
    fn search_returns_first_page_and_total() {
        let f = fixture("first-page", hundreds);
        let r = found(search(&f.svc, SID, &req(3, "fail", 100)));
        assert_eq!((r.seq, r.offset, r.total), (3, 0, 250));
        assert_eq!(r.rows.len(), 100);
        assert_eq!(names(&r.rows)[0], "fail0000.txt");
        assert_eq!(names(&r.rows)[99], "fail0099.txt");
        assert!(
            r.rows
                .iter()
                .all(|row| !row.is_dir && row.path.contains(r"\Dokumen\"))
        );
        assert!(r.suggestions.is_empty());
    }

    #[test]
    fn page_serves_rest_without_research() {
        let f = fixture("paging", hundreds);
        let all = found(search(&f.svc, SID, &req(1, "fail", 1000)));
        assert_eq!(all.rows.len(), 250);
        let first = found(search(&f.svc, SID, &req(2, "fail", 100)));
        assert_eq!(first.rows, all.rows[..100]);

        // A change after the search does not alter its pages: they come from
        // the search's results, not a new search.
        let (_, dir) = slot_of(&f.svc, r"\Dokumen");
        f.svc
            .modify(0, |v| v.index.insert(file(9_000_000, dir, "fail0000a.txt")))
            .unwrap();

        let second = found(f.svc.page(SID, C, 2, 100, 100));
        assert_eq!((second.seq, second.offset, second.total), (2, 100, 250));
        assert_eq!(second.rows, all.rows[100..200]);
        let tail = found(f.svc.page(SID, C, 2, 200, 100));
        assert_eq!(tail.rows, all.rows[200..]);
        assert!(found(f.svc.page(SID, C, 2, 400, 100)).rows.is_empty());

        // Only the latest search of a client is kept, and only for that client.
        assert_eq!(error(f.svc.page(SID, C, 1, 100, 100)), (1, String::new()));
        assert_eq!(error(f.svc.page(BIN_SID, C, 2, 100, 100)).0, 2);
    }

    #[test]
    fn new_search_cancels_previous() {
        // The service reports a cancelled search as `Error` with an empty
        // message and the search's seq; it keeps no results for paging.
        let root = Temp::new("cancel-root");
        let data = Temp::new("cancel-data");
        let svc = synthetic(&root, &data, 200_000);

        let cancel = AtomicBool::new(true);
        assert_eq!(
            error(svc.search(SID, C, &req(5, "f", 100), &cancel)),
            (5, String::new())
        );
        assert_eq!(error(svc.page(SID, C, 5, 0, 10)).0, 5);

        let r = found(search(&svc, SID, &req(6, "f", 100)));
        assert_eq!((r.total, r.rows.len()), (200_000, 100));
    }

    #[test]
    fn other_sid_bin_hidden_and_show_all_reveals() {
        let f = fixture("bin", bin);
        let hidden = found(search(&f.svc, SID, &req(1, "rahsia", 100)));
        assert_eq!((hidden.total, hidden.rows.len()), (0, 0));

        let all = SearchReq {
            show_all: true,
            ..req(2, "rahsia", 100)
        };
        let shown = found(search(&f.svc, SID, &all));
        assert_eq!((shown.total, names(&shown.rows)), (1, vec!["rahsia.txt"]));

        // The bin's owner sees it without "show all".
        let own = found(search(&f.svc, BIN_SID, &req(3, "rahsia", 100)));
        assert_eq!(own.total, 1);
    }

    #[test]
    fn new_slot_beyond_mask_is_hidden_until_recompute() {
        let f = fixture("new-slot", |root| {
            bin(root);
            touch(root, r"Dokumen\lama.txt");
        });
        // Masks for SID are computed here.
        assert_eq!(found(search(&f.svc, SID, &req(1, "lama", 100))).total, 1);

        let (_, bin_dir) = slot_of(&f.svc, BIN_SID);
        let (_, docs) = slot_of(&f.svc, r"\Dokumen");
        let insert = |raw: RawEntry| {
            f.svc.volumes()[0].write().unwrap().index.insert(raw);
        };

        insert(file(9_000_001, bin_dir, "baru-rahsia.txt"));
        assert_eq!(
            found(search(&f.svc, SID, &req(2, "baru-rahsia", 100))).total,
            0
        );
        bump(&f.svc);
        // Recomputed: hidden by the mask itself now.
        assert_eq!(
            found(search(&f.svc, SID, &req(3, "baru-rahsia", 100))).total,
            0
        );
        let all = SearchReq {
            show_all: true,
            ..req(4, "baru-rahsia", 100)
        };
        assert_eq!(found(search(&f.svc, SID, &all)).total, 1);

        insert(file(9_000_002, docs, "baru-awam.txt"));
        assert_eq!(
            found(search(&f.svc, SID, &req(5, "baru-awam", 100))).total,
            0
        );
        bump(&f.svc);
        let r = found(search(&f.svc, SID, &req(6, "baru-awam", 100)));
        assert_eq!((r.total, names(&r.rows)), (1, vec!["baru-awam.txt"]));
    }

    #[test]
    fn moved_dir_rechecked_by_path() {
        let f = fixture("moved", |root| {
            bin(root);
            touch(root, r"Projek\a\nota-projek.txt");
        });
        assert_eq!(
            found(search(&f.svc, SID, &req(1, "nota-projek", 100))).total,
            1
        );

        // Move `Projek\a` into the other user's bin without bumping: the file
        // keeps its slot, which the old mask shows.
        let (_, bin_dir) = slot_of(&f.svc, BIN_SID);
        let (_, projek) = slot_of(&f.svc, r"\Projek");
        let (_, a) = slot_of(&f.svc, r"\Projek\a");
        {
            let set = f.svc.volumes();
            let mut v = set[0].write().unwrap();
            assert!(v.index.remove_link(a, projek, "a"));
            v.index.insert(RawEntry {
                is_dir: true,
                ..file(a, bin_dir, "a")
            });
        }

        let r = found(search(&f.svc, SID, &req(2, "nota-projek", 100)));
        assert_eq!((r.total, r.rows.len()), (0, 0));
        let all = SearchReq {
            show_all: true,
            ..req(3, "nota-projek", 100)
        };
        let shown = found(search(&f.svc, SID, &all));
        assert_eq!(shown.total, 1);
        assert!(
            shown.rows[0].path.contains(r"\$Recycle.Bin\"),
            "{}",
            shown.rows[0].path
        );
    }

    #[test]
    fn rows_dropped_on_later_pages_are_counted_once() {
        let f = fixture("page-drop", |root| {
            bin(root);
            for i in 0..20 {
                touch(root, &format!(r"Projek\a\nota{i:02}.txt"));
            }
        });
        let first = found(search(&f.svc, SID, &req(1, "nota", 5)));
        assert_eq!((first.total, first.rows.len()), (20, 5));

        let (_, bin_dir) = slot_of(&f.svc, BIN_SID);
        let (_, projek) = slot_of(&f.svc, r"\Projek");
        let (_, a) = slot_of(&f.svc, r"\Projek\a");
        {
            let set = f.svc.volumes();
            let mut v = set[0].write().unwrap();
            assert!(v.index.remove_link(a, projek, "a"));
            v.index.insert(RawEntry {
                is_dir: true,
                ..file(a, bin_dir, "a")
            });
        }
        let next = found(f.svc.page(SID, C, 1, 5, 5));
        assert_eq!((next.total, next.rows.len()), (15, 0));
        // Asking for the same rows again does not count them again.
        assert_eq!(found(f.svc.page(SID, C, 1, 5, 5)).total, 15);
    }

    #[test]
    fn parse_error_is_localised() {
        let f = fixture("parse", hundreds);
        let ms = SearchReq {
            lang: Lang::Ms,
            ..req(9, "\"abc", 100)
        };
        let expected = parse("\"abc", chrono::Local::now()).unwrap_err();
        let (seq, message) = error(search(&f.svc, SID, &ms));
        assert_eq!(seq, 9);
        assert_eq!(message, expected.message(Lang::Ms));
        assert_ne!(message, expected.message(Lang::En));
    }

    #[test]
    fn suggestions_respect_masks() {
        let f = fixture("suggest", |root| {
            bin(root);
            touch(root, r"Dokumen\rahsio.txt");
        });
        let r = found(search(&f.svc, SID, &req(1, "rahsiu", 100)));
        assert_eq!(
            (r.total, r.suggestions.clone()),
            (0, vec!["rahsio.txt".to_string()])
        );

        let all = SearchReq {
            show_all: true,
            ..req(2, "rahsiu", 100)
        };
        let mut s = found(search(&f.svc, SID, &all)).suggestions;
        s.sort();
        assert_eq!(s, ["rahsia.txt", "rahsio.txt"]);

        // Suggestions only when nothing was found.
        assert!(
            found(search(&f.svc, SID, &req(3, "rahsio", 100)))
                .suggestions
                .is_empty()
        );
    }

    #[test]
    fn status_lists_volumes() {
        let f = fixture("status", hundreds);
        let Response::Status { volumes } = f.svc.status() else {
            panic!("expected Status");
        };
        assert_eq!(volumes.len(), 1);
        let v = &volumes[0];
        // The root, `Dokumen` and its 250 files.
        assert_eq!(v.entries, 252);
        assert!(!v.fast && !v.live);
        assert!(v.index_age_s.is_some());
    }

    #[test]
    fn set_volumes_replaces_set_and_forgets_results() {
        let f = fixture("replace", hundreds);
        let first = found(search(&f.svc, SID, &req(1, "fail", 10)));
        assert_eq!(first.total, 250);
        let other = Temp::new("replace-other");
        touch(&other.0, r"lain\fail-lain.txt");
        let data = Temp::new("replace-other-data");
        let (vols, errors) = load_roots_in(&data.0, std::slice::from_ref(&other.0), false);
        assert!(errors.is_empty());
        f.svc.set_volumes(vols);
        assert_eq!(error(f.svc.page(SID, C, 1, 10, 10)).0, 1);
        let r = found(search(&f.svc, SID, &req(2, "fail", 10)));
        assert_eq!((r.total, names(&r.rows)), (1, vec!["fail-lain.txt"]));
    }

    #[test]
    fn swap_index_forgets_kept_results_and_keeps_the_id() {
        let f = fixture("swap", hundreds);
        let first = found(search(&f.svc, SID, &req(1, "fail", 10)));
        assert_eq!(first.total, 250);
        let id = f.svc.volumes()[0].read().unwrap().id;
        let other = Temp::new("swap-other");
        touch(&other.0, r"lain\fail-lain.txt");
        let data = Temp::new("swap-other-data");
        let (mut vols, errors) = load_roots_in(&data.0, std::slice::from_ref(&other.0), false);
        assert!(errors.is_empty());
        assert!(f.svc.swap_index(id, vols.remove(0)));
        assert_eq!(error(f.svc.page(SID, C, 1, 10, 10)), (1, String::new()));
        {
            let set = f.svc.volumes();
            let v = set[0].read().unwrap();
            assert_eq!(v.id, id);
            assert!(
                v.dirty.load(Ordering::Relaxed),
                "the swapped index is unsaved"
            );
        }
        let r = found(search(&f.svc, SID, &req(2, "fail", 10)));
        assert_eq!((r.total, names(&r.rows)), (1, vec!["fail-lain.txt"]));
        assert!(!f.svc.swap_index(id + 99, {
            let (mut v, _) = load_roots_in(&data.0, std::slice::from_ref(&other.0), false);
            v.remove(0)
        }));
    }

    #[test]
    fn a_search_that_raced_a_set_change_keeps_nothing() {
        let f = fixture("race", hundreds);
        let set = f.svc.volumes();
        // The set changes after the search took it.
        let id = set[0].read().unwrap().id;
        f.svc.remove_volume(id);
        assert!(!f.svc.is_current_set(&set));
        assert!(f.svc.is_current_set(&f.svc.volumes()));
    }

    #[test]
    fn modify_changes_generation_before_unlocking() {
        let f = fixture("modify", |root| touch(root, r"Dokumen\lama.txt"));
        assert_eq!(found(search(&f.svc, SID, &req(1, "lama", 100))).total, 1);
        let (_, docs) = slot_of(&f.svc, r"\Dokumen");
        let before = f.svc.volumes()[0].read().unwrap().generation;
        let slot = f
            .svc
            .modify(0, |v| v.index.insert(file(9_000_003, docs, "segera.txt")))
            .unwrap();
        assert!(f.svc.volumes()[0].read().unwrap().generation > before);
        // Visible at once: the mask was recomputed for the new generation.
        let r = found(search(&f.svc, SID, &req(2, "segera", 100)));
        assert_eq!((r.total, names(&r.rows)), (1, vec!["segera.txt"]));
        assert!(slot > 0);
        assert!(f.svc.modify(7, |_| ()).is_none());
    }

    #[test]
    fn new_entries_extend_the_mask_and_moves_recompute_it() {
        let f = fixture("extend", |root| {
            touch(root, r"Dokumen\lama.txt");
            touch(root, r"Kongsi\x.txt");
            bin(root);
        });
        let masks = &f.svc.masks;
        assert_eq!(found(search(&f.svc, SID, &req(1, "txt", 100))).total, 2);
        assert_eq!((masks.computations(), masks.extensions()), (1, 0));
        let (_, docs) = slot_of(&f.svc, r"\Dokumen");
        let (_, bin_dir) = slot_of(&f.svc, &format!(r"\$Recycle.Bin\{BIN_SID}"));
        f.svc
            .modify(0, |v| {
                v.index.insert(file(9_000_010, docs, "baru.txt"));
                v.index.insert(file(9_000_011, bin_dir, "rahsia-baru.txt"));
            })
            .unwrap();
        // Only the new slots were worked out, and the other user's new file
        // is hidden like the old one.
        let r = found(search(&f.svc, SID, &req(2, "txt", 100)));
        assert_eq!(names(&r.rows), ["baru.txt", "lama.txt", "x.txt"]);
        assert_eq!((masks.computations(), masks.extensions()), (2, 1));
        // The other user sees both of their own files.
        let r = found(search(&f.svc, BIN_SID, &req(3, "rahsia", 100)));
        assert_eq!(r.total, 2);

        // Removing a folder with files in it moves them: a full recompute.
        let before = masks.extensions();
        let (_, kongsi) = slot_of(&f.svc, r"\Kongsi");
        f.svc.modify(0, |v| v.index.remove_frn(kongsi)).unwrap();
        let r = found(search(&f.svc, SID, &req(4, "txt", 100)));
        assert_eq!(names(&r.rows), ["baru.txt", "lama.txt"]);
        assert_eq!(masks.extensions(), before);
    }

    #[test]
    fn a_swapped_in_index_gets_a_full_mask() {
        let f = fixture("extend-swap", |root| touch(root, r"Dokumen\lama.txt"));
        found(search(&f.svc, SID, &req(1, "lama", 100)));
        let (id, root) = {
            let set = f.svc.volumes();
            let v = set[0].read().unwrap();
            (v.id, PathBuf::from(&v.index.info().root))
        };
        let (mut again, errors) = load_roots_in(&f._data.0, std::slice::from_ref(&root), true);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(f.svc.swap_index(id, again.pop().unwrap()));
        found(search(&f.svc, SID, &req(2, "lama", 100)));
        assert_eq!(f.svc.masks.extensions(), 0);
        assert_eq!(f.svc.masks.computations(), 2);
    }

    #[test]
    fn a_replaced_index_is_renamed_and_never_reuses_a_mask() {
        let ix = || cari_core::testing::empty_index();
        let (a, b) = (
            Volume::new(ix(), Mode::Fast, 1),
            Volume::new(ix(), Mode::Fast, 2),
        );
        assert_ne!(a.index_id(), b.index_id());
        let mut v = a;
        let before = v.index_id();
        v.index_mut().reserve(1);
        assert_eq!(v.index_id(), before, "an edit in place keeps the name");
        v.replace_index(ix());
        assert_ne!(v.index_id(), before);

        let masks = PrivacyMasks::with_paths(|_: &str, _: &str| HiddenPaths {
            hide: vec![r"c:\users".into()],
            ..HiddenPaths::default()
        });
        v.generation = 1;
        masks.get(SID, 0, &v);
        // Same generation number by mistake, other object: recomputed.
        v.replace_index(ix());
        v.generation = 2;
        masks.get(SID, 0, &v);
        assert_eq!((masks.computations(), masks.extensions()), (2, 0));
    }

    #[test]
    fn masks_match_recomputing_through_random_service_changes() {
        use cari_core::privacy::hidden_subtrees;
        use cari_core::testing::{Rng, empty_index, random_rules, random_step};

        let loaded = |index: VolumeIndex| LoadedVolume {
            index,
            mode: Mode::Fast,
            stale: false,
            save_error: None,
            warnings: Vec::new(),
            index_file: None,
            borrowed: false,
        };
        let data = Temp::new("random-masks-data");
        for seed in 1..=4u64 {
            let mut rng = Rng(0xD1B5_4A32_D192_ED03 ^ seed);
            let (hide, allow) = random_rules(&mut rng);
            let rules = HiddenPaths {
                hide: hide.clone(),
                allow: allow.clone(),
                incomplete: false,
            };
            let masks = PrivacyMasks::with_paths(move |_: &str, _: &str| rules.clone());
            let svc = Service::build(
                vec![loaded(empty_index())],
                data.0.clone(),
                masks,
                PAGE_BYTES,
            );
            let (mut next_frn, mut ghosts) = (100u64, Vec::new());
            for step in 0..500 {
                let what = rng.below(100);
                match what {
                    // Edits in place: the mask may be extended.
                    0..=84 => {
                        svc.modify(0, |v| {
                            random_step(&mut rng, v.index_mut(), &mut next_frn, &mut ghosts)
                        })
                        .unwrap();
                    }
                    // A new index object in an existing volume, with or
                    // without a change: never extended from the old mask.
                    85..=91 => {
                        let mut copy = read(&svc.volumes()[0]).index().clone();
                        if rng.below(2) == 0 {
                            random_step(&mut rng, &mut copy, &mut next_frn, &mut ghosts);
                        }
                        svc.modify(0, |v| v.replace_index(copy)).unwrap();
                    }
                    92..=96 => {
                        let (id, mut copy) = {
                            let set = svc.volumes();
                            let v = read(&set[0]);
                            (v.id, v.index().clone())
                        };
                        random_step(&mut rng, &mut copy, &mut next_frn, &mut ghosts);
                        assert!(svc.swap_index(id, loaded(copy)));
                    }
                    _ => {
                        let copy = read(&svc.volumes()[0]).index().clone();
                        svc.set_volumes(vec![loaded(copy)]);
                    }
                }
                let set = svc.volumes();
                let v = read(&set[0]);
                let mask = svc.masks.get(SID, 0, &v);
                let fresh = hidden_subtrees(v.index(), &hide, &allow);
                let searchable = |bits: &FixedBitSet| {
                    (0..v.index().slots())
                        .filter(|&s| v.index().is_searchable(s) && bits.contains(s as usize))
                        .collect::<Vec<u32>>()
                };
                assert_eq!(
                    searchable(&mask),
                    searchable(&fresh),
                    "seed {seed}, step {step} (kind {what}), rules {hide:?} / {allow:?}"
                );
            }
            assert!(
                svc.masks.extensions() > 100,
                "seed {seed}: {}",
                svc.masks.extensions()
            );
        }
    }

    #[test]
    fn connections_of_one_user_keep_separate_results() {
        let f = fixture("conns", |root| {
            hundreds(root);
            touch(root, r"Dokumen\lama.txt");
        });
        let (c1, c2) = (ConnId(1), ConnId(2));
        let a = AtomicBool::new(false);
        found(f.svc.search(SID, c1, &req(1, "fail", 10), &a));
        found(f.svc.search(SID, c2, &req(1, "lama", 10), &a));
        let p = found(f.svc.page(SID, c1, 1, 10, 10));
        assert_eq!(names(&p.rows)[0], "fail0010.txt");
        assert!(found(f.svc.page(SID, c2, 1, 0, 10)).rows.len() == 1);
        f.svc.close(c1);
        assert_eq!(error(f.svc.page(SID, c1, 1, 10, 10)).0, 1);
        assert_eq!(found(f.svc.page(SID, c2, 1, 0, 10)).total, 1);
    }

    #[test]
    fn running_search_stops_when_cancelled() {
        let root = Temp::new("cancel-run-root");
        let data = Temp::new("cancel-run-data");
        let svc = synthetic(&root, &data, 400_000);
        // A path term builds every entry's path: a slow search.
        let slow = SearchReq {
            show_all: true,
            ..req(1, r"tiada\ada", 100)
        };
        // One search thread, so that the 64K-slot chunks run one after
        // another and a cancel can skip the rest; with a thread per chunk
        // every chunk would already be running.
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let t = Instant::now();
        assert_eq!(pool.install(|| found(search(&svc, SID, &slow))).total, 0);
        let full = t.elapsed();

        let cancel = AtomicBool::new(false);
        let t = Instant::now();
        let r = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(full / 10);
                cancel.store(true, Ordering::Relaxed);
            });
            pool.install(|| {
                svc.search(
                    SID,
                    C,
                    &SearchReq {
                        seq: 2,
                        ..slow.clone()
                    },
                    &cancel,
                )
            })
        });
        let took = t.elapsed();
        assert_eq!(error(r), (2, String::new()));
        assert!(
            took < full * 3 / 5,
            "cancelled after {took:?}; a full search takes {full:?}"
        );
    }

    #[test]
    fn incomplete_profile_list_hides_hive_folders() {
        let build = |root: &Path| {
            touch(root, r"Siti\NTUSER.DAT");
            touch(root, r"Siti\nota-siti.txt");
            touch(root, r"Data\nota-data.txt");
        };
        // The real rules, with ProfileList read in full or not.
        let paths = |incomplete: bool| {
            PrivacyMasks::with_paths(move |root: &str, sid: &str| {
                let list = if incomplete {
                    Err(Vec::new())
                } else {
                    Ok(Vec::new())
                };
                cari_win::default_hidden_prefixes_with(root, sid, list)
            })
        };
        let f = fixture_with("incomplete", paths(true), PAGE_BYTES, build);
        let r = found(search(&f.svc, SID, &req(1, "nota", 100)));
        assert_eq!(names(&r.rows), ["nota-data.txt"]);
        let f = fixture_with("complete", paths(false), PAGE_BYTES, build);
        assert_eq!(found(search(&f.svc, SID, &req(1, "nota", 100))).total, 2);
    }

    #[test]
    fn concurrent_searches_compute_one_mask() {
        let slow_paths = PrivacyMasks::with_paths(|root: &str, sid: &str| {
            std::thread::sleep(Duration::from_millis(50));
            cari_win::default_hidden_prefixes(root, sid)
        });
        let f = fixture_with("coalesce", slow_paths, PAGE_BYTES, hundreds);
        let start = Barrier::new(8);
        std::thread::scope(|s| {
            for n in 0..8 {
                let (svc, start) = (&f.svc, &start);
                s.spawn(move || {
                    start.wait();
                    let r =
                        svc.search(SID, ConnId(n), &req(1, "fail", 10), &AtomicBool::new(false));
                    assert_eq!(found(r).total, 250);
                });
            }
        });
        assert_eq!(f.svc.masks.computations(), 1);
        // Another client gets its own mask.
        found(search(&f.svc, BIN_SID, &req(1, "fail", 10)));
        assert_eq!(f.svc.masks.computations(), 2);
    }

    #[test]
    fn pages_are_capped_at_max_page() {
        let root = Temp::new("cap-root");
        let data = Temp::new("cap-data");
        let svc = synthetic(&root, &data, 6_000);
        let first = found(search(&svc, SID, &req(1, "f", 10_000)));
        assert_eq!((first.total, first.rows.len()), (6_000, MAX_PAGE as usize));
        assert_eq!(first.next_offset, MAX_PAGE);
        let rest = found(svc.page(SID, C, 1, first.next_offset, 10_000));
        assert_eq!((rest.rows.len(), rest.next_offset), (1_000, 6_000));
    }

    #[test]
    fn show_all_results_page_without_filtering() {
        let f = fixture("show-all-page", |root| {
            for i in 0..10 {
                touch(root, &format!(r"$Recycle.Bin\{BIN_SID}\rahsia{i}.txt"));
            }
        });
        let all = SearchReq {
            show_all: true,
            ..req(1, "rahsia", 4)
        };
        let first = found(search(&f.svc, SID, &all));
        assert_eq!((first.total, first.rows.len()), (10, 4));
        let rest = found(f.svc.page(SID, C, 1, first.next_offset, 10));
        assert_eq!((rest.total, rest.rows.len()), (10, 6));
        assert_eq!(names(&rest.rows)[0], "rahsia4.txt");
    }

    #[test]
    fn page_stops_at_byte_budget_and_resumes_at_next_offset() {
        let probe = fixture("budget-probe", hundreds);
        let all = found(search(&probe.svc, SID, &req(1, "fail", 1000))).rows;
        let all: Vec<String> = names(&all).into_iter().map(String::from).collect();
        // The budget fixture's root has a name of the same length.
        let path_len = probe.svc.volumes()[0]
            .read()
            .unwrap()
            .index
            .info()
            .root
            .len()
            + r"Dokumen\fail0000.txt".len()
            + "-budget".len()
            - "-budget-probe".len();
        // Room for three paths per page.
        let f = fixture_with("budget", PrivacyMasks::new(), path_len * 3 + 1, hundreds);
        let first = found(search(&f.svc, SID, &req(1, "fail", 100)));
        assert_eq!((first.rows.len(), first.next_offset), (3, 3));
        let mut got: Vec<String> = names(&first.rows).into_iter().map(String::from).collect();
        let mut next = first.next_offset;
        while (next as usize) < all.len() {
            let p = found(f.svc.page(SID, C, 1, next, 100));
            assert!(!p.rows.is_empty() && p.rows.len() <= 3);
            got.extend(names(&p.rows).into_iter().map(String::from));
            next = p.next_offset;
        }
        assert_eq!(got, all);
        // A page always gets one row, even over budget.
        let tiny = fixture_with("budget-tiny", PrivacyMasks::new(), 1, hundreds);
        let r = found(search(&tiny.svc, SID, &req(1, "fail", 100)));
        assert_eq!((r.rows.len(), r.next_offset), (1, 1));
    }
}
