//! Where the search window's searches go: the indexer over the pipe, or,
//! without one, a [`Service`] run in this process in slow mode (spec §7.3).
//!
//! # Choosing a backend
//!
//! [`Backend::connect_or_start`] tries, in order:
//! 1. this user's running indexer, for [`CONNECT_TIMEOUT`], then its
//!    `Hello` for [`HELLO_TIMEOUT`] ([`cari_ipc::client`], shared with the
//!    command line). An indexer that answers but cannot be used (another
//!    version, a refusal) means local mode: launching another would find
//!    the pipe taken;
//! 2. when the user is an administrator, the indexer launched elevated
//!    (UAC), then connecting for up to [`LAUNCH_WAIT`]. Its `Hello` gets
//!    [`LAUNCH_HELLO_TIMEOUT`]: a fresh indexer answers only once it has
//!    read every volume;
//! 3. otherwise, or when UAC is refused, local mode: the volumes are loaded
//!    here and kept live ([`Live`]), and the window shows
//!    [`Banner::SlowMode`](crate::state::Banner::SlowMode).
//!
//! Tests set `CARI_PIPE`; then no indexer is ever launched (an elevated
//! release indexer would not listen there anyway).
//!
//! # The worker
//!
//! [`BackendHandle`] owns a worker thread; the window only sends it jobs and
//! polls for [`Event`]s, so the UI thread never waits on the pipe or a
//! load. Over the pipe, requests are written as they come and a reader
//! thread hands each answer straight to the window, so a new search reaches
//! the indexer while the old one runs, and the indexer stops the old one.
//! Every answer must come within [`REPLY_TIMEOUT`]; a late one shuts the
//! connection. Locally, a search is skipped (answered with an empty
//! `Error`) when a newer one was sent before it started, and stopped when
//! one is sent while it runs.
//!
//! # Losing the indexer
//!
//! When the pipe breaks (the indexer died, was killed, or hung), the
//! window gets [`Event::Lost`] and the worker connects again, at once and
//! then every [`RETRY_EVERY`], [`RETRIES`] times in all. When that fails it
//! switches to local mode. Either way the window then gets
//! [`Event::Ready`] with `restart`, and sends the search on screen again
//! ([`UiState::restart`](crate::state::UiState::restart)); requests sent in
//! between are dropped.
//!
//! # Exit
//!
//! The tray's Exit sends `Shutdown`; when the window then closes, the
//! worker waits up to [`STOP_REPLY_WAIT`] for its answer before it closes
//! the connection, so the request is not lost with it. An Exit while an
//! indexer is being launched (UAC, then up to [`LAUNCH_HELLO_TIMEOUT`] for
//! its first answer) cannot reach that indexer yet: the launch carries on
//! after the window has closed, and once the new indexer answers it is told
//! to stop (`Shutdown`) instead of being used. The process stays (with no
//! window and no tray) until then, at most the launch's own limits;
//! [`finish_exit`] is that wait, called once the window is gone.

use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cari_engine::live::{Live, LiveConfig};
use cari_engine::load::{self, LoadedVolume};
use cari_engine::log::{Level, log};
use cari_engine::privacy::PrivacyMasks;
use cari_engine::service::{ConnId, Service};
use cari_engine::settings::Settings;
pub use cari_ipc::client::{CONNECT_TIMEOUT, HELLO_TIMEOUT, REPLY_TIMEOUT};
use cari_ipc::client::{HandshakeError, Session};
use cari_ipc::pipe::{PIPE_ENV, PipeClient, PipeConn, indexer_pipe_name};
use cari_ipc::proto::{
    MAX_REQUEST, MAX_RESPONSE, PROTO_VERSION, Request, Response, read_frame, write_frame,
};

/// Pause between attempts to reach the indexer again after losing it.
pub const RETRY_EVERY: Duration = Duration::from_secs(2);
/// Attempts to reach the indexer again before switching to local mode.
pub const RETRIES: u32 = 3;
/// How long a just-launched indexer has to open its pipe.
pub const LAUNCH_WAIT: Duration = Duration::from_secs(10);
/// How long a just-launched indexer has to answer `Hello`: it answers once
/// every volume is read (about 40 s for 8 million entries the first time).
pub const LAUNCH_HELLO_TIMEOUT: Duration = Duration::from_secs(60);
/// Local mode looks for a running indexer this often at first...
pub const PROBE_FAST: Duration = Duration::from_secs(5);
/// ...for this long after it began...
pub const PROBE_FAST_FOR: Duration = Duration::from_secs(60);
/// ...and this often after that.
pub const PROBE_SLOW: Duration = Duration::from_secs(30);
/// Longest wait for the worker to stop when the window closes.
const QUIT_WAIT: Duration = Duration::from_secs(5);
/// On Exit, how long the window waits for the indexer to answer
/// `Shutdown` before it closes the connection.
pub const STOP_REPLY_WAIT: Duration = Duration::from_secs(2);
/// Local connection id (one window, one connection).
const LOCAL_CONN: ConnId = ConnId(1);

/// What launching the elevated indexer gave.
pub use cari_shell::{LaunchOutcome, Launched};

/// Opens a connection to the pipe `name`, waiting at most the given time.
pub type ConnectFn = Arc<dyn Fn(&str, Duration) -> io::Result<PipeConn> + Send + Sync>;
/// Loads the volumes for local mode with these settings' exclusions.
/// With `rescan`, every volume is walked again (the saved indexes hold the
/// old exclusions); without, the saved indexes are read as they are. Set,
/// the flag asks it to give up as soon as it can (and save nothing).
pub type LoadLocalFn =
    Arc<dyn Fn(&Settings, bool, &AtomicBool) -> io::Result<LocalParts> + Send + Sync>;
/// Asks the window to draw again (from any thread).
pub type WakeFn = Arc<dyn Fn() + Send + Sync>;

/// What local mode runs on.
pub struct LocalParts {
    pub volumes: Vec<LoadedVolume>,
    /// Where the index files are saved.
    pub index_dir: PathBuf,
    pub live: LiveConfig,
    pub masks: PrivacyMasks,
    /// Kept for as long as local mode runs (an elevated window's protected
    /// folder).
    pub hold: Option<Box<dyn Send>>,
}

/// Everything the backend reaches outside this process, so tests can stand
/// in for it. [`BackendDeps::real`] is the real thing.
#[derive(Clone)]
pub struct BackendDeps {
    /// `cari_shell::is_admin_member` for real.
    pub is_admin_member: fn() -> bool,
    /// Starts the elevated indexer: `cari_shell::autostart::launch_indexer`
    /// for real, which runs the user's start-with-Windows task when it is
    /// registered (no UAC) and asks UAC otherwise. Called off the window's
    /// thread.
    pub launch_indexer_elevated: fn() -> io::Result<LaunchOutcome>,
    pub connect: ConnectFn,
    pub load_local: LoadLocalFn,
    pub pipe_name: String,
    /// The SID local searches are filtered for.
    pub client_sid: String,
    /// Whether an indexer may be launched (not with a test pipe).
    pub may_launch: bool,
    pub retry_every: Duration,
    pub launch_wait: Duration,
    pub hello_timeout: Duration,
    pub launch_hello_timeout: Duration,
    pub reply_timeout: Duration,
    /// Local mode looks for an indexer every `probe_fast` for
    /// `probe_fast_for`, then every `probe_slow`.
    pub probe_fast: Duration,
    pub probe_fast_for: Duration,
    pub probe_slow: Duration,
    /// The data folder's `cari-indexer-user.log`, where an indexer that
    /// fails at start writes why (`None`: not read).
    pub user_log: Option<PathBuf>,
}

/// For the tests: nobody counts as an administrator, so no UAC.
#[cfg(test)]
fn not_admin() -> bool {
    false
}

/// For the tests: launching always fails.
#[cfg(test)]
fn cannot_launch() -> io::Result<LaunchOutcome> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "launching the indexer is not available in this build",
    ))
}

impl BackendDeps {
    /// The real pipe, volumes and data folder.
    pub fn real() -> BackendDeps {
        let sid = cari_win::current_user_sid().unwrap_or_else(|e| {
            log(Level::Warn, &format!("current user unknown: {e}"));
            String::new()
        });
        BackendDeps {
            is_admin_member: cari_shell::is_admin_member,
            launch_indexer_elevated: cari_shell::autostart::launch_indexer,
            connect: Arc::new(PipeClient::connect),
            load_local: Arc::new(load_local_real),
            pipe_name: indexer_pipe_name(&sid),
            client_sid: sid,
            may_launch: std::env::var_os(PIPE_ENV).is_none(),
            retry_every: RETRY_EVERY,
            launch_wait: LAUNCH_WAIT,
            hello_timeout: HELLO_TIMEOUT,
            launch_hello_timeout: LAUNCH_HELLO_TIMEOUT,
            reply_timeout: REPLY_TIMEOUT,
            probe_fast: PROBE_FAST,
            probe_fast_for: PROBE_FAST_FOR,
            probe_slow: PROBE_SLOW,
            user_log: cari_engine::paths::data_dir()
                .ok()
                .map(|d| d.join(cari_engine::paths::USER_LOG_FILE)),
        }
    }
}

/// Local mode's volumes, as the command line loads them: the settings'
/// exclusions apply. Not elevated, the index files are the data folder's,
/// and the elevated indexer's (readable, never written) are read too.
/// Elevated (which the window should not be), they are the protected
/// folder's, held while local mode runs. With `rescan`, every volume is
/// walked again. Fails when nothing loaded and something went wrong.
fn load_local_real(
    settings: &Settings,
    rescan: bool,
    cancel: &AtomicBool,
) -> io::Result<LocalParts> {
    let dir = cari_engine::paths::data_dir()?;
    load::set_exclusions(load::exclusions_of(settings));
    let indexer_dir = cari_engine::paths::indexer_dir(&dir);
    let (volumes, errors, index_dir, hold): (_, _, _, Option<Box<dyn Send>>) =
        if cari_win::is_elevated() {
            let sid = cari_win::current_user_sid()?;
            let protected = cari_win::secure_dir::open_protected_dir(&indexer_dir, &sid)?;
            let path = protected.path().to_path_buf();
            let (v, e) = load::load_all_at(&path, rescan, cancel, true);
            (v, e, path, Some(Box::new(protected)))
        } else {
            let (v, e) = load::load_all_also_reading(&dir, &indexer_dir, rescan, cancel);
            (v, e, dir, None)
        };
    for (root, e) in &errors {
        log(Level::Warn, &format!("{root}: not loaded: {e}"));
    }
    if volumes.is_empty()
        && let Some((root, e)) = errors.first()
    {
        return Err(io::Error::other(format!("{root}: {e}")));
    }
    Ok(LocalParts {
        volumes,
        index_dir,
        live: LiveConfig::default(),
        masks: PrivacyMasks::default(),
        hold,
    })
}

/// Which backend answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The elevated indexer.
    Fast,
    /// An indexer that is not elevated.
    Slow,
    /// This process, in slow mode.
    Local,
}

/// Why launching the indexer from the window did not help.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchProblem {
    Refused,
    /// It started but did not answer in time.
    NoAnswer,
    Failed(String),
    /// It started and exited at once with this code; the reason it logged,
    /// when it did.
    Exited {
        code: u32,
        reason: Option<String>,
    },
}

/// What the worker tells the window.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Response(Response),
    /// A backend answers from now on. With `restart`, the search on screen
    /// was lost with the old one and must be sent again.
    Ready {
        mode: Mode,
        restart: bool,
    },
    /// The indexer stopped answering; the worker is reaching for another.
    Lost,
    /// The banner's button launched the indexer; waiting for it (UAC,
    /// then its first answer). Ends with `Ready` or `LaunchFailed`.
    Launching,
    LaunchFailed(LaunchProblem),
    /// Something the window should say, without changing the backend.
    Problem(Problem),
}

/// A problem shown under the banner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// The pipe is held by a program that is not this Cari's indexer.
    PipeTaken,
    /// Local mode could not load the index.
    LocalLoadFailed(String),
    /// The same search was answered too late twice running (over
    /// [`REPLY_TIMEOUT`] each): it is not sent again.
    SearchTooSlow,
    /// An indexer of another version held the pipe. `stopped`: it was
    /// asked to stop (`Request::Shutdown` without a Hello) and did.
    OldIndexer { stopped: bool },
}

/// How the worker reaches the window and itself.
#[derive(Clone)]
struct Ports {
    events: Sender<Event>,
    jobs: Sender<Job>,
    wake: WakeFn,
    /// The window closed: a launch under way stops the indexer it started.
    quitting: Arc<AtomicBool>,
    /// Launches under way (UAC or the new indexer's first answer).
    launches: Arc<AtomicUsize>,
}

impl Ports {
    fn new(events: Sender<Event>, jobs: Sender<Job>, wake: WakeFn) -> Ports {
        Ports {
            events,
            jobs,
            wake,
            quitting: Arc::new(AtomicBool::new(false)),
            launches: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn emit(&self, e: Event) {
        let _ = self.events.send(e);
        (self.wake)();
    }

    fn quitting(&self) -> bool {
        self.quitting.load(Ordering::SeqCst)
    }

    /// Counts a launch as under way until the guard drops.
    fn launch_guard(&self) -> LaunchGuard {
        self.launches.fetch_add(1, Ordering::SeqCst);
        LaunchGuard(Arc::clone(&self.launches))
    }
}

/// See [`Ports::launch_guard`].
struct LaunchGuard(Arc<AtomicUsize>);

impl Drop for LaunchGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

enum Job {
    Request(Request, Arc<AtomicBool>),
    Reindex(Settings),
    Launch,
    /// A launch from the banner finished, for the connection of this
    /// generation.
    Launched(Result<Link, LaunchProblem>, u64),
    /// The connection of this generation broke with a request unanswered;
    /// `true`: it was shut because an answer came too late.
    Lost(u64, bool),
    /// The indexer closed the connection of this generation while nothing
    /// was asked (its idle limit): reconnect at the next request.
    Idle(u64),
    /// A local reload finished.
    Reloaded,
    Quit,
}

/// The backend the worker runs.
pub enum Backend {
    Pipe(Link),
    Local(LocalIndex),
}

impl Backend {
    /// Connects to the indexer, launches it, or loads the volumes here (see
    /// the module notes). `generation` tags the connection's reader.
    fn connect_or_start(
        settings: &Settings,
        deps: &BackendDeps,
        ports: &Ports,
        generation: u64,
    ) -> Backend {
        match (deps.connect)(&deps.pipe_name, CONNECT_TIMEOUT) {
            Ok(conn) => match Link::open(conn, deps, deps.hello_timeout, ports, generation) {
                Ok(link) => return Backend::Pipe(link),
                Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                    log(Level::Warn, &format!("indexer not usable: {e}"));
                    let stopped = stop_other_version(deps);
                    ports.emit(Event::Problem(Problem::OldIndexer { stopped }));
                    if stopped && let Some(link) = try_launch(deps, ports, generation) {
                        return Backend::Pipe(link);
                    }
                }
                Err(e) => log(Level::Warn, &format!("indexer not usable: {e}")),
            },
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                // Another program holds the pipe: an indexer launched now
                // could not listen there either.
                log(Level::Error, &format!("indexer pipe taken: {e}"));
                ports.emit(Event::Problem(Problem::PipeTaken));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                log(Level::Info, &format!("no indexer: {e}"));
                if let Some(link) = try_launch(deps, ports, generation) {
                    return Backend::Pipe(link);
                }
            }
            // The pipe exists but every instance is taken (an indexer busy
            // with clients): launching another would only find it there.
            // Local mode looks for it again soon.
            Err(e) => log(Level::Info, &format!("indexer busy: {e}")),
        }
        if ports.quitting() {
            // The window closed meanwhile: nothing to load for.
            return Backend::Local(LocalIndex::empty(deps, ports));
        }
        Backend::Local(LocalIndex::start(settings, deps, ports))
    }

    pub fn mode(&self) -> Mode {
        match self {
            Backend::Pipe(l) if l.elevated => Mode::Fast,
            Backend::Pipe(_) => Mode::Slow,
            Backend::Local(_) => Mode::Local,
        }
    }

    fn stop(self) {
        match self {
            Backend::Pipe(l) => l.close(),
            Backend::Local(l) => l.stop(),
        }
    }
}

/// Launches the indexer elevated when this user may (UAC), and connects to
/// it.
fn try_launch(deps: &BackendDeps, ports: &Ports, generation: u64) -> Option<Link> {
    if !deps.may_launch || !(deps.is_admin_member)() {
        return None;
    }
    let _launching = ports.launch_guard();
    match (deps.launch_indexer_elevated)() {
        Ok(LaunchOutcome::Started(process)) => match launched(deps, ports, generation, &process) {
            Ok(link) => Some(link),
            Err(p @ LaunchProblem::Exited { .. }) => {
                ports.emit(Event::LaunchFailed(p));
                None
            }
            Err(_) => None,
        },
        Ok(LaunchOutcome::Refused) => {
            log(Level::Info, "UAC refused");
            None
        }
        Err(e) => {
            log(Level::Warn, &format!("cannot launch the indexer: {e}"));
            None
        }
    }
}

/// How long an indexer of another version may take to save and go.
pub const OTHER_VERSION_STOP_WAIT: Duration = Duration::from_secs(15);

/// Asks an indexer of another version to stop with the frozen
/// `Request::Shutdown` (no Hello), and waits for its pipe to go. Whether it
/// went.
fn stop_other_version(deps: &BackendDeps) -> bool {
    let asked = (deps.connect)(&deps.pipe_name, CONNECT_TIMEOUT)
        .and_then(|conn| cari_ipc::client::shutdown_first(conn, deps.reply_timeout));
    if let Err(e) = asked {
        log(
            Level::Warn,
            &format!("the indexer of another version did not stop: {e}"),
        );
        return false;
    }
    let started = Instant::now();
    while started.elapsed() < OTHER_VERSION_STOP_WAIT {
        match cari_ipc::pipe::pipe_exists(&deps.pipe_name) {
            Ok(false) => {
                log(Level::Info, "the indexer of another version stopped");
                return true;
            }
            Ok(true) => thread::sleep(Duration::from_millis(20)),
            Err(e) => {
                log(Level::Warn, &format!("cannot see the indexer's pipe: {e}"));
                return false;
            }
        }
    }
    log(
        Level::Warn,
        "the indexer of another version is still running",
    );
    false
}

/// How often a launch looks again for the new indexer's pipe, and at
/// whether its process has exited.
const LAUNCH_POLL: Duration = Duration::from_millis(200);

/// Connects to an indexer just launched (`process`). When the process exits
/// at once with an error, says so with the reason it logged. When the
/// window closed meanwhile, the indexer is told to stop instead (see the
/// module notes on Exit).
fn launched(
    deps: &BackendDeps,
    ports: &Ports,
    generation: u64,
    process: &Launched,
) -> Result<Link, LaunchProblem> {
    let deadline = Instant::now() + deps.launch_wait;
    let conn = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match (deps.connect)(&deps.pipe_name, left.min(LAUNCH_POLL)) {
            Ok(conn) => break conn,
            Err(e) => {
                if let Some(p) = exited(deps, process) {
                    return Err(p);
                }
                if e.kind() == io::ErrorKind::PermissionDenied || Instant::now() >= deadline {
                    log(Level::Warn, &format!("launched indexer not found: {e}"));
                    return Err(LaunchProblem::NoAnswer);
                }
            }
        }
    };
    match Link::open(conn, deps, deps.launch_hello_timeout, ports, generation) {
        Ok(mut link) if ports.quitting() => {
            log(
                Level::Info,
                "Cari exited while the indexer started: stopping it",
            );
            link.stop_indexer(STOP_REPLY_WAIT);
            Err(LaunchProblem::NoAnswer)
        }
        Ok(link) => Ok(link),
        Err(e) => {
            log(Level::Warn, &format!("launched indexer not usable: {e}"));
            // It may have bound the pipe and then failed (its protected
            // folder): give it a moment to be seen gone.
            for _ in 0..10 {
                if let Some(p) = exited(deps, process) {
                    return Err(p);
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(LaunchProblem::NoAnswer)
        }
    }
}

/// `Exited` when the launched indexer has exited with an error (not 0,
/// which is an indexer that found another one running), with the reason it
/// appended to the user log. That file is the user's own; it is only shown.
fn exited(deps: &BackendDeps, process: &Launched) -> Option<LaunchProblem> {
    let code = process.exit_code().filter(|&c| c != 0)?;
    let reason = match (&deps.user_log, process.pid()) {
        (Some(path), Some(pid)) => std::fs::read(path)
            .ok()
            .and_then(|bytes| {
                let tail = &bytes[bytes.len().saturating_sub(USER_LOG_TAIL)..];
                cari_engine::paths::find_fatal(&String::from_utf8_lossy(tail), pid)
            })
            .map(|r| shown_reason(&r)),
        _ => None,
    };
    log(
        Level::Warn,
        &format!("the launched indexer exited with {code}: {reason:?}"),
    );
    Some(LaunchProblem::Exited { code, reason })
}

/// How much of the end of the user log is searched for the reason.
const USER_LOG_TAIL: usize = 64 * 1024;

/// A logged reason as the notice shows it: no control characters, at most
/// 400 characters.
fn shown_reason(r: &str) -> String {
    let clean: String = r.chars().filter(|c| !c.is_control()).collect();
    match clean.char_indices().nth(400) {
        Some((at, _)) => format!("{}…", &clean[..at]),
        None => clean,
    }
}

/// Connects to a running indexer, as at start but never launching one.
fn reach(deps: &BackendDeps, ports: &Ports, generation: u64) -> io::Result<Link> {
    let conn = (deps.connect)(&deps.pipe_name, CONNECT_TIMEOUT)?;
    Link::open(conn, deps, deps.hello_timeout, ports, generation)
}

/// A connection to the indexer: requests are written by the worker,
/// answers read by a thread of their own, and a timer shuts the connection
/// when the oldest unanswered request is older than the reply timeout.
pub struct Link {
    writer: PipeConn,
    closer: PipeConn,
    /// When each unanswered request was sent, oldest first.
    sent: Arc<Mutex<VecDeque<Instant>>>,
    alive: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
    timer: Option<JoinHandle<()>>,
    elevated: bool,
}

impl Link {
    fn open(
        conn: PipeConn,
        deps: &BackendDeps,
        hello_timeout: Duration,
        ports: &Ports,
        generation: u64,
    ) -> io::Result<Link> {
        let session =
            Session::handshake(conn, hello_timeout, deps.reply_timeout).map_err(|e| match e {
                HandshakeError::NoAnswer(e) => e,
                HandshakeError::OldIndexer => {
                    io::Error::new(io::ErrorKind::InvalidData, "another version of the indexer")
                }
            })?;
        let elevated = session.elevated();
        let writer = session.into_conn();
        let closer = writer.try_clone()?;
        let mut reading = writer.try_clone()?;
        let timing = writer.try_clone()?;
        let sent = Arc::new(Mutex::new(VecDeque::<Instant>::new()));
        let alive = Arc::new(AtomicBool::new(true));
        // Set by the timer when it shuts the connection for a late answer.
        let late = Arc::new(AtomicBool::new(false));
        let reader = {
            let sent = Arc::clone(&sent);
            let alive = Arc::clone(&alive);
            let late = Arc::clone(&late);
            let ports = ports.clone();
            thread::Builder::new()
                .name("cari-ui-read".into())
                .spawn(move || {
                    loop {
                        match read_frame::<_, Response>(&mut reading, MAX_RESPONSE) {
                            Ok(resp) => {
                                lock(&sent).pop_front();
                                ports.emit(Event::Response(resp));
                            }
                            Err(e) => {
                                if alive.swap(false, Ordering::SeqCst) {
                                    // Closed with nothing asked: the
                                    // indexer's idle limit, not a loss.
                                    let job = if lock(&sent).is_empty() {
                                        log(
                                            Level::Info,
                                            &format!("indexer closed an idle connection: {e}"),
                                        );
                                        Job::Idle(generation)
                                    } else {
                                        log(Level::Warn, &format!("indexer connection lost: {e}"));
                                        Job::Lost(generation, late.load(Ordering::SeqCst))
                                    };
                                    let _ = ports.jobs.send(job);
                                }
                                reading.shutdown();
                                return;
                            }
                        }
                    }
                })?
        };
        let timer = {
            let sent = Arc::clone(&sent);
            let alive = Arc::clone(&alive);
            let late = Arc::clone(&late);
            let limit = deps.reply_timeout;
            let tick = (limit / 4).clamp(Duration::from_millis(10), Duration::from_millis(250));
            thread::Builder::new()
                .name("cari-ui-timer".into())
                .spawn(move || {
                    while alive.load(Ordering::SeqCst) {
                        thread::sleep(tick);
                        let overdue = lock(&sent).front().is_some_and(|t| t.elapsed() > limit);
                        if overdue {
                            log(Level::Warn, "the indexer did not answer in time");
                            late.store(true, Ordering::SeqCst);
                            timing.shutdown();
                            return;
                        }
                    }
                })
        };
        let timer = match timer {
            Ok(t) => t,
            Err(e) => {
                // Closing on purpose: the reader must not report a loss.
                alive.store(false, Ordering::SeqCst);
                closer.shutdown();
                let _ = reader.join();
                return Err(e);
            }
        };
        Ok(Link {
            writer,
            closer,
            sent,
            alive,
            reader: Some(reader),
            timer: Some(timer),
            elevated,
        })
    }

    /// Writes `req`; its answer comes from the reader.
    fn send(&mut self, req: &Request) -> io::Result<()> {
        lock(&self.sent).push_back(Instant::now());
        write_frame(&mut self.writer, req, MAX_REQUEST)
    }

    /// The connection has not broken (yet).
    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    /// Waits up to `limit` for every request sent to be answered; `false`
    /// when time ran out or the connection broke first.
    fn drain(&self, limit: Duration) -> bool {
        let until = Instant::now() + limit;
        loop {
            if lock(&self.sent).is_empty() {
                return true;
            }
            if !self.is_alive() || Instant::now() >= until {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Sends `Shutdown` and waits up to `limit` for the answer.
    fn stop_indexer(&mut self, limit: Duration) {
        match self.send(&Request::Shutdown) {
            Ok(()) => {
                if !self.drain(limit) {
                    log(Level::Warn, "the indexer did not answer Shutdown in time");
                }
            }
            Err(e) => log(Level::Warn, &format!("Shutdown not sent: {e}")),
        }
    }

    fn close(mut self) {
        self.shut();
    }

    fn shut(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
        self.closer.shutdown();
        for t in [self.reader.take(), self.timer.take()]
            .into_iter()
            .flatten()
        {
            let _ = t.join();
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.shut();
    }
}

/// The volumes loaded in this process, kept live, searched for the
/// current user.
pub struct LocalIndex {
    svc: Arc<Service>,
    live: Option<Live>,
    sid: String,
    load: LoadLocalFn,
    ports: Ports,
    reloading: Option<JoinHandle<()>>,
    /// Set to make the running reload give up (stop).
    reload_cancel: Arc<AtomicBool>,
    /// Settings that came while a reload ran: the latest is loaded next.
    pending: Option<Settings>,
    _hold: Option<Box<dyn Send>>,
}

impl LocalIndex {
    /// Nothing loaded (the window closed before there was anything to
    /// load for).
    fn empty(deps: &BackendDeps, ports: &Ports) -> LocalIndex {
        LocalIndex {
            svc: Service::with_privacy(Vec::new(), std::env::temp_dir(), PrivacyMasks::default()),
            live: None,
            sid: deps.client_sid.clone(),
            load: Arc::clone(&deps.load_local),
            ports: ports.clone(),
            reloading: None,
            reload_cancel: Arc::new(AtomicBool::new(false)),
            pending: None,
            _hold: None,
        }
    }

    /// Loads the saved indexes (`rescan` false: the volumes are walked again
    /// only where there is none).
    fn start(settings: &Settings, deps: &BackendDeps, ports: &Ports) -> LocalIndex {
        let (svc, live, hold) = match (deps.load_local)(settings, false, &AtomicBool::new(false)) {
            Ok(p) => {
                log(
                    Level::Info,
                    &format!("local mode: {} volume(s)", p.volumes.len()),
                );
                let svc = Service::with_privacy(p.volumes, p.index_dir, p.masks);
                let live = Live::start(Arc::clone(&svc), p.live);
                (svc, Some(live), p.hold)
            }
            Err(e) => {
                log(Level::Error, &format!("local mode: nothing loaded: {e}"));
                ports.emit(Event::Problem(Problem::LocalLoadFailed(e.to_string())));
                let svc = Service::with_privacy(
                    Vec::new(),
                    std::env::temp_dir(),
                    PrivacyMasks::default(),
                );
                (svc, None, None)
            }
        };
        LocalIndex {
            svc,
            live,
            sid: deps.client_sid.clone(),
            load: Arc::clone(&deps.load_local),
            ports: ports.clone(),
            reloading: None,
            reload_cancel: Arc::new(AtomicBool::new(false)),
            pending: None,
            _hold: hold,
        }
    }

    fn answer(&self, req: Request, cancel: &AtomicBool) -> Option<Response> {
        Some(match req {
            Request::Search(r) if cancel.load(Ordering::Relaxed) => Response::Error {
                seq: r.seq,
                message: String::new(),
            },
            Request::Search(r) => self.svc.search(&self.sid, LOCAL_CONN, &r, cancel),
            Request::Page { seq, offset, count } => {
                self.svc.page(&self.sid, LOCAL_CONN, seq, offset, count)
            }
            Request::Status => self.svc.status(),
            Request::Hello { .. } => Response::Hello {
                version: PROTO_VERSION,
                elevated: false,
                pid: std::process::id(),
            },
            Request::Reindex | Request::Shutdown => Response::Ok,
        })
    }

    /// Walks the volumes again with `settings` in the background (the saved
    /// indexes hold the old exclusions); the old ones are searched until
    /// the new ones replace them. Settings that come meanwhile wait, the
    /// latest replacing any earlier.
    fn reindex(&mut self, settings: Settings) {
        if self.reloading.is_some() {
            self.pending = Some(settings);
            return;
        }
        let svc = Arc::clone(&self.svc);
        let load = Arc::clone(&self.load);
        let ports = self.ports.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        self.reload_cancel = Arc::clone(&cancel);
        let spawned = thread::Builder::new()
            .name("cari-ui-reindex".into())
            .spawn(move || {
                let loaded = load(&settings, true, &cancel);
                if cancel.load(Ordering::SeqCst) {
                    // Local mode stopped meanwhile: nothing to replace.
                    log(Level::Info, "local reindex cancelled");
                    return;
                }
                match loaded {
                    Ok(p) => {
                        svc.set_volumes(p.volumes);
                        log(Level::Info, "local mode: volumes loaded again");
                    }
                    Err(e) => {
                        log(Level::Warn, &format!("local reindex: {e}"));
                        ports.emit(Event::Problem(Problem::LocalLoadFailed(e.to_string())));
                    }
                }
                let _ = ports.jobs.send(Job::Reloaded);
            });
        match spawned {
            Ok(h) => self.reloading = Some(h),
            Err(e) => log(Level::Warn, &format!("local reindex thread: {e}")),
        }
    }

    /// A reload finished: starts the one waiting, if any.
    fn reloaded(&mut self) {
        if let Some(h) = self.reloading.take() {
            let _ = h.join();
        }
        if let Some(s) = self.pending.take() {
            self.reindex(s);
        }
    }

    /// Stops local mode. A reload under way is told to give up, not
    /// waited for (a walk of a large volume takes long); it saves nothing
    /// once told, and its result is dropped.
    fn stop(mut self) {
        self.reload_cancel.store(true, Ordering::SeqCst);
        drop(self.reloading.take());
        if let Some(live) = self.live.take() {
            live.stop();
        }
        self.svc.close(LOCAL_CONN);
    }
}

/// The window's end of the worker.
pub struct BackendHandle {
    jobs: Sender<Job>,
    events: Receiver<Event>,
    /// Cancel flag of the newest search sent.
    current: Arc<AtomicBool>,
    done: Option<Receiver<()>>,
    worker: Option<JoinHandle<()>>,
    quitting: Arc<AtomicBool>,
    launches: Arc<AtomicUsize>,
    /// Longest an exit may wait for a launch under way.
    launch_limit: Duration,
}

impl BackendHandle {
    /// Starts the worker, which picks a backend ([`Backend::connect_or_start`])
    /// and then serves the jobs sent here. `wake` is called after every
    /// event.
    pub fn start(settings: Settings, deps: BackendDeps, wake: WakeFn) -> io::Result<BackendHandle> {
        let (jobs, job_rx) = mpsc::channel();
        let (event_tx, events) = mpsc::channel();
        let (done_tx, done) = mpsc::channel();
        let ports = Ports::new(event_tx, jobs.clone(), wake);
        let quitting = Arc::clone(&ports.quitting);
        let launches = Arc::clone(&ports.launches);
        let launch_limit =
            deps.launch_wait + deps.launch_hello_timeout + STOP_REPLY_WAIT + QUIT_WAIT;
        let worker = thread::Builder::new()
            .name("cari-ui-backend".into())
            .spawn(move || {
                Worker::new(settings, deps, ports, job_rx).run();
                let _ = done_tx.send(());
            })?;
        Ok(BackendHandle {
            jobs,
            events,
            current: Arc::new(AtomicBool::new(false)),
            done: Some(done),
            worker: Some(worker),
            quitting,
            launches,
            launch_limit,
        })
    }

    /// Sends a request. A search stops the one before it.
    pub fn send(&mut self, req: Request) {
        if matches!(req, Request::Search(_)) {
            self.current.store(true, Ordering::Relaxed);
            self.current = Arc::new(AtomicBool::new(false));
        }
        let _ = self.jobs.send(Job::Request(req, Arc::clone(&self.current)));
    }

    /// The settings changed in a way that needs the volumes read again
    /// (exclusions); they are already saved.
    pub fn reindex(&self, settings: Settings) {
        let _ = self.jobs.send(Job::Reindex(settings));
    }

    /// Launches the elevated indexer and switches to it (the slow-mode
    /// banner's button). Ignored while a launch is under way.
    pub fn launch_elevated(&self) {
        let _ = self.jobs.send(Job::Launch);
    }

    /// The next event, if any.
    pub fn poll(&self) -> Option<Event> {
        self.events.try_recv().ok()
    }

    /// Waits up to `limit` for the next event (tests).
    pub fn wait(&self, limit: Duration) -> Option<Event> {
        self.events.recv_timeout(limit).ok()
    }
}

impl Drop for BackendHandle {
    /// Stops the worker (local mode saves its indexes; a `Shutdown` sent
    /// last gets [`STOP_REPLY_WAIT`] for its answer). A worker still busy
    /// after [`QUIT_WAIT`] (a load, an indexer that keeps it waiting) is
    /// left to end with the process. While a launch is under way the wait
    /// moves to [`finish_exit`], after the window is gone.
    fn drop(&mut self) {
        self.quitting.store(true, Ordering::SeqCst);
        let _ = self.jobs.send(Job::Quit);
        let Some(done) = self.done.take() else {
            return;
        };
        let launching = || self.launches.load(Ordering::SeqCst) > 0;
        if !launching() {
            if done.recv_timeout(QUIT_WAIT).is_ok() {
                if let Some(w) = self.worker.take() {
                    let _ = w.join();
                }
                return;
            }
            if !launching() {
                return;
            }
        }
        *lock(&PENDING_EXIT) = Some((done, Instant::now() + self.launch_limit));
    }
}

/// A worker still finishing a launch when the window closed: its done
/// signal and the latest time to wait for it.
static PENDING_EXIT: Mutex<Option<(Receiver<()>, Instant)>> = Mutex::new(None);

/// Waits for a worker that was finishing a launch when the window closed
/// (see the module notes on Exit). Call once the window is gone; returns at
/// once when there is none.
pub fn finish_exit() {
    let pending = lock(&PENDING_EXIT).take();
    if let Some((done, until)) = pending {
        log(Level::Info, "waiting for the indexer launch to finish");
        let _ = done.recv_timeout(until.saturating_duration_since(Instant::now()));
    }
}

struct Worker {
    settings: Settings,
    deps: BackendDeps,
    ports: Ports,
    jobs: Receiver<Job>,
    backend: Option<Backend>,
    /// Generation of the newest connection made (or being made).
    generation: u64,
    /// Generation of the connection in use.
    link_gen: u64,
    /// The indexer closed an idle connection; this was its mode. The next
    /// request connects again.
    asleep: Option<Mode>,
    /// When local mode began, and when to look for an indexer next.
    local_since: Instant,
    probe_at: Option<Instant>,
    /// A failed look was logged (once per stay in local mode).
    probe_logged: bool,
    /// A launch from the banner is under way.
    launching: bool,
    /// `Shutdown` was sent to the indexer (Exit): its answer is waited for
    /// before the connection closes.
    stop_sent: bool,
    /// The query of the newest search sent.
    last_query: Option<String>,
    /// The query whose answer came too late once already: when it is late
    /// again, it is not sent again.
    slow_query: Option<String>,
    /// The window closed.
    quit: bool,
}

impl Worker {
    fn new(settings: Settings, deps: BackendDeps, ports: Ports, jobs: Receiver<Job>) -> Worker {
        Worker {
            settings,
            deps,
            ports,
            jobs,
            backend: None,
            generation: 0,
            link_gen: 0,
            asleep: None,
            local_since: Instant::now(),
            probe_at: None,
            probe_logged: false,
            launching: false,
            stop_sent: false,
            last_query: None,
            slow_query: None,
            quit: false,
        }
    }

    fn next_gen(&mut self) -> u64 {
        self.generation += 1;
        self.generation
    }

    fn run(mut self) {
        let generation = self.next_gen();
        let backend =
            Backend::connect_or_start(&self.settings, &self.deps, &self.ports, generation);
        self.link_gen = generation;
        self.ready(backend, false);
        while !self.quit
            && let Some(job) = self.next_job()
        {
            match job {
                Job::Request(req, cancel) => self.request(req, &cancel),
                Job::Reindex(s) => self.reindex(s),
                Job::Launch => self.launch(),
                Job::Launched(r, generation) => self.launched(r, generation),
                Job::Lost(generation, late) if self.is_current(generation) => self.lost(late),
                Job::Idle(generation) if self.is_current(generation) => self.sleep(),
                Job::Lost(..) | Job::Idle(_) => {}
                Job::Reloaded => {
                    if let Some(Backend::Local(local)) = &mut self.backend {
                        local.reloaded();
                    }
                }
                Job::Quit => self.quit = true,
            }
        }
        if self.launching {
            self.wait_for_launch();
        }
        if let Some(b) = self.backend.take() {
            if self.stop_sent
                && let Backend::Pipe(link) = &b
                && !link.drain(STOP_REPLY_WAIT)
            {
                log(Level::Warn, "the indexer did not answer Shutdown in time");
            }
            b.stop();
        }
    }

    /// The window closed while the banner's launch runs: waits for it (it
    /// stops the indexer it started), within the launch's own limits.
    fn wait_for_launch(&mut self) {
        let until = Instant::now()
            + self.deps.launch_wait
            + self.deps.launch_hello_timeout
            + STOP_REPLY_WAIT;
        loop {
            match self
                .jobs
                .recv_timeout(until.saturating_duration_since(Instant::now()))
            {
                // Started just before the window closed: stop it too.
                Ok(Job::Launched(Ok(mut link), _)) => {
                    link.stop_indexer(STOP_REPLY_WAIT);
                    return;
                }
                Ok(Job::Launched(..)) | Err(_) => return,
                Ok(_) => {}
            }
        }
    }

    /// Whether `generation` is the connection in use.
    fn is_current(&self, generation: u64) -> bool {
        generation == self.link_gen && matches!(self.backend, Some(Backend::Pipe(_)))
    }

    /// The next job; in local mode, looks for an indexer while waiting.
    fn next_job(&mut self) -> Option<Job> {
        loop {
            let Some(at) = self.probe_at else {
                return self.jobs.recv().ok();
            };
            match self
                .jobs
                .recv_timeout(at.saturating_duration_since(Instant::now()))
            {
                Ok(job) => return Some(job),
                Err(RecvTimeoutError::Disconnected) => return None,
                Err(RecvTimeoutError::Timeout) => self.probe(),
            }
        }
    }

    fn ready(&mut self, backend: Backend, restart: bool) {
        let mode = backend.mode();
        log(Level::Info, &format!("backend: {mode:?}"));
        self.asleep = None;
        self.probe_logged = false;
        self.probe_at = (mode == Mode::Local).then(|| {
            self.local_since = Instant::now();
            self.local_since + self.deps.probe_fast
        });
        self.backend = Some(backend);
        self.ports.emit(Event::Ready { mode, restart });
    }

    /// Local mode: switches to an indexer that has started since, keeping
    /// the window's search (it is sent again).
    fn probe(&mut self) {
        let now = Instant::now();
        let every = if now.duration_since(self.local_since) < self.deps.probe_fast_for {
            self.deps.probe_fast
        } else {
            self.deps.probe_slow
        };
        self.probe_at = Some(now + every);
        if self.launching || !matches!(self.backend, Some(Backend::Local(_))) {
            return;
        }
        let generation = self.next_gen();
        match reach(&self.deps, &self.ports, generation) {
            Ok(link) => {
                log(Level::Info, "an indexer is running now: leaving local mode");
                if let Some(b) = self.backend.take() {
                    b.stop();
                }
                self.link_gen = generation;
                self.ready(Backend::Pipe(link), true);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) if !self.probe_logged => {
                self.probe_logged = true;
                log(Level::Info, &format!("indexer probe: {e}"));
            }
            Err(_) => {}
        }
    }

    fn request(&mut self, req: Request, cancel: &AtomicBool) {
        if let Request::Search(r) = &req {
            self.last_query = Some(r.query.clone());
        }
        if self.backend.is_none() && self.asleep.is_some() {
            self.wake_up(req);
            return;
        }
        match &mut self.backend {
            Some(Backend::Pipe(link)) => {
                if matches!(req, Request::Shutdown) {
                    self.stop_sent = true;
                }
                // A failed write is noticed by the reader too (the
                // connection is shut here), which reports the loss.
                if let Err(e) = link.send(&req) {
                    log(Level::Warn, &format!("writing to the indexer: {e}"));
                    link.closer.shutdown();
                }
            }
            Some(Backend::Local(local)) => {
                if let Some(resp) = local.answer(req, cancel) {
                    self.ports.emit(Event::Response(resp));
                }
            }
            None => {}
        }
    }

    /// The indexer closed an idle connection: drops it quietly.
    fn sleep(&mut self) {
        if let Some(b) = self.backend.take() {
            self.asleep = Some(b.mode());
            b.stop();
        }
    }

    /// A request after an idle close: connects again and sends it. A page
    /// belongs to the old connection's search, so the window is told to
    /// search again instead. If the indexer is gone, as after a loss.
    fn wake_up(&mut self, req: Request) {
        let was = self.asleep.take();
        let generation = self.next_gen();
        match reach(&self.deps, &self.ports, generation) {
            Ok(link) => {
                self.link_gen = generation;
                let mode = Backend::Pipe(link);
                if matches!(req, Request::Page { .. }) || Some(mode.mode()) != was {
                    self.ready(mode, true);
                } else {
                    self.backend = Some(mode);
                    self.request(req, &AtomicBool::new(false));
                }
            }
            Err(e) => {
                log(Level::Warn, &format!("indexer gone while idle: {e}"));
                self.reconnect(true);
            }
        }
    }

    fn reindex(&mut self, settings: Settings) {
        self.settings = settings.clone();
        match &mut self.backend {
            Some(Backend::Pipe(_)) => self.request(Request::Reindex, &AtomicBool::new(false)),
            Some(Backend::Local(local)) => local.reindex(settings),
            None if self.asleep.is_some() => {
                self.request(Request::Reindex, &AtomicBool::new(false));
            }
            None => {}
        }
    }

    /// The connection broke (`late`: shut for a late answer). Connects
    /// again and has the window send its search again, except when the
    /// same search was late twice running: then the window is told, and
    /// the search is not sent again (it would only be late again, for
    /// ever).
    fn lost(&mut self, late: bool) {
        let again = late && self.last_query.is_some() && self.slow_query == self.last_query;
        if again {
            log(
                Level::Warn,
                "the same search was too slow twice: not sent again",
            );
            self.slow_query = None;
            self.ports.emit(Event::Problem(Problem::SearchTooSlow));
        } else if late {
            self.slow_query = self.last_query.clone();
        } else {
            self.slow_query = None;
        }
        self.reconnect(!again);
    }

    /// The pipe broke: connects again, or switches to local mode. With
    /// `restart`, the window sends its search again.
    fn reconnect(&mut self, restart: bool) {
        self.ports.emit(Event::Lost);
        self.asleep = None;
        if let Some(b) = self.backend.take() {
            b.stop();
        }
        for attempt in 0..RETRIES {
            if attempt > 0 && !self.pause(self.deps.retry_every) {
                self.quit = true;
                return;
            }
            let generation = self.next_gen();
            match reach(&self.deps, &self.ports, generation) {
                Ok(link) => {
                    self.link_gen = generation;
                    self.ready(Backend::Pipe(link), restart);
                    return;
                }
                Err(e) => log(
                    Level::Info,
                    &format!("indexer attempt {}: {e}", attempt + 1),
                ),
            }
        }
        let local = LocalIndex::start(&self.settings, &self.deps, &self.ports);
        self.ready(Backend::Local(local), restart);
    }

    /// Waits `d`, dropping requests (the search is sent again once a
    /// backend is ready). `false` when the window closed.
    fn pause(&mut self, d: Duration) -> bool {
        let until = Instant::now() + d;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match self.jobs.recv_timeout(left) {
                Ok(Job::Quit) | Err(RecvTimeoutError::Disconnected) => return false,
                Ok(Job::Reindex(s)) => self.settings = s,
                // A launch that ends now is dropped; the window waits for
                // the coming Ready.
                Ok(Job::Launched(..)) => self.launching = false,
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => return true,
            }
        }
    }

    /// The banner's button: launches the elevated indexer on a thread of
    /// its own (UAC and the indexer's first answer take a while), so local
    /// searches go on meanwhile. One launch at a time.
    fn launch(&mut self) {
        let mode = self.backend.as_ref().map(Backend::mode);
        if self.launching || !matches!(mode, Some(Mode::Local | Mode::Slow)) {
            return;
        }
        self.launching = true;
        self.ports.emit(Event::Launching);
        let deps = self.deps.clone();
        let ports = self.ports.clone();
        let generation = self.next_gen();
        let guard = ports.launch_guard();
        let spawned = thread::Builder::new()
            .name("cari-ui-launch".into())
            .spawn(move || {
                let _launching = guard;
                let r = match (deps.launch_indexer_elevated)() {
                    Ok(LaunchOutcome::Started(process)) => {
                        launched(&deps, &ports, generation, &process)
                    }
                    Ok(LaunchOutcome::Refused) => Err(LaunchProblem::Refused),
                    Err(e) => Err(LaunchProblem::Failed(e.to_string())),
                };
                let _ = ports.jobs.send(Job::Launched(r, generation));
            });
        if let Err(e) = spawned {
            self.launching = false;
            self.ports
                .emit(Event::LaunchFailed(LaunchProblem::Failed(e.to_string())));
        }
    }

    /// A launch ended: switches to the indexer it started, or says why not.
    fn launched(&mut self, r: Result<Link, LaunchProblem>, generation: u64) {
        self.launching = false;
        let was_pipe = matches!(self.backend, Some(Backend::Pipe(_)));
        let problem = match r {
            // From a non-elevated indexer, only an elevated one helps.
            Ok(link) if link.is_alive() && (link.elevated || !was_pipe) => {
                if let Some(b) = self.backend.take() {
                    b.stop();
                }
                self.link_gen = generation;
                self.ready(Backend::Pipe(link), true);
                return;
            }
            Ok(_) => LaunchProblem::NoAnswer,
            Err(p) => p,
        };
        self.ports.emit(Event::LaunchFailed(problem));
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::AtomicU32;

    use cari_ipc::pipe::PipeServer;
    use cari_ipc::proto::{HitRow, Lang, SearchReq, SortKey};

    use super::*;

    /// A unique temp folder, removed on drop.
    struct Temp(PathBuf);

    impl Temp {
        fn new(tag: &str) -> Temp {
            static N: AtomicU32 = AtomicU32::new(0);
            let p = std::env::temp_dir().join(format!(
                "cari-ui-backend-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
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

    /// A folder with three "laporan" files and its data folder.
    fn tree(tag: &str) -> (Temp, Temp) {
        let root = Temp::new(&format!("{tag}-root"));
        let data = Temp::new(&format!("{tag}-data"));
        for name in [
            "laporan-a.txt",
            "laporan-b.txt",
            "Laporan C.docx",
            "nota.txt",
        ] {
            std::fs::write(root.0.join(name), b"x").unwrap();
        }
        (root, data)
    }

    /// Local mode over `root` only: no real volume is ever looked at.
    fn local_loader(root: &Path, data: &Path, loads: Arc<AtomicU32>) -> LoadLocalFn {
        let root = root.to_path_buf();
        let data = data.to_path_buf();
        Arc::new(move |_s: &Settings, _rescan: bool, _: &AtomicBool| {
            loads.fetch_add(1, Ordering::SeqCst);
            let (volumes, errors) = load::load_roots_in(&data, std::slice::from_ref(&root), false);
            assert!(errors.is_empty(), "{errors:?}");
            let roots: Vec<String> = volumes
                .iter()
                .map(|v| v.index.info().root.clone())
                .collect();
            Ok(LocalParts {
                volumes,
                index_dir: data.clone(),
                live: LiveConfig {
                    volumes_fn: Some(Arc::new(move || roots.clone())),
                    ..LiveConfig::default()
                },
                masks: PrivacyMasks::with_paths(|_, _| cari_win::HiddenPaths::default()),
                hold: None,
            })
        })
    }

    fn pipe_name(tag: &str) -> String {
        static N: AtomicU32 = AtomicU32::new(0);
        format!(
            r"\\.\pipe\cari-ui-backend-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        )
    }

    thread_local! {
        /// UAC prompts asked for on this thread (the tests that count them
        /// call `connect_or_start` on their own thread).
        static LAUNCHES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }

    fn launches() -> u32 {
        LAUNCHES.with(std::cell::Cell::get)
    }

    fn count_launch_refused() -> io::Result<LaunchOutcome> {
        LAUNCHES.with(|n| n.set(n.get() + 1));
        Ok(LaunchOutcome::Refused)
    }

    fn admin() -> bool {
        true
    }

    fn deps(pipe: &str, load_local: LoadLocalFn) -> BackendDeps {
        BackendDeps {
            is_admin_member: not_admin,
            launch_indexer_elevated: cannot_launch,
            connect: Arc::new(PipeClient::connect),
            load_local,
            pipe_name: pipe.to_string(),
            client_sid: cari_win::current_user_sid().unwrap(),
            may_launch: true,
            retry_every: Duration::from_millis(50),
            launch_wait: Duration::from_millis(300),
            hello_timeout: Duration::from_secs(5),
            launch_hello_timeout: Duration::from_secs(5),
            reply_timeout: Duration::from_secs(5),
            probe_fast: Duration::from_millis(100),
            probe_fast_for: Duration::from_secs(1),
            probe_slow: Duration::from_millis(300),
            user_log: None,
        }
    }

    fn ports() -> (Ports, Receiver<Event>, Receiver<Job>) {
        let (events, event_rx) = mpsc::channel();
        let (jobs, job_rx) = mpsc::channel();
        let ports = Ports::new(events, jobs, Arc::new(|| {}));
        (ports, event_rx, job_rx)
    }

    fn search(seq: u64, query: &str) -> Request {
        Request::Search(SearchReq {
            seq,
            query: query.to_string(),
            page: 100,
            sort: SortKey::Name,
            descending: false,
            show_all: false,
            show_system: false,
            lang: Lang::En,
        })
    }

    /// Events until one matches `want` (within `limit`).
    fn until(h: &BackendHandle, limit: Duration, want: impl Fn(&Event) -> bool) -> Vec<Event> {
        let deadline = Instant::now() + limit;
        let mut seen = Vec::new();
        while let Some(e) = h.wait(deadline.saturating_duration_since(Instant::now())) {
            let done = want(&e);
            seen.push(e);
            if done {
                return seen;
            }
        }
        panic!("not seen within {limit:?}: {seen:?}");
    }

    fn rows_of(e: &Event) -> Option<(u64, Vec<String>)> {
        match e {
            Event::Response(Response::Results { seq, rows, .. }) => {
                Some((*seq, rows.iter().map(|r| r.path.clone()).collect()))
            }
            _ => None,
        }
    }

    #[test]
    fn backend_local_when_no_indexer_and_not_admin() {
        let (root, data) = tree("local");
        let loads = Arc::new(AtomicU32::new(0));
        let mut d = deps(
            &pipe_name("none"),
            local_loader(&root.0, &data.0, Arc::clone(&loads)),
        );
        d.launch_indexer_elevated = count_launch_refused;
        let (ports, _events, _jobs) = ports();
        let before = launches();
        let b = Backend::connect_or_start(&Settings::default(), &d, &ports, 1);
        assert_eq!(b.mode(), Mode::Local);
        assert_eq!(loads.load(Ordering::SeqCst), 1);
        assert_eq!(launches(), before, "not an admin: no UAC");
        let Backend::Local(local) = &b else {
            unreachable!()
        };
        let Some(Response::Results { rows, total, .. }) =
            local.answer(search(1, "laporan"), &AtomicBool::new(false))
        else {
            panic!("no results");
        };
        assert_eq!(total, 3);
        assert_eq!(rows.len(), 3);
        b.stop();
    }

    #[test]
    fn admin_launches_and_falls_back_to_local_when_refused() {
        let (root, data) = tree("refused");
        let loads = Arc::new(AtomicU32::new(0));
        let mut d = deps(
            &pipe_name("none"),
            local_loader(&root.0, &data.0, Arc::clone(&loads)),
        );
        d.is_admin_member = admin;
        d.launch_indexer_elevated = count_launch_refused;
        let (ports, _events, _jobs) = ports();
        let before = launches();
        let b = Backend::connect_or_start(&Settings::default(), &d, &ports, 1);
        assert_eq!(b.mode(), Mode::Local);
        assert!(launches() > before, "UAC was asked");
        b.stop();

        // With a test pipe, never.
        d.may_launch = false;
        let before = launches();
        let b = Backend::connect_or_start(&Settings::default(), &d, &ports, 1);
        assert_eq!(b.mode(), Mode::Local);
        assert_eq!(launches(), before);
        b.stop();
    }

    #[test]
    fn a_busy_indexer_is_not_launched_again() {
        let (root, data) = tree("busy");
        let pipe = pipe_name("busy");
        let sid = cari_win::current_user_sid().unwrap();
        let server = PipeServer::bind(&pipe, &sid).unwrap();
        // Its one listening instance taken and not accepted: busy.
        let _held = PipeClient::connect_unchecked(&pipe, Duration::from_secs(1)).unwrap();
        let mut d = deps(
            &pipe,
            local_loader(&root.0, &data.0, Arc::new(AtomicU32::new(0))),
        );
        d.is_admin_member = admin;
        d.launch_indexer_elevated = count_launch_refused;
        let (ports, _events, _jobs) = ports();
        let before = launches();
        let b = Backend::connect_or_start(&Settings::default(), &d, &ports, 1);
        assert_eq!(b.mode(), Mode::Local);
        assert_eq!(launches(), before, "busy is not gone: no UAC");
        b.stop();
        drop(server);
    }

    #[test]
    fn stopping_local_mode_cancels_a_reload_instead_of_waiting() {
        let (root, data) = tree("cancel");
        let seen_cancel = Arc::new(AtomicBool::new(false));
        let plain = local_loader(&root.0, &data.0, Arc::new(AtomicU32::new(0)));
        let load: LoadLocalFn = {
            let seen_cancel = Arc::clone(&seen_cancel);
            Arc::new(move |s: &Settings, rescan: bool, cancel: &AtomicBool| {
                if rescan {
                    // A walk that only ends when told to.
                    let started = Instant::now();
                    while !cancel.load(Ordering::SeqCst) {
                        assert!(started.elapsed() < Duration::from_secs(20));
                        thread::sleep(Duration::from_millis(10));
                    }
                    seen_cancel.store(true, Ordering::SeqCst);
                    return Err(io::Error::other("cancelled"));
                }
                plain(s, rescan, cancel)
            })
        };
        let d = deps(&pipe_name("none"), load);
        let (ports, _events, _jobs) = ports();
        let Backend::Local(mut local) =
            Backend::connect_or_start(&Settings::default(), &d, &ports, 1)
        else {
            panic!("local mode expected");
        };
        local.reindex(Settings::default());
        thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        local.stop();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "stop waited for the reload: {:?}",
            started.elapsed()
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !seen_cancel.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "the reload was never told to stop"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_search_late_twice_is_not_sent_again() {
        let pipe = pipe_name("slow");
        let connections = Arc::new(AtomicU32::new(0));
        let server = {
            let connections = Arc::clone(&connections);
            fake(&pipe, 3, move |_, conn| {
                connections.fetch_add(1, Ordering::SeqCst);
                // Hello is answered; a search never is.
                while let Ok(req) = read_frame::<_, Request>(conn, MAX_REQUEST) {
                    if let Request::Hello { .. } = req
                        && write_frame(conn, &hello(true), MAX_RESPONSE).is_err()
                    {
                        return;
                    }
                }
            })
        };
        let mut d = deps(
            &pipe,
            Arc::new(|_: &Settings, _, _: &AtomicBool| panic!("no local mode")),
        );
        d.reply_timeout = Duration::from_millis(300);
        let mut h = BackendHandle::start(Settings::default(), d, Arc::new(|| {})).unwrap();
        let ready = |restart: bool| move |e: &Event| matches!(e, Event::Ready { restart: r, .. } if *r == restart);
        until(&h, Duration::from_secs(10), ready(false));
        h.send(search(1, "lambat"));
        until(&h, Duration::from_secs(10), ready(true));
        // The window sends its search again, as UiState::restart does.
        h.send(search(2, "lambat"));
        let seen = until(&h, Duration::from_secs(10), ready(false));
        assert!(
            seen.contains(&Event::Problem(Problem::SearchTooSlow)),
            "{seen:?}"
        );
        // Nothing more: no third try.
        assert!(h.wait(Duration::from_millis(800)).is_none());
        assert_eq!(connections.load(Ordering::SeqCst), 3);
        drop(h);
        server.join().unwrap();
    }

    /// A pipe server in this process. Each connection is handed to
    /// `serve`; the server stops after `connections` of them.
    fn fake(
        name: &str,
        connections: usize,
        serve: impl Fn(usize, &mut PipeConn) + Send + 'static,
    ) -> JoinHandle<()> {
        let sid = cari_win::current_user_sid().unwrap();
        let server = PipeServer::bind(name, &sid).unwrap();
        thread::spawn(move || {
            for n in 0..connections {
                let Ok((mut conn, _)) = server.accept() else {
                    return;
                };
                serve(n, &mut conn);
            }
        })
    }

    fn hello(elevated: bool) -> Response {
        Response::Hello {
            version: PROTO_VERSION,
            elevated,
            pid: 1,
        }
    }

    fn row(path: &str) -> HitRow {
        HitRow {
            path: path.to_string(),
            name_start: 3,
            size: 1,
            mtime: 0,
            ctime: 0,
            is_dir: false,
            stale: false,
        }
    }

    #[test]
    fn exit_waits_for_the_answer_to_shutdown() {
        let pipe = pipe_name("exitwait");
        let (written_tx, written) = mpsc::channel();
        let server = fake(&pipe, 1, move |_, conn| {
            while let Ok(req) = read_frame::<_, Request>(conn, MAX_REQUEST) {
                let resp = match req {
                    Request::Hello { .. } => hello(true),
                    Request::Shutdown => {
                        // A slow answer: the window must still be there.
                        thread::sleep(Duration::from_millis(300));
                        let ok = write_frame(conn, &Response::Ok, MAX_RESPONSE).is_ok();
                        let _ = written_tx.send(ok);
                        return;
                    }
                    _ => Response::Ok,
                };
                if write_frame(conn, &resp, MAX_RESPONSE).is_err() {
                    return;
                }
            }
        });
        let d = deps(
            &pipe,
            Arc::new(|_: &Settings, _, _: &AtomicBool| panic!("no local mode")),
        );
        let mut h = BackendHandle::start(Settings::default(), d, Arc::new(|| {})).unwrap();
        until(&h, Duration::from_secs(10), |e| {
            matches!(
                e,
                Event::Ready {
                    mode: Mode::Fast,
                    ..
                }
            )
        });
        h.send(Request::Shutdown);
        drop(h);
        assert_eq!(
            written.recv_timeout(Duration::from_secs(5)),
            Ok(true),
            "the connection closed before the indexer answered Shutdown"
        );
        server.join().unwrap();
    }

    /// An indexer of another version: it answers Hello with its own
    /// version, and on the next connection answers a Shutdown sent without
    /// a Hello with `answer`.
    fn other_version(pipe: &str, answer: Response) -> JoinHandle<()> {
        fake(pipe, 2, move |n, conn| {
            let Ok(req) = read_frame::<_, Request>(conn, MAX_REQUEST) else {
                return;
            };
            let resp = match (n, req) {
                (0, Request::Hello { .. }) => Response::Hello {
                    version: PROTO_VERSION + 1,
                    elevated: true,
                    pid: 1,
                },
                (1, Request::Shutdown) => answer.clone(),
                (_, other) => panic!("unexpected request on connection {n}: {other:?}"),
            };
            let _ = write_frame(conn, &resp, MAX_RESPONSE);
        })
    }

    fn old_indexer_problem(events: &Receiver<Event>) -> Option<bool> {
        events.try_iter().find_map(|e| match e {
            Event::Problem(Problem::OldIndexer { stopped }) => Some(stopped),
            _ => None,
        })
    }

    #[test]
    fn an_indexer_of_another_version_is_stopped_and_named() {
        let (root, data) = tree("oldstop");
        let pipe = pipe_name("oldstop");
        let server = other_version(&pipe, Response::Ok);
        let loads = Arc::new(AtomicU32::new(0));
        let d = deps(&pipe, local_loader(&root.0, &data.0, Arc::clone(&loads)));
        let (ports, events, _jobs) = ports();
        let b = Backend::connect_or_start(&Settings::default(), &d, &ports, 1);
        assert_eq!(old_indexer_problem(&events), Some(true));
        server.join().unwrap();
        assert!(
            !cari_ipc::pipe::pipe_exists(&pipe).unwrap(),
            "the old indexer's pipe is gone"
        );
        assert_eq!(b.mode(), Mode::Local, "not an admin: no launch");
        b.stop();
    }

    #[test]
    fn an_indexer_of_another_version_that_refuses_is_named() {
        let (root, data) = tree("oldrefuse");
        let pipe = pipe_name("oldrefuse");
        let server = other_version(
            &pipe,
            Response::Error {
                seq: 0,
                message: "Hello expected first".into(),
            },
        );
        let loads = Arc::new(AtomicU32::new(0));
        let d = deps(&pipe, local_loader(&root.0, &data.0, Arc::clone(&loads)));
        let (ports, events, _jobs) = ports();
        let b = Backend::connect_or_start(&Settings::default(), &d, &ports, 1);
        assert_eq!(old_indexer_problem(&events), Some(false));
        server.join().unwrap();
        assert_eq!(b.mode(), Mode::Local);
        b.stop();
    }

    /// The user log the failing launch below writes to.
    static FAILING_LOG: Mutex<Option<PathBuf>> = Mutex::new(None);

    /// A "launch" whose process exits at once with 3, after logging why as
    /// the indexer does.
    fn launch_that_fails() -> io::Result<LaunchOutcome> {
        let child = std::process::Command::new("cmd")
            .args(["/c", "ping -n 2 127.0.0.1 >nul & exit 3"])
            .stdout(std::process::Stdio::null())
            .spawn()?;
        if let Some(path) = lock(&FAILING_LOG).as_ref() {
            let line = cari_engine::paths::fatal_line(child.id(), "cannot create the pipe x");
            std::fs::write(path, format!("older line\r\n{line}\r\n"))?;
        }
        Ok(LaunchOutcome::Started(Launched::from_child(child)))
    }

    #[test]
    fn a_launched_indexer_that_exits_at_once_says_why() {
        let (root, data) = tree("exits");
        let log_file = data.0.join(cari_engine::paths::USER_LOG_FILE);
        *lock(&FAILING_LOG) = Some(log_file.clone());
        let mut d = deps(
            &pipe_name("exits"),
            local_loader(&root.0, &data.0, Arc::new(AtomicU32::new(0))),
        );
        d.is_admin_member = admin;
        d.launch_indexer_elevated = launch_that_fails;
        d.launch_wait = Duration::from_secs(20);
        d.user_log = Some(log_file);
        let (ports, events, _jobs) = ports();
        let started = Instant::now();
        let b = Backend::connect_or_start(&Settings::default(), &d, &ports, 1);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "waited the whole launch wait: {:?}",
            started.elapsed()
        );
        let problem = events.try_iter().find_map(|e| match e {
            Event::LaunchFailed(p) => Some(p),
            _ => None,
        });
        assert_eq!(
            problem,
            Some(LaunchProblem::Exited {
                code: 3,
                reason: Some("cannot create the pipe x".into()),
            })
        );
        assert_eq!(b.mode(), Mode::Local);
        b.stop();
    }

    fn launch_started() -> io::Result<LaunchOutcome> {
        Ok(LaunchOutcome::Started(Launched::untracked()))
    }

    #[test]
    fn exit_during_the_launch_wait_stops_the_launched_indexer() {
        let pipe = pipe_name("exitlaunch");
        let (got_tx, got) = mpsc::channel();
        let server = fake(&pipe, 1, move |_, conn| {
            // A fresh indexer answers Hello only once its volumes are read.
            let Ok(Request::Hello { .. }) = read_frame::<_, Request>(conn, MAX_REQUEST) else {
                return;
            };
            thread::sleep(Duration::from_millis(800));
            if write_frame(conn, &hello(true), MAX_RESPONSE).is_err() {
                return;
            }
            if let Ok(req) = read_frame::<_, Request>(conn, MAX_REQUEST) {
                let _ = write_frame(conn, &Response::Ok, MAX_RESPONSE);
                let _ = got_tx.send(req);
            }
        });
        let mut d = deps(
            &pipe,
            Arc::new(|_: &Settings, _, _: &AtomicBool| panic!("no local mode")),
        );
        d.is_admin_member = admin;
        d.launch_indexer_elevated = launch_started;
        // No indexer at first; the launched one opens the pipe.
        let calls = Arc::new(AtomicU32::new(0));
        d.connect = Arc::new(move |name: &str, wait: Duration| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(io::Error::new(io::ErrorKind::NotFound, "not running"))
            } else {
                PipeClient::connect(name, wait)
            }
        });
        let h = BackendHandle::start(Settings::default(), d, Arc::new(|| {})).unwrap();
        thread::sleep(Duration::from_millis(300));
        let started = Instant::now();
        drop(h);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "closing the window must not wait for the launch"
        );
        finish_exit();
        assert_eq!(
            got.recv_timeout(Duration::from_secs(5)),
            Ok(Request::Shutdown),
            "the launched indexer was not told to stop"
        );
        server.join().unwrap();
    }

    /// Answers Hello and searches (one fixed row) until the client leaves.
    fn indexer_like(conn: &mut PipeConn, path: &str) {
        while let Ok(req) = read_frame::<_, Request>(conn, MAX_REQUEST) {
            let resp = match req {
                Request::Hello { .. } => hello(true),
                Request::Search(r) => Response::Results {
                    seq: r.seq,
                    offset: 0,
                    next_offset: 1,
                    total: 1,
                    rows: vec![row(path)],
                    suggestions: Vec::new(),
                    elapsed_ms: 1,
                    indexed: 1,
                    stale: false,
                },
                _ => Response::Ok,
            };
            if write_frame(conn, &resp, MAX_RESPONSE).is_err() {
                return;
            }
        }
    }

    #[test]
    fn backend_switches_to_local_after_pipe_loss() {
        let (root, data) = tree("loss");
        let pipe = pipe_name("loss");
        // Answers the Hello and one search, reads a second search and hangs
        // up without answering; no one listens after that.
        let server = fake(&pipe, 1, |_, conn| {
            for _ in 0..2 {
                let Ok(req) = read_frame::<_, Request>(conn, MAX_REQUEST) else {
                    return;
                };
                let resp = match req {
                    Request::Search(r) => Response::Results {
                        seq: r.seq,
                        offset: 0,
                        next_offset: 1,
                        total: 1,
                        rows: vec![row(r"C:\pipe\laporan.txt")],
                        suggestions: Vec::new(),
                        elapsed_ms: 1,
                        indexed: 1,
                        stale: false,
                    },
                    _ => hello(false),
                };
                write_frame(conn, &resp, MAX_RESPONSE).unwrap();
            }
            let _ = read_frame::<_, Request>(conn, MAX_REQUEST);
        });
        let loads = Arc::new(AtomicU32::new(0));
        let d = deps(&pipe, local_loader(&root.0, &data.0, Arc::clone(&loads)));
        let mut h = BackendHandle::start(Settings::default(), d, Arc::new(|| {})).unwrap();
        let seen = until(&h, Duration::from_secs(10), |e| {
            matches!(e, Event::Ready { .. })
        });
        assert_eq!(
            seen.last(),
            Some(&Event::Ready {
                mode: Mode::Slow,
                restart: false
            })
        );
        h.send(search(1, "laporan"));
        let seen = until(&h, Duration::from_secs(10), |e| rows_of(e).is_some());
        assert_eq!(
            rows_of(seen.last().unwrap()),
            Some((1, vec![r"C:\pipe\laporan.txt".to_string()]))
        );

        // The server hangs up on this one: lost, three attempts, then
        // local mode.
        let started = Instant::now();
        h.send(search(2, "laporan"));
        server.join().unwrap();
        let seen = until(&h, Duration::from_secs(20), |e| {
            matches!(e, Event::Ready { .. })
        });
        assert!(seen.contains(&Event::Lost), "{seen:?}");
        assert_eq!(
            seen.last(),
            Some(&Event::Ready {
                mode: Mode::Local,
                restart: true
            })
        );
        // Two pauses between the three attempts.
        assert!(started.elapsed() >= Duration::from_millis(100));
        assert_eq!(loads.load(Ordering::SeqCst), 1);

        h.send(search(3, "laporan"));
        let seen = until(&h, Duration::from_secs(10), |e| rows_of(e).is_some());
        let (seq, rows) = rows_of(seen.last().unwrap()).unwrap();
        assert_eq!(seq, 3);
        assert_eq!(rows.len(), 3, "{rows:?}");
    }

    #[test]
    fn backend_reconnects_when_the_indexer_comes_back() {
        let (root, data) = tree("back");
        let pipe = pipe_name("back");
        // First connection: Hello, then hang up on the first search.
        // Second: a full indexer.
        let server = fake(&pipe, 2, |n, conn| {
            if n == 0 {
                let _ = read_frame::<_, Request>(conn, MAX_REQUEST);
                write_frame(conn, &hello(true), MAX_RESPONSE).unwrap();
                let _ = read_frame::<_, Request>(conn, MAX_REQUEST);
            } else {
                indexer_like(conn, r"C:\back\laporan.txt");
            }
        });
        let loads = Arc::new(AtomicU32::new(0));
        let d = deps(&pipe, local_loader(&root.0, &data.0, Arc::clone(&loads)));
        let mut h = BackendHandle::start(Settings::default(), d, Arc::new(|| {})).unwrap();
        until(&h, Duration::from_secs(10), |e| {
            *e == Event::Ready {
                mode: Mode::Fast,
                restart: false,
            }
        });
        h.send(search(4, "laporan"));
        let seen = until(&h, Duration::from_secs(10), |e| {
            matches!(e, Event::Ready { .. })
        });
        assert!(seen.contains(&Event::Lost));
        assert_eq!(
            seen.last(),
            Some(&Event::Ready {
                mode: Mode::Fast,
                restart: true
            })
        );
        assert_eq!(loads.load(Ordering::SeqCst), 0, "never went local");
        h.send(search(5, "laporan"));
        let seen = until(&h, Duration::from_secs(10), |e| rows_of(e).is_some());
        assert_eq!(rows_of(seen.last().unwrap()).unwrap().0, 5);
        drop(h);
        server.join().unwrap();
    }

    #[test]
    fn a_hung_indexer_is_dropped_after_the_reply_timeout() {
        let (root, data) = tree("hung");
        let pipe = pipe_name("hung");
        let server = fake(&pipe, 1, |_, conn| {
            let _ = read_frame::<_, Request>(conn, MAX_REQUEST);
            write_frame(conn, &hello(true), MAX_RESPONSE).unwrap();
            // Reads the search, never answers, until the client leaves.
            while read_frame::<_, Request>(conn, MAX_REQUEST).is_ok() {}
        });
        let loads = Arc::new(AtomicU32::new(0));
        let mut d = deps(&pipe, local_loader(&root.0, &data.0, Arc::clone(&loads)));
        d.reply_timeout = Duration::from_millis(300);
        let mut h = BackendHandle::start(Settings::default(), d, Arc::new(|| {})).unwrap();
        until(&h, Duration::from_secs(10), |e| {
            matches!(e, Event::Ready { .. })
        });
        let sent = Instant::now();
        h.send(search(1, "laporan"));
        let seen = until(&h, Duration::from_secs(10), |e| {
            matches!(e, Event::Ready { .. })
        });
        assert!(sent.elapsed() >= Duration::from_millis(300));
        assert!(seen.contains(&Event::Lost));
        assert_eq!(
            seen.last(),
            Some(&Event::Ready {
                mode: Mode::Local,
                restart: true
            })
        );
        drop(h);
        server.join().unwrap();
    }

    #[test]
    fn an_indexer_of_another_version_means_local_mode() {
        let (root, data) = tree("old");
        let pipe = pipe_name("old");
        let server = fake(&pipe, 1, |_, conn| {
            let _ = read_frame::<_, Request>(conn, MAX_REQUEST);
            let old = Response::Hello {
                version: PROTO_VERSION + 1,
                elevated: true,
                pid: 1,
            };
            let _ = write_frame(conn, &old, MAX_RESPONSE);
            let _ = read_frame::<_, Request>(conn, MAX_REQUEST);
        });
        let loads = Arc::new(AtomicU32::new(0));
        let mut d = deps(&pipe, local_loader(&root.0, &data.0, Arc::clone(&loads)));
        d.is_admin_member = admin;
        d.launch_indexer_elevated = count_launch_refused;
        let (ports, _events, _jobs) = ports();
        let before = launches();
        let b = Backend::connect_or_start(&Settings::default(), &d, &ports, 1);
        assert_eq!(b.mode(), Mode::Local);
        assert_eq!(launches(), before, "an indexer runs: no launch");
        b.stop();
        server.join().unwrap();
    }

    #[test]
    fn a_newer_local_search_skips_the_older_one() {
        let (root, data) = tree("cancel");
        let loads = Arc::new(AtomicU32::new(0));
        let d = deps(&pipe_name("none"), local_loader(&root.0, &data.0, loads));
        let mut h = BackendHandle::start(Settings::default(), d, Arc::new(|| {})).unwrap();
        // Sent before the backend is ready: the first is stale by the time
        // it is served.
        h.send(search(1, "laporan"));
        h.send(search(2, "nota"));
        let seen = until(&h, Duration::from_secs(10), |e| {
            matches!(e, Event::Response(Response::Results { seq: 2, .. }))
        });
        assert!(seen.iter().any(|e| matches!(
            e,
            Event::Response(Response::Error { seq: 1, message }) if message.is_empty()
        )));
        assert!(
            !seen
                .iter()
                .any(|e| matches!(e, Event::Response(Response::Results { seq: 1, .. })))
        );
    }
    #[test]
    fn an_idle_close_is_not_a_loss_and_the_next_search_reconnects() {
        let (root, data) = tree("idle");
        let pipe = pipe_name("idle");
        // First connection: Hello, then the indexer's idle limit closes it
        // with nothing asked. Second: a full indexer.
        let server = fake(&pipe, 2, |n, conn| {
            if n == 0 {
                let _ = read_frame::<_, Request>(conn, MAX_REQUEST);
                write_frame(conn, &hello(true), MAX_RESPONSE).unwrap();
            } else {
                indexer_like(conn, r"C:\idle\laporan.txt");
            }
        });
        let loads = Arc::new(AtomicU32::new(0));
        let d = deps(&pipe, local_loader(&root.0, &data.0, Arc::clone(&loads)));
        let mut h = BackendHandle::start(Settings::default(), d, Arc::new(|| {})).unwrap();
        until(&h, Duration::from_secs(10), |e| {
            *e == Event::Ready {
                mode: Mode::Fast,
                restart: false,
            }
        });
        // Closed quietly: nothing for the window.
        assert_eq!(h.wait(Duration::from_millis(500)), None);

        h.send(search(1, "laporan"));
        let seen = until(&h, Duration::from_secs(10), |e| rows_of(e).is_some());
        assert!(
            !seen
                .iter()
                .any(|e| matches!(e, Event::Lost | Event::Ready { .. })),
            "{seen:?}"
        );
        assert_eq!(
            rows_of(seen.last().unwrap()),
            Some((1, vec![r"C:\idle\laporan.txt".to_string()]))
        );
        assert_eq!(loads.load(Ordering::SeqCst), 0, "never went local");
        drop(h);
        server.join().unwrap();
    }

    #[test]
    fn local_mode_switches_to_an_indexer_that_starts_later() {
        let (root, data) = tree("probe");
        let pipe = pipe_name("probe");
        let loads = Arc::new(AtomicU32::new(0));
        let d = deps(&pipe, local_loader(&root.0, &data.0, Arc::clone(&loads)));
        let mut h = BackendHandle::start(Settings::default(), d, Arc::new(|| {})).unwrap();
        until(&h, Duration::from_secs(10), |e| {
            *e == Event::Ready {
                mode: Mode::Local,
                restart: false,
            }
        });
        // Some probes find nothing first.
        thread::sleep(Duration::from_millis(250));
        let server = fake(&pipe, 1, |_, conn| {
            indexer_like(conn, r"C:\probe\laporan.txt");
        });
        until(&h, Duration::from_secs(10), |e| {
            *e == Event::Ready {
                mode: Mode::Fast,
                restart: true,
            }
        });
        h.send(search(1, "laporan"));
        let seen = until(&h, Duration::from_secs(10), |e| rows_of(e).is_some());
        assert_eq!(
            rows_of(seen.last().unwrap()),
            Some((1, vec![r"C:\probe\laporan.txt".to_string()]))
        );
        assert_eq!(loads.load(Ordering::SeqCst), 1, "loaded once, at start");
        drop(h);
        server.join().unwrap();
    }

    /// Permits for the loader's rescans.
    #[derive(Default)]
    struct Gate {
        permits: Mutex<u32>,
        open: std::sync::Condvar,
    }

    #[test]
    fn local_reindex_rescans_and_keeps_the_latest_settings() {
        let (root, data) = tree("reindex");
        let sub = root.0.join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("rahsia.txt"), b"x").unwrap();
        let gate = Arc::new(Gate::default());
        let rescans = Arc::new(Mutex::new(Vec::<bool>::new()));
        let finished = Arc::new(AtomicU32::new(0));
        let load: LoadLocalFn = {
            let (root, data) = (root.0.clone(), data.0.clone());
            let (gate, rescans, finished) = (
                Arc::clone(&gate),
                Arc::clone(&rescans),
                Arc::clone(&finished),
            );
            Arc::new(move |s: &Settings, rescan: bool, _: &AtomicBool| {
                lock(&rescans).push(rescan);
                if rescan {
                    let mut p = lock(&gate.permits);
                    while *p == 0 {
                        p = gate.open.wait(p).unwrap();
                    }
                    *p -= 1;
                }
                load::set_exclusions(load::exclusions_of(s));
                let (volumes, errors) =
                    load::load_roots_in(&data, std::slice::from_ref(&root), rescan);
                assert!(errors.is_empty(), "{errors:?}");
                finished.fetch_add(1, Ordering::SeqCst);
                Ok(LocalParts {
                    volumes,
                    index_dir: data.clone(),
                    live: LiveConfig {
                        volumes_fn: Some(Arc::new(Vec::new)),
                        ..LiveConfig::default()
                    },
                    masks: PrivacyMasks::with_paths(|_, _| cari_win::HiddenPaths::default()),
                    hold: None,
                })
            })
        };
        let d = deps(&pipe_name("none"), load);
        let mut h = BackendHandle::start(Settings::default(), d, Arc::new(|| {})).unwrap();
        until(&h, Duration::from_secs(10), |e| {
            matches!(e, Event::Ready { .. })
        });

        let excluded = Settings {
            excluded_folders: vec![sub.display().to_string()],
            ..Settings::default()
        };
        h.reindex(excluded);
        let deadline = Instant::now() + Duration::from_secs(10);
        while lock(&rescans).len() < 2 {
            assert!(Instant::now() < deadline, "the reload did not start");
            thread::sleep(Duration::from_millis(10));
        }
        // Comes while the first reload runs: waits for it, not dropped.
        h.reindex(Settings::default());
        *lock(&gate.permits) = 2;
        gate.open.notify_all();
        while finished.load(Ordering::SeqCst) < 3 {
            assert!(Instant::now() < deadline, "the second reload did not run");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(*lock(&rescans), vec![false, true, true]);

        let mut seq = 0;
        loop {
            seq += 1;
            h.send(search(seq, "rahsia"));
            // The last reload's volumes may replace the set while this
            // search runs (the loader counts itself finished just before
            // they are set): an empty Error then means "search again".
            let seen = until(&h, Duration::from_secs(10), |e| {
                matches!(rows_of(e), Some((s, _)) if s == seq)
                    || matches!(e, Event::Response(Response::Error { seq: s, .. }) if *s == seq)
            });
            if rows_of(seen.last().unwrap()).is_some_and(|(_, rows)| !rows.is_empty()) {
                break;
            }
            assert!(Instant::now() < deadline, "the file was not found again");
            thread::sleep(Duration::from_millis(20));
        }
        drop(h);
        load::set_exclusions(load::exclusions_of(&Settings::default()));
    }

    static LAUNCH_CALLS: AtomicU32 = AtomicU32::new(0);
    static LAUNCH_RELEASE: AtomicBool = AtomicBool::new(false);

    /// A UAC prompt the user takes their time over, then refuses.
    fn slow_refused_launch() -> io::Result<LaunchOutcome> {
        LAUNCH_CALLS.fetch_add(1, Ordering::SeqCst);
        while !LAUNCH_RELEASE.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(10));
        }
        Ok(LaunchOutcome::Refused)
    }

    #[test]
    fn a_launch_runs_beside_local_searches_and_only_once() {
        let (root, data) = tree("launch");
        let loads = Arc::new(AtomicU32::new(0));
        let mut d = deps(&pipe_name("none"), local_loader(&root.0, &data.0, loads));
        d.launch_indexer_elevated = slow_refused_launch;
        let mut h = BackendHandle::start(Settings::default(), d, Arc::new(|| {})).unwrap();
        until(&h, Duration::from_secs(10), |e| {
            matches!(e, Event::Ready { .. })
        });

        h.launch_elevated();
        until(&h, Duration::from_secs(10), |e| *e == Event::Launching);
        let deadline = Instant::now() + Duration::from_secs(10);
        while LAUNCH_CALLS.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "UAC never came up");
            thread::sleep(Duration::from_millis(5));
        }
        // UAC is up: searches are still answered.
        h.send(search(1, "laporan"));
        let seen = until(&h, Duration::from_secs(10), |e| rows_of(e).is_some());
        assert_eq!(rows_of(seen.last().unwrap()).unwrap().1.len(), 3);
        // A second click while it is pending does nothing.
        h.launch_elevated();
        h.send(search(2, "laporan"));
        let seen = until(&h, Duration::from_secs(10), |e| rows_of(e).is_some());
        assert!(!seen.contains(&Event::Launching), "{seen:?}");
        thread::sleep(Duration::from_millis(100));
        assert_eq!(LAUNCH_CALLS.load(Ordering::SeqCst), 1);

        LAUNCH_RELEASE.store(true, Ordering::SeqCst);
        until(&h, Duration::from_secs(10), |e| {
            *e == Event::LaunchFailed(LaunchProblem::Refused)
        });
        assert_eq!(LAUNCH_CALLS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_squatted_pipe_is_not_launched_over() {
        let (root, data) = tree("squat");
        let loads = Arc::new(AtomicU32::new(0));
        let mut d = deps(
            &pipe_name("squat"),
            local_loader(&root.0, &data.0, Arc::clone(&loads)),
        );
        d.is_admin_member = admin;
        d.launch_indexer_elevated = count_launch_refused;
        d.connect = Arc::new(|_: &str, _: Duration| {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "squatter"))
        });
        let (ports, events, _jobs) = ports();
        let before = launches();
        let b = Backend::connect_or_start(&Settings::default(), &d, &ports, 1);
        assert_eq!(b.mode(), Mode::Local);
        assert_eq!(launches(), before, "the pipe is taken: no UAC");
        assert_eq!(events.try_recv(), Ok(Event::Problem(Problem::PipeTaken)));
        b.stop();
    }

    #[test]
    fn a_failed_local_load_is_reported() {
        let d = deps(
            &pipe_name("none"),
            Arc::new(|_: &Settings, _: bool, _: &AtomicBool| Err(io::Error::other("disk on fire"))),
        );
        let (ports, events, _jobs) = ports();
        let b = Backend::connect_or_start(&Settings::default(), &d, &ports, 1);
        assert_eq!(b.mode(), Mode::Local);
        assert_eq!(
            events.try_recv(),
            Ok(Event::Problem(Problem::LocalLoadFailed(
                "disk on fire".into()
            )))
        );
        b.stop();
    }
}
