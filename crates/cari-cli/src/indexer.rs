//! `cari --indexer`: the long-lived indexer (spec §7.1). It owns the pipe
//! `\\.\pipe\cari-<user SID>`, keeps every volume loaded and live, and
//! answers the UI and the command line.
//!
//! **Files.** The indexer's own files live in `<data>\indexer`: its log
//! (`cari.log`, rotated) always, and its index files when elevated. The
//! elevated indexer creates that folder protected (only SYSTEM and
//! Administrators may change it, the user may read; see
//! [`cari_win::secure_dir`]) and holds it open for its whole run, so a
//! junction or link the user plants cannot steer its writes. Not elevated,
//! the index files stay in the data folder, shared with the command line.
//! The settings are always read from the data folder.
//!
//! **Start.** The data folder, the log and the settings come first; then
//! the pipe is bound, so a second indexer finds it taken and exits with 0
//! before loading anything. Only then are the volumes loaded (less the
//! excluded ones) and the live threads started. A client that connects
//! while the volumes load waits for its first answer.
//!
//! **Connections.** At most [`MAX_CONNECTIONS`]; one more is closed at
//! once. Each gets a [`ConnId`] and a thread. Its first request must be a
//! `Hello` with this [`PROTO_VERSION`]; anything else is answered with an
//! `Error` and the connection closed. A reader thread decodes requests
//! into a queue of [`QUEUE`]; the connection thread answers them in order,
//! one response per request. A `Search` arriving makes the search before
//! it stop (its answer is then an empty `Error`), so fast typing never
//! queues up work. The client's SID comes from the pipe (the token of the
//! process on the other end), never from a message. A connection idle for
//! [`IDLE`] is closed. When a connection ends (also by a panic), its search
//! is cancelled and its kept results are dropped ([`Service::close`]). A
//! frame that does not decode ends that connection only.
//!
//! **Requests.** `Reindex` reads the settings again and reloads every
//! volume from scratch in the background (answering `Ok` at once); the old
//! indexes are searched until the new ones replace them. The reload saves
//! nothing itself: it marks the new indexes changed, and the live saver,
//! the one writer of index files, saves them. `Shutdown` answers `Ok`,
//! cancels a running reindex, stops the live threads (which saves every
//! changed index) and exits with 0, or with [`EXIT_FATAL`] when an index
//! could not be saved. Logoff, shutdown, console close and Ctrl+C do the
//! same.
//!
//! **Exclusions** (settings): excluded volumes are not loaded, excluded
//! folders are left out of walks and of live refreshes, and every client's
//! privacy mask hides them too, which is what keeps them out of results on
//! volumes read from the `$MFT`. "Papar semua fail" turns the mask off and
//! shows them there.
//!
//! [`PIPE_ENV`], `CARI_ROOTS` and `CARI_DATA_DIR` are test hooks. An
//! elevated indexer in a release build ignores them (and logs a warning),
//! so nobody can point a privileged process at other files or a pipe of
//! their choosing.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use cari_engine::live::{Live, LiveConfig};
use cari_engine::load::{self, LoadError, LoadedVolume, ROOTS_ENV};
use cari_engine::log::{LOG_FILE, Level, init_log, log};
use cari_engine::paths::{self, DATA_DIR_ENV, INDEXER_DIR};
use cari_engine::privacy::PrivacyMasks;
use cari_engine::service::{ConnId, Service};
use cari_ipc::pipe::{PIPE_ENV, PipeConn, PipeServer, PipeWaker, indexer_pipe_name};
use cari_ipc::proto::{
    MAX_REQUEST, MAX_RESPONSE, PROTO_VERSION, Request, Response, read_frame, write_frame,
};
use cari_win::secure_dir::{ProtectedDir, on_console_event, open_protected_dir};

/// Exit code of a normal stop, or of an indexer that found another one
/// already running.
pub const EXIT_OK: i32 = 0;
/// Exit code of a setup error, or of a stop that could not save (logged).
pub const EXIT_FATAL: i32 = 2;

/// Most connections served at once.
pub const MAX_CONNECTIONS: usize = 32;
/// Requests read ahead per connection.
pub const QUEUE: usize = 8;
/// A connection with no request for this long is closed.
pub const IDLE: Duration = Duration::from_secs(10 * 60);
/// Debug builds only: replaces [`IDLE`], in milliseconds, for tests.
pub const IDLE_ENV: &str = "CARI_TEST_IDLE_MS";

/// Pause after an `accept` error, so a lasting one does not spin.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);
/// How long a logoff, shutdown or console close waits for the save.
const CONSOLE_WAIT: Duration = Duration::from_secs(4);

/// Whether the test hooks (pipe name, data folder, roots) may be used: not
/// by an elevated release build.
fn test_hooks_allowed(elevated: bool, debug_build: bool) -> bool {
    !elevated || debug_build
}

/// Runs the indexer until a client asks it to stop. Returns the exit code.
pub fn run_indexer() -> i32 {
    let elevated = cari_win::is_elevated();
    let mut ignored = Vec::new();
    if !test_hooks_allowed(elevated, cfg!(debug_assertions)) {
        for name in [PIPE_ENV, DATA_DIR_ENV, ROOTS_ENV] {
            if std::env::var_os(name).is_some() {
                // SAFETY: nothing else runs yet: this is the first thing the
                // indexer does, before any thread is started.
                unsafe { std::env::remove_var(name) };
                ignored.push(name);
            }
        }
    }
    let dir = match paths::data_dir() {
        Ok(dir) => dir,
        Err(e) => return fatal_unlogged(&format!("data folder: {e}")),
    };
    let sid = match cari_win::current_user_sid() {
        Ok(sid) => sid,
        Err(e) => return fatal_unlogged(&format!("current user unknown: {e}")),
    };
    let own = dir.join(INDEXER_DIR);
    // Held until the end of this function.
    let protected: Option<ProtectedDir> = if elevated {
        match open_protected_dir(&own, &sid) {
            Ok(p) => Some(p),
            // Its own folder cannot be trusted, so the log cannot go there.
            Err(e) => return fatal_unlogged(&format!("{}: {e}", own.display())),
        }
    } else {
        None
    };
    let index_dir = if elevated { own.clone() } else { dir.clone() };
    init_log(&own.join(LOG_FILE), "indexer");
    for name in ignored {
        log(
            Level::Warn,
            &format!("{name} ignored: test hooks are off in an elevated release build"),
        );
    }
    let code = run(&dir, &index_dir, &sid, elevated);
    drop(protected);
    code
}

fn run(dir: &Path, index_dir: &Path, sid: &str, elevated: bool) -> i32 {
    let (_, warning) = load::apply_settings(dir);
    if let Some(w) = warning {
        log(Level::Warn, &w);
    }
    let name = indexer_pipe_name(sid);
    let server = match PipeServer::bind(&name, sid) {
        Ok(server) => server,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            log(Level::Info, &format!("already running on {name}; exiting"));
            return EXIT_OK;
        }
        Err(e) => return fatal(&format!("cannot create the pipe {name}: {e}")),
    };
    log(
        Level::Info,
        &format!(
            "started on {name} ({}), index files in {}{}",
            if elevated { "elevated" } else { "not elevated" },
            index_dir.display(),
            if std::env::var_os(PIPE_ENV).is_some() {
                " [test pipe]"
            } else {
                ""
            }
        ),
    );

    let stop = Arc::new(AtomicBool::new(false));
    let done = Arc::new(Done::default());
    watch_console(&stop, &server.waker(), &done);

    let volumes = load_volumes(index_dir, false, &AtomicBool::new(false), true);
    let svc = Service::with_privacy(volumes, index_dir.to_path_buf(), PrivacyMasks::default());
    let live = Live::start(Arc::clone(&svc), LiveConfig::default());
    let ctx = Arc::new(Ctx {
        svc,
        data_dir: dir.to_path_buf(),
        index_dir: index_dir.to_path_buf(),
        elevated,
        stop,
        waker: server.waker(),
        connections: AtomicUsize::new(0),
        reindex: Mutex::new(None),
        reindex_cancel: Arc::new(AtomicBool::new(false)),
        idle: idle_limit(),
    });
    serve(&server, &ctx);

    // A reindex is cancelled first, so the live saver is the only writer
    // left; it saves every changed index as it stops.
    ctx.reindex_cancel.store(true, Ordering::SeqCst);
    let running = ctx
        .reindex
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    if let Some(h) = running {
        let _ = h.join();
    }
    live.stop();
    drop(server);
    let unsaved = ctx
        .svc
        .volumes()
        .iter()
        .filter(|v| {
            v.read()
                .unwrap_or_else(PoisonError::into_inner)
                .dirty
                .load(Ordering::SeqCst)
        })
        .count();
    let code = if unsaved > 0 {
        log(
            Level::Error,
            &format!("stopped; {unsaved} index(es) could not be saved"),
        );
        EXIT_FATAL
    } else {
        log(Level::Info, "stopped");
        EXIT_OK
    };
    done.set();
    code
}

fn fatal(msg: &str) -> i32 {
    log(Level::Error, msg);
    eprintln!("cari --indexer: {msg}");
    EXIT_FATAL
}

/// A setup error before the log exists (or where it cannot be trusted).
fn fatal_unlogged(msg: &str) -> i32 {
    eprintln!("cari --indexer: {msg}");
    EXIT_FATAL
}

/// [`IDLE`], or in a debug build the value of [`IDLE_ENV`].
fn idle_limit() -> Duration {
    if cfg!(debug_assertions)
        && let Some(ms) = std::env::var(IDLE_ENV)
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
    {
        return Duration::from_millis(ms);
    }
    IDLE
}

/// Set once the indexer has stopped and saved.
#[derive(Default)]
struct Done {
    flag: Mutex<bool>,
    cv: Condvar,
}

impl Done {
    fn set(&self) {
        *self.flag.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.cv.notify_all();
    }

    fn wait(&self, limit: Duration) {
        let flag = self.flag.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = self
            .cv
            .wait_timeout_while(flag, limit, |done| !*done)
            .unwrap_or_else(PoisonError::into_inner);
    }
}

struct Console {
    stop: Arc<AtomicBool>,
    waker: PipeWaker,
    done: Arc<Done>,
}

static CONSOLE: OnceLock<Console> = OnceLock::new();

/// Stops the indexer (saving) on logoff, shutdown, console close and
/// Ctrl+C. Windows ends the process once the handler returns, so it waits
/// for the save, up to [`CONSOLE_WAIT`].
fn watch_console(stop: &Arc<AtomicBool>, waker: &PipeWaker, done: &Arc<Done>) {
    let console = Console {
        stop: Arc::clone(stop),
        waker: waker.clone(),
        done: Arc::clone(done),
    };
    if CONSOLE.set(console).is_err() {
        return;
    }
    fn on_event(kind: u32) {
        if let Some(c) = CONSOLE.get() {
            log(Level::Info, &format!("console event {kind}: stopping"));
            c.stop.store(true, Ordering::SeqCst);
            c.waker.wake();
            c.done.wait(CONSOLE_WAIT);
        }
    }
    if let Err(e) = on_console_event(on_event) {
        log(Level::Warn, &format!("console events not watched: {e}"));
    }
}

/// Loads every volume (`rescan`: from scratch) and logs what went wrong.
fn load_volumes(
    index_dir: &Path,
    rescan: bool,
    cancel: &AtomicBool,
    save: bool,
) -> Vec<LoadedVolume> {
    let (volumes, errors) = load::load_all_at(index_dir, rescan, cancel, save);
    log_load(&volumes, &errors);
    volumes
}

fn log_load(volumes: &[LoadedVolume], errors: &[(String, LoadError)]) {
    for v in volumes {
        let root = &v.index.info().root;
        log(
            Level::Info,
            &format!(
                "{root}: {} entries, {:?}{}",
                v.index.live_len(),
                v.mode,
                if v.stale { ", stale" } else { "" }
            ),
        );
        for w in &v.warnings {
            log(Level::Warn, &format!("{root}: {w}"));
        }
        if let Some(e) = &v.save_error {
            log(Level::Warn, &format!("{root}: index not saved: {e}"));
        }
    }
    for (root, e) in errors {
        log(Level::Error, &format!("{root}: not loaded: {e}"));
    }
}

/// What every connection shares.
struct Ctx {
    svc: Arc<Service>,
    /// Where the settings are.
    data_dir: PathBuf,
    /// Where the index files are.
    index_dir: PathBuf,
    elevated: bool,
    /// A client (or the console) asked the indexer to stop.
    stop: Arc<AtomicBool>,
    waker: PipeWaker,
    /// Connections being served.
    connections: AtomicUsize,
    /// The running (or last) reindex.
    reindex: Mutex<Option<JoinHandle<()>>>,
    /// Set at shutdown: a running reindex gives up.
    reindex_cancel: Arc<AtomicBool>,
    idle: Duration,
}

impl Ctx {
    fn request_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.waker.wake();
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }
}

/// Accepts connections until a client asks the indexer to stop.
fn serve(server: &PipeServer, ctx: &Arc<Ctx>) {
    let mut last = 0u64;
    let mut last_error = String::new();
    let mut warned_full = false;
    while !ctx.stopping() {
        match server.accept() {
            Ok((conn, client_sid)) => {
                if ctx.connections.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                    ctx.connections.fetch_sub(1, Ordering::SeqCst);
                    if !warned_full {
                        log(
                            Level::Warn,
                            &format!("more than {MAX_CONNECTIONS} connections; closing extras"),
                        );
                        warned_full = true;
                    }
                    drop(conn);
                    continue;
                }
                warned_full = false;
                last += 1;
                let id = ConnId(last);
                let worker = Arc::clone(ctx);
                let spawned = thread::Builder::new()
                    .name(format!("cari-conn-{last}"))
                    .spawn(move || connection(&worker, conn, &client_sid, id));
                if let Err(e) = spawned {
                    // The closure (and the connection) was dropped unrun.
                    ctx.connections.fetch_sub(1, Ordering::SeqCst);
                    log(Level::Error, &format!("connection thread: {e}"));
                }
            }
            Err(_) if ctx.stopping() => break,
            Err(e) => {
                // Logged once while it repeats.
                let text = e.to_string();
                if text != last_error {
                    log(Level::Warn, &format!("accept: {text}"));
                    last_error = text;
                }
                thread::sleep(ACCEPT_RETRY);
            }
        }
    }
}

/// The cancel flag of a connection's latest search.
type Current = Arc<Mutex<Arc<AtomicBool>>>;

fn current_flag(c: &Current) -> Arc<AtomicBool> {
    Arc::clone(&c.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Ends a connection on every path, a panic included: its search stops,
/// the pipe is shut (which also frees its reader thread), its kept results
/// are dropped and its place is given back.
struct ConnGuard<'a> {
    ctx: &'a Ctx,
    id: ConnId,
    current: Current,
    closer: Option<PipeConn>,
}

impl Drop for ConnGuard<'_> {
    fn drop(&mut self) {
        current_flag(&self.current).store(true, Ordering::Relaxed);
        if let Some(c) = &self.closer {
            c.shutdown();
        }
        self.ctx.svc.close(self.id);
        self.ctx.connections.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The answer to a first request that is not a matching `Hello`, if any.
fn refuse_first(req: &Request) -> Option<Response> {
    let message = match req {
        Request::Hello { version } if *version == PROTO_VERSION => return None,
        Request::Hello { .. } => {
            "This Cari does not match the running indexer; restart Cari. / \
             Cari ini tidak sepadan dengan pengindeks yang sedang berjalan; mulakan semula Cari."
        }
        _ => "Hello expected first. / Hello dijangka dahulu.",
    };
    Some(Response::Error {
        seq: 0,
        message: message.to_string(),
    })
}

/// Serves one connection until it ends.
fn connection(ctx: &Ctx, mut conn: PipeConn, client_sid: &str, id: ConnId) {
    let current: Current = Arc::new(Mutex::new(Arc::new(AtomicBool::new(false))));
    let mut guard = ConnGuard {
        ctx,
        id,
        current: Arc::clone(&current),
        closer: None,
    };
    let (reader, closer) = match (conn.try_clone(), conn.try_clone()) {
        (Ok(r), Ok(c)) => (r, c),
        (Err(e), _) | (_, Err(e)) => {
            log(Level::Warn, &format!("connection {}: {e}", id.0));
            return;
        }
    };
    guard.closer = Some(closer);
    let (tx, rx) = mpsc::sync_channel::<(Request, Arc<AtomicBool>)>(QUEUE);
    let reading = {
        let current = Arc::clone(&current);
        thread::Builder::new()
            .name(format!("cari-conn-{}-read", id.0))
            .spawn(move || read_requests(reader, &current, &tx))
    };
    let reading = match reading {
        Ok(h) => h,
        Err(e) => {
            log(
                Level::Error,
                &format!("connection {}: reader thread: {e}", id.0),
            );
            return;
        }
    };

    let mut first = true;
    loop {
        let (req, cancel) = match rx.recv_timeout(ctx.idle) {
            Ok(item) => item,
            Err(RecvTimeoutError::Timeout) => {
                log(Level::Info, &format!("connection {}: idle; closed", id.0));
                break;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if first {
            first = false;
            if let Some(refusal) = refuse_first(&req) {
                log(
                    Level::Warn,
                    &format!("connection {}: no matching Hello; closed", id.0),
                );
                let _ = write_frame(&mut conn, &refusal, MAX_RESPONSE);
                break;
            }
        }
        let stop_after = matches!(req, Request::Shutdown);
        let resp = answer(ctx, client_sid, id, req, &cancel);
        if let Err(e) = write_frame(&mut conn, &resp, MAX_RESPONSE) {
            if e.kind() == io::ErrorKind::InvalidInput {
                log(Level::Error, &format!("connection {}: {e}", id.0));
            }
            break;
        }
        if stop_after {
            log(Level::Info, "shutdown requested");
            ctx.request_stop();
            break;
        }
    }
    drop(rx); // a reader blocked on a full queue gives up
    drop(guard);
    let _ = reading.join();
}

/// Reads requests into `tx` until the connection ends or a frame is bad. A
/// search makes the search before it stop.
fn read_requests(
    mut reader: PipeConn,
    current: &Current,
    tx: &mpsc::SyncSender<(Request, Arc<AtomicBool>)>,
) {
    while let Ok(req) = read_frame::<_, Request>(&mut reader, MAX_REQUEST) {
        let flag = if matches!(req, Request::Search(_)) {
            let fresh = Arc::new(AtomicBool::new(false));
            let old = std::mem::replace(
                &mut *current.lock().unwrap_or_else(PoisonError::into_inner),
                Arc::clone(&fresh),
            );
            old.store(true, Ordering::Relaxed);
            fresh
        } else {
            current_flag(current)
        };
        if tx.send((req, flag)).is_err() {
            break;
        }
    }
    // Client gone, or a frame that does not decode: the stream position is
    // lost, so the connection ends; a search still running stops.
    current_flag(current).store(true, Ordering::Relaxed);
    reader.shutdown();
}

fn answer(ctx: &Ctx, client_sid: &str, id: ConnId, req: Request, cancel: &AtomicBool) -> Response {
    match req {
        Request::Hello { .. } => Response::Hello {
            version: PROTO_VERSION,
            elevated: ctx.elevated,
            pid: std::process::id(),
        },
        Request::Search(r) if cancel.load(Ordering::Relaxed) => Response::Error {
            seq: r.seq,
            message: String::new(),
        },
        Request::Search(r) => ctx.svc.search(client_sid, id, &r, cancel),
        Request::Page { seq, offset, count } => ctx.svc.page(client_sid, id, seq, offset, count),
        Request::Status => ctx.svc.status(),
        Request::Reindex => {
            start_reindex(ctx);
            Response::Ok
        }
        Request::Shutdown => Response::Ok,
    }
}

/// Reloads every volume from scratch in the background, with the settings
/// read again; does nothing while a reindex runs or the indexer stops. The
/// reload writes no index file: the new indexes are marked changed and the
/// live saver writes them.
fn start_reindex(ctx: &Ctx) {
    let mut slot = ctx.reindex.lock().unwrap_or_else(PoisonError::into_inner);
    if ctx.stopping() || slot.as_ref().is_some_and(|h| !h.is_finished()) {
        return;
    }
    let svc = Arc::clone(&ctx.svc);
    let data_dir = ctx.data_dir.clone();
    let index_dir = ctx.index_dir.clone();
    let cancel = Arc::clone(&ctx.reindex_cancel);
    let spawned = thread::Builder::new()
        .name("cari-reindex".into())
        .spawn(move || {
            log(Level::Info, "reindex started");
            let (_, warning) = load::apply_settings(&data_dir);
            if let Some(w) = warning {
                log(Level::Warn, &w);
            }
            let volumes = load_volumes(&index_dir, true, &cancel, false);
            if cancel.load(Ordering::SeqCst) {
                log(Level::Info, "reindex cancelled");
                return;
            }
            svc.set_volumes(volumes);
            mark_all_dirty(&svc);
            log(Level::Info, "reindex done");
        });
    match spawned {
        Ok(h) => *slot = Some(h),
        Err(e) => log(Level::Error, &format!("reindex thread: {e}")),
    }
}

fn mark_all_dirty(svc: &Service) {
    for v in svc.volumes().iter() {
        read(v).dirty.store(true, Ordering::SeqCst);
    }
}

fn read<T>(l: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    l.read().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hooks_are_off_only_in_an_elevated_release_build() {
        assert!(test_hooks_allowed(false, false));
        assert!(test_hooks_allowed(false, true));
        assert!(test_hooks_allowed(true, true));
        assert!(!test_hooks_allowed(true, false));
    }

    #[test]
    fn first_request_must_be_a_matching_hello() {
        assert!(
            refuse_first(&Request::Hello {
                version: PROTO_VERSION
            })
            .is_none()
        );
        for req in [
            Request::Hello {
                version: PROTO_VERSION + 1,
            },
            Request::Status,
        ] {
            match refuse_first(&req) {
                Some(Response::Error { seq: 0, message }) => assert!(!message.is_empty()),
                other => panic!("{other:?}"),
            }
        }
    }
}
