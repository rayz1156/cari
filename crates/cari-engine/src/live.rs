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
//!   (`CancelIoEx` on the volume handle) until the thread notices. A volume
//!   that has no journal even after a rescan is marked stale and left as it
//!   is (results may be out of date; the status says so).
//! - **Slow volumes** (walked folders; FAT drives, or no elevation): a
//!   recursive `ReadDirectoryChangesW` on the root collects the parent
//!   folders of the changed paths (changes inside the data folder, where
//!   the index files are written, are ignored). After
//!   [`LiveConfig::debounce`] without new events (or at most four debounce
//!   periods after the first), the folders are refreshed in rounds of at
//!   most [`MAX_DIRS`]: one pass over the index (under its read lock) finds
//!   them by their names from the root, a second collects their children;
//!   then each is listed again with `list_dir`, its new subfolders walked,
//!   all outside the lock, and patched with [`refresh_dir_with`] under the
//!   write lock, which then costs time in the size of that folder only. A
//!   lost-changes overflow means a full walk in the background, then a swap
//!   (a walk already running is cancelled and started again). A volume
//!   loaded `stale` (its saved index, unchecked) gets that walk at once.
//!
//! The manager also polls the mounted volumes every
//! [`LiveConfig::poll_volumes`] (the hotplug ruling). A new root is loaded
//! in the background and added; a root that is gone is saved, removed from
//! the service and its thread stopped. Every [`LiveConfig::save_every`], and
//! on [`Live::stop`], each volume changed since its last save is written.
//!
//! **Removable drives.** Every handle a volume thread holds (the volume
//! handle, or the watched root folder) is registered for device
//! notifications. When Windows asks to remove the drive, the thread is
//! stopped and its handles closed before the request is answered, so
//! "Safely Remove Hardware" works while Cari runs; if the removal is
//! cancelled the thread starts again, and once it is done the volume is
//! removed from the service. The thread's rescans and walks, and a load of
//! the same root, are cancelled too and waited for (until shortly before the
//! answer is due). A rebuild from the `$MFT` stops before its next block; if
//! its scan failed and it is enumerating instead, that cannot be interrupted:
//! its handle stays open, and Windows may refuse the removal. The
//! manager looks for removal requests between the files of a periodic save
//! and between volume removals, so a request waits for at most one save and
//! one stop.
//!
//! **Writes.** Every index change goes through [`Service::modify`], so the
//! volume gets a new generation before its write lock is released; a
//! finished rescan or walk replaces the volume through
//! [`Service::swap_index`], which also forgets kept results that point into
//! the old index. The live index is never compacted. A thread is tied to
//! one volume by [`Volume::id`]: a volume replaced by a reindex gets a new
//! thread, and the old one ends when it finds its volume gone.
//!
//! **Saving** takes a copy of the index under its read lock (and clears
//! [`Volume::dirty`] there, so no change slips between the copy and the
//! mark); compressing and writing the file happen after the lock is
//! released, so live writes do not wait for the disk. The copy is the only
//! one: `persist::save_owned` compacts it in place when needed. A failed write marks
//! the volume dirty again. Live saves are made one at a time, so a file is
//! never overwritten by an older copy. Background rescans and walks save
//! nothing themselves: they are saved after they are swapped in, and a
//! rescan whose result will not be used is cancelled.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

use cari_core::VolumeIndex;
use cari_core::model::{Meta, RawEntry, UsnState, flags};
use cari_core::persist;
use cari_fallback::watch::{DirWatcher, Watch};
use cari_ntfs::journal::{self, UsnError};
use cari_ntfs::usn::{
    FILE_DELETE, HARD_LINK_CHANGE, PendingRenames, RENAME_OLD_NAME, UsnRecord, apply_usn,
};
use cari_ntfs::volume::NtfsVolume;
pub use cari_win::device::DeviceEvent;
use rayon::prelude::*;

use crate::load::{
    LoadError, LoadWarning, LoadedVolume, Mode, excluded_folders, is_path_excluded, load_root_with,
    mounted_roots, ntfs_open_root,
};
use crate::paths;
use crate::refresh::refresh_dir_with;
use crate::service::{Service, Volume};

/// Most journal records applied under one write lock.
pub const BATCH: usize = 4_096;
/// Most changed folders refreshed after one pass over the index.
pub const MAX_DIRS: usize = 256;
/// How often the manager and the slow threads look at the stop flag.
const TICK: Duration = Duration::from_millis(50);
/// How long stopping one volume's thread may take.
const STOP_WAIT: Duration = Duration::from_millis(1_500);
/// How long [`Live::stop`] may wait for the threads, all together.
const STOP_TOTAL: Duration = Duration::from_millis(2_000);
/// How long a removal request waits for the volume's handles to close.
const ACK_WAIT: Duration = Duration::from_secs(5);
/// Taken off [`ACK_WAIT`] when waiting for a volume's jobs, so the answer
/// reaches Windows in time.
const ACK_MARGIN: Duration = Duration::from_millis(500);
/// Read errors in a row before a fast thread gives up for a while.
const MAX_READ_ERRORS: u32 = 5;

/// Lists the roots volumes are indexed under (tests inject one).
pub type VolumesFn = Arc<dyn Fn() -> Vec<String> + Send + Sync>;
/// Called with a device event from a system thread.
pub type DeviceCallback = Box<dyn Fn(DeviceEvent) + Send + Sync>;
/// Registers `callback` for the device behind a raw handle; the returned
/// value unregisters on drop (`None`: could not register). Tests inject a
/// fake.
pub type RegisterFn = Arc<dyn Fn(isize, DeviceCallback) -> Option<Box<dyn Send>> + Send + Sync>;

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
    /// Replaces `cari_win::device::watch_device_handle` (tests).
    pub register: Option<RegisterFn>,
}

impl Default for LiveConfig {
    fn default() -> Self {
        LiveConfig {
            save_every: Duration::from_secs(600),
            poll_volumes: Duration::from_secs(5),
            debounce: Duration::from_millis(200),
            volumes_fn: None,
            register: None,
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
    /// When [`Live::stop`] must be done waiting for threads.
    deadline: Mutex<Option<Instant>>,
    /// The manager thread, woken by device events.
    manager: Mutex<Option<Thread>>,
    saver: Arc<Saver>,
}

impl Shared {
    /// When waiting for `wait` more must end: never past the stop deadline.
    fn wait_until(&self, wait: Duration) -> Instant {
        let own = Instant::now() + wait;
        match *lock(&self.deadline) {
            Some(d) => own.min(d),
            None => own,
        }
    }
}

impl Live {
    /// Starts a thread for every volume of `svc`, and the manager. Slow
    /// volumes are already watched when this returns, so a change made
    /// after it is seen.
    pub fn start(svc: Arc<Service>, cfg: LiveConfig) -> Live {
        let saver = Arc::new(Saver::new(svc.data_dir()));
        let shared = Arc::new(Shared {
            svc,
            cfg,
            stop: AtomicBool::new(false),
            deadline: Mutex::new(None),
            manager: Mutex::new(None),
            saver,
        });
        let mut manager = Manager::new(Arc::clone(&shared));
        manager.ensure_threads();
        // If the thread cannot start, the manager is dropped here, which
        // stops the volume threads it started.
        let manager = thread::Builder::new()
            .name("cari-live".into())
            .spawn(move || manager.run())
            .ok();
        if let Some(m) = &manager {
            *lock(&shared.manager) = Some(m.thread().clone());
        }
        Live { shared, manager }
    }

    /// Stops every thread (waiting at most two seconds for them all) and
    /// saves the volumes changed since their last save; returns once they
    /// are saved.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        *lock(&self.shared.deadline) = Some(Instant::now() + STOP_TOTAL);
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

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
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

/// Drops `value` (a device registration) on a thread of its own: a
/// registration must not be dropped while its callback waits for us.
fn drop_later(value: Box<dyn Send>) {
    let _ = thread::Builder::new()
        .name("cari-live-unregister".into())
        .spawn(move || drop(value));
}

// -------------------------------------------------------------------- saving

/// Writes index files, one at a time.
struct Saver {
    data_dir: PathBuf,
    /// Held from the copy to the end of the write, so the copies reach the
    /// file in the order they were taken.
    lock: Mutex<()>,
}

/// Writes an owned index copy to a file (`persist::save_owned`; tests inject
/// failures).
type WriteFn<'a> = &'a dyn Fn(VolumeIndex, &Path) -> io::Result<()>;

impl Saver {
    fn new(data_dir: &Path) -> Saver {
        Saver {
            data_dir: data_dir.to_path_buf(),
            lock: Mutex::new(()),
        }
    }

    /// Writes every volume changed since its last save.
    fn save_dirty(&self, svc: &Service) {
        for v in svc.volumes().iter() {
            self.save(v);
        }
    }

    /// Writes the volume with id `id` if it changed since its last save.
    fn save_id(&self, svc: &Service, id: u64) {
        if let Some(v) = svc.volumes().iter().find(|v| read(v).id == id) {
            self.save(v);
        }
    }

    fn save(&self, vol: &RwLock<Volume>) {
        self.save_with(vol, &|ix, path| persist::save_owned(ix, path));
    }

    /// Copies the index under the read lock, then hands the copy to `write`
    /// after releasing it; that is the only copy (`save_owned` compacts it in
    /// place). Returns whether a file was written.
    fn save_with(&self, vol: &RwLock<Volume>, write: WriteFn) -> bool {
        let _one_at_a_time = lock(&self.lock);
        let copy = {
            let v = read(vol);
            // Another folder's index (the elevated indexer's): never
            // copied here. It stays dirty, for the walk that replaces it.
            if v.borrowed {
                return false;
            }
            // Under the read lock no writer runs, so the copy holds every
            // change the cleared mark stood for.
            if !v.dirty.swap(false, Ordering::Relaxed) {
                return false;
            }
            v.index().clone()
        };
        let path = paths::index_path_in(&self.data_dir, copy.info().serial);
        let result = write(copy, &path);
        let written = result.is_ok();
        if let Err(e) = result {
            read(vol).dirty.store(true, Ordering::Relaxed);
            set_save_failed(vol, Some(e.to_string()));
        } else if read(vol).warnings.iter().any(is_save_failed) {
            // The file is current again: an older failure no longer holds.
            set_save_failed(vol, None);
        }
        written
    }
}

fn is_save_failed(w: &LoadWarning) -> bool {
    matches!(w, LoadWarning::SaveFailed { .. })
}

/// Replaces the volume's [`LoadWarning::SaveFailed`] with one for `detail`,
/// or drops it. Only the warnings change, not the index, so the generation
/// stays.
fn set_save_failed(vol: &RwLock<Volume>, detail: Option<String>) {
    let mut v = vol.write().unwrap_or_else(PoisonError::into_inner);
    v.warnings.retain(|w| !is_save_failed(w));
    if let Some(detail) = detail {
        v.warnings.push(LoadWarning::SaveFailed { detail });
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
    /// The device notification on the thread's handle.
    registration: Option<Box<dyn Send>>,
    /// The rescans and walks the thread started.
    jobs: Jobs,
}

/// A background job (rescan, walk or load); cancelled when dropped.
struct Job {
    rx: Receiver<Result<LoadedVolume, LoadError>>,
    watch: JobWatch,
}

/// What others keep of a [`Job`]: a way to cancel it and to see it end.
#[derive(Clone, Default)]
struct JobWatch {
    cancel: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
}

impl JobWatch {
    /// The job's thread has returned (or never started).
    fn finished(&self) -> bool {
        self.done.load(Ordering::Relaxed)
    }
}

/// The jobs a volume thread started, for the manager to cancel when the
/// drive is about to be removed.
type Jobs = Arc<Mutex<Vec<JobWatch>>>;

/// Cancels `watches` and waits until they all ended or `deadline` passed.
/// Returns whether they all ended. A job that does not look at its flag
/// (an `$MFT` scan) runs on regardless.
fn cancel_and_wait(watches: &[JobWatch], deadline: Instant) -> bool {
    for w in watches {
        w.cancel.store(true, Ordering::Relaxed);
    }
    loop {
        if watches.iter().all(JobWatch::finished) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// Work for a [`Job`]: gives up once its flag is set.
type Work = Arc<dyn Fn(&AtomicBool) -> Result<LoadedVolume, LoadError> + Send + Sync>;

impl Job {
    /// Runs `work` on its own thread. A job that cannot start reports
    /// failure (`Disconnected`).
    fn start(name: &str, work: &Work) -> Job {
        let (tx, rx) = mpsc::channel();
        let watch = JobWatch::default();
        let theirs = watch.clone();
        let work = Arc::clone(work);
        let spawned = thread::Builder::new().name(name.into()).spawn(move || {
            let _ = tx.send(work(&theirs.cancel));
            theirs.done.store(true, Ordering::Relaxed);
        });
        if spawned.is_err() {
            watch.done.store(true, Ordering::Relaxed);
        }
        Job { rx, watch }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.watch.cancel.store(true, Ordering::Relaxed);
    }
}

/// A device event for the manager; `ack` is answered once the volume's
/// handles are closed.
struct DevEvent {
    id: u64,
    event: DeviceEvent,
    ack: Option<Sender<()>>,
    /// When the callback sent it; the answer is due [`ACK_WAIT`] later.
    sent: Instant,
}

struct Manager {
    shared: Arc<Shared>,
    threads: HashMap<u64, VolThread>,
    /// Volumes without a thread on purpose: never again (`None`) or not
    /// before a time.
    resting: HashMap<u64, Option<Instant>>,
    /// Volumes whose drive is being removed, with their registration,
    /// kept until the removal is cancelled or done.
    held: HashMap<u64, Option<Box<dyn Send>>>,
    /// Loads in flight, by root key.
    loading: HashMap<String, Job>,
    /// Roots whose load failed; tried again once they leave the list.
    failed: HashSet<String>,
    /// The roots of the last poll (`None` before the first).
    listed: Option<HashSet<String>>,
    events: Receiver<DevEvent>,
    events_tx: Sender<DevEvent>,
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
        let (events_tx, events) = mpsc::channel();
        Manager {
            shared,
            threads: HashMap::new(),
            resting: HashMap::new(),
            held: HashMap::new(),
            loading: HashMap::new(),
            failed: HashSet::new(),
            listed: None,
            events,
            events_tx,
            next_poll,
            next_save,
        }
    }

    fn svc(&self) -> &Service {
        &self.shared.svc
    }

    fn run(mut self) {
        while !self.shared.stop.load(Ordering::Relaxed) {
            self.device_events();
            self.collect_loads();
            self.ensure_threads();
            let now = Instant::now();
            if now >= self.next_poll {
                self.poll();
                self.next_poll = Instant::now() + self.shared.cfg.poll_volumes;
            }
            if now >= self.next_save {
                self.save_all(&|ix, path| persist::save_owned(ix, path));
                self.next_save = Instant::now() + self.shared.cfg.save_every;
            }
            thread::park_timeout(TICK);
        }
        // Dropping `self` stops the volume threads and saves.
    }

    /// Writes every changed volume with `write`, acting on device events
    /// between the files, so a removal request is not kept waiting for all
    /// of them.
    fn save_all(&mut self, write: WriteFn) {
        let set = self.svc().volumes();
        for v in set.iter() {
            self.shared.saver.save_with(v, write);
            self.device_events();
        }
    }

    fn present(&self) -> Vec<Present> {
        self.svc()
            .volumes()
            .iter()
            .map(|v| {
                let v = read(v);
                Present {
                    id: v.id,
                    root: v.index().info().root.clone(),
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
        for (_, reg) in self.held.extract_if(|id, _| !ids.contains(id)) {
            if let Some(r) = reg {
                drop_later(r);
            }
        }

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
            if let Some(r) = t.registration {
                drop_later(r);
            }
            let end = t.handle.join().unwrap_or(End::Retry);
            self.rest_after(id, end);
        }

        for p in present {
            let waiting = self.held.contains_key(&p.id)
                || match self.resting.get(&p.id) {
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

    /// Records what to do with volume `id` after its thread ended with
    /// `end`. A volume that cannot be kept live is marked stale: its
    /// results may be out of date.
    fn rest_after(&mut self, id: u64, end: End) {
        let rest = match end {
            End::GiveUp => {
                modify_id(self.svc(), id, |v| v.stale = true);
                None
            }
            _ => Some(Instant::now() + self.shared.cfg.poll_volumes),
        };
        self.resting.insert(id, rest);
    }

    /// Registers for removal of the device behind `handle`, for volume `id`.
    fn register(&self, id: u64, handle: isize) -> Option<Box<dyn Send>> {
        let tx = self.events_tx.clone();
        let shared = Arc::clone(&self.shared);
        let callback: DeviceCallback = Box::new(move |event| {
            let (ack_tx, ack_rx) = mpsc::channel();
            let wait = event == DeviceEvent::QueryRemove;
            let ack = wait.then_some(ack_tx);
            let sent = Instant::now();
            if tx
                .send(DevEvent {
                    id,
                    event,
                    ack,
                    sent,
                })
                .is_err()
            {
                return;
            }
            if let Some(t) = lock(&shared.manager).as_ref() {
                t.unpark();
            }
            if wait {
                // Answered once the handles are closed (or the manager is
                // gone: the sender is dropped).
                let _ = ack_rx.recv_timeout(ACK_WAIT);
            }
        });
        match &self.shared.cfg.register {
            Some(f) => f(handle, callback),
            None => cari_win::device::watch_device_handle(handle, callback)
                .ok()
                .map(|r| Box::new(r) as Box<dyn Send>),
        }
    }

    fn start_thread(&mut self, p: Present) {
        let stop = Arc::new(AtomicBool::new(false));
        let ctx = VolCtx {
            svc: Arc::clone(&self.shared.svc),
            id: p.id,
            root: p.root.clone(),
            stop: Arc::clone(&stop),
            saver: Arc::clone(&self.shared.saver),
            jobs: Jobs::default(),
        };
        let jobs = Arc::clone(&ctx.jobs);
        let rescan = rescan_work(self.svc(), &p.root);
        let retry = Some(Instant::now() + self.shared.cfg.poll_volumes);
        let (handle, journal, registration) = match p.mode {
            Mode::Fast => {
                let vol = match NtfsVolume::open(&ntfs_open_root(&p.root)) {
                    Ok(v) => v,
                    Err(_) => {
                        self.resting.insert(p.id, retry);
                        return;
                    }
                };
                let registration = self.register(p.id, vol.raw_handle());
                let journal: Arc<dyn Journal> = Arc::new(vol);
                let src = Arc::clone(&journal);
                let spawned = thread::Builder::new()
                    .name("cari-live-usn".into())
                    .spawn(move || ctx.finish(run_fast(&ctx, src, rescan)));
                (spawned, Some(journal), registration)
            }
            Mode::Slow => {
                let watcher = match DirWatcher::open(Path::new(&p.root)) {
                    Ok(w) => Box::new(w),
                    Err(_) => {
                        self.resting.insert(p.id, retry);
                        return;
                    }
                };
                let registration = self.register(p.id, watcher.raw_handle());
                let debounce = self.shared.cfg.debounce;
                let stale = p.stale;
                let spawned = thread::Builder::new()
                    .name("cari-live-dir".into())
                    .spawn(move || ctx.finish(run_slow(&ctx, watcher, debounce, rescan, stale)));
                (spawned, None, registration)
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
                        registration,
                        jobs,
                    },
                );
            }
            Err(_) => {
                if let Some(r) = registration {
                    drop_later(r);
                }
                self.resting.insert(p.id, retry);
            }
        }
    }

    /// Stops the threads of `ids` and waits (a bounded time) for them.
    /// Their registrations are returned, for the caller to drop (later).
    fn stop_threads(&mut self, ids: &[u64]) -> Vec<(u64, Box<dyn Send>)> {
        let mut stopping: Vec<(u64, VolThread)> = ids
            .iter()
            .filter_map(|&id| self.threads.remove(&id).map(|t| (id, t)))
            .collect();
        let registrations = stopping
            .iter_mut()
            .filter_map(|(id, t)| t.registration.take().map(|r| (*id, r)))
            .collect();
        for (_, t) in &stopping {
            t.stop.store(true, Ordering::Relaxed);
        }
        let deadline = self.shared.wait_until(STOP_WAIT);
        loop {
            let running: Vec<&VolThread> = stopping
                .iter()
                .map(|(_, t)| t)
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
        for (_, t) in stopping {
            // One still blocked is left to end on its own.
            if t.handle.is_finished() {
                let _ = t.handle.join();
            }
        }
        registrations
    }

    /// Stops the thread of volume `id`, drops its registration later, saves
    /// and removes the volume from the service.
    fn remove(&mut self, id: u64) {
        for (_, r) in self.stop_threads(&[id]) {
            drop_later(r);
        }
        if let Some(Some(r)) = self.held.remove(&id) {
            drop_later(r);
        }
        self.shared.saver.save_id(self.svc(), id);
        self.svc().remove_volume(id);
        self.resting.remove(&id);
    }

    /// Acts on the removal events of the drives.
    fn device_events(&mut self) {
        while let Ok(e) = self.events.try_recv() {
            self.device_event(e);
        }
    }

    fn device_event(&mut self, e: DevEvent) {
        match e.event {
            DeviceEvent::QueryRemove => {
                // Close the handles before Windows goes on: the thread's
                // own, the manager's copy of the journal, and those of the
                // jobs reading the drive (rescans, walks, a load of its
                // root). The USN enumeration that stands in for a failed
                // `$MFT` scan cannot be interrupted: its handle stays open
                // until it ends, which may make Windows refuse the removal.
                let jobs = self.threads.get(&e.id).map(|t| Arc::clone(&t.jobs));
                let key = self
                    .present()
                    .into_iter()
                    .find(|p| p.id == e.id)
                    .map(|p| root_key(&p.root));
                let reg = self.stop_threads(&[e.id]).pop().map(|(_, r)| r);
                let mut watches: Vec<JobWatch> = jobs.map(|j| lock(&j).clone()).unwrap_or_default();
                if let Some(job) = key.and_then(|k| self.loading.remove(&k)) {
                    watches.push(job.watch.clone());
                }
                let due = e.sent + ACK_WAIT.saturating_sub(ACK_MARGIN);
                cancel_and_wait(&watches, due);
                let reg = match self.held.remove(&e.id) {
                    Some(Some(old)) => Some(old),
                    _ => reg,
                };
                self.held.insert(e.id, reg);
                modify_id(self.svc(), e.id, |v| v.live = false);
            }
            DeviceEvent::RemoveCancelled => {
                // Its thread starts again (with a new registration).
                if let Some(Some(r)) = self.held.remove(&e.id) {
                    drop_later(r);
                }
            }
            DeviceEvent::RemoveComplete => self.remove(e.id),
        }
        if let Some(ack) = e.ack {
            let _ = ack.send(());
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
                self.remove(p.id);
                self.device_events();
            }
        }
        self.failed.retain(|k| listed.contains_key(k));
        // A load of a root that left meanwhile is cancelled.
        self.loading.retain(|k, _| listed.contains_key(k));
        self.listed = Some(listed.keys().cloned().collect());
        let known: HashSet<String> = self.present().iter().map(|p| root_key(&p.root)).collect();
        for (key, root) in listed {
            if known.contains(&key) || self.loading.contains_key(&key) || self.failed.contains(&key)
            {
                continue;
            }
            let data_dir = self.svc().data_dir().to_path_buf();
            let work: Work =
                Arc::new(move |cancel| load_root_with(&data_dir, &root, false, cancel, true));
            self.loading
                .insert(key, Job::start("cari-live-load", &work));
        }
    }

    /// Adds the volumes whose load finished, if their root is still listed.
    fn collect_loads(&mut self) {
        let keys: Vec<String> = self.loading.keys().cloned().collect();
        for key in keys {
            let result = match self.loading.get(&key).map(|j| j.rx.try_recv()) {
                Some(Err(TryRecvError::Empty)) | None => continue,
                Some(r) => r,
            };
            self.loading.remove(&key);
            let still_listed = self.listed.as_ref().is_none_or(|l| l.contains(&key));
            // A reindex may have loaded the same root meanwhile.
            let present = self.present().iter().any(|p| root_key(&p.root) == key);
            match result {
                Ok(Ok(v)) if still_listed && !present => {
                    // `None` (refused) if it appeared since the check.
                    let _ = self.svc().add_volume(v);
                }
                Ok(Ok(_)) => {}
                _ => {
                    self.failed.insert(key);
                }
            }
        }
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        self.loading.clear();
        let ids: Vec<u64> = self.threads.keys().copied().collect();
        for (_, r) in self.stop_threads(&ids) {
            drop_later(r);
        }
        for (_, r) in self.held.drain() {
            if let Some(r) = r {
                drop_later(r);
            }
        }
        self.shared.saver.save_dirty(self.svc());
    }
}

/// A full rebuild of the volume at `root`, not saved (it is saved once
/// swapped in).
fn rescan_work(svc: &Service, root: &str) -> Work {
    let data_dir = svc.data_dir().to_path_buf();
    let root = root.to_string();
    Arc::new(move |cancel| load_root_with(&data_dir, &root, true, cancel, false))
}

// ------------------------------------------------------------ volume threads

/// What a volume thread works on.
struct VolCtx {
    svc: Arc<Service>,
    id: u64,
    root: String,
    stop: Arc<AtomicBool>,
    saver: Arc<Saver>,
    /// The jobs started, for the manager to cancel (see [`Jobs`]).
    jobs: Jobs,
}

impl VolCtx {
    /// Starts a [`Job`] and lists it in [`VolCtx::jobs`] (ended ones are
    /// dropped from the list).
    fn start_job(&self, name: &str, work: &Work) -> Job {
        let job = Job::start(name, work);
        let mut jobs = lock(&self.jobs);
        jobs.retain(|w| !w.finished());
        jobs.push(job.watch.clone());
        job
    }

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

    /// Swaps a finished rescan or walk in and saves it. `None` when the
    /// volume left the service.
    fn swap(&self, loaded: LoadedVolume) -> Option<(Mode, Option<UsnState>)> {
        let mode = loaded.mode;
        let usn = loaded.index.usn.clone();
        if !self.svc.swap_index(self.id, loaded) {
            return None;
        }
        self.saver.save_id(&self.svc, self.id);
        Some((mode, usn))
    }

    /// Runs `rescan` as a [`Job`], so a stop request is not held up by it
    /// (it is cancelled then), and swaps the result in. The old index stays
    /// searchable meanwhile.
    fn rescan_and_swap(&self, rescan: &Work) -> Swap {
        let job = self.start_job("cari-live-rescan", rescan);
        let loaded = loop {
            if self.stopped() {
                return Swap::Stopped;
            }
            match job.rx.recv_timeout(TICK) {
                Ok(Ok(l)) => break l,
                Ok(Err(_)) | Err(RecvTimeoutError::Disconnected) => return Swap::Failed,
                Err(RecvTimeoutError::Timeout) => {}
            }
        };
        match self.swap(loaded) {
            None => Swap::Stopped,
            Some((mode, usn)) => Swap::Done { mode, usn },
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
    /// The file reference of what the name `name` inside the folder
    /// `parent_frn` is now, looked up through that folder's id (so a rename
    /// of any folder above does not matter); `NotFound` when the folder is
    /// gone or holds no such name.
    fn link_id(&self, parent_frn: u64, name: &str) -> io::Result<u64>;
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

    fn link_id(&self, parent_frn: u64, name: &str) -> io::Result<u64> {
        NtfsVolume::link_id(self, parent_frn, name)
    }
}

/// The fast volume thread; see the module notes.
fn run_fast(ctx: &VolCtx, src: Arc<dyn Journal>, rescan: Work) -> End {
    let Some(mut pos) = ctx.read(|v| v.index().usn.clone()) else {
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
            apply_usn(v.index_mut(), piece, &mut stat, pending);
            if last {
                v.index_mut().usn = Some(next.clone());
            }
            v.dirty.store(true, Ordering::Relaxed);
        });
        if applied.is_none() {
            return false;
        }
    }
    remove_gone_links(ctx, src, records)
}

/// A hard link removed while others remain gives only `HARD_LINK_CHANGE`
/// with the removed name, the same record as a link added, so
/// [`apply_usn`] keeps the link (Plan 1 ruling, Task 10). Here each such
/// link of a file with several links is looked up on disk, outside the
/// lock, by name inside its parent folder opened by id (the index's path
/// may lag behind renames of folders above): one that is gone, or now
/// names another file, is removed, and so is one whose parent folder is
/// gone. One that cannot be checked stays. `false` when the volume left the service.
fn remove_gone_links(ctx: &VolCtx, src: &dyn Journal, records: &[UsnRecord]) -> bool {
    let changed: BTreeSet<(u64, u64, &str)> = records
        .iter()
        .filter(|r| {
            r.reason & HARD_LINK_CHANGE != 0 && r.reason & (FILE_DELETE | RENAME_OLD_NAME) == 0
        })
        .map(|r| (r.frn, r.parent_frn, r.name.as_str()))
        .collect();
    if changed.is_empty() {
        return true;
    }
    let Some(candidates) = ctx.read(|v| {
        changed
            .iter()
            .filter(|(frn, ..)| v.index().find(*frn).len() > 1)
            .filter(|&&(frn, parent, name)| v.index().find_link(frn, parent, name).is_some())
            .copied()
            .collect::<Vec<_>>()
    }) else {
        return false;
    };
    let gone: Vec<(u64, u64, &str)> = candidates
        .into_par_iter()
        .filter(|&(frn, parent, name)| match src.link_id(parent, name) {
            Ok(id) => id != frn,
            Err(e) => e.kind() == io::ErrorKind::NotFound,
        })
        .collect();
    if gone.is_empty() {
        return true;
    }
    ctx.modify(|v| {
        for &(frn, parent, name) in &gone {
            // Never the last link: that goes with FILE_DELETE.
            if v.index().find(frn).len() > 1 && v.index_mut().remove_link(frn, parent, name) {
                v.dirty.store(true, Ordering::Relaxed);
            }
        }
    })
    .is_some()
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

/// The data folder relative to `root`, lowercase, when it lies inside it.
fn inside_root(root: &str, dir: &Path) -> Option<String> {
    let dir = std::path::absolute(dir)
        .ok()?
        .display()
        .to_string()
        .to_lowercase();
    let rel = dir.strip_prefix(&root_key(root))?.trim_end_matches('\\');
    (!rel.is_empty()).then(|| rel.to_string())
}

/// Whether `path` (relative to the root) is `dir` or lies inside it.
fn is_under(path: &str, dir: &str) -> bool {
    let p = path.to_lowercase();
    p.strip_prefix(dir)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('\\'))
}

/// The slow volume thread; see the module notes.
fn run_slow(
    ctx: &VolCtx,
    mut watcher: Box<dyn Watcher>,
    debounce: Duration,
    walk: Work,
    stale: bool,
) -> End {
    // Our own index files change there; listing them is pointless.
    let ignored = inside_root(&ctx.root, ctx.svc.data_dir());
    // Folders to list again, relative to the root ("" is the root).
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    let mut first_event: Option<Instant> = None;
    let mut last_event: Option<Instant> = None;
    let mut walking: Option<Job> = stale.then(|| ctx.start_job("cari-live-walk", &walk));
    // Above every frn the index has held; found by the first round.
    let mut next_frn: Option<u64> = None;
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
                    if ignored.as_deref().is_some_and(|d| is_under(&p, d)) {
                        continue;
                    }
                    dirs.insert(parent_of(&p));
                }
                if !dirs.is_empty() {
                    let now = Instant::now();
                    first_event.get_or_insert(now);
                    last_event = Some(now);
                }
            }
            Ok(Watch::Overflow) => {
                // Anything may have changed. A walk already running may
                // have read past some of the lost changes: start it again
                // (dropping the old job cancels it).
                walking = Some(ctx.start_job("cari-live-walk", &walk));
                dirs.clear();
                first_event = None;
            }
            Ok(Watch::Timeout) => {}
            Err(_) if ctx.stopped() => return End::Stopped,
            // The root is gone or cannot be watched any more.
            Err(_) => return End::Retry,
        }

        if let Some(job) = &walking {
            match job.rx.try_recv() {
                Err(TryRecvError::Empty) => {}
                Ok(Ok(loaded)) => {
                    walking = None;
                    if ctx.swap(loaded).is_none() {
                        return End::Stopped;
                    }
                    next_frn = None;
                }
                Ok(Err(_)) | Err(TryRecvError::Disconnected) => walking = None,
            }
        }

        let quiet = last_event.is_some_and(|t| t.elapsed() >= debounce);
        let overdue = first_event.is_some_and(|t| t.elapsed() >= debounce * 4);
        if walking.is_none() && !dirs.is_empty() && (quiet || overdue) {
            first_event = None;
            if !refresh_all(ctx, std::mem::take(&mut dirs), &mut next_frn) {
                return End::Stopped;
            }
        }
    }
}

/// The folder holding `path` (relative to the root): `""` for the root.
fn parent_of(path: &str) -> String {
    let p = path.trim_end_matches('\\');
    p.rfind('\\')
        .map_or_else(String::new, |i| p[..i].to_string())
}

/// Depth of a relative path: `""` is 0.
fn depth(rel: &str) -> usize {
    rel.split('\\').filter(|c| !c.is_empty()).count()
}

/// Refreshes `dirs`, shallowest first (so a new folder is inserted, walked,
/// before its own changes are looked at), in rounds of [`MAX_DIRS`].
/// `false` when the volume left the service.
fn refresh_all(ctx: &VolCtx, dirs: BTreeSet<String>, next_frn: &mut Option<u64>) -> bool {
    let mut dirs: Vec<String> = dirs.into_iter().collect();
    dirs.sort_by_key(|d| (depth(d), d.clone()));
    for round in dirs.chunks(MAX_DIRS) {
        if ctx.stopped() {
            return true;
        }
        if refresh_round(ctx, round, next_frn).is_none() {
            return false;
        }
    }
    true
}

/// The live folders of an index by parent, with lowercase names: enough to
/// find a folder by its path without a pass over every entry. Built under
/// the read lock; valid while only the slow thread writes the index.
struct Tree {
    root: u32,
    dirs: HashMap<u32, Vec<(String, u32)>>,
    max_frn: u64,
}

impl Tree {
    fn build(ix: &VolumeIndex) -> Option<Tree> {
        let root = ix
            .find(ix.info().root_frn)
            .into_iter()
            .find(|&s| ix.entry(s).flags & flags::DELETED == 0)?;
        let mut dirs: HashMap<u32, Vec<(String, u32)>> = HashMap::new();
        let mut max_frn = 0;
        for s in 0..ix.slots() {
            let e = ix.entry(s);
            // Deleted slots too: a frn is never given out twice.
            max_frn = max_frn.max(e.frn);
            if e.flags & (flags::DIR | flags::DELETED | flags::ORPHAN) == flags::DIR && s != root {
                dirs.entry(e.parent)
                    .or_default()
                    .push((ix.lower_name(s).to_string(), s));
            }
        }
        Some(Tree {
            root,
            dirs,
            max_frn,
        })
    }

    /// The deepest folder of `rel` (relative to the root) the index has:
    /// its slot, its path relative to the root (lowercase), and whether it
    /// is `rel` itself.
    fn resolve(&self, rel: &str) -> (u32, String, bool) {
        let mut cur = self.root;
        let mut found: Vec<String> = Vec::new();
        let comps: Vec<String> = rel
            .split('\\')
            .filter(|c| !c.is_empty())
            .map(str::to_lowercase)
            .collect();
        for c in &comps {
            let next = self
                .dirs
                .get(&cur)
                .and_then(|kids| kids.iter().find(|(n, _)| n == c));
            match next {
                Some(&(_, s)) => {
                    cur = s;
                    found.push(c.clone());
                }
                None => break,
            }
        }
        let exact = found.len() == comps.len();
        (cur, found.join("\\"), exact)
    }
}

/// `rel` with its short (8.3) names expanded, lowercase, when that differs.
fn long_rel(root: &str, rel: &str) -> Option<String> {
    let full = Path::new(root).join(rel);
    let long = cari_fallback::long_path(&full)?;
    let long = long.display().to_string().to_lowercase();
    let rel2 = long.strip_prefix(&root_key(root))?.trim_end_matches('\\');
    (rel2 != rel.to_lowercase()).then(|| rel2.to_string())
}

/// A child in the index: its slot, and whether it is a folder.
type Children = HashMap<String, (u32, bool)>;

/// The live children of each of `targets`, by lowercase name.
fn children_of(ix: &VolumeIndex, targets: &HashSet<u32>) -> HashMap<u32, Children> {
    let mut out: HashMap<u32, Children> = HashMap::new();
    for s in 0..ix.slots() {
        let e = ix.entry(s);
        if e.flags & flags::DELETED == 0 && targets.contains(&e.parent) && s != e.parent {
            out.entry(e.parent)
                .or_default()
                .insert(ix.lower_name(s).to_string(), (s, e.flags & flags::DIR != 0));
        }
    }
    out
}

/// Refreshes the folders `rels` with two passes over the index under its
/// read lock. Returns how long each folder held the write lock, or `None`
/// when the volume left the service.
fn refresh_round(
    ctx: &VolCtx,
    rels: &[String],
    next_frn: &mut Option<u64>,
) -> Option<Vec<Duration>> {
    let (tree, root_lower) =
        ctx.read(|v| (Tree::build(v.index()), v.index().info().root.to_lowercase()))?;
    let Some(tree) = tree else {
        return Some(Vec::new());
    };
    let next = next_frn.get_or_insert(tree.max_frn + 1);
    // Each folder found once; one not in the index yet stands for its
    // deepest ancestor there, whose refresh walks it in whole.
    let mut targets: HashMap<u32, String> = HashMap::new();
    for rel in rels {
        let (mut slot, mut found, exact) = tree.resolve(rel);
        if !exact && let Some(long) = long_rel(&ctx.root, rel) {
            let (s, f, _) = tree.resolve(&long);
            if depth(&f) > depth(&found) {
                (slot, found) = (s, f);
            }
        }
        targets.insert(slot, found);
    }
    let set: HashSet<u32> = targets.keys().copied().collect();
    let mut children = ctx.read(|v| children_of(v.index(), &set))?;
    let mut order: Vec<(u32, String)> = targets.into_iter().collect();
    order.sort_by_key(|(_, rel)| (depth(rel), rel.clone()));
    let mut held = Vec::with_capacity(order.len());
    for (slot, rel) in order {
        if ctx.stopped() {
            break;
        }
        let kids = children.remove(&slot).unwrap_or_default();
        if let Some(t) = refresh_one(ctx, slot, &rel, &root_lower, kids, next)? {
            held.push(t);
        }
    }
    Some(held)
}

/// Whether `slot` is still the folder at `path` (lowercase full path).
fn still_at(ix: &VolumeIndex, slot: u32, path: &str) -> bool {
    slot < ix.slots()
        && ix.entry(slot).flags & (flags::DELETED | flags::DIR) == flags::DIR
        && ix.full_path(slot).to_lowercase() == path
}

/// The walk of a new folder, or nothing for a junction, mount point or
/// symlink (their targets are elsewhere).
fn walk_dir(path: &Path, cancel: &AtomicBool) -> Vec<RawEntry> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if !m.file_type().is_symlink() => {
            cari_fallback::walk_cancellable(path, &excluded_folders(), cancel)
        }
        _ => Vec::new(),
    }
}

/// Lists the folder `rel` (at `slot`) again and patches the index. Every
/// listed folder the index does not have as a folder is walked before the
/// write lock is taken; nothing is walked under it. Returns how long the
/// write lock was held (`None` inside: nothing was written), or `None`
/// when the volume left the service.
fn refresh_one(
    ctx: &VolCtx,
    slot: u32,
    rel: &str,
    root_lower: &str,
    kids: Children,
    next_frn: &mut u64,
) -> Option<Option<Duration>> {
    let dir: PathBuf = Path::new(&ctx.root).join(rel);
    // An excluded folder is never listed, and never enters the index from
    // its parent's listing either.
    if is_path_excluded(&dir) {
        return Some(None);
    }
    // Gone already: its parent was reported too.
    let Ok(mut listing) = cari_fallback::list_dir(&dir) else {
        return Some(None);
    };
    listing.retain(|r| !is_path_excluded(&dir.join(&r.name)));
    let mut walked: HashMap<String, Vec<RawEntry>> = listing
        .iter()
        .filter(|r| r.is_dir && !kids.get(&r.name.to_lowercase()).is_some_and(|k| k.1))
        .map(|r| {
            (
                r.name.to_lowercase(),
                walk_dir(&dir.join(&r.name), &ctx.stop),
            )
        })
        .collect();
    if ctx.stopped() {
        // The walks may be cut short.
        return Some(None);
    }
    let children: HashMap<String, u32> = kids.into_iter().map(|(n, (s, _))| (n, s)).collect();
    let want = format!("{root_lower}{rel}");
    ctx.modify(|v| {
        let started = Instant::now();
        if !still_at(v.index(), slot, &want) {
            return None;
        }
        let mut walk = |p: &Path| {
            let key = p
                .file_name()
                .map(|n| n.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            walked.remove(&key).unwrap_or_default()
        };
        if refresh_dir_with(v.index_mut(), slot, children, next_frn, listing, &mut walk).changed() {
            v.dirty.store(true, Ordering::Relaxed);
        }
        Some(started.elapsed())
    })
}
#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;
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
            index_file: None,
            borrowed: false,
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
        /// What each (parent folder id, name) on disk is: a file id, or an
        /// error. Names not listed are not found.
        disk: Mutex<HashMap<(u64, String), Result<u64, io::ErrorKind>>>,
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

        fn link_id(&self, parent_frn: u64, name: &str) -> io::Result<u64> {
            match self
                .disk
                .lock()
                .unwrap()
                .get(&(parent_frn, name.to_string()))
            {
                Some(Ok(id)) => Ok(*id),
                Some(Err(kind)) => Err((*kind).into()),
                None => Err(io::ErrorKind::NotFound.into()),
            }
        }
    }

    fn never_rescan() -> Work {
        Arc::new(|_: &AtomicBool| panic!("unexpected rescan"))
    }

    fn ctx_for(svc: &Arc<Service>, root: &str, stop: &Arc<AtomicBool>) -> VolCtx {
        VolCtx {
            svc: Arc::clone(svc),
            id: read(&svc.volumes()[0]).id,
            root: root.into(),
            stop: Arc::clone(stop),
            saver: Arc::new(Saver::new(svc.data_dir())),
            jobs: Jobs::default(),
        }
    }

    struct Running {
        svc: Arc<Service>,
        stop: Arc<AtomicBool>,
        handle: JoinHandle<End>,
        _data: Temp,
    }

    /// Runs the fast loop on one volume on its own thread.
    fn run_fast_on(vol: LoadedVolume, src: Arc<FakeJournal>, rescan: Work) -> Running {
        let data = Temp::new("data");
        let svc = Service::new(vec![vol], data.0.clone());
        let stop = Arc::new(AtomicBool::new(false));
        let ctx = ctx_for(&svc, r"Z:\", &stop);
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
        v.index()
            .iter_live()
            .any(|s| v.index().is_searchable(s) && v.index().name(s) == name)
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
            assert_eq!(v.index().usn, Some(usn(1, 200)));
            assert!(v.dirty.load(Ordering::Relaxed));
            let s = v.index().find(50)[0];
            assert_eq!(v.index().entry(s).size, 42, "size from stat");
        }
        assert_eq!(*src.froms.lock().unwrap(), [usn(1, 100), usn(1, 200)]);
        let (end, took) = stop(r, &src);
        assert_eq!(end, End::Stopped);
        assert!(took < Duration::from_secs(1), "{took:?}");
    }

    /// A record of a link of file `frn` in the root added or removed.
    fn link_change(frn: u64, name: &str, at: i64) -> UsnRecord {
        UsnRecord {
            reason: HARD_LINK_CHANGE | CLOSE,
            ..create(frn, name, at)
        }
    }

    #[test]
    fn hard_link_removal_is_checked_on_disk() {
        // File 70 has three links in the root; file 71 one.
        let mut vol = fast_volume(&[], usn(1, 100));
        for (frn, name) in [
            (70, "a.txt"),
            (70, "b.txt"),
            (70, "c.txt"),
            (71, "satu.txt"),
        ] {
            vol.index.insert(raw(frn, ROOT_FRN, name, false));
        }
        let src = FakeJournal::new(vec![Ok((
            usn(1, 200),
            vec![
                // b.txt was removed; a.txt still is file 70; c.txt cannot be
                // checked; d.txt is a new link; satu.txt is the only link.
                link_change(70, "b.txt", 110),
                link_change(70, "a.txt", 120),
                link_change(70, "c.txt", 130),
                link_change(70, "d.txt", 140),
                link_change(71, "satu.txt", 150),
            ],
        ))]);
        src.disk.lock().unwrap().extend([
            ((ROOT_FRN, "a.txt".to_string()), Ok(70)),
            (
                (ROOT_FRN, "c.txt".to_string()),
                Err(io::ErrorKind::PermissionDenied),
            ),
            ((ROOT_FRN, "d.txt".to_string()), Ok(70)),
        ]);
        let r = run_fast_on(vol, Arc::clone(&src), never_rescan());
        assert!(wait_until(
            || read(&r.svc.volumes()[0]).index().usn == Some(usn(1, 200))
        ));
        assert!(!has_name(&r.svc, "b.txt"), "removed link still indexed");
        for kept in ["a.txt", "c.txt", "d.txt", "satu.txt"] {
            assert!(has_name(&r.svc, kept), "{kept}");
        }
        stop(r, &src);
    }

    #[test]
    fn a_link_name_reused_by_another_file_is_removed() {
        let mut vol = fast_volume(&[], usn(1, 100));
        for name in ["a.txt", "b.txt"] {
            vol.index.insert(raw(70, ROOT_FRN, name, false));
        }
        let src = FakeJournal::new(vec![Ok((usn(1, 200), vec![link_change(70, "b.txt", 110)]))]);
        // b.txt now names file 99, created after the link was removed.
        src.disk
            .lock()
            .unwrap()
            .insert((ROOT_FRN, "b.txt".to_string()), Ok(99));
        let r = run_fast_on(vol, Arc::clone(&src), never_rescan());
        assert!(wait_until(
            || read(&r.svc.volumes()[0]).index().usn == Some(usn(1, 200))
        ));
        let set = r.svc.volumes();
        let v = read(&set[0]);
        let links: Vec<&str> = v
            .index()
            .find(70)
            .iter()
            .map(|&s| v.index().name(s))
            .collect();
        assert_eq!(links, ["a.txt"]);
        drop(v);
        drop(set);
        stop(r, &src);
    }

    #[test]
    fn a_link_under_a_renamed_folder_is_kept() {
        // Folder 60 was "lama" when indexed; NTFS has since renamed it
        // "baru", and that rename is not applied yet. File 70 has a link in
        // it and one in the root.
        let mut vol = fast_volume(&[], usn(1, 100));
        vol.index.insert(raw(60, ROOT_FRN, "lama", true));
        vol.index.insert(raw(70, 60, "a.txt", false));
        vol.index.insert(raw(70, ROOT_FRN, "b.txt", false));
        let record = UsnRecord {
            parent_frn: 60,
            ..link_change(70, "a.txt", 110)
        };
        let src = FakeJournal::new(vec![Ok((usn(1, 200), vec![record]))]);
        // The disk knows the link only under the folder's new name, which
        // a lookup by path from the index (Z:\lama\a.txt) would miss.
        src.disk
            .lock()
            .unwrap()
            .insert((60, "a.txt".to_string()), Ok(70));
        let r = run_fast_on(vol, Arc::clone(&src), never_rescan());
        assert!(wait_until(
            || read(&r.svc.volumes()[0]).index().usn == Some(usn(1, 200))
        ));
        let set = r.svc.volumes();
        let v = read(&set[0]);
        assert_eq!(
            v.index().find(70).len(),
            2,
            "a link that still exists was removed"
        );
        drop(v);
        drop(set);
        stop(r, &src);
    }

    #[test]
    fn a_link_whose_folder_is_gone_is_removed() {
        let mut vol = fast_volume(&[], usn(1, 100));
        vol.index.insert(raw(60, ROOT_FRN, "lama", true));
        vol.index.insert(raw(70, 60, "a.txt", false));
        vol.index.insert(raw(70, ROOT_FRN, "b.txt", false));
        let record = UsnRecord {
            parent_frn: 60,
            ..link_change(70, "a.txt", 110)
        };
        let src = FakeJournal::new(vec![Ok((usn(1, 200), vec![record]))]);
        let r = run_fast_on(vol, Arc::clone(&src), never_rescan());
        assert!(wait_until(
            || read(&r.svc.volumes()[0]).index().usn == Some(usn(1, 200))
        ));
        let set = r.svc.volumes();
        let v = read(&set[0]);
        let links: Vec<&str> = v
            .index()
            .find(70)
            .iter()
            .map(|&s| v.index().name(s))
            .collect();
        assert_eq!(links, ["b.txt"]);
        drop(v);
        drop(set);
        stop(r, &src);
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
        let stop_flag = Arc::new(AtomicBool::new(false));
        let ctx = ctx_for(&svc, r"Z:\", &stop_flag);
        let journal: Arc<dyn Journal> = Arc::clone(&src) as Arc<dyn Journal>;
        let handle = thread::spawn(move || run_fast(&ctx, journal, never_rescan()));
        assert!(wait_until(
            || read(&svc.volumes()[0]).index().usn == Some(usn(1, 9_999))
        ));
        let after = read(&svc.volumes()[0]).generation;
        assert_eq!(read(&svc.volumes()[0]).index().live_len(), n + 1);
        // One write per piece, each with a new generation.
        assert!(after - before >= 3, "{before} -> {after}");
        stop_flag.store(true, Ordering::Relaxed);
        src.cancel();
        assert_eq!(handle.join().unwrap(), End::Stopped);
    }

    #[test]
    fn journal_reset_rescans_and_swaps() {
        let src = FakeJournal::new(vec![Err(UsnError::Reset)]);
        let rescan: Work = Arc::new(|_: &AtomicBool| Ok(fast_volume(&["imbas.txt"], usn(2, 5))));
        let r = run_fast_on(
            fast_volume(&["lama.txt"], usn(1, 100)),
            Arc::clone(&src),
            rescan,
        );
        assert!(wait_until(|| has_name(&r.svc, "imbas.txt")));
        assert!(!has_name(&r.svc, "lama.txt"));
        // Swapped in, then saved by the live saver.
        assert!(wait_until(|| !read(&r.svc.volumes()[0])
            .dirty
            .load(Ordering::Relaxed)));
        let path = paths::index_path_in(r.svc.data_dir(), 0xFA57);
        assert!(wait_until(|| path.exists()));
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
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&started);
        let seen = Arc::clone(&cancelled);
        let rescan: Work = Arc::new(move |cancel: &AtomicBool| {
            flag.store(true, Ordering::Relaxed);
            let end = Instant::now() + Duration::from_secs(3);
            while Instant::now() < end && !cancel.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(5));
            }
            seen.store(cancel.load(Ordering::Relaxed), Ordering::Relaxed);
            Err(LoadError::Cancelled)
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
        // The rescan is told to give up.
        assert!(wait_until(|| cancelled.load(Ordering::Relaxed)));
    }

    #[test]
    fn no_journal_after_a_rescan_gives_up() {
        let src = FakeJournal::new(vec![Err(UsnError::NotActive)]);
        let rescan: Work = Arc::new(|_: &AtomicBool| {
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
            saver: Arc::new(Saver::new(&data.0)),
            jobs: Jobs::default(),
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
        let root_str = read(&svc.volumes()[0]).index().info().root.clone();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let ctx = ctx_for(&svc, &root_str, &stop_flag);
        let walk = rescan_work(&svc, &root_str);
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
        let root_str = read(&svc.volumes()[0]).index().info().root.clone();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let ctx = ctx_for(&svc, &root_str, &stop_flag);
        let walk = rescan_work(&svc, &root_str);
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
        let tree = Tree::build(&ix).unwrap();
        assert_eq!(tree.max_frn, 4);
        let (slot, rel, exact) = tree.resolve(r"satu\DUA");
        assert_eq!(
            (ix.full_path(slot).as_str(), rel.as_str(), exact),
            (r"C:\akar\Satu\Dua", r"satu\dua", true)
        );
        let (slot, rel, exact) = tree.resolve(r"satu\tiada\lagi");
        assert_eq!(
            (ix.full_path(slot).as_str(), exact),
            (r"C:\akar\Satu", false)
        );
        assert_eq!(rel, "satu");
        let (_, rel, exact) = tree.resolve("");
        assert_eq!((rel.as_str(), exact), ("", true));
        let (slot, _, exact) = tree.resolve(r"tiada");
        assert_eq!((ix.full_path(slot).as_str(), exact), (r"C:\akar\", false));
    }

    // ---------------------------------------------------------------- saving

    fn one_volume(tag: &str) -> (Arc<Service>, Temp) {
        let data = Temp::new(tag);
        let svc = Service::new(vec![fast_volume(&["a.txt"], usn(1, 1))], data.0.clone());
        (svc, data)
    }

    #[test]
    fn save_copies_under_the_lock_and_writes_after_it() {
        let (svc, data) = one_volume("save-unlocked");
        let saver = Saver::new(&data.0);
        let set = svc.volumes();
        let vol = &set[0];
        read(vol).dirty.store(true, Ordering::Relaxed);
        let free_while_writing = AtomicBool::new(false);
        let written = saver.save_with(vol, &|ix, path| {
            // The volume can be written to while the file is written.
            free_while_writing.store(vol.try_write().is_ok(), Ordering::Relaxed);
            persist::save_owned(ix, path)
        });
        assert!(written);
        assert!(free_while_writing.load(Ordering::Relaxed));
        assert!(!read(vol).dirty.load(Ordering::Relaxed));
        assert!(paths::index_path_in(&data.0, 0xFA57).exists());
        // Clean: nothing to write.
        assert!(!saver.save_with(vol, &|_, _| panic!("clean volume written")));
    }

    #[test]
    fn a_borrowed_index_is_never_saved_until_a_walk_replaces_it() {
        let data = Temp::new("save-borrowed");
        let mut borrowed = fast_volume(&["a.txt"], usn(1, 1));
        borrowed.borrowed = true;
        let svc = Service::new(vec![borrowed], data.0.clone());
        let saver = Saver::new(&data.0);
        let vol = Arc::clone(&svc.volumes()[0]);
        read(&vol).dirty.store(true, Ordering::Relaxed);
        assert!(!saver.save_with(&vol, &|_, _| panic!("a borrowed index was written")));
        assert!(!paths::index_path_in(&data.0, 0xFA57).exists());

        // A walk replaces it: from then on it is this folder's own.
        let id = read(&vol).id;
        assert!(svc.swap_index(id, fast_volume(&["a.txt", "b.txt"], usn(1, 2))));
        saver.save_dirty(&svc);
        assert!(paths::index_path_in(&data.0, 0xFA57).exists());
    }

    #[test]
    fn failed_write_marks_the_volume_dirty_again() {
        let (svc, data) = one_volume("save-fail");
        let saver = Saver::new(&data.0);
        let set = svc.volumes();
        read(&set[0]).dirty.store(true, Ordering::Relaxed);
        let written = saver.save_with(&set[0], &|_, _| Err(io::Error::other("disk full")));
        assert!(!written);
        assert!(read(&set[0]).dirty.load(Ordering::Relaxed));
        assert_eq!(
            read(&set[0]).warnings,
            [LoadWarning::SaveFailed {
                detail: "disk full".into()
            }]
        );
    }

    #[test]
    fn a_later_save_clears_the_save_warning() {
        let (svc, data) = one_volume("save-clears");
        let saver = Saver::new(&data.0);
        let set = svc.volumes();
        let vol = &set[0];
        set_save_failed(vol, Some("disk full".into()));
        read(vol).dirty.store(true, Ordering::Relaxed);
        assert!(saver.save_with(vol, &|ix, path| persist::save_owned(ix, path)));
        assert!(read(vol).warnings.is_empty(), "{:?}", read(vol).warnings);
        let cari_ipc::proto::Response::Status { volumes } = svc.status() else {
            panic!()
        };
        assert!(volumes[0].warnings.is_empty());
    }

    // ------------------------------------------------------------ slow mode

    /// A service over the folder `root` walked as one volume.
    fn walked(root: &Temp, data: &Temp) -> Arc<Service> {
        let (vols, errors) =
            crate::load::load_roots_in(&data.0, std::slice::from_ref(&root.0), false);
        assert!(errors.is_empty(), "{errors:?}");
        Service::new(vols, data.0.clone())
    }

    #[test]
    fn events_inside_the_data_folder_are_ignored() {
        let root = Temp::new("ignore");
        let data_dir = root.0.join("data");
        std::fs::create_dir(&data_dir).unwrap();
        let data = Temp(data_dir);
        let svc = walked(&root, &data);
        std::fs::write(data.0.join("index-x.tmp"), "x").unwrap();
        std::fs::write(root.0.join("biasa.txt"), "x").unwrap();
        let root_str = read(&svc.volumes()[0]).index().info().root.clone();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let ctx = ctx_for(&svc, &root_str, &stop_flag);
        let watcher = Box::new(FakeWatcher(VecDeque::from([
            Watch::Changed(vec![r"data\index-x.tmp".into()]),
            Watch::Changed(vec!["biasa.txt".into()]),
        ])));
        let handle = thread::spawn(move || {
            run_slow(
                &ctx,
                watcher,
                Duration::from_millis(20),
                never_rescan(),
                false,
            )
        });
        assert!(wait_until(|| has_name(&svc, "biasa.txt")));
        thread::sleep(Duration::from_millis(100));
        assert!(!has_name(&svc, "index-x.tmp"));
        stop_flag.store(true, Ordering::Relaxed);
        assert_eq!(handle.join().unwrap(), End::Stopped);
        drop(data);
    }

    #[test]
    fn more_folders_than_one_round_are_all_refreshed() {
        let root = Temp::new("rounds");
        let data = Temp::new("rounds-data");
        let n = MAX_DIRS + 44;
        for i in 0..n {
            std::fs::create_dir(root.0.join(format!("d{i}"))).unwrap();
        }
        let svc = walked(&root, &data);
        let rels: BTreeSet<String> = (0..n)
            .map(|i| {
                std::fs::write(root.0.join(format!(r"d{i}\f{i}.txt")), "x").unwrap();
                format!("d{i}")
            })
            .collect();
        let root_str = read(&svc.volumes()[0]).index().info().root.clone();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let ctx = ctx_for(&svc, &root_str, &stop_flag);
        let mut next = None;
        assert!(refresh_all(&ctx, rels, &mut next));
        for i in [0, MAX_DIRS - 1, MAX_DIRS, n - 1] {
            assert!(has_name(&svc, &format!("f{i}.txt")), "f{i}.txt");
        }
        assert!(read(&svc.volumes()[0]).dirty.load(Ordering::Relaxed));
    }

    #[test]
    fn a_folder_turned_from_a_file_is_walked_outside_the_lock() {
        let root = Temp::new("kind");
        let data = Temp::new("kind-data");
        std::fs::write(root.0.join("jadi"), "x").unwrap();
        let svc = walked(&root, &data);
        std::fs::remove_file(root.0.join("jadi")).unwrap();
        std::fs::create_dir(root.0.join("jadi")).unwrap();
        std::fs::write(root.0.join(r"jadi\dalam.txt"), "x").unwrap();
        let root_str = read(&svc.volumes()[0]).index().info().root.clone();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let ctx = ctx_for(&svc, &root_str, &stop_flag);
        let mut next = None;
        assert!(refresh_all(
            &ctx,
            BTreeSet::from([String::new()]),
            &mut next
        ));
        assert!(has_name(&svc, "dalam.txt"));
    }

    #[test]
    fn long_names_need_no_expanding() {
        let root = Temp::new("long");
        std::fs::create_dir(root.0.join("Folder Panjang")).unwrap();
        let root_str = format!("{}\\", root.0.display());
        assert_eq!(long_rel(&root_str, "folder panjang"), None);
        assert_eq!(long_rel(&root_str, "tiada"), None);
    }

    #[test]
    fn data_folder_inside_the_root_is_found() {
        assert_eq!(
            inside_root(r"C:\akar\", Path::new(r"C:\Akar\Data\Cari")).as_deref(),
            Some(r"data\cari")
        );
        assert_eq!(inside_root(r"C:\akar\", Path::new(r"D:\data")), None);
        assert!(is_under(r"Data\Cari\x.tmp", r"data\cari"));
        assert!(is_under(r"data\cari", r"data\cari"));
        assert!(!is_under(r"data\caribou.txt", r"data\cari"));
    }

    // ---------------------------------------------------------- the manager

    #[test]
    fn give_up_marks_the_volume_stale_and_rests_for_good() {
        let (svc, _data) = one_volume("giveup");
        let (mut m, _) = manager_for(&svc);
        let id = read(&svc.volumes()[0]).id;
        m.rest_after(id, End::GiveUp);
        assert!(read(&svc.volumes()[0]).stale);
        assert_eq!(m.resting.get(&id), Some(&None));
        m.rest_after(id, End::Retry);
        assert!(matches!(m.resting.get(&id), Some(Some(_))));
    }

    fn manager_for(svc: &Arc<Service>) -> (Manager, Arc<Shared>) {
        let shared = Arc::new(Shared {
            saver: Arc::new(Saver::new(svc.data_dir())),
            svc: Arc::clone(svc),
            cfg: LiveConfig::default(),
            stop: AtomicBool::new(false),
            deadline: Mutex::new(None),
            manager: Mutex::new(None),
        });
        (Manager::new(Arc::clone(&shared)), shared)
    }

    #[test]
    fn stop_waits_for_stuck_threads_no_longer_than_its_deadline() {
        let (svc, _data) = one_volume("stuck");
        let (mut m, shared) = manager_for(&svc);
        for id in 100..103 {
            let handle = thread::spawn(|| {
                thread::sleep(Duration::from_secs(5));
                End::Stopped
            });
            m.threads.insert(
                id,
                VolThread {
                    stop: Arc::new(AtomicBool::new(false)),
                    handle,
                    journal: None,
                    registration: None,
                    jobs: Jobs::default(),
                },
            );
        }
        *lock(&shared.deadline) = Some(Instant::now() + Duration::from_millis(300));
        let started = Instant::now();
        drop(m);
        let took = started.elapsed();
        assert!(took < Duration::from_secs(1), "{took:?}");
    }

    #[test]
    fn a_load_finished_after_its_root_left_is_not_added() {
        let (svc, _data) = one_volume("late");
        let (mut m, _) = manager_for(&svc);
        let (tx, rx) = mpsc::channel();
        tx.send(Ok(fast_volume(&["lewat.txt"], usn(1, 1)))).unwrap();
        let watch = JobWatch::default();
        let cancel = Arc::clone(&watch.cancel);
        m.loading.insert(r"y:\".into(), Job { rx, watch });
        m.listed = Some(HashSet::from([r"z:\".to_string()]));
        m.collect_loads();
        assert_eq!(svc.volumes().len(), 1);
        assert!(m.loading.is_empty());
        assert!(cancel.load(Ordering::Relaxed), "a dropped job is cancelled");
    }

    /// Work that runs until cancelled, then takes `linger` to end.
    fn until_cancelled(linger: Duration) -> Work {
        Arc::new(move |cancel: &AtomicBool| {
            while !cancel.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(5));
            }
            thread::sleep(linger);
            Err(LoadError::Cancelled)
        })
    }

    fn query_remove(id: u64) -> (DevEvent, Receiver<()>) {
        let (ack, ack_rx) = mpsc::channel();
        let e = DevEvent {
            id,
            event: DeviceEvent::QueryRemove,
            ack: Some(ack),
            sent: Instant::now(),
        };
        (e, ack_rx)
    }

    #[test]
    fn query_remove_is_answered_between_saves() {
        let data = Temp::new("busy-save");
        let vols = (0..3).map(|_| fast_volume(&["a.txt"], usn(1, 1))).collect();
        let svc = Service::new(vols, data.0.clone());
        for v in svc.volumes().iter() {
            read(v).dirty.store(true, Ordering::Relaxed);
        }
        let id = read(&svc.volumes()[2]).id;
        let (mut m, _) = manager_for(&svc);
        let tx = m.events_tx.clone();
        let (event, ack_rx) = query_remove(id);
        let event = Mutex::new(Some(event));
        let writes = AtomicUsize::new(0);
        let acked_before_second = AtomicBool::new(false);
        m.save_all(&|_, _| {
            match writes.fetch_add(1, Ordering::Relaxed) {
                0 => {
                    if let Some(e) = lock(&event).take() {
                        tx.send(e).unwrap();
                    }
                }
                1 => acked_before_second.store(ack_rx.try_recv().is_ok(), Ordering::Relaxed),
                _ => {}
            }
            Ok(())
        });
        assert_eq!(writes.load(Ordering::Relaxed), 3);
        assert!(acked_before_second.load(Ordering::Relaxed));
        assert!(m.held.contains_key(&id));
    }

    #[test]
    fn query_remove_cancels_the_volume_jobs_and_waits_for_them() {
        let (svc, _data) = one_volume("eject-jobs");
        let id = read(&svc.volumes()[0]).id;
        let (mut m, _) = manager_for(&svc);
        let linger = Duration::from_millis(150);
        // A walk started by the volume's thread, still held by it.
        let walk = Job::start("test-walk", &until_cancelled(linger));
        let jobs = Jobs::default();
        lock(&jobs).push(walk.watch.clone());
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(5));
            }
            End::Stopped
        });
        m.threads.insert(
            id,
            VolThread {
                stop,
                handle,
                journal: None,
                registration: None,
                jobs,
            },
        );
        // A load of the same root.
        let load = Job::start("test-load", &until_cancelled(linger));
        let load_watch = load.watch.clone();
        m.loading.insert(root_key(r"Z:\"), load);

        let (event, ack_rx) = query_remove(id);
        let started = Instant::now();
        m.device_event(event);
        let took = started.elapsed();
        assert!(ack_rx.try_recv().is_ok());
        assert!(took >= linger && took < ACK_WAIT, "{took:?}");
        assert!(walk.watch.finished() && load_watch.finished());
        assert!(m.loading.is_empty());
        assert!(!m.threads.contains_key(&id));
    }

    #[test]
    fn query_remove_answers_in_time_when_a_job_cannot_be_interrupted() {
        let (svc, _data) = one_volume("eject-stuck");
        let id = read(&svc.volumes()[0]).id;
        let (mut m, _) = manager_for(&svc);
        // Like an $MFT scan: ignores its cancel flag.
        let stuck: Work = Arc::new(|_: &AtomicBool| {
            thread::sleep(Duration::from_secs(8));
            Err(LoadError::Cancelled)
        });
        m.loading
            .insert(root_key(r"Z:\"), Job::start("test-mft", &stuck));
        let (event, ack_rx) = query_remove(id);
        let started = Instant::now();
        m.device_event(event);
        let took = started.elapsed();
        assert!(ack_rx.try_recv().is_ok());
        assert!(took < ACK_WAIT - ACK_MARGIN / 2, "{took:?}");
    }

    #[test]
    fn slow_thread_registers_its_walk_job() {
        let root = Temp::new("track-walk");
        let data = Temp::new("track-walk-data");
        let svc = walked(&root, &data);
        let root_str = read(&svc.volumes()[0]).index().info().root.clone();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let ctx = ctx_for(&svc, &root_str, &stop_flag);
        let jobs = Arc::clone(&ctx.jobs);
        let watcher = Box::new(FakeWatcher(VecDeque::new()));
        let walk = until_cancelled(Duration::ZERO);
        let handle =
            thread::spawn(move || run_slow(&ctx, watcher, Duration::from_millis(20), walk, true));
        assert!(wait_until(|| lock(&jobs).len() == 1));
        let watch = lock(&jobs)[0].clone();
        assert!(!watch.finished());
        stop_flag.store(true, Ordering::Relaxed);
        assert_eq!(handle.join().unwrap(), End::Stopped);
        assert!(wait_until(|| watch.finished()));
    }

    /// Callbacks given to the fake registration, in order.
    type Registered = Arc<Mutex<Vec<Arc<DeviceCallback>>>>;

    fn fake_register(store: &Registered) -> RegisterFn {
        let store = Arc::clone(store);
        Arc::new(move |_handle, cb| {
            store.lock().unwrap().push(Arc::new(cb));
            Some(Box::new(()) as Box<dyn Send>)
        })
    }

    fn is_live(svc: &Service) -> bool {
        svc.volumes().first().is_some_and(|v| read(v).live)
    }

    #[test]
    fn query_remove_closes_cancel_reopens_complete_removes() {
        let root = Temp::new("eject");
        let data = Temp::new("eject-data");
        let svc = walked(&root, &data);
        let root_str = read(&svc.volumes()[0]).index().info().root.clone();
        let registered: Registered = Arc::default();
        let listed = root_str.clone();
        let cfg = LiveConfig {
            poll_volumes: Duration::from_millis(50),
            debounce: Duration::from_millis(20),
            volumes_fn: Some(Arc::new(move || vec![listed.clone()])),
            register: Some(fake_register(&registered)),
            ..LiveConfig::default()
        };
        let live = Live::start(Arc::clone(&svc), cfg);
        assert!(is_live(&svc));
        let first = Arc::clone(&registered.lock().unwrap()[0]);

        // Windows asks: answered only once the thread and its handles are
        // gone; the volume stays searchable meanwhile.
        let started = Instant::now();
        first(DeviceEvent::QueryRemove);
        assert!(started.elapsed() < ACK_WAIT, "{:?}", started.elapsed());
        assert!(!is_live(&svc));
        assert_eq!(svc.volumes().len(), 1);
        // Not restarted while the removal is pending, polls included.
        thread::sleep(Duration::from_millis(300));
        assert!(!is_live(&svc));
        assert_eq!(registered.lock().unwrap().len(), 1);

        // Cancelled: watched again, with a new registration.
        first(DeviceEvent::RemoveCancelled);
        assert!(wait_until(|| is_live(&svc)));
        assert!(wait_until(|| registered.lock().unwrap().len() == 2));
        std::fs::write(root.0.join("selepas.txt"), "x").unwrap();
        assert!(wait_until(|| has_name(&svc, "selepas.txt")));

        // Removed: the volume leaves the service.
        let second = Arc::clone(&registered.lock().unwrap()[1]);
        second(DeviceEvent::QueryRemove);
        second(DeviceEvent::RemoveComplete);
        assert!(wait_until(|| svc.volumes().is_empty()));
        live.stop();
    }

    // ---------------------------------------------------------- timing tests

    /// An index of about `n` entries under `root` (root frn
    /// [`ROOT_FRN`]): `extra_dirs` in the root, then folders of 999 files.
    fn big_index(root: &str, n: usize, extra_dirs: &[&str]) -> VolumeIndex {
        let info = VolumeInfo {
            serial: 0xB16,
            root: root.into(),
            fs: FsKind::Other("folder".into()),
            root_frn: ROOT_FRN,
        };
        let mut raws = Vec::with_capacity(n + extra_dirs.len() + 1);
        raws.push(raw(ROOT_FRN, ROOT_FRN, ".", true));
        let mut frn = 10u64;
        for d in extra_dirs {
            raws.push(raw(frn, ROOT_FRN, d, true));
            frn += 1;
        }
        while raws.len() < n {
            let dir = frn;
            raws.push(raw(dir, ROOT_FRN, &format!("pukal{dir}"), true));
            frn += 1;
            for i in 0..999 {
                raws.push(raw(frn, dir, &format!("fail{i}.dat"), false));
                frn += 1;
            }
        }
        VolumeIndex::build(info, raws)
    }

    #[test]
    #[ignore = "timing; run with --release --ignored --nocapture"]
    fn perf_refresh_50_dirs_on_a_2m_index() {
        let root = Temp::new("perf-refresh");
        let data = Temp::new("perf-refresh-data");
        let names: Vec<String> = (0..50).map(|i| format!("ubah{i}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        for n in &names {
            std::fs::create_dir(root.0.join(n)).unwrap();
            for j in 0..20 {
                std::fs::write(root.0.join(n).join(format!("baru{j}.txt")), "x").unwrap();
            }
        }
        let root_str = format!("{}\\", root.0.display());
        let index = big_index(&root_str, 2_000_000, &refs);
        let svc = Service::new(
            vec![LoadedVolume {
                index,
                mode: Mode::Slow,
                stale: false,
                save_error: None,
                warnings: Vec::new(),
                index_file: None,
                borrowed: false,
            }],
            data.0.clone(),
        );
        let stop_flag = Arc::new(AtomicBool::new(false));
        let ctx = ctx_for(&svc, &root_str, &stop_flag);
        let mut next = None;
        let started = Instant::now();
        let held = refresh_round(&ctx, &names, &mut next).unwrap();
        let total = started.elapsed();
        let max = held.iter().max().copied().unwrap_or_default();
        let sum: Duration = held.iter().sum();
        println!(
            "refresh of {} dirs on {} entries: {total:?} in all; write lock per dir: \
             max {max:?}, mean {:?}",
            held.len(),
            read(&svc.volumes()[0]).index().live_len(),
            sum / held.len().max(1) as u32,
        );
        assert_eq!(held.len(), 50);
        assert!(has_name(&svc, "baru19.txt"));
        assert!(max < Duration::from_millis(20), "write lock held {max:?}");
    }

    #[test]
    #[ignore = "timing; run with --release --ignored --nocapture"]
    fn timing_apply_4096_records_through_modify() {
        let mut vol = fast_volume(&[], usn(1, 0));
        vol.index = big_index(r"Z:\", 2_000_000, &[]);
        vol.index.usn = Some(usn(1, 0));
        let records: Vec<UsnRecord> = (0..BATCH)
            .map(|i| create(10_000_000 + i as u64, &format!("t{i}.txt"), i as i64))
            .collect();
        let src = FakeJournal::new(vec![Ok((usn(1, 99_999), records))]);
        let data = Temp::new("apply-timing");
        let svc = Service::new(vec![vol], data.0.clone());
        let stop_flag = Arc::new(AtomicBool::new(false));
        let ctx = ctx_for(&svc, r"Z:\", &stop_flag);
        let records = match src.script.lock().unwrap().pop_front() {
            Some(Ok((_, r))) => r,
            _ => unreachable!(),
        };
        let mut pending = PendingRenames::default();
        let started = Instant::now();
        assert!(apply_batch(
            &ctx,
            src.as_ref(),
            &records,
            &usn(1, 99_999),
            &mut pending
        ));
        let took = started.elapsed();
        println!(
            "{} records applied through modify on {} entries: {took:?}",
            records.len(),
            read(&svc.volumes()[0]).index().live_len()
        );
        assert!(has_name(&svc, "t4095.txt"));
    }
}
