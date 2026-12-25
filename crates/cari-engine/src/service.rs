//! The search service shared by the indexer, the UI's slow mode and the
//! command line: the loaded volumes, searches with per-client privacy
//! masks, paging of results, and status.
//!
//! **Volumes.** The set of volumes is fixed until [`Service::set_volumes`]
//! replaces it (reindex, hotplug). Each volume sits behind its own
//! `RwLock`; whoever changes an index takes the write lock and then marks
//! the change, either with [`Service::bump`] after releasing the lock or by
//! setting `generation` to [`Service::next_generation`] while holding it.
//! Generations are unique across the service, so a mask is never reused for
//! a different index state, even across `set_volumes`. Anything that
//! renumbers slots (`VolumeIndex::compact`) must set a new generation before
//! releasing the write lock.
//!
//! **Privacy.** Unless the request has `show_all`, each volume is searched
//! with the client's [`PrivacyMasks`] mask, and every row sent is checked
//! again against the same rules by its full path, which catches folders
//! moved into hidden ones since the mask was computed. A row failing that
//! check is dropped and `total` goes down by one (once per row).
//!
//! **Paging.** The full, sorted result of a client's latest search is kept,
//! one per client SID; [`Service::page`] serves later rows from it, by
//! position in that result. Rows dropped by the privacy check leave a gap,
//! so a client asks for pages by position (`offset + count`), not by the
//! number of rows it received. A newer search by the same SID, from any
//! connection, replaces the kept result.
//!
//! **Errors.** A query that does not parse gives `Error` with the parse
//! message in the request's language. A cancelled search, or a page of a
//! search that is no longer kept, gives `Error` with an empty message: not
//! something to show, the client searches again.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard};
use std::time::{Instant, SystemTime};

use cari_core::fuzzy::suggest;
use cari_core::query::{self, Node, Query, Term};
use cari_core::search::{Hit, SearchOptions, search};
use cari_core::{FsKind, VolumeIndex};
use cari_ipc::proto::{HitRow, Response, SearchReq, VolumeStatus};
use fixedbitset::FixedBitSet;

use crate::load::{LoadedVolume, Mode};
use crate::paths;
use crate::privacy::{Mask, PrivacyMasks};

/// Most "did you mean" names sent.
const MAX_SUGGESTIONS: usize = 5;
/// Most rows in one response, whatever the request asks for.
pub const MAX_PAGE: u32 = 5_000;

/// One loaded volume.
pub struct Volume {
    pub index: VolumeIndex,
    pub mode: Mode,
    /// The index may be missing recent changes.
    pub stale: bool,
    /// Kept current by a live thread.
    pub live: bool,
    pub warnings: Vec<String>,
    /// Changes whenever the index does; see the module notes.
    pub generation: u64,
}

/// The volumes, as one set.
type VolumeSet = Arc<[RwLock<Volume>]>;

/// A client's latest search, for paging.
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
    /// Latest search per client SID (uppercased).
    kept: Mutex<HashMap<String, Kept>>,
    generations: AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn read<T>(l: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    l.read().unwrap_or_else(PoisonError::into_inner)
}

/// What a page of rows needs from a search.
struct Rows<'a> {
    guards: &'a [RwLockReadGuard<'a, Volume>],
    /// One per volume; `None` with `show_all`.
    masks: Option<&'a [Arc<Mask>]>,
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

    /// Rows for `hits[start..end]`. Positions that give no row are added to
    /// `dropped`; the result is how many were new there.
    fn page(
        &self,
        hits: &[Hit],
        start: usize,
        end: usize,
        dropped: &mut HashSet<u32>,
    ) -> (Vec<HitRow>, u64) {
        let mut rows = Vec::with_capacity(end - start);
        let mut newly = 0;
        for (pos, &hit) in hits.iter().enumerate().take(end).skip(start) {
            match self.row(hit) {
                Some(r) => rows.push(r),
                None => newly += u64::from(dropped.insert(pos as u32)),
            }
        }
        (rows, newly)
    }
}

fn masked(bits: &FixedBitSet, idx: u32) -> bool {
    idx as usize >= bits.len() || bits.contains(idx as usize)
}

impl Service {
    pub fn new(volumes: Vec<LoadedVolume>, data_dir: PathBuf) -> Arc<Service> {
        let svc = Service {
            volumes: RwLock::new(Arc::from(Vec::new())),
            data_dir,
            masks: PrivacyMasks::new(),
            kept: Mutex::new(HashMap::new()),
            generations: AtomicU64::new(0),
        };
        svc.set_volumes(volumes);
        Arc::new(svc)
    }

    /// The current set of volumes. A later [`Service::set_volumes`] does
    /// not change a set already returned.
    pub fn volumes(&self) -> Arc<[RwLock<Volume>]> {
        Arc::clone(&read(&self.volumes))
    }

    /// Replaces every volume (reindex, hotplug). Kept results and masks of
    /// the old set are forgotten.
    pub fn set_volumes(&self, v: Vec<LoadedVolume>) {
        let set: Vec<RwLock<Volume>> = v
            .into_iter()
            .map(|l| {
                RwLock::new(Volume {
                    index: l.index,
                    mode: l.mode,
                    stale: l.stale,
                    live: false,
                    warnings: l.warnings,
                    generation: self.next_generation(),
                })
            })
            .collect();
        *self.volumes.write().unwrap_or_else(PoisonError::into_inner) = Arc::from(set);
        self.masks.clear();
        lock(&self.kept).clear();
    }

    /// A generation no volume has had.
    pub fn next_generation(&self) -> u64 {
        self.generations.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Marks volume `vol`'s index as changed. Takes the volume's write lock,
    /// so call it after releasing yours.
    pub fn bump(&self, vol: usize) {
        let set = self.volumes();
        if let Some(v) = set.get(vol) {
            let generation = self.next_generation();
            v.write().unwrap_or_else(PoisonError::into_inner).generation = generation;
        }
    }

    /// Runs `req` for the client `client_sid` and returns its first page,
    /// or `Error` (see the module notes). Stops early when `cancel` is set.
    pub fn search(&self, client_sid: &str, req: &SearchReq, cancel: &AtomicBool) -> Response {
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
        let guards: Vec<RwLockReadGuard<Volume>> = set.iter().map(read).collect();
        let masks: Option<Vec<Arc<Mask>>> = (!req.show_all).then(|| {
            guards
                .iter()
                .enumerate()
                .map(|(i, g)| self.masks.mask(client_sid, i, g))
                .collect()
        });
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
        };
        let end = result.hits.len().min(req.page.min(MAX_PAGE) as usize);
        let mut dropped = HashSet::new();
        let (rows, newly) = rows_of.page(&result.hits, 0, end, &mut dropped);
        let total = (result.total as u64).saturating_sub(newly);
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
        // A newer search may have started while this one ran.
        if cancel.load(Ordering::Relaxed) {
            return gone();
        }
        kept.insert(
            client_sid.to_ascii_uppercase(),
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
            total,
            rows,
            suggestions,
            elapsed_ms: elapsed_ms(started),
            indexed,
            stale,
        }
    }

    /// Rows `offset..offset + count` (at most [`MAX_PAGE`]) of the client's
    /// latest search, which must be search `seq`.
    pub fn page(&self, client_sid: &str, seq: u64, offset: u32, count: u32) -> Response {
        let started = Instant::now();
        let key = client_sid.to_ascii_uppercase();
        let (hits, set, show_all) = match lock(&self.kept).get(&key) {
            Some(k) if k.seq == seq => (Arc::clone(&k.hits), Arc::clone(&k.set), k.show_all),
            _ => {
                return Response::Error {
                    seq,
                    message: String::new(),
                };
            }
        };
        let guards: Vec<RwLockReadGuard<Volume>> = set.iter().map(read).collect();
        let masks: Option<Vec<Arc<Mask>>> = (!show_all).then(|| {
            guards
                .iter()
                .enumerate()
                .map(|(i, g)| self.masks.mask(client_sid, i, g))
                .collect()
        });
        let rows_of = Rows {
            guards: &guards,
            masks: masks.as_deref(),
        };
        let start = (offset as usize).min(hits.len());
        let end = start
            .saturating_add(count.min(MAX_PAGE) as usize)
            .min(hits.len());
        let mut dropped = HashSet::new();
        let (rows, _) = rows_of.page(&hits, start, end, &mut dropped);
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
                _ => {
                    return Response::Error {
                        seq,
                        message: String::new(),
                    };
                }
            }
        };
        Response::Results {
            seq,
            offset,
            total,
            rows,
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

fn elapsed_ms(started: Instant) -> u32 {
    u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX)
}

/// The word to base "did you mean" on: the longest plain name term that is
/// not negated (as the command line does).
fn suggestion_term(q: &Query) -> Option<String> {
    fn walk<'a>(n: &'a Node, best: &mut Option<&'a str>) {
        match n {
            Node::And(v) | Node::Or(v) => v.iter().for_each(|c| walk(c, best)),
            Node::Not(_) => {}
            Node::Term(Term::Text {
                needle,
                in_path: false,
            }) => {
                if best.is_none_or(|b| needle.chars().count() > b.chars().count()) {
                    *best = Some(needle);
                }
            }
            Node::Term(_) => {}
        }
    }
    let mut best = None;
    walk(q.root.as_ref()?, &mut best);
    best.map(str::to_string)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use cari_core::query::parse;
    use cari_core::{FsKind, RawEntry, VolumeIndex, VolumeInfo};
    use cari_ipc::proto::{HitRow, Lang, Response, SearchReq, SortKey};

    use super::*;
    use crate::load::{LoadedVolume, Mode, load_roots_in};

    /// A client that owns none of the fixture's recycle bins.
    const SID: &str = "S-1-5-21-9-9-9-500";
    /// The owner of the fixture's recycle bin.
    const BIN_SID: &str = "S-1-5-21-1-2-3-1001";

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
        let root = Temp::new(&format!("{tag}-root"));
        build(&root.0);
        let data = Temp::new(&format!("{tag}-data"));
        let (vols, errors) = load_roots_in(&data.0, std::slice::from_ref(&root.0), false);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(vols.len(), 1);
        Fixture {
            svc: Service::new(vols, data.0.clone()),
            _root: root,
            _data: data,
        }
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
        total: u64,
        rows: Vec<HitRow>,
        suggestions: Vec<String>,
    }

    fn found(r: Response) -> Found {
        match r {
            Response::Results {
                seq,
                offset,
                total,
                rows,
                suggestions,
                ..
            } => Found {
                seq,
                offset,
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
        svc.search(sid, r, &AtomicBool::new(false))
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
        f.svc.volumes()[0]
            .write()
            .unwrap()
            .index
            .insert(file(9_000_000, dir, "fail0000a.txt"));
        f.svc.bump(0);

        let second = found(f.svc.page(SID, 2, 100, 100));
        assert_eq!((second.seq, second.offset, second.total), (2, 100, 250));
        assert_eq!(second.rows, all.rows[100..200]);
        let tail = found(f.svc.page(SID, 2, 200, 100));
        assert_eq!(tail.rows, all.rows[200..]);
        assert!(found(f.svc.page(SID, 2, 400, 100)).rows.is_empty());

        // Only the latest search of a client is kept, and only for that client.
        assert_eq!(error(f.svc.page(SID, 1, 100, 100)), (1, String::new()));
        assert_eq!(error(f.svc.page(BIN_SID, 2, 100, 100)).0, 2);
    }

    #[test]
    fn new_search_cancels_previous() {
        // The service reports a cancelled search as `Error` with an empty
        // message and the search's seq; it keeps no results for paging.
        let root = Temp::new("cancel-root");
        let data = Temp::new("cancel-data");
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
        raws.extend((0..200_000u64).map(|i| file(10 + i, 1, &format!("f{i}.txt"))));
        let index = VolumeIndex::build(info, raws);
        let lv = LoadedVolume {
            index,
            mode: Mode::Slow,
            stale: false,
            save_error: None,
            warnings: Vec::new(),
        };
        let svc = Service::new(vec![lv], data.0.clone());

        let cancel = AtomicBool::new(true);
        assert_eq!(
            error(svc.search(SID, &req(5, "f", 100), &cancel)),
            (5, String::new())
        );
        assert_eq!(error(svc.page(SID, 5, 0, 10)).0, 5);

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
        f.svc.bump(0);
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
        f.svc.bump(0);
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
        let next = found(f.svc.page(SID, 1, 5, 5));
        assert_eq!((next.total, next.rows.len()), (15, 0));
        // Asking for the same rows again does not count them again.
        assert_eq!(found(f.svc.page(SID, 1, 5, 5)).total, 15);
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
        assert_eq!(error(f.svc.page(SID, 1, 10, 10)).0, 1);
        let r = found(search(&f.svc, SID, &req(2, "fail", 10)));
        assert_eq!((r.total, names(&r.rows)), (1, vec!["fail-lain.txt"]));
    }
}
