//! Keeping the loaded volumes current while the indexer (or the UI's slow
//! mode) runs.
//!
//! [`Live::start`] runs one manager thread and one thread per volume:
//!
//! - **Fast volumes** (NTFS, read from the `$MFT`): a loop on
//!   `journal::read(.., wait = true)`, which blocks inside `DeviceIoControl`
//!   until the journal has records. Each batch is applied with `apply_usn`
//!   in pieces of at most [`BATCH`] records, one [`Service::modify`] each,
//!   with the sizes and times read beforehand so the write lock is held only
//!   for the index changes; then `index.usn` moves on. A journal that was
//!   reset, truncated past our position or switched off (or a buffer that
//!   does not parse) means a full rescan in the background: the old index
//!   stays searchable and the new one is swapped in when ready (spec §7.2
//!   "pulih sendiri"). To stop, the manager cancels the blocked read
//!   (`CancelIoEx` on the volume handle) until the thread notices.
//! - **Slow volumes** (walked folders; FAT drives, or no elevation): a
//!   recursive `ReadDirectoryChangesW` on the root collects the parent
//!   folders of the changed paths. After [`LiveConfig::debounce`] without
//!   new events (or at most four debounce periods after the first), each
//!   folder is found in the index by its names from the root, listed again
//!   with `list_dir`, and patched with [`refresh_dir`]. A lost-changes
//!   overflow, or a burst of more than [`MAX_DIRS`] folders, means a full
//!   walk in the background, then a swap. A volume loaded `stale` (its
//!   saved index, unchecked) gets that walk at once.
//!
//! The manager also polls the mounted volumes every
//! [`LiveConfig::poll_volumes`] (the hotplug ruling: polling, not device
//! notifications). A new root is loaded in the background and added; a
//! root that is gone is saved, removed from the service and its thread
//! stopped. Every [`LiveConfig::save_every`], and on [`Live::stop`], each
//! volume changed since its last save is written with `persist::save`.
//!
//! **Writes.** Every index change goes through [`Service::modify`], so the
//! volume gets a new generation before its write lock is released. The live
//! index is never compacted. A thread is tied to one volume by
//! [`Volume::id`]: a volume replaced by a reindex gets a new thread, and
//! the old one ends when it finds its volume gone.
//!
//! **Saving** holds the volume's read lock while the file is written:
//! searches go on, live writes to that volume wait. A volume a thread
//! changed is marked [`Volume::dirty`]; the saver clears the mark under the
//! same read lock, so no change can slip between the file and the mark.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cari_core::VolumeIndex;
use cari_core::model::{Meta, RawEntry, UsnState, flags};
use cari_core::persist;
use cari_fallback::watch::{DirWatcher, Watch};
use cari_ntfs::journal::{self, UsnError};
use cari_ntfs::usn::{PendingRenames, UsnRecord, apply_usn};
use cari_ntfs::volume::NtfsVolume;
use rayon::prelude::*;

use crate::load::{LoadError, LoadedVolume, Mode, load_root_in, mounted_roots, ntfs_open_root};
use crate::paths;
use crate::refresh::refresh_dir;
use crate::service::{Service, Volume};

/// Most journal records applied under one write lock.
pub const BATCH: usize = 4_096;
/// More changed folders than this in one debounce window: walk everything.
pub const MAX_DIRS: usize = 256;
/// How often the manager and the slow threads look at the stop flag.
const TICK: Duration = Duration::from_millis(50);
/// How long [`Live::stop`] waits for the volume threads.
const STOP_WAIT: Duration = Duration::from_millis(1_500);
/// Read errors in a row before a fast thread gives up for a while.
const MAX_READ_ERRORS: u32 = 5;
const FILE_DELETE: u32 = 0x200;

/// Lists the roots volumes are indexed under (tests inject one).
pub type VolumesFn = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

#[derive(Clone)]
pub struct LiveConfig {
    /// Dirty volumes are saved this often (600 s).
    pub save_every: Duration,
    /// The mounted volumes are compared with the service this often (5 s).
    pub poll_volumes: Duration,
    /// Slow mode waits this long without events before refreshing (200 ms).
    pub debounce: Duration,
    /// Replaces `load::mounted_roots` for the volume poll (tests).
    pub volumes_fn: Option<VolumesFn>,
}

impl Default for LiveConfig {
    fn default() -> Self {
        LiveConfig {
            save_every: Duration::from_secs(600),
            poll_volumes: Duration::from_secs(5),
            debounce: Duration::from_millis(200),
            volumes_fn: None,
        }
    }
}

/// The running live threads; see the module notes.
pub struct Live {
    shared: Arc<Shared>,
    manager: Option<JoinHandle<()>>,
}

struct Shared {
    svc: Arc<Service>,
    cfg: LiveConfig,
    stop: AtomicBool,
}

impl Live {
    /// Starts a thread for every volume of `svc`, and the manager. Slow
    /// volumes are already watched when this returns, so a change made
    /// after it is seen.
    pub fn start(svc: Arc<Service>, cfg: LiveConfig) -> Live {
        let shared = Arc::new(Shared {
            svc,
            cfg,
            stop: AtomicBool::new(false),
        });
        let mut manager = Manager::new(Arc::clone(&shared));
        manager.ensure_threads();
        // If the thread cannot start, the manager is dropped here, which
        // stops the volume threads it started.
        let manager = thread::Builder::new()
            .name("cari-live".into())
            .spawn(move || manager.run())
            .ok();
        Live { shared, manager }
    }

    /// Stops every thread and saves the volumes changed since their last
    /// save; returns once they are saved.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(m) = self.manager.take() {
            m.thread().unpark();
            let _ = m.join();
        }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn read<T>(l: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    l.read().unwrap_or_else(PoisonError::into_inner)
}

/// Comparison form of a root: lowercase, ending in `\`.
fn root_key(root: &str) -> String {
    let mut k = root.to_lowercase();
    if !k.ends_with('\\') {
        k.push('\\');
    }
    k
}

/// Runs `f` through [`Service::modify`] on the volume whose id is `id`.
/// `None` when the service no longer has that volume.
fn modify_id<R>(svc: &Service, id: u64, f: impl FnOnce(&mut Volume) -> R) -> Option<R> {
    let mut f = Some(f);
    // The set may change between finding the position and locking it.
    for _ in 0..3 {
        let pos = svc.volumes().iter().position(|v| read(v).id == id)?;
        let r = svc.modify(pos, |v| {
            if v.id == id {
                f.take().map(|f| f(v))
            } else {
                None
            }
        });
        if let Some(Some(r)) = r {
            return Some(r);
        }
    }
    None
}

/// Writes every volume changed since its last save.
fn save_dirty(svc: &Service) {
    for v in svc.volumes().iter() {
        save_volume(svc.data_dir(), &read(v));
    }
}

fn save_volume(data_dir: &Path, v: &Volume) {
    // Under the read lock no writer runs, so the file holds every change
    // the cleared mark stood for.
    if v.dirty.swap(false, Ordering::Relaxed) {
        let path = paths::index_path_in(data_dir, v.index.info().serial);
        if persist::save(&v.index, &path).is_err() {
            v.dirty.store(true, Ordering::Relaxed);
        }
    }
}

// ------------------------------------------------------------------ manager

/// How a volume thread ended.
#[derive(Debug, PartialEq, Eq)]
enum End {
    /// Asked to stop, or its volume left the service.
    Stopped,
    /// Something failed; start a new thread after a poll period.
    Retry,
    /// Cannot be kept live (no journal at all).
    GiveUp,
}

struct VolThread {
    stop: Arc<AtomicBool>,
    handle: JoinHandle<End>,
    /// The fast thread's journal, to cancel its blocked read.
    journal: Option<Arc<dyn Journal>>,
}

/// A load started by the volume poll.
type Loading = Receiver<Result<LoadedVolume, LoadError>>;

struct Manager {
    shared: Arc<Shared>,
    threads: HashMap<u64, VolThread>,
    /// Volumes without a thread on purpose: never again (`None`) or not
    /// before a time.
    resting: HashMap<u64, Option<Instant>>,
    /// Loads in flight, by root key.
    loading: HashMap<String, Loading>,
    /// Roots whose load failed; tried again once they leave the list.
    failed: HashSet<String>,
    next_poll: Instant,
    next_save: Instant,
}

/// What the manager needs to know about a volume.
struct Present {
    id: u64,
    root: String,
    mode: Mode,
    stale: bool,
}

impl Manager {
    fn new(shared: Arc<Shared>) -> Manager {
        let now = Instant::now();
        let next_poll = now + shared.cfg.poll_volumes;
        let next_save = now + shared.cfg.save_every;
        Manager {
            shared,
            threads: HashMap::new(),
            resting: HashMap::new(),
            loading: HashMap::new(),
            failed: HashSet::new(),
            next_poll,
            next_save,
        }
    }

    fn svc(&self) -> &Service {
        &self.shared.svc
    }

    fn run(mut self) {
        while !self.shared.stop.load(Ordering::Relaxed) {
            self.collect_loads();
            self.ensure_threads();
            let now = Instant::now();
            if now >= self.next_poll {
                self.poll();
                self.next_poll = Instant::now() + self.shared.cfg.poll_volumes;
            }
            if now >= self.next_save {
                save_dirty(self.svc());
                self.next_save = Instant::now() + self.shared.cfg.save_every;
            }
            thread::park_timeout(TICK);
        }
        // Dropping `self` stops the volume threads and saves.
    }

    fn present(&self) -> Vec<Present> {
        self.svc()
            .volumes()
            .iter()
            .map(|v| {
                let v = read(v);
                Present {
                    id: v.id,
                    root: v.index.info().root.clone(),
                    mode: v.mode,
                    stale: v.stale,
                }
            })
            .collect()
    }

    /// Reaps ended threads, stops those of volumes no longer in the
    /// service, and starts one for every volume without one.
    fn ensure_threads(&mut self) {
        let present = self.present();
        let ids: HashSet<u64> = present.iter().map(|p| p.id).collect();
        let gone: Vec<u64> = self
            .threads
            .keys()
            .copied()
            .filter(|id| !ids.contains(id))
            .collect();
        self.stop_threads(&gone);
        self.resting.retain(|id, _| ids.contains(id));

        let ended: Vec<u64> = self
            .threads
            .iter()
            .filter(|(_, t)| t.handle.is_finished())
            .map(|(&id, _)| id)
            .collect();
        for id in ended {
            let Some(t) = self.threads.remove(&id) else {
                continue;
            };
            let retry = Some(Instant::now() + self.shared.cfg.poll_volumes);
            let rest = match t.handle.join() {
                Ok(End::GiveUp) => None,
                _ => retry,
            };
            self.resting.insert(id, rest);
        }

        for p in present {
            let waiting = match self.resting.get(&p.id) {
                Some(None) => true,
                Some(Some(at)) => Instant::now() < *at,
                None => false,
            };
            if !self.threads.contains_key(&p.id) && !waiting {
                self.resting.remove(&p.id);
                self.start_thread(p);
            }
        }
    }

    fn start_thread(&mut self, p: Present) {
        let stop = Arc::new(AtomicBool::new(false));
        let ctx = VolCtx {
            svc: Arc::clone(&self.shared.svc),
            id: p.id,
            root: p.root.clone(),
            stop: Arc::clone(&stop),
        };
        let rescan = rescan_fn(self.svc(), &p.root);
        let retry = Some(Instant::now() + self.shared.cfg.poll_volumes);
        let (handle, journal) = match p.mode {
            Mode::Fast => {
                let journal: Arc<dyn Journal> = match NtfsVolume::open(&ntfs_open_root(&p.root)) {
                    Ok(v) => Arc::new(v),
                    Err(_) => {
                        self.resting.insert(p.id, retry);
                        return;
                    }
                };
                let src = Arc::clone(&journal);
                let spawned = thread::Builder::new()
                    .name("cari-live-usn".into())
                    .spawn(move || ctx.finish(run_fast(&ctx, src, rescan)));
                (spawned, Some(journal))
            }
            Mode::Slow => {
                let watcher = match DirWatcher::open(Path::new(&p.root)) {
                    Ok(w) => Box::new(w),
                    Err(_) => {
                        self.resting.insert(p.id, retry);
                        return;
                    }
                };
                let debounce = self.shared.cfg.debounce;
                let stale = p.stale;
                let spawned = thread::Builder::new()
                    .name("cari-live-dir".into())
                    .spawn(move || ctx.finish(run_slow(&ctx, watcher, debounce, rescan, stale)));
                (spawned, None)
            }
        };
        match handle {
            Ok(handle) => {
                modify_id(self.svc(), p.id, |v| v.live = true);
                self.threads.insert(
                    p.id,
                    VolThread {
                        stop,
                        handle,
                        journal,
                    },
                );
            }
            Err(_) => {
                self.resting.insert(p.id, retry);
            }
        }
    }

    /// Stops the threads of `ids` and waits (a bounded time) for them.
    fn stop_threads(&mut self, ids: &[u64]) {
        let stopping: Vec<VolThread> = ids
            .iter()
            .filter_map(|id| self.threads.remove(id))
            .collect();
        for t in &stopping {
            t.stop.store(true, Ordering::Relaxed);
        }
        let deadline = Instant::now() + STOP_WAIT;
        loop {
            let running: Vec<&VolThread> = stopping
                .iter()
                .filter(|t| !t.handle.is_finished())
                .collect();
            if running.is_empty() || Instant::now() >= deadline {
                break;
            }
            // A read that started after an earlier cancel needs another.
            for t in running {
                if let Some(j) = &t.journal {
                    j.cancel();
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        for t in stopping {
            // One still blocked is left to end on its own.
            if t.handle.is_finished() {
                let _ = t.handle.join();
            }
        }
    }

    /// Compares the mounted volumes with the service.
    fn poll(&mut self) {
        let roots = match &self.shared.cfg.volumes_fn {
            Some(f) => f(),
            None => match mounted_roots() {
                Ok(r) => r,
                // Not knowing is not the same as every volume gone.
                Err(_) => return,
            },
        };
        let listed: HashMap<String, String> =
            roots.into_iter().map(|r| (root_key(&r), r)).collect();
        for p in self.present() {
            if !listed.contains_key(&root_key(&p.root)) {
                self.stop_threads(&[p.id]);
                let svc = Arc::clone(&self.shared.svc);
                if let Some(v) = svc.volumes().iter().find(|v| read(v).id == p.id) {
                    save_volume(svc.data_dir(), &read(v));
                }
                svc.remove_volume(p.id);
                self.resting.remove(&p.id);
            }
        }
        self.failed.retain(|k| listed.contains_key(k));
        let known: HashSet<String> = self.present().iter().map(|p| root_key(&p.root)).collect();
        for (key, root) in listed {
            if known.contains(&key) || self.loading.contains_key(&key) || self.failed.contains(&key)
            {
                continue;
            }
            let (tx, rx) = mpsc::channel();
            let data_dir = self.svc().data_dir().to_path_buf();
            let spawned = thread::Builder::new()
                .name("cari-live-load".into())
                .spawn(move || {
                    let _ = tx.send(load_root_in(&data_dir, &root, false));
                });
            if spawned.is_ok() {
                self.loading.insert(key, rx);
            }
        }
    }

    /// Adds the volumes whose load finished.
    fn collect_loads(&mut self) {
        let keys: Vec<String> = self.loading.keys().cloned().collect();
        for key in keys {
            let result = match self.loading.get(&key).map(Receiver::try_recv) {
                Some(Err(TryRecvError::Empty)) | None => continue,
                Some(r) => r,
            };
            self.loading.remove(&key);
            match result {
                Ok(Ok(v)) => {
                    self.svc().add_volume(v);
                }
                _ => {
                    self.failed.insert(key);
                }
            }
        }
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        let ids: Vec<u64> = self.threads.keys().copied().collect();
        self.stop_threads(&ids);
        save_dirty(self.svc());
    }
}

/// A full rebuild of the volume at `root`, saved, for a swap.
type Rescan = Arc<dyn Fn() -> Result<LoadedVolume, LoadError> + Send + Sync>;

fn rescan_fn(svc: &Service, root: &str) -> Rescan {
    let data_dir = svc.data_dir().to_path_buf();
    let root = root.to_string();
    Arc::new(move || load_root_in(&data_dir, &root, true))
}

// ------------------------------------------------------------ volume threads

/// What a volume thread works on.
struct VolCtx {
    svc: Arc<Service>,
    id: u64,
    root: String,
    stop: Arc<AtomicBool>,
}

impl VolCtx {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Sleeps up to `d`, waking early when asked to stop.
    fn nap(&self, d: Duration) {
        let end = Instant::now() + d;
        while !self.stopped() && Instant::now() < end {
            thread::sleep(TICK.min(end.saturating_duration_since(Instant::now())));
        }
    }

    fn modify<R>(&self, f: impl FnOnce(&mut Volume) -> R) -> Option<R> {
        modify_id(&self.svc, self.id, f)
    }

    /// Reads the volume; `None` when it left the service.
    fn read<R>(&self, f: impl FnOnce(&Volume) -> R) -> Option<R> {
        let set = self.svc.volumes();
        let v = set.iter().find(|v| read(v).id == self.id)?;
        Some(f(&read(v)))
    }

    /// The volume is no longer kept live.
    fn finish(&self, end: End) -> End {
        self.modify(|v| v.live = false);
        end
    }

    /// Runs `rescan` on its own thread, so a stop request is not held up
    /// by it, and swaps the result in. The old index stays searchable
    /// meanwhile.
    fn rescan_and_swap(&self, rescan: &Rescan) -> Swap {
        let (tx, rx) = mpsc::channel();
        let job = Arc::clone(rescan);
        let spawned = thread::Builder::new()
            .name("cari-live-rescan".into())
            .spawn(move || {
                let _ = tx.send(job());
            });
        if spawned.is_err() {
            return Swap::Failed;
        }
        let loaded = loop {
            if self.stopped() {
                return Swap::Stopped;
            }
            match rx.recv_timeout(TICK) {
                Ok(Ok(l)) => break l,
                Ok(Err(_)) | Err(RecvTimeoutError::Disconnected) => return Swap::Failed,
                Err(RecvTimeoutError::Timeout) => {}
            }
        };
        let mode = loaded.mode;
        let swapped = self.modify(|v| {
            v.index = loaded.index;
            v.mode = loaded.mode;
            v.stale = loaded.stale;
            v.warnings = loaded.warnings;
            // The load saved it, unless that failed.
            v.dirty
                .store(loaded.save_error.is_some(), Ordering::Relaxed);
            v.index.usn.clone()
        });
        match swapped {
            None => Swap::Stopped,
            Some(usn) => Swap::Done { mode, usn },
        }
    }
}

enum Swap {
    Done { mode: Mode, usn: Option<UsnState> },
    Stopped,
    Failed,
}

/// The journal of a fast volume. Implemented by [`NtfsVolume`]; tests use
/// a fake.
trait Journal: Send + Sync {
    /// Blocks until records exist after `from`; see `journal::read`.
    fn read_wait(&self, from: UsnState) -> Result<(UsnState, Vec<UsnRecord>), UsnError>;
    fn stat(&self, frn: u64) -> Option<Meta>;
    /// Makes a blocked [`Journal::read_wait`] return an error.
    fn cancel(&self);
}

impl Journal for NtfsVolume {
    fn read_wait(&self, from: UsnState) -> Result<(UsnState, Vec<UsnRecord>), UsnError> {
        journal::read(self, from, true)
    }

    fn stat(&self, frn: u64) -> Option<Meta> {
        self.stat_by_frn(frn)
    }

    fn cancel(&self) {
        let _ = self.cancel_io();
    }
}

/// The fast volume thread; see the module notes.
fn run_fast(ctx: &VolCtx, src: Arc<dyn Journal>, rescan: Rescan) -> End {
    let Some(mut pos) = ctx.read(|v| v.index.usn.clone()) else {
        return End::Stopped;
    };
    let mut pending = PendingRenames::default();
    let mut errors = 0;
    loop {
        if ctx.stopped() {
            return End::Stopped;
        }
        let Some(from) = pos.clone() else {
            match ctx.rescan_and_swap(&rescan) {
                Swap::Done {
                    mode: Mode::Fast,
                    usn: Some(usn),
                } => {
                    pos = Some(usn);
                    pending = PendingRenames::default();
                    continue;
                }
                // No journal even after a rescan.
                Swap::Done {
                    mode: Mode::Fast,
                    usn: None,
                } => return End::GiveUp,
                // Walked instead: a slow thread takes over.
                Swap::Done { .. } | Swap::Failed => return End::Retry,
                Swap::Stopped => return End::Stopped,
            }
        };
        match src.read_wait(from) {
            Ok((next, records)) => {
                errors = 0;
                if !records.is_empty()
                    && !apply_batch(ctx, src.as_ref(), &records, &next, &mut pending)
                {
                    return End::Stopped;
                }
                pos = Some(next);
            }
            Err(
                UsnError::Reset | UsnError::Truncated | UsnError::NotActive | UsnError::Parse(_),
            ) => {
                pos = None;
            }
            Err(UsnError::Io(_)) if ctx.stopped() => return End::Stopped,
            Err(UsnError::Io(_)) => {
                errors += 1;
                if errors >= MAX_READ_ERRORS {
                    return End::Retry;
                }
                ctx.nap(Duration::from_secs(1));
            }
        }
    }
}

/// Applies `records` in pieces of at most [`BATCH`], then records `next` as
/// the index's position. `false` when the volume left the service.
fn apply_batch(
    ctx: &VolCtx,
    src: &dyn Journal,
    records: &[UsnRecord],
    next: &UsnState,
    pending: &mut PendingRenames,
) -> bool {
    let pieces = records.chunks(BATCH).count();
    for (i, piece) in records.chunks(BATCH).enumerate() {
        // Read outside the lock: opening files is slow.
        let frns: HashSet<u64> = piece
            .iter()
            .filter(|r| r.reason & FILE_DELETE == 0)
            .map(|r| r.frn)
            .collect();
        let metas: HashMap<u64, Option<Meta>> = frns
            .into_par_iter()
            .map(|frn| (frn, src.stat(frn)))
            .collect();
        let last = i + 1 == pieces;
        let applied = ctx.modify(|v| {
            let mut stat = |frn: u64| match metas.get(&frn) {
                Some(m) => m.clone(),
                None => src.stat(frn),
            };
            apply_usn(&mut v.index, piece, &mut stat, pending);
            if last {
                v.index.usn = Some(next.clone());
            }
            v.dirty.store(true, Ordering::Relaxed);
        });
        if applied.is_none() {
            return false;
        }
    }
    true
}

/// Folder changes, for the slow thread. Implemented by [`DirWatcher`];
/// tests use a fake.
trait Watcher: Send {
    fn next(&mut self, timeout: Duration) -> io::Result<Watch>;
}

impl Watcher for DirWatcher {
    fn next(&mut self, timeout: Duration) -> io::Result<Watch> {
        DirWatcher::next(self, timeout)
    }
}

/// The slow volume thread; see the module notes.
fn run_slow(
    ctx: &VolCtx,
    mut watcher: Box<dyn Watcher>,
    debounce: Duration,
    walk: Rescan,
    stale: bool,
) -> End {
    // Folders to list again, relative to the root ("" is the root).
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    let mut first_event: Option<Instant> = None;
    let mut last_event: Option<Instant> = None;
    let mut walking: Option<Receiver<Result<LoadedVolume, LoadError>>> =
        stale.then(|| start_walk(&walk));
    let mut walk_again = false;
    loop {
        if ctx.stopped() {
            return End::Stopped;
        }
        let wait = match last_event {
            Some(t) if walking.is_none() && !dirs.is_empty() => {
                debounce.saturating_sub(t.elapsed()).min(TICK)
            }
            _ => TICK,
        };
        match watcher.next(wait) {
            Ok(Watch::Changed(paths)) => {
                for p in paths {
                    dirs.insert(parent_of(&p));
                }
                let now = Instant::now();
                first_event.get_or_insert(now);
                last_event = Some(now);
            }
            Ok(Watch::Overflow) => {
                // Anything may have changed. A walk already running may
                // have read past some of the lost changes: walk again.
                if walking.is_some() {
                    walk_again = true;
                } else {
                    walking = Some(start_walk(&walk));
                }
                dirs.clear();
                first_event = None;
            }
            Ok(Watch::Timeout) => {}
            Err(_) if ctx.stopped() => return End::Stopped,
            // The root is gone or cannot be watched any more.
            Err(_) => return End::Retry,
        }

        if let Some(rx) = &walking {
            match rx.try_recv() {
                Err(TryRecvError::Empty) => {}
                Ok(Ok(loaded)) => {
                    if !swap_walk(ctx, loaded) {
                        return End::Stopped;
                    }
                    walking = None;
                }
                Ok(Err(_)) | Err(TryRecvError::Disconnected) => walking = None,
            }
            if walking.is_none() && walk_again {
                walk_again = false;
                walking = Some(start_walk(&walk));
                dirs.clear();
                first_event = None;
            }
        }

        let quiet = last_event.is_some_and(|t| t.elapsed() >= debounce);
        let overdue = first_event.is_some_and(|t| t.elapsed() >= debounce * 4);
        if walking.is_none() && !dirs.is_empty() && (quiet || overdue) {
            first_event = None;
            if dirs.len() > MAX_DIRS {
                walking = Some(start_walk(&walk));
                dirs.clear();
            } else if !refresh_all(ctx, std::mem::take(&mut dirs)) {
                return End::Stopped;
            }
        }
    }
}

/// Starts a full walk on its own thread. A walk that cannot start reports
/// failure through the channel.
fn start_walk(walk: &Rescan) -> Receiver<Result<LoadedVolume, LoadError>> {
    let (tx, rx) = mpsc::channel();
    let job = Arc::clone(walk);
    // On a spawn failure the sender is dropped and the receiver reports
    // `Disconnected`.
    let _ = thread::Builder::new()
        .name("cari-live-walk".into())
        .spawn(move || {
            let _ = tx.send(job());
        });
    rx
}

/// Swaps a finished walk in. `false` when the volume left the service.
fn swap_walk(ctx: &VolCtx, loaded: LoadedVolume) -> bool {
    ctx.modify(|v| {
        v.index = loaded.index;
        v.stale = loaded.stale;
        v.warnings = loaded.warnings;
        v.dirty
            .store(loaded.save_error.is_some(), Ordering::Relaxed);
    })
    .is_some()
}

/// The folder holding `path` (relative to the root): `""` for the root.
fn parent_of(path: &str) -> String {
    let p = path.trim_end_matches('\\');
    p.rfind('\\')
        .map_or_else(String::new, |i| p[..i].to_string())
}

/// Refreshes `dirs`, shallowest first, so a new folder is inserted before
/// its own changes are looked at. `false` when the volume left the
/// service.
fn refresh_all(ctx: &VolCtx, dirs: BTreeSet<String>) -> bool {
    let mut dirs: Vec<String> = dirs.into_iter().collect();
    dirs.sort_by_key(|d| (d.split('\\').filter(|c| !c.is_empty()).count(), d.clone()));
    dirs.iter().all(|d| refresh_one(ctx, d))
}

/// A folder found in an index.
struct Found {
    slot: u32,
    /// Relative to the root, as found (an ancestor of what was asked for
    /// when that is not in the index yet).
    rel: String,
    /// Its full path, lowercase.
    path: String,
}

/// The deepest folder of `rel` (relative to the root) that the index has:
/// `rel` itself, else its nearest ancestor present, else the root. One
/// pass over the entries finds the candidates by name; their paths decide.
fn resolve(ix: &VolumeIndex, rel: &str) -> Option<Found> {
    let root = ix
        .find(ix.info().root_frn)
        .into_iter()
        .find(|&s| ix.entry(s).flags & flags::DELETED == 0)?;
    let comps: Vec<String> = rel
        .split('\\')
        .filter(|c| !c.is_empty())
        .map(str::to_lowercase)
        .collect();
    let mut candidates: Vec<Vec<u32>> = vec![Vec::new(); comps.len()];
    if !comps.is_empty() {
        for s in 0..ix.slots() {
            let e = ix.entry(s);
            if e.flags & flags::DIR == 0 || e.flags & flags::DELETED != 0 {
                continue;
            }
            let name = ix.lower_name(s);
            for (k, c) in comps.iter().enumerate() {
                if name == c {
                    candidates[k].push(s);
                }
            }
        }
    }
    let root_path = ix.info().root.to_lowercase();
    for k in (0..comps.len()).rev() {
        let want_rel = comps[..=k].join("\\");
        let want = format!("{root_path}{want_rel}");
        for &s in &candidates[k] {
            if ix.is_searchable(s) && ix.full_path(s).to_lowercase() == want {
                return Some(Found {
                    slot: s,
                    rel: want_rel,
                    path: want,
                });
            }
        }
    }
    Some(Found {
        slot: root,
        rel: String::new(),
        path: root_path,
    })
}

/// Whether `slot` is still the folder at `path` (lowercase full path).
fn still_at(ix: &VolumeIndex, slot: u32, path: &str) -> bool {
    slot < ix.slots()
        && ix.entry(slot).flags & (flags::DELETED | flags::DIR) == flags::DIR
        && ix.full_path(slot).to_lowercase() == path
}

/// The walk of a new folder, or nothing for a junction, mount point or
/// symlink (their targets are elsewhere).
fn walk_dir(path: &Path) -> Vec<RawEntry> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if !m.file_type().is_symlink() => cari_fallback::walk(path, &[]),
        _ => Vec::new(),
    }
}

/// Lists the folder `rel` (or its deepest ancestor in the index) again and
/// patches the index. New subfolders are walked before the write lock is
/// taken. `false` when the volume left the service.
fn refresh_one(ctx: &VolCtx, rel: &str) -> bool {
    let found = ctx.read(|v| {
        let ix = &v.index;
        resolve(ix, rel).map(|f| {
            let children: HashSet<String> = (0..ix.slots())
                .filter(|&s| {
                    let e = ix.entry(s);
                    e.parent == f.slot && e.flags & flags::DELETED == 0 && s != f.slot
                })
                .map(|s| ix.lower_name(s).to_string())
                .collect();
            (f, children)
        })
    });
    let Some(found) = found else {
        return false;
    };
    let Some((found, children)) = found else {
        return true;
    };
    let dir: PathBuf = Path::new(&ctx.root).join(&found.rel);
    // Gone already: its parent was reported too.
    let Ok(listing) = cari_fallback::list_dir(&dir) else {
        return true;
    };
    let mut walked: HashMap<String, Vec<RawEntry>> = listing
        .iter()
        .filter(|r| r.is_dir && !children.contains(&r.name.to_lowercase()))
        .map(|r| (r.name.to_lowercase(), walk_dir(&dir.join(&r.name))))
        .collect();
    ctx.modify(|v| {
        let ix = &mut v.index;
        let slot = if still_at(ix, found.slot, &found.path) {
            found.slot
        } else {
            match resolve(ix, &found.rel) {
                Some(f) if f.rel == found.rel => f.slot,
                _ => return,
            }
        };
        let mut walk = |p: &Path| {
            let key = p
                .file_name()
                .map(|n| n.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            walked.remove(&key).unwrap_or_else(|| walk_dir(p))
        };
        if refresh_dir(ix, slot, listing, &mut walk).changed() {
            v.dirty.store(true, Ordering::Relaxed);
        }
    })
    .is_some()
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Condvar, Mutex};

    use cari_core::model::{FsKind, VolumeInfo};

    use super::*;

    const ROOT_FRN: u64 = 5;
    const FILE_CREATE: u32 = 0x100;
    const CLOSE: u32 = 0x8000_0000;

    /// A unique temp directory, removed on drop.
    struct Temp(PathBuf);

    impl Temp {
        fn new(tag: &str) -> Temp {
            use std::sync::atomic::AtomicU32;
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let p =
                std::env::temp_dir().join(format!("cari-live-{tag}-{}-{n}", std::process::id()));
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

    fn raw(frn: u64, parent: u64, name: &str, is_dir: bool) -> RawEntry {
        RawEntry {
            frn,
            parent_frn: parent,
            name: name.into(),
            is_dir,
            size: 0,
            mtime: 1,
            ctime: 1,
            attrs: if is_dir { 0x10 } else { 0x20 },
        }
    }

    fn usn(journal_id: u64, next_usn: i64) -> UsnState {
        UsnState {
            journal_id,
            next_usn,
        }
    }

    /// A fast volume indexed with `names` in its root, at `position`.
    fn fast_volume(names: &[&str], position: UsnState) -> LoadedVolume {
        let info = VolumeInfo {
            serial: 0xFA57,
            root: r"Z:\".into(),
            fs: FsKind::Ntfs,
            root_frn: ROOT_FRN,
        };
        let mut raws = vec![raw(ROOT_FRN, ROOT_FRN, ".", true)];
        for (i, n) in names.iter().enumerate() {
            raws.push(raw(100 + i as u64, ROOT_FRN, n, false));
        }
        let mut index = VolumeIndex::build(info, raws);
        index.usn = Some(position);
        LoadedVolume {
            index,
            mode: Mode::Fast,
            stale: false,
            save_error: None,
            warnings: Vec::new(),
        }
    }

    fn create(frn: u64, name: &str, at: i64) -> UsnRecord {
        UsnRecord {
            frn,
            parent_frn: ROOT_FRN,
            usn: at,
            reason: FILE_CREATE | CLOSE,
            attrs: 0x20,
            name: name.into(),
            timestamp: 7,
        }
    }

    type ReadResult = Result<(UsnState, Vec<UsnRecord>), UsnError>;

    /// A scripted journal: each read takes the next result, then blocks
    /// until cancelled.
    #[derive(Default)]
    struct FakeJournal {
        script: Mutex<VecDeque<ReadResult>>,
        froms: Mutex<Vec<UsnState>>,
        cancelled: Mutex<bool>,
        wake: Condvar,
    }

    impl FakeJournal {
        fn new(script: Vec<ReadResult>) -> Arc<FakeJournal> {
            Arc::new(FakeJournal {
                script: Mutex::new(script.into()),
                ..FakeJournal::default()
            })
        }
    }

    impl Journal for FakeJournal {
        fn read_wait(&self, from: UsnState) -> ReadResult {
            self.froms.lock().unwrap().push(from);
            if let Some(r) = self.script.lock().unwrap().pop_front() {
                return r;
            }
            let mut c = self.cancelled.lock().unwrap();
            while !*c {
                c = self.wake.wait(c).unwrap();
            }
            *c = false;
            Err(UsnError::Io(io::Error::from_raw_os_error(995)))
        }

        fn stat(&self, _frn: u64) -> Option<Meta> {
            Some(Meta {
                size: 42,
                mtime: 9,
                ctime: 9,
                attrs: 0x20,
                is_dir: false,
            })
        }

        fn cancel(&self) {
            *self.cancelled.lock().unwrap() = true;
            self.wake.notify_all();
        }
    }

    fn never_rescan() -> Rescan {
        Arc::new(|| panic!("unexpected rescan"))
    }

    struct Running {
        svc: Arc<Service>,
        stop: Arc<AtomicBool>,
        handle: JoinHandle<End>,
        _data: Temp,
    }

    /// Runs the fast loop on one volume on its own thread.
    fn run_fast_on(vol: LoadedVolume, src: Arc<FakeJournal>, rescan: Rescan) -> Running {
        let data = Temp::new("data");
        let svc = Service::new(vec![vol], data.0.clone());
        let id = read(&svc.volumes()[0]).id;
        let stop = Arc::new(AtomicBool::new(false));
        let ctx = VolCtx {
            svc: Arc::clone(&svc),
            id,
            root: r"Z:\".into(),
            stop: Arc::clone(&stop),
        };
        let handle = thread::spawn(move || run_fast(&ctx, src, rescan));
        Running {
            svc,
            stop,
            handle,
            _data: data,
        }
    }

    fn has_name(svc: &Service, name: &str) -> bool {
        let set = svc.volumes();
        let v = read(&set[0]);
        v.index
            .iter_live()
            .any(|s| v.index.is_searchable(s) && v.index.name(s) == name)
    }

    fn wait_until(mut done: impl FnMut() -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            if done() {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        done()
    }

    /// Stops the loop the way the manager does, and returns how it ended.
    fn stop(r: Running, src: &FakeJournal) -> (End, Duration) {
        let start = Instant::now();
        r.stop.store(true, Ordering::Relaxed);
        src.cancel();
        let end = r.handle.join().unwrap();
        (end, start.elapsed())
    }

    #[test]
    fn fast_loop_applies_batches_and_moves_the_position() {
        let src = FakeJournal::new(vec![Ok((usn(1, 200), vec![create(50, "baru.txt", 150)]))]);
        let r = run_fast_on(
            fast_volume(&["lama.txt"], usn(1, 100)),
            Arc::clone(&src),
            never_rescan(),
        );
        assert!(wait_until(|| has_name(&r.svc, "baru.txt")));
        assert!(wait_until(|| src.froms.lock().unwrap().len() == 2));
        {
            let set = r.svc.volumes();
            let v = read(&set[0]);
            assert_eq!(v.index.usn, Some(usn(1, 200)));
            assert!(v.dirty.load(Ordering::Relaxed));
            let s = v.index.find(50)[0];
            assert_eq!(v.index.entry(s).size, 42, "size from stat");
        }
        assert_eq!(*src.froms.lock().unwrap(), [usn(1, 100), usn(1, 200)]);
        let (end, took) = stop(r, &src);
        assert_eq!(end, End::Stopped);
        assert!(took < Duration::from_secs(1), "{took:?}");
    }

    #[test]
    fn large_batches_are_applied_in_pieces() {
        let n = BATCH * 2 + 10;
        let records: Vec<UsnRecord> = (0..n)
            .map(|i| create(1_000 + i as u64, &format!("f{i}.txt"), i as i64))
            .collect();
        let src = FakeJournal::new(vec![Ok((usn(1, 9_999), records))]);
        let vol = fast_volume(&[], usn(1, 0));
        let data = Temp::new("pieces");
        let svc = Service::new(vec![vol], data.0.clone());
        let before = read(&svc.volumes()[0]).generation;
        let id = read(&svc.volumes()[0]).id;
        let stop_flag = Arc::new(AtomicBool::new(false));
        let ctx = VolCtx {
            svc: Arc::clone(&svc),
            id,
            root: r"Z:\".into(),
            stop: Arc::clone(&stop_flag),
        };
        let journal: Arc<dyn Journal> = Arc::clone(&src) as Arc<dyn Journal>;
        let handle = thread::spawn(move || run_fast(&ctx, journal, never_rescan()));
        assert!(wait_until(
            || read(&svc.volumes()[0]).index.usn == Some(usn(1, 9_999))
        ));
        let after = read(&svc.volumes()[0]).generation;
        assert_eq!(read(&svc.volumes()[0]).index.live_len(), n + 1);
        // One write per piece, each with a new generation.
        assert!(after - before >= 3, "{before} -> {after}");
        stop_flag.store(true, Ordering::Relaxed);
        src.cancel();
        assert_eq!(handle.join().unwrap(), End::Stopped);
    }

    #[test]
    fn journal_reset_rescans_and_swaps() {
        let src = FakeJournal::new(vec![Err(UsnError::Reset)]);
        let rescan: Rescan = Arc::new(|| Ok(fast_volume(&["imbas.txt"], usn(2, 5))));
        let r = run_fast_on(
            fast_volume(&["lama.txt"], usn(1, 100)),
            Arc::clone(&src),
            rescan,
        );
        assert!(wait_until(|| has_name(&r.svc, "imbas.txt")));
        assert!(!has_name(&r.svc, "lama.txt"));
        // Reading goes on from the new index's position.
        assert!(wait_until(|| src.froms.lock().unwrap().len() == 2));
        assert_eq!(src.froms.lock().unwrap()[1], usn(2, 5));
        let (end, _) = stop(r, &src);
        assert_eq!(end, End::Stopped);
    }

    #[test]
    fn old_index_stays_searchable_during_a_rescan_and_stop_does_not_wait_for_it() {
        let src = FakeJournal::new(vec![Err(UsnError::Truncated)]);
        let started = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&started);
        let rescan: Rescan = Arc::new(move || {
            flag.store(true, Ordering::Relaxed);
            thread::sleep(Duration::from_secs(3));
            Ok(fast_volume(&[], usn(2, 0)))
        });
        let r = run_fast_on(
            fast_volume(&["lama.txt"], usn(1, 100)),
            Arc::clone(&src),
            rescan,
        );
        assert!(wait_until(|| started.load(Ordering::Relaxed)));
        assert!(has_name(&r.svc, "lama.txt"));
        let (end, took) = stop(r, &src);
        assert_eq!(end, End::Stopped);
        assert!(took < Duration::from_millis(500), "{took:?}");
    }

    #[test]
    fn no_journal_after_a_rescan_gives_up() {
        let src = FakeJournal::new(vec![Err(UsnError::NotActive)]);
        let rescan: Rescan = Arc::new(|| {
            let mut v = fast_volume(&[], usn(0, 0));
            v.index.usn = None;
            Ok(v)
        });
        let r = run_fast_on(fast_volume(&[], usn(1, 100)), Arc::clone(&src), rescan);
        assert_eq!(r.handle.join().unwrap(), End::GiveUp);
    }

    #[test]
    fn volume_removed_from_the_service_ends_the_thread() {
        let src = FakeJournal::new(vec![
            Ok((usn(1, 150), vec![create(50, "a.txt", 120)])),
            Ok((usn(1, 200), vec![create(51, "b.txt", 160)])),
        ]);
        let vol = fast_volume(&[], usn(1, 100));
        let data = Temp::new("removed");
        let svc = Service::new(vec![vol], data.0.clone());
        let id = read(&svc.volumes()[0]).id;
        assert!(svc.remove_volume(id));
        let ctx = VolCtx {
            svc: Arc::clone(&svc),
            id,
            root: r"Z:\".into(),
            stop: Arc::new(AtomicBool::new(false)),
        };
        assert_eq!(run_fast(&ctx, src, never_rescan()), End::Stopped);
    }

    /// A scripted watcher; then it times out forever.
    struct FakeWatcher(VecDeque<Watch>);

    impl Watcher for FakeWatcher {
        fn next(&mut self, timeout: Duration) -> io::Result<Watch> {
            match self.0.pop_front() {
                Some(w) => Ok(w),
                None => {
                    thread::sleep(timeout);
                    Ok(Watch::Timeout)
                }
            }
        }
    }

    #[test]
    fn overflow_walks_the_whole_root_and_swaps() {
        let root = Temp::new("overflow");
        let data = Temp::new("overflow-data");
        let (vols, errors) =
            crate::load::load_roots_in(&data.0, std::slice::from_ref(&root.0), false);
        assert!(errors.is_empty(), "{errors:?}");
        let svc = Service::new(vols, data.0.clone());
        std::fs::create_dir(root.0.join("jauh")).unwrap();
        std::fs::write(root.0.join(r"jauh\hilang.txt"), "x").unwrap();
        let id = read(&svc.volumes()[0]).id;
        let root_str = read(&svc.volumes()[0]).index.info().root.clone();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let ctx = VolCtx {
            svc: Arc::clone(&svc),
            id,
            root: root_str.clone(),
            stop: Arc::clone(&stop_flag),
        };
        let walk = rescan_fn(&svc, &root_str);
        let watcher = Box::new(FakeWatcher(VecDeque::from([Watch::Overflow])));
        let handle =
            thread::spawn(move || run_slow(&ctx, watcher, Duration::from_millis(20), walk, false));
        assert!(wait_until(|| has_name(&svc, "hilang.txt")));
        stop_flag.store(true, Ordering::Relaxed);
        assert_eq!(handle.join().unwrap(), End::Stopped);
    }

    #[test]
    fn stale_volume_is_walked_at_start() {
        let root = Temp::new("stale");
        let data = Temp::new("stale-data");
        let (vols, _) = crate::load::load_roots_in(&data.0, std::slice::from_ref(&root.0), false);
        std::fs::write(root.0.join("selepas.txt"), "x").unwrap();
        // Loaded again from its file: stale, without the new file.
        let (vols2, _) = crate::load::load_roots_in(&data.0, std::slice::from_ref(&root.0), false);
        drop(vols);
        assert!(vols2[0].stale);
        let svc = Service::new(vols2, data.0.clone());
        assert!(!has_name(&svc, "selepas.txt"));
        let id = read(&svc.volumes()[0]).id;
        let root_str = read(&svc.volumes()[0]).index.info().root.clone();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let ctx = VolCtx {
            svc: Arc::clone(&svc),
            id,
            root: root_str.clone(),
            stop: Arc::clone(&stop_flag),
        };
        let walk = rescan_fn(&svc, &root_str);
        let watcher = Box::new(FakeWatcher(VecDeque::new()));
        let handle =
            thread::spawn(move || run_slow(&ctx, watcher, Duration::from_millis(20), walk, true));
        assert!(wait_until(|| has_name(&svc, "selepas.txt")));
        assert!(!read(&svc.volumes()[0]).stale);
        stop_flag.store(true, Ordering::Relaxed);
        assert_eq!(handle.join().unwrap(), End::Stopped);
    }

    #[test]
    fn parent_of_paths() {
        assert_eq!(parent_of(r"a\b\c.txt"), r"a\b");
        assert_eq!(parent_of("c.txt"), "");
        assert_eq!(parent_of(r"a\b\"), "a");
    }

    #[test]
    fn resolve_finds_the_deepest_folder_present() {
        let info = VolumeInfo {
            serial: 1,
            root: r"C:\akar\".into(),
            fs: FsKind::Other("folder".into()),
            root_frn: 1,
        };
        let ix = VolumeIndex::build(
            info,
            vec![
                raw(1, 1, ".", true),
                raw(2, 1, "Satu", true),
                raw(3, 2, "Dua", true),
                raw(4, 1, "dua", true),
            ],
        );
        let f = resolve(&ix, r"satu\DUA").unwrap();
        assert_eq!(
            (ix.full_path(f.slot).as_str(), f.rel.as_str()),
            (r"C:\akar\Satu\Dua", r"satu\dua")
        );
        let f = resolve(&ix, r"satu\tiada\lagi").unwrap();
        assert_eq!(ix.full_path(f.slot), r"C:\akar\Satu");
        let f = resolve(&ix, "").unwrap();
        assert_eq!(f.rel, "");
        let f = resolve(&ix, r"tiada").unwrap();
        assert_eq!(ix.full_path(f.slot), r"C:\akar\");
    }
}
