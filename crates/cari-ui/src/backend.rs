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

use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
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
/// Longest wait for the worker to stop when the window closes.
const QUIT_WAIT: Duration = Duration::from_secs(5);
/// Local connection id (one window, one connection).
const LOCAL_CONN: ConnId = ConnId(1);

/// What launching the elevated indexer gave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchOutcome {
    Started,
    /// The user said no to UAC.
    Refused,
}

/// Opens a connection to the pipe `name`, waiting at most the given time.
pub type ConnectFn = Arc<dyn Fn(&str, Duration) -> io::Result<PipeConn> + Send + Sync>;
/// Loads the volumes for local mode with these settings' exclusions.
pub type LoadLocalFn = Arc<dyn Fn(&Settings) -> io::Result<LocalParts> + Send + Sync>;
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
    /// Task 11: `cari_shell::elevate::is_admin_member`.
    pub is_admin_member: fn() -> bool,
    /// Task 11: `cari_shell::elevate::launch_indexer_elevated`.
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
}

/// Until Task 11 brings `cari_shell::elevate`: nobody counts as an
/// administrator, so the window never launches the indexer itself.
fn not_admin() -> bool {
    false
}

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
            is_admin_member: not_admin,
            launch_indexer_elevated: cannot_launch,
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
        }
    }
}

/// Local mode's volumes, as the command line loads them: the settings'
/// exclusions apply. Not elevated, the index files are the data folder's,
/// and the elevated indexer's (readable, never written) are read too.
/// Elevated (which the window should not be), they are the protected
/// folder's, held while local mode runs.
fn load_local_real(settings: &Settings) -> io::Result<LocalParts> {
    let dir = cari_engine::paths::data_dir()?;
    load::set_exclusions(load::exclusions_of(settings));
    let indexer_dir = dir.join(cari_engine::paths::INDEXER_DIR);
    let (volumes, errors, index_dir, hold): (_, _, _, Option<Box<dyn Send>>) =
        if cari_win::is_elevated() {
            let sid = cari_win::current_user_sid()?;
            let protected = cari_win::secure_dir::open_protected_dir(&indexer_dir, &sid)?;
            let path = protected.path().to_path_buf();
            let never = AtomicBool::new(false);
            let (v, e) = load::load_all_at(&path, false, &never, true);
            (v, e, path, Some(Box::new(protected)))
        } else {
            let (v, e) = load::load_all_also_reading(&dir, &indexer_dir, false);
            (v, e, dir, None)
        };
    for (root, e) in &errors {
        log(Level::Warn, &format!("{root}: not loaded: {e}"));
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
    LaunchFailed(LaunchProblem),
}

/// How the worker reaches the window and itself.
#[derive(Clone)]
struct Ports {
    events: Sender<Event>,
    jobs: Sender<Job>,
    wake: WakeFn,
}

impl Ports {
    fn emit(&self, e: Event) {
        let _ = self.events.send(e);
        (self.wake)();
    }
}

enum Job {
    Request(Request, Arc<AtomicBool>),
    Reindex(Settings),
    Launch,
    /// The connection of this generation broke.
    Lost(u64),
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
                Err(e) => log(Level::Warn, &format!("indexer not usable: {e}")),
            },
            Err(e) => {
                log(Level::Info, &format!("no indexer: {e}"));
                if deps.may_launch && (deps.is_admin_member)() {
                    match (deps.launch_indexer_elevated)() {
                        Ok(LaunchOutcome::Started) => {
                            if let Some(link) = launched(deps, ports, generation) {
                                return Backend::Pipe(link);
                            }
                        }
                        Ok(LaunchOutcome::Refused) => log(Level::Info, "UAC refused"),
                        Err(e) => log(Level::Warn, &format!("cannot launch the indexer: {e}")),
                    }
                }
            }
        }
        Backend::Local(LocalIndex::start(settings, deps))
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

/// Connects to an indexer just launched.
fn launched(deps: &BackendDeps, ports: &Ports, generation: u64) -> Option<Link> {
    let conn = match (deps.connect)(&deps.pipe_name, deps.launch_wait) {
        Ok(conn) => conn,
        Err(e) => {
            log(Level::Warn, &format!("launched indexer not found: {e}"));
            return None;
        }
    };
    match Link::open(conn, deps, deps.launch_hello_timeout, ports, generation) {
        Ok(link) => Some(link),
        Err(e) => {
            log(Level::Warn, &format!("launched indexer not usable: {e}"));
            None
        }
    }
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
        let reader = {
            let sent = Arc::clone(&sent);
            let alive = Arc::clone(&alive);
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
                                    log(Level::Warn, &format!("indexer connection lost: {e}"));
                                    let _ = ports.jobs.send(Job::Lost(generation));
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
            let limit = deps.reply_timeout;
            let tick = (limit / 4).clamp(Duration::from_millis(10), Duration::from_millis(250));
            thread::Builder::new()
                .name("cari-ui-timer".into())
                .spawn(move || {
                    while alive.load(Ordering::SeqCst) {
                        thread::sleep(tick);
                        let late = lock(&sent).front().is_some_and(|t| t.elapsed() > limit);
                        if late {
                            log(Level::Warn, "the indexer did not answer in time");
                            timing.shutdown();
                            return;
                        }
                    }
                })
        };
        let timer = match timer {
            Ok(t) => t,
            Err(e) => {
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
    reloading: Option<JoinHandle<()>>,
    _hold: Option<Box<dyn Send>>,
}

impl LocalIndex {
    fn start(settings: &Settings, deps: &BackendDeps) -> LocalIndex {
        let (svc, live, hold) = match (deps.load_local)(settings) {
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
            reloading: None,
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

    /// Loads the volumes again with `settings` in the background; the old
    /// ones are searched until the new ones replace them.
    fn reindex(&mut self, settings: Settings) {
        if self.reloading.as_ref().is_some_and(|h| !h.is_finished()) {
            return;
        }
        let svc = Arc::clone(&self.svc);
        let load = Arc::clone(&self.load);
        let spawned =
            thread::Builder::new()
                .name("cari-ui-reindex".into())
                .spawn(move || match load(&settings) {
                    Ok(p) => {
                        svc.set_volumes(p.volumes);
                        log(Level::Info, "local mode: volumes loaded again");
                    }
                    Err(e) => log(Level::Warn, &format!("local reindex: {e}")),
                });
        match spawned {
            Ok(h) => self.reloading = Some(h),
            Err(e) => log(Level::Warn, &format!("local reindex thread: {e}")),
        }
    }

    fn stop(mut self) {
        if let Some(h) = self.reloading.take() {
            let _ = h.join();
        }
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
    done: Receiver<()>,
    worker: Option<JoinHandle<()>>,
}

impl BackendHandle {
    /// Starts the worker, which picks a backend ([`Backend::connect_or_start`])
    /// and then serves the jobs sent here. `wake` is called after every
    /// event.
    pub fn start(settings: Settings, deps: BackendDeps, wake: WakeFn) -> io::Result<BackendHandle> {
        let (jobs, job_rx) = mpsc::channel();
        let (event_tx, events) = mpsc::channel();
        let (done_tx, done) = mpsc::channel();
        let ports = Ports {
            events: event_tx,
            jobs: jobs.clone(),
            wake,
        };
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
            done,
            worker: Some(worker),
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
    /// banner's button).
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
    /// Stops the worker (local mode saves its indexes). A worker still busy
    /// after [`QUIT_WAIT`] (a load, an indexer that keeps it waiting) is
    /// left to end with the process.
    fn drop(&mut self) {
        let _ = self.jobs.send(Job::Quit);
        if self.done.recv_timeout(QUIT_WAIT).is_ok()
            && let Some(w) = self.worker.take()
        {
            let _ = w.join();
        }
    }
}

struct Worker {
    settings: Settings,
    deps: BackendDeps,
    ports: Ports,
    jobs: Receiver<Job>,
    backend: Option<Backend>,
    generation: u64,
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
        }
    }

    fn run(mut self) {
        self.generation += 1;
        let backend =
            Backend::connect_or_start(&self.settings, &self.deps, &self.ports, self.generation);
        self.ready(backend, false);
        while let Ok(job) = self.jobs.recv() {
            match job {
                Job::Request(req, cancel) => self.request(req, &cancel),
                Job::Reindex(s) => self.reindex(s),
                Job::Launch => self.launch(),
                Job::Lost(generation) if generation == self.generation => {
                    if !self.reconnect() {
                        break;
                    }
                }
                Job::Lost(_) => {}
                Job::Quit => break,
            }
        }
        if let Some(b) = self.backend.take() {
            b.stop();
        }
    }

    fn ready(&mut self, backend: Backend, restart: bool) {
        let mode = backend.mode();
        log(Level::Info, &format!("backend: {mode:?}"));
        self.backend = Some(backend);
        self.ports.emit(Event::Ready { mode, restart });
    }

    fn request(&mut self, req: Request, cancel: &AtomicBool) {
        match &mut self.backend {
            Some(Backend::Pipe(link)) => {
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

    fn reindex(&mut self, settings: Settings) {
        self.settings = settings.clone();
        match &mut self.backend {
            Some(Backend::Pipe(link)) => {
                if let Err(e) = link.send(&Request::Reindex) {
                    log(Level::Warn, &format!("writing to the indexer: {e}"));
                    link.closer.shutdown();
                }
            }
            Some(Backend::Local(local)) => local.reindex(settings),
            None => {}
        }
    }

    /// The pipe broke: connects again, or switches to local mode. `false`
    /// when the window closed meanwhile.
    fn reconnect(&mut self) -> bool {
        self.ports.emit(Event::Lost);
        if let Some(b) = self.backend.take() {
            b.stop();
        }
        for attempt in 0..RETRIES {
            if attempt > 0 && !self.pause(self.deps.retry_every) {
                return false;
            }
            self.generation += 1;
            let found = (self.deps.connect)(&self.deps.pipe_name, CONNECT_TIMEOUT).and_then(|c| {
                Link::open(
                    c,
                    &self.deps,
                    self.deps.hello_timeout,
                    &self.ports,
                    self.generation,
                )
            });
            match found {
                Ok(link) => {
                    self.ready(Backend::Pipe(link), true);
                    return true;
                }
                Err(e) => log(
                    Level::Info,
                    &format!("indexer attempt {}: {e}", attempt + 1),
                ),
            }
        }
        let local = LocalIndex::start(&self.settings, &self.deps);
        self.ready(Backend::Local(local), true);
        true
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
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => return true,
            }
        }
    }

    /// The banner's button: launches the elevated indexer and switches to
    /// it from local mode.
    fn launch(&mut self) {
        if !matches!(self.backend, Some(Backend::Local(_))) {
            return;
        }
        let problem = match (self.deps.launch_indexer_elevated)() {
            Ok(LaunchOutcome::Started) => {
                self.generation += 1;
                match launched(&self.deps, &self.ports, self.generation) {
                    Some(link) => {
                        if let Some(b) = self.backend.take() {
                            b.stop();
                        }
                        self.ready(Backend::Pipe(link), true);
                        return;
                    }
                    None => LaunchProblem::NoAnswer,
                }
            }
            Ok(LaunchOutcome::Refused) => LaunchProblem::Refused,
            Err(e) => LaunchProblem::Failed(e.to_string()),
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
        Arc::new(move |_s: &Settings| {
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
        }
    }

    fn ports() -> (Ports, Receiver<Event>, Receiver<Job>) {
        let (events, event_rx) = mpsc::channel();
        let (jobs, job_rx) = mpsc::channel();
        let ports = Ports {
            events,
            jobs,
            wake: Arc::new(|| {}),
        };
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
        // Answers the Hello and one search, then hangs up; no one listens
        // after that.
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
        server.join().unwrap();

        // The server hung up: lost, three attempts, then local mode.
        let started = Instant::now();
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

        h.send(search(2, "laporan"));
        let seen = until(&h, Duration::from_secs(10), |e| rows_of(e).is_some());
        let (seq, rows) = rows_of(seen.last().unwrap()).unwrap();
        assert_eq!(seq, 2);
        assert_eq!(rows.len(), 3, "{rows:?}");
    }

    #[test]
    fn backend_reconnects_when_the_indexer_comes_back() {
        let (root, data) = tree("back");
        let pipe = pipe_name("back");
        // First connection: Hello, then hang up. Second: a full indexer.
        let server = fake(&pipe, 2, |n, conn| {
            if n == 0 {
                let _ = read_frame::<_, Request>(conn, MAX_REQUEST);
                write_frame(conn, &hello(true), MAX_RESPONSE).unwrap();
                thread::sleep(Duration::from_millis(50));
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
}
