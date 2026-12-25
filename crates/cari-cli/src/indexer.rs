//! `cari --indexer`: the long-lived indexer (spec §7.1). It owns the pipe
//! `\\.\pipe\cari-<user SID>`, keeps every volume loaded and live, and
//! answers the UI and the command line.
//!
//! **Files.** Elevated, the indexer keeps its log (`cari.log`, rotated) and
//! its index files in `<data>\indexer` (under `%LOCALAPPDATA%\Cari` when
//! the data folder's volume keeps no access control lists, see
//! [`cari_engine::paths::indexer_dir`]). The elevated indexer (and the
//! elevated command line, which shares these index files) creates that folder protected (only SYSTEM and
//! Administrators may change it, the user may read; see
//! [`cari_win::secure_dir`]) and holds it open for its whole run, so a
//! junction or link the user plants cannot steer its writes. Not elevated,
//! the index files stay in the data folder, shared with the command line,
//! and the log is `cari-indexer-user.log` there. An indexer that cannot
//! start (elevated or not) exits with [`EXIT_SETUP`] and appends why to
//! that file, for the window that launched it.
//! The settings are always read from the data folder.
//!
//! **Start.** The pipe is bound first, so a second indexer finds it taken
//! and exits with 0 before touching any file. Then the protected folder
//! (elevated), the log and the settings. Only then are the volumes loaded (less the
//! excluded ones) and the live threads started. A client that connects
//! while the volumes load waits for its first answer.
//!
//! **Connections.** At most [`MAX_CONNECTIONS`]; one more is closed at
//! once. Each gets a [`ConnId`] and a thread. Its first request must be a
//! `Hello` with this [`PROTO_VERSION`], or a `Shutdown` (which any version
//! may send without a `Hello`); anything else is answered with an `Error`
//! and the connection closed. A reader thread decodes requests
//! into a queue of [`QUEUE`]; the connection thread answers them in order,
//! one response per request. A `Search` arriving makes the search before
//! it stop (its answer is then an empty `Error`), so fast typing never
//! queues up work. The client's SID comes from the pipe (the token of the
//! process on the other end), never from a message. A connection idle for
//! [`IDLE`] is closed. So is one whose client stops reading: a response
//! that cannot be written within [`WRITE_TIMEOUT`] ends it. When a
//! connection ends (also by a panic), its search is cancelled and its kept
//! results are dropped ([`Service::close`]). A frame that does not decode
//! ends that connection only.
//!
//! **Requests.** `Reindex` reads the settings again and reloads every
//! volume from scratch in the background (answering `Ok` at once); the old
//! indexes are searched until the new ones replace them. The reload saves
//! nothing itself: it marks the new indexes changed, and the live saver,
//! the one writer of index files, saves them. `Shutdown` answers `Ok`,
//! cancels a running reindex, stops the live threads (which saves every
//! changed index) and exits with 0, or with [`EXIT_FATAL`] when an index
//! could not be saved. Logoff, shutdown, console close and Ctrl+C do the
//! same, except that they do not wait for a running reindex: the live
//! volumes are saved first, within the seconds Windows allows. Logoff and
//! shutdown reach it through a hidden window, not the console (see
//! [`watch_console`]).
//!
//! **Exclusions** (settings): excluded volumes are not loaded, excluded
//! folders are left out of walks and of live refreshes, and every client's
//! privacy mask hides them too, which is what keeps them out of results on
//! volumes read from the `$MFT`. "Papar semua fail" turns the mask off and
//! shows them there.
//!
//! **Updates** (spec §7.8, §7.11-1). The installed copy,
//! `<Program Files>\Cari\cari.exe`, is updated only by its own elevated
//! indexer ([`update_plan`]): elevated, started from that path (captured at
//! start: after a swap the running image has another name), and its folder
//! one only administrators can change. Then the `.old`/`.new` leftovers of
//! the last swap are removed, and a thread ([`start_updates`]) checks
//! [`UPDATE_FIRST_AFTER`] after the start and then every [`UPDATE_EVERY`],
//! with the rate limit in `update-state.toml` in the protected folder (the
//! window of the installed copy reads it there; the user may read the
//! folder's files). Before each check it reads the settings again, only
//! for `auto_update`, and checks the install folder again. The running
//! indexer is not restarted: the new exe runs from the next start. Any
//! other indexer logs [`UPDATE_OFF_NOT_INSTALLED`] (or why not) and never
//! checks; a portable copy is updated by its window.
//!
//! [`PIPE_ENV`], `CARI_ROOTS` and `CARI_DATA_DIR` are test hooks. An
//! elevated indexer in a release build ignores them (and logs a warning),
//! so nobody can point a privileged process at other files or a pipe of
//! their choosing.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cari_engine::live::{Live, LiveConfig};
use cari_engine::load::{self, LoadError, LoadedVolume};
use cari_engine::log::{LOG_FILE, Level, init_log, log};
use cari_engine::paths;
use cari_engine::privacy::PrivacyMasks;
use cari_engine::service::{ConnId, Service};
use cari_engine::settings::Settings;
use cari_ipc::pipe::{PIPE_ENV, PipeConn, PipeServer, PipeWaker, indexer_pipe_name};
use cari_ipc::proto::{
    Lang, MAX_REQUEST, MAX_RESPONSE, PROTO_VERSION, Request, Response, read_frame, write_frame,
};
use cari_update::swap::{read_installed_version, write_installed_version};
use cari_update::{
    Fetch, Outcome, STATE_FILE, Severity, UpdateConfig, UpdateThread, WinHttp, embedded_config,
    outcome_line, run_check_above, spawn_loop,
};
use cari_win::install::{install_dir_is_protected, is_installed_copy};
use cari_win::secure_dir::{ProtectedDir, on_console_event};
use cari_win::session;

use crate::hooks;

/// Exit code of a normal stop, or of an indexer that found another one
/// already running.
pub const EXIT_OK: i32 = 0;
/// Exit code of a stop that could not save (logged).
pub const EXIT_FATAL: i32 = 2;
/// Exit code of an indexer that could not start: the reason is on stderr
/// and, when the data folder is known, in its [`USER_LOG_FILE`] (see
/// [`cari_engine::paths::fatal_line`]), where the window that launched it
/// reads it.
pub const EXIT_SETUP: i32 = 3;

/// Most connections served at once.
pub const MAX_CONNECTIONS: usize = 32;
/// Requests read ahead per connection.
pub const QUEUE: usize = 8;
/// A connection with no request for this long is closed.
pub const IDLE: Duration = Duration::from_secs(10 * 60);
/// Debug builds only: replaces [`IDLE`], in milliseconds, for tests.
pub const IDLE_ENV: &str = "CARI_TEST_IDLE_MS";
pub use cari_engine::paths::USER_LOG_FILE;
/// A response that cannot be written for this long (the client stopped
/// reading) ends the connection.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// Debug builds only: replaces [`WRITE_TIMEOUT`], in milliseconds, for
/// tests.
pub const WRITE_TIMEOUT_ENV: &str = "CARI_TEST_WRITE_TIMEOUT_MS";

/// Pause after an `accept` error, so a lasting one does not spin.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);
/// How long a logoff, shutdown or console close waits for the save.
const CONSOLE_WAIT: Duration = Duration::from_secs(4);
/// What Windows shows while logoff or shutdown waits for the save.
const SESSION_REASON: &str = "Cari sedang menyimpan indeks / Cari is saving its index";

pub use cari_update::{EVERY as UPDATE_EVERY, FIRST_AFTER as UPDATE_FIRST_AFTER};

/// The start-up log line of an indexer not started from the installed
/// copy (F27). The others: not elevated, install folder not protected, no
/// release key in this build.
pub const UPDATE_OFF_NOT_INSTALLED: &str = "update: off (not the installed copy)";
const UPDATE_OFF_NOT_ELEVATED: &str = "update: off (not elevated)";
const UPDATE_OFF_UNPROTECTED: &str = "update: off (the install folder is not protected)";
const UPDATE_OFF_NO_KEY: &str = "update: off (this build has no release key)";
const UPDATE_OFF_NO_EXE: &str = "update: off (own path unknown)";
const UPDATE_ON: &str = "update: on (installed copy, checked by this indexer)";
/// Logged (once while it lasts) when a check is skipped because the
/// install folder is no longer one only administrators can change.
pub const UPDATE_SKIPPED_UNPROTECTED: &str =
    "update: skipped (the install folder is not protected)";
/// Logged (once while it lasts) when the protected folder for the state
/// file is missing: it is never created here (fail-closed).
pub const UPDATE_SKIPPED_NO_STATE_FOLDER: &str =
    "update: skipped (the folder of the state file is missing)";

/// Runs the indexer until a client asks it to stop. Returns the exit code.
pub fn run_indexer() -> i32 {
    // Captured first: after a swap the running image has another name.
    let exe = std::env::current_exe().ok();
    let elevated = cari_win::is_elevated();
    // SAFETY: nothing else runs yet: this is the first thing the indexer
    // does, before any thread is started.
    let ignored = unsafe { hooks::drop_test_hooks(elevated) };
    let dir = match paths::data_dir() {
        Ok(dir) => dir,
        Err(e) => return fatal_setup(None, &format!("data folder: {e}")),
    };
    let sid = match cari_win::current_user_sid() {
        Ok(sid) => sid,
        Err(e) => return fatal_setup(Some(&dir), &format!("current user unknown: {e}")),
    };
    // The pipe first: a second indexer stops here, touching no file.
    let name = indexer_pipe_name(&sid);
    let server = match PipeServer::bind(&name, &sid) {
        Ok(server) => server,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            if !elevated {
                init_log(&dir.join(USER_LOG_FILE), "indexer");
                log(Level::Info, &format!("already running on {name}; exiting"));
            }
            return EXIT_OK;
        }
        Err(e) => return fatal_setup(Some(&dir), &format!("cannot create the pipe {name}: {e}")),
    };
    // Held until the end of this function.
    let protected: Option<ProtectedDir> = if elevated {
        match hooks::protected_dir(&dir, &sid) {
            Ok(p) => Some(p),
            // Its own folder cannot be trusted, so the log cannot go there.
            Err(e) => return fatal_setup(Some(&dir), &hooks::protected_dir_problem(&dir, &e)),
        }
    } else {
        None
    };
    let (index_dir, log_file) = match &protected {
        Some(p) => (p.path().to_path_buf(), p.path().join(LOG_FILE)),
        None => (dir.clone(), dir.join(USER_LOG_FILE)),
    };
    init_log(&log_file, "indexer");
    for name in ignored {
        log(
            Level::Warn,
            &format!("{name} ignored: test hooks are off in an elevated release build"),
        );
    }
    let update = match &exe {
        Some(exe) => plan(exe, elevated, &is_installed_copy, &install_dir_is_protected),
        None => Err(UPDATE_OFF_NO_EXE),
    };
    let code = run(&dir, &index_dir, server, &name, elevated, update);
    drop(protected);
    code
}

/// The exe the indexer updates: `exe` itself, when the indexer is
/// elevated, `exe` is the installed copy and its folder is protected.
/// `None` otherwise: a portable copy is updated by its window.
pub fn update_plan(
    exe: &Path,
    elevated: bool,
    protected: &dyn Fn(&Path) -> io::Result<bool>,
) -> Option<PathBuf> {
    update_plan_with(exe, elevated, &is_installed_copy, protected)
}

/// [`update_plan`] with the installed-copy test given.
pub fn update_plan_with(
    exe: &Path,
    elevated: bool,
    is_installed: &dyn Fn(&Path) -> bool,
    protected: &dyn Fn(&Path) -> io::Result<bool>,
) -> Option<PathBuf> {
    plan(exe, elevated, is_installed, protected).ok()
}

/// [`update_plan_with`], or the log line saying why not.
fn plan(
    exe: &Path,
    elevated: bool,
    is_installed: &dyn Fn(&Path) -> bool,
    protected: &dyn Fn(&Path) -> io::Result<bool>,
) -> Result<PathBuf, &'static str> {
    if !is_installed(exe) {
        return Err(UPDATE_OFF_NOT_INSTALLED);
    }
    if !elevated {
        return Err(UPDATE_OFF_NOT_ELEVATED);
    }
    let dir = exe.parent().ok_or(UPDATE_OFF_NOT_INSTALLED)?;
    match protected(dir) {
        Ok(true) => Ok(exe.to_path_buf()),
        _ => Err(UPDATE_OFF_UNPROTECTED),
    }
}

/// What one tick of the update thread did.
#[derive(Debug, PartialEq)]
pub enum Tick {
    /// `auto_update = false` in the settings: nothing was done.
    OptedOut,
    /// Not checked, for the reason given (a log line).
    Refused(&'static str),
    Checked(Outcome),
}

/// One tick of the installed copy's update thread. The settings in
/// `data_dir` are read again, safely ([`Settings::load_for`]: the folder
/// is the user's), for `auto_update` only (a missing, refused or invalid
/// file means on). The state file's folder must exist: it is the
/// protected folder, and [`cari_update::UpdateState::save`] would
/// otherwise create an unprotected one. The install folder must still be
/// `protected`. Only then is its
/// [`cari_update::swap::INSTALLED_VERSION_FILE`] read: the release must be
/// newer than it too, so one user's indexer never installs what is not
/// newer than another's install (missing or unreadable: logged, and the
/// check compares with the running and pending versions only). Then
/// [`run_check_above`]; after an install the record is written.
pub fn update_tick(
    cfg: &UpdateConfig,
    data_dir: &Path,
    fetch: &dyn Fetch,
    protected: &dyn Fn(&Path) -> io::Result<bool>,
    now: i64,
) -> Tick {
    if !Settings::load_for(data_dir, true).0.auto_update {
        return Tick::OptedOut;
    }
    if !cfg.state_file.parent().is_some_and(Path::is_dir) {
        return Tick::Refused(UPDATE_SKIPPED_NO_STATE_FOLDER);
    }
    let install_dir = cfg.target_exe.parent().unwrap_or(Path::new(""));
    if !matches!(protected(install_dir), Ok(true)) {
        return Tick::Refused(UPDATE_SKIPPED_UNPROTECTED);
    }
    let record = read_installed_version(install_dir);
    let outcome = run_check_above(cfg, fetch, now, record.as_ref().ok().copied());
    if outcome != Outcome::NotDue
        && let Err(e) = &record
    {
        log(
            Level::Info,
            &format!("{UPDATE_NO_RECORD} ({e}); compared with the running and pending versions"),
        );
    }
    if let Outcome::Installed(version) = outcome
        && let Err(e) = write_installed_version(install_dir, version)
    {
        log(
            Level::Warn,
            &format!("update: the installed-version record not written: {e}"),
        );
    }
    Tick::Checked(outcome)
}

/// The start of the log line of a check made without the installed-version
/// record.
pub const UPDATE_NO_RECORD: &str = "update: no installed-version record";

fn level_of(severity: Severity) -> Level {
    match severity {
        Severity::Info => Level::Info,
        Severity::Warn => Level::Warn,
    }
}

/// Whether a folder is one only administrators can change, as
/// [`install_dir_is_protected`] answers.
pub type InstallDirCheck = dyn Fn(&Path) -> io::Result<bool> + Send;

/// Starts the update thread: [`update_tick`] after `first_after`, then
/// every `every`. Each outcome but [`Outcome::NotDue`] is logged; a
/// refusal once while it lasts. Dropping the thread stops it.
pub fn start_updates(
    cfg: UpdateConfig,
    data_dir: PathBuf,
    fetch: Box<dyn Fetch>,
    protected: Box<InstallDirCheck>,
    first_after: Duration,
    every: Duration,
) -> UpdateThread {
    let mut refused: Option<&'static str> = None;
    spawn_loop(first_after, every, move |now| {
        match update_tick(&cfg, &data_dir, fetch.as_ref(), protected.as_ref(), now) {
            Tick::OptedOut => refused = None,
            Tick::Refused(why) => {
                if refused != Some(why) {
                    log(Level::Warn, why);
                    refused = Some(why);
                }
            }
            Tick::Checked(outcome) => {
                refused = None;
                if let Some((severity, line)) = outcome_line(&outcome) {
                    log(level_of(severity), &line);
                }
            }
        }
    })
}

/// The update thread of the installed copy, after removing the leftovers
/// of the last swap; `None` (logged why) when this indexer does not update.
fn updates_for(
    update: Result<PathBuf, &'static str>,
    data_dir: &Path,
    index_dir: &Path,
) -> Option<UpdateThread> {
    let target = match update {
        Ok(target) => target,
        Err(why) => {
            log(Level::Info, why);
            return None;
        }
    };
    let removed = cari_update::swap::cleanup(&target);
    if removed > 0 {
        log(
            Level::Info,
            &format!("update: removed {removed} old exe(s)"),
        );
    }
    let Some(cfg) = embedded_config(target, index_dir.join(STATE_FILE)) else {
        log(Level::Info, UPDATE_OFF_NO_KEY);
        return None;
    };
    log(Level::Info, UPDATE_ON);
    Some(start_updates(
        cfg,
        data_dir.to_path_buf(),
        Box::new(WinHttp),
        Box::new(install_dir_is_protected),
        UPDATE_FIRST_AFTER,
        UPDATE_EVERY,
    ))
}

fn run(
    dir: &Path,
    index_dir: &Path,
    server: PipeServer,
    name: &str,
    elevated: bool,
    update: Result<PathBuf, &'static str>,
) -> i32 {
    let (_, warning) = load::apply_settings_for(dir, elevated);
    if let Some(w) = warning {
        log(Level::Warn, &w);
    }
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
    let by_console = Arc::new(AtomicBool::new(false));
    let done = Arc::new(Done::default());
    watch_console(&stop, &by_console, &server.waker(), &done);

    // Before the volumes load, so the leftovers of the last swap go at once.
    let updates = updates_for(update, dir, index_dir);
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
        idle: test_limit(IDLE_ENV, IDLE),
        write_timeout: test_limit(WRITE_TIMEOUT_ENV, WRITE_TIMEOUT),
        writes: Mutex::new(HashMap::new()),
        epoch: Instant::now(),
    });
    let watchdog = {
        let ctx = Arc::clone(&ctx);
        thread::Builder::new()
            .name("cari-write-watch".into())
            .spawn(move || watch_writes(&ctx))
    };
    if let Err(e) = &watchdog {
        log(Level::Warn, &format!("write watchdog: {e}"));
    }
    serve(&server, &ctx);

    // A reindex is cancelled first, so the live saver is the only writer
    // left; it saves every changed index as it stops.
    ctx.reindex_cancel.store(true, Ordering::SeqCst);
    let running = ctx
        .reindex
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    match running {
        // Logoff or shutdown leaves seconds: the live volumes are saved
        // first, not after a reindex that may not stop (an MFT read).
        Some(_) if by_console.load(Ordering::SeqCst) => {
            log(Level::Info, "console stop: not waiting for the reindex");
        }
        Some(h) => {
            let _ = h.join();
        }
        None => {}
    }
    // The live volumes are saved first: at logoff the seconds Windows
    // allows are not spent waiting for the update thread. Then the thread
    // stops; a download in progress is left to end with the process.
    live.stop();
    drop(updates);
    if let Ok(h) = watchdog {
        let _ = h.join();
    }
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

/// A setup error before the log exists (or where it cannot be trusted):
/// on stderr, and in the data folder's [`USER_LOG_FILE`] for the window.
/// That file is the user's, so it is appended to without following links
/// and never read here.
fn fatal_setup(dir: Option<&Path>, msg: &str) -> i32 {
    eprintln!("cari --indexer: {msg}");
    if let Some(dir) = dir {
        let line = format!(
            "{} {}",
            cari_engine::log::timestamp(),
            cari_engine::paths::fatal_line(std::process::id(), msg)
        );
        if let Err(e) = cari_win::userfile::append_line_no_follow(&dir.join(USER_LOG_FILE), &line) {
            eprintln!("cari --indexer: cannot write {USER_LOG_FILE}: {e}");
        }
    }
    EXIT_SETUP
}

/// `default`, or in a debug build the milliseconds in `env` when set.
fn test_limit(env: &str, default: Duration) -> Duration {
    if cfg!(debug_assertions)
        && let Some(ms) = std::env::var(env).ok().and_then(|v| v.parse::<u64>().ok())
    {
        return Duration::from_millis(ms);
    }
    default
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
    by_console: Arc<AtomicBool>,
    waker: PipeWaker,
    done: Arc<Done>,
}

static CONSOLE: OnceLock<Console> = OnceLock::new();

/// Stops the indexer (saving) on logoff, shutdown, console close and
/// Ctrl+C. Windows ends the process once the handler returns, so it waits
/// for the save, up to [`CONSOLE_WAIT`].
///
/// A console handler hears Ctrl+C and the console closing only: Windows
/// tells a process that loads `user32.dll` (`cari.exe` does) of logoff and
/// shutdown through its windows, and an indexer started by the window has
/// let go of its console anyway. So a hidden window
/// ([`cari_win::session`]) hears those and stops the indexer the same way,
/// showing why the session waits while it saves.
fn watch_console(
    stop: &Arc<AtomicBool>,
    by_console: &Arc<AtomicBool>,
    waker: &PipeWaker,
    done: &Arc<Done>,
) {
    let console = Console {
        stop: Arc::clone(stop),
        by_console: Arc::clone(by_console),
        waker: waker.clone(),
        done: Arc::clone(done),
    };
    if CONSOLE.set(console).is_err() {
        return;
    }
    fn stop_and_wait(why: &str) {
        if let Some(c) = CONSOLE.get() {
            log(Level::Info, &format!("{why}: stopping"));
            c.by_console.store(true, Ordering::SeqCst);
            c.stop.store(true, Ordering::SeqCst);
            c.waker.wake();
            c.done.wait(CONSOLE_WAIT);
        }
    }
    fn on_event(kind: u32) {
        stop_and_wait(&format!("console event {kind}"));
    }
    fn on_session_end() {
        stop_and_wait("session end");
    }
    if let Err(e) = on_console_event(on_event) {
        log(Level::Warn, &format!("console events not watched: {e}"));
    }
    if let Err(e) = session::on_session_end(on_session_end, SESSION_REASON) {
        log(
            Level::Warn,
            &format!("logoff and shutdown not watched: {e}"),
        );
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
            log(Level::Warn, &format!("{root}: {}", w.message(Lang::En)));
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
    write_timeout: Duration,
    /// Each connection's write in progress, watched by [`watch_writes`].
    writes: Mutex<HashMap<u64, Arc<WriteWatch>>>,
    /// Zero point of [`WriteWatch::since_ms`].
    epoch: Instant,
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
        self.ctx
            .writes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.id.0);
        self.ctx.svc.close(self.id);
        self.ctx.connections.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A connection's write in progress, so a client that stops reading cannot
/// keep its place: [`watch_writes`] shuts a write that takes longer than
/// [`WRITE_TIMEOUT`].
struct WriteWatch {
    /// When the write began, in ms after [`Ctx::epoch`] (at least 1); 0
    /// when not writing.
    since_ms: AtomicU64,
    closer: Mutex<PipeConn>,
}

fn ms_since(epoch: Instant) -> u64 {
    u64::try_from(epoch.elapsed().as_millis())
        .unwrap_or(u64::MAX)
        .max(1)
}

/// Writes one response, watched.
fn send(ctx: &Ctx, watch: &WriteWatch, conn: &mut PipeConn, resp: &Response) -> io::Result<()> {
    watch.since_ms.store(ms_since(ctx.epoch), Ordering::SeqCst);
    let r = write_frame(conn, resp, MAX_RESPONSE);
    watch.since_ms.store(0, Ordering::SeqCst);
    r
}

/// Until the indexer stops: shuts every connection whose write has taken
/// longer than the write timeout (the blocked write then fails and the
/// connection ends).
fn watch_writes(ctx: &Ctx) {
    let tick = (ctx.write_timeout / 4).clamp(Duration::from_millis(10), Duration::from_secs(1));
    let limit = u64::try_from(ctx.write_timeout.as_millis()).unwrap_or(u64::MAX);
    while !ctx.stopping() {
        thread::sleep(tick);
        let now = ms_since(ctx.epoch);
        let stuck: Vec<(u64, Arc<WriteWatch>)> = ctx
            .writes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|(_, w)| {
                let since = w.since_ms.load(Ordering::SeqCst);
                since != 0 && now.saturating_sub(since) > limit
            })
            .map(|(id, w)| (*id, Arc::clone(w)))
            .collect();
        for (id, w) in stuck {
            log(
                Level::Warn,
                &format!("connection {id}: write timed out; closed"),
            );
            w.closer
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .shutdown();
            w.since_ms.store(0, Ordering::SeqCst);
        }
    }
}

/// The answer to a first request that is neither a matching `Hello` nor a
/// `Shutdown`, if any. A `Shutdown` needs no `Hello`, from this version on
/// and in every later one (see [`Request::Shutdown`]): a Cari of another
/// version can always stop this indexer.
fn refuse_first(req: &Request) -> Option<Response> {
    let message = match req {
        Request::Hello { version } if *version == PROTO_VERSION => return None,
        Request::Shutdown => return None,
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
    let (reader, closer, watched) = match (conn.try_clone(), conn.try_clone(), conn.try_clone()) {
        (Ok(r), Ok(c), Ok(w)) => (r, c, w),
        (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
            log(Level::Warn, &format!("connection {}: {e}", id.0));
            return;
        }
    };
    guard.closer = Some(closer);
    let watch = Arc::new(WriteWatch {
        since_ms: AtomicU64::new(0),
        closer: Mutex::new(watched),
    });
    ctx.writes
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(id.0, Arc::clone(&watch));
    let (tx, rx) = mpsc::sync_channel::<(Request, Arc<AtomicBool>)>(QUEUE);
    let reading = {
        let current = Arc::clone(&current);
        let stopper = Stopper {
            stop: Arc::clone(&ctx.stop),
            waker: ctx.waker.clone(),
            id,
        };
        thread::Builder::new()
            .name(format!("cari-conn-{}-read", id.0))
            .spawn(move || read_requests(reader, &current, &tx, &stopper))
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
                let _ = send(ctx, &watch, &mut conn, &refusal);
                break;
            }
        }
        let stop_after = matches!(req, Request::Shutdown);
        let resp = answer(ctx, client_sid, id, req, &cancel);
        if let Err(e) = send(ctx, &watch, &mut conn, &resp) {
            if e.kind() == io::ErrorKind::InvalidInput {
                log(Level::Error, &format!("connection {}: {e}", id.0));
            }
            break;
        }
        if stop_after {
            // Already asked by the reader; this covers nothing new but
            // keeps the stop next to its answer.
            ctx.request_stop();
            break;
        }
    }
    drop(rx); // a reader blocked on a full queue gives up
    drop(guard);
    let _ = reading.join();
}

/// Stops the indexer from a connection's reader thread.
struct Stopper {
    stop: Arc<AtomicBool>,
    waker: PipeWaker,
    id: ConnId,
}

impl Stopper {
    fn request(&self) {
        log(
            Level::Info,
            &format!("connection {}: shutdown requested", self.id.0),
        );
        self.stop.store(true, Ordering::SeqCst);
        self.waker.wake();
    }
}

/// Reads requests into `tx` until the connection ends or a frame is bad. A
/// search makes the search before it stop.
///
/// A `Shutdown` on an accepted connection stops the indexer as soon as it
/// is read, not when its turn to be answered comes: the answer to a
/// request queued before it (a search the client gave up on) may fail to
/// be written, which ends the connection before the `Shutdown` is reached.
fn read_requests(
    mut reader: PipeConn,
    current: &Current,
    tx: &mpsc::SyncSender<(Request, Arc<AtomicBool>)>,
    stopper: &Stopper,
) {
    let mut first = true;
    let mut accepted = false;
    while let Ok(req) = read_frame::<_, Request>(&mut reader, MAX_REQUEST) {
        if first {
            first = false;
            accepted = refuse_first(&req).is_none();
        }
        if accepted && matches!(req, Request::Shutdown) {
            stopper.request();
        }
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
    let elevated = ctx.elevated;
    let spawned = thread::Builder::new()
        .name("cari-reindex".into())
        .spawn(move || {
            log(Level::Info, "reindex started");
            let (_, warning) = load::apply_settings_for(&data_dir, elevated);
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
    fn first_request_must_be_a_matching_hello_or_shutdown() {
        assert!(
            refuse_first(&Request::Hello {
                version: PROTO_VERSION
            })
            .is_none()
        );
        // Stopping needs no Hello, whatever the client's version.
        assert!(refuse_first(&Request::Shutdown).is_none());
        for req in [
            Request::Hello {
                version: PROTO_VERSION + 1,
            },
            Request::Status,
            Request::Reindex,
        ] {
            match refuse_first(&req) {
                Some(Response::Error { seq: 0, message }) => assert!(!message.is_empty()),
                other => panic!("{other:?}"),
            }
        }
    }
}
