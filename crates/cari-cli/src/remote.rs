//! The command line's side of the pipe: asks the running indexer instead of
//! loading every volume here.
//!
//! The command line never starts an indexer (that would mean UAC, spec
//! §7.11-3); it only looks for one, for [`CONNECT_TIMEOUT`]. Each answer
//! must arrive within [`REPLY_TIMEOUT`]: an indexer that hangs has its
//! connection shut ([`PipeConn::shutdown`]), and the caller loads the
//! volumes itself, as it does when no indexer runs.
//!
//! Results are paged by `next_offset` (positions the client may not see
//! are skipped, so the number of rows says nothing about where a page
//! ended). An `Error` with an empty message means the search was replaced
//! or its volumes changed: the search starts again, quietly, and rows
//! already handed out are not handed out again.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cari_ipc::pipe::{PipeClient, PipeConn, indexer_pipe_name};
use cari_ipc::proto::{
    HitRow, MAX_REQUEST, MAX_RESPONSE, PROTO_VERSION, Request, Response, SearchReq, VolumeStatus,
    read_frame, write_frame,
};

/// How long to look for a running indexer.
pub const CONNECT_TIMEOUT: Duration = Duration::from_millis(300);
/// Longest wait for one answer. The first answer can wait for the indexer
/// to finish loading its volumes; a search over millions of entries can
/// take seconds.
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(30);
/// Most rows asked for at once (the indexer may send fewer).
pub const PAGE: usize = 10_000;
/// Times a search is started again after an empty `Error`.
const RETRIES: u32 = 20;
/// Pause before starting a search again.
const RETRY_PAUSE: Duration = Duration::from_millis(25);

/// Why talking to the indexer stopped.
#[derive(Debug)]
pub enum Failure {
    /// No indexer, or it stopped answering properly: load locally instead.
    Indexer(io::Error),
    /// The indexer refused the request with this message (already in the
    /// request's language).
    Server(String),
    /// Writing a row failed.
    Output(io::Error),
}

impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Failure {
        Failure::Indexer(e)
    }
}

/// The end of a search.
#[derive(Debug, Clone, PartialEq)]
pub struct Searched {
    /// Matches the client may see.
    pub total: u64,
    /// "Did you mean" names, when nothing matched.
    pub suggestions: Vec<String>,
    /// Time the indexer took to search.
    pub elapsed_ms: u32,
    /// Some volume's index may be missing recent changes.
    pub stale: bool,
}

/// A connection to the indexer, past the `Hello`.
pub struct Remote {
    conn: PipeConn,
    watchdog: Watchdog,
    elevated: bool,
    seq: u64,
}

impl Remote {
    /// Connects to this user's indexer (`CARI_PIPE` in tests), whose exe
    /// must be Cari's, and says `Hello`.
    pub fn connect() -> Result<Remote, Failure> {
        let sid = cari_win::current_user_sid()?;
        let conn = PipeClient::connect(&indexer_pipe_name(&sid), CONNECT_TIMEOUT)?;
        Remote::handshake(conn, REPLY_TIMEOUT)
    }

    /// Says `Hello` on `conn`, waiting at most `reply_timeout` for each
    /// answer from then on.
    pub fn handshake(conn: PipeConn, reply_timeout: Duration) -> Result<Remote, Failure> {
        let closer = conn.try_clone()?;
        let mut remote = Remote {
            conn,
            watchdog: Watchdog::start(closer, reply_timeout)?,
            elevated: false,
            seq: 0,
        };
        match remote.ask(&Request::Hello {
            version: PROTO_VERSION,
        })? {
            Response::Hello {
                version, elevated, ..
            } if version == PROTO_VERSION => {
                remote.elevated = elevated;
                Ok(remote)
            }
            Response::Error { message, .. } if !message.is_empty() => Err(Failure::Server(message)),
            other => Err(unexpected(&other).into()),
        }
    }

    /// Whether the indexer runs elevated (fast mode).
    pub fn elevated(&self) -> bool {
        self.elevated
    }

    /// Runs `req` (its `seq` and `page` are set here) and hands each row,
    /// in order, to `row`, until `limit` rows (0: all) or the end of the
    /// results, or until `row` returns `false`.
    pub fn search(
        &mut self,
        mut req: SearchReq,
        limit: usize,
        row: &mut dyn FnMut(&HitRow) -> io::Result<bool>,
    ) -> Result<Searched, Failure> {
        let want = if limit == 0 { usize::MAX } else { limit };
        // Rows handed to `row` over every attempt.
        let mut delivered = 0usize;
        let mut retries = 0;
        'attempt: loop {
            self.seq += 1;
            req.seq = self.seq;
            req.page = page_size(want);
            let mut resp = self.ask(&Request::Search(req.clone()))?;
            let mut seen = 0usize;
            let mut first: Option<Searched> = None;
            loop {
                match resp {
                    Response::Results {
                        seq,
                        offset,
                        next_offset,
                        total,
                        rows,
                        suggestions,
                        elapsed_ms,
                        stale,
                        ..
                    } if seq == req.seq => {
                        let done = first.get_or_insert(Searched {
                            total,
                            suggestions,
                            elapsed_ms,
                            stale,
                        });
                        done.total = total;
                        done.stale |= stale;
                        for r in rows.iter().take(want - seen) {
                            seen += 1;
                            if seen > delivered {
                                delivered = seen;
                                if !row(r).map_err(Failure::Output)? {
                                    return Ok(done.clone());
                                }
                            }
                        }
                        if seen >= want || seen as u64 >= total || next_offset <= offset {
                            return Ok(done.clone());
                        }
                        resp = self.ask(&Request::Page {
                            seq: req.seq,
                            offset: next_offset,
                            count: page_size(want - seen),
                        })?;
                    }
                    Response::Error { message, .. } if message.is_empty() => {
                        retries += 1;
                        if retries > RETRIES {
                            return Err(io::Error::other(
                                "the indexer kept giving up on the search",
                            )
                            .into());
                        }
                        thread::sleep(RETRY_PAUSE);
                        continue 'attempt;
                    }
                    Response::Error { message, .. } => return Err(Failure::Server(message)),
                    other => return Err(unexpected(&other).into()),
                }
            }
        }
    }

    /// Every volume's status.
    pub fn status(&mut self) -> Result<Vec<VolumeStatus>, Failure> {
        match self.ask(&Request::Status)? {
            Response::Status { volumes } => Ok(volumes),
            Response::Error { message, .. } if !message.is_empty() => Err(Failure::Server(message)),
            other => Err(unexpected(&other).into()),
        }
    }

    /// Asks the indexer to rebuild every index (in the background).
    pub fn reindex(&mut self) -> Result<(), Failure> {
        match self.ask(&Request::Reindex)? {
            Response::Ok => Ok(()),
            Response::Error { message, .. } if !message.is_empty() => Err(Failure::Server(message)),
            other => Err(unexpected(&other).into()),
        }
    }

    /// Sends `req` and reads its answer, within the reply timeout.
    fn ask(&mut self, req: &Request) -> io::Result<Response> {
        self.watchdog.arm();
        let r = write_frame(&mut self.conn, req, MAX_REQUEST)
            .and_then(|()| read_frame(&mut self.conn, MAX_RESPONSE));
        if self.watchdog.disarm() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the indexer did not answer in time",
            ));
        }
        r
    }
}

/// Rows to ask for when `want` more are wanted.
fn page_size(want: usize) -> u32 {
    want.min(PAGE) as u32
}

fn unexpected(resp: &Response) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("unexpected answer from the indexer: {resp:?}"),
    )
}

/// Shuts the connection when an answer takes longer than the timeout.
struct Watchdog {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

struct Shared {
    state: Mutex<State>,
    cv: Condvar,
    /// The connection was shut for taking too long.
    fired: AtomicBool,
}

#[derive(Default)]
struct State {
    deadline: Option<Instant>,
    quit: bool,
}

impl Watchdog {
    fn start(closer: PipeConn, timeout: Duration) -> io::Result<Watchdog> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            cv: Condvar::new(),
            fired: AtomicBool::new(false),
        });
        let thread = {
            let shared = Arc::clone(&shared);
            thread::Builder::new()
                .name("cari-reply-watch".into())
                .spawn(move || watch(&shared, &closer, timeout))?
        };
        Ok(Watchdog {
            shared,
            thread: Some(thread),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts the clock.
    fn arm(&self) {
        self.lock().deadline = Some(Instant::now());
        self.shared.cv.notify_all();
    }

    /// Stops the clock; `true` if time ran out (the connection is shut).
    fn disarm(&self) -> bool {
        self.lock().deadline = None;
        self.shared.fired.load(Ordering::SeqCst)
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.lock().quit = true;
        self.shared.cv.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The watchdog thread. `State::deadline` holds when the clock started.
fn watch(shared: &Shared, closer: &PipeConn, timeout: Duration) {
    let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        if state.quit {
            return;
        }
        state = match state.deadline {
            None => shared
                .cv
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner),
            Some(started) => {
                let left = timeout.saturating_sub(started.elapsed());
                if left.is_zero() {
                    shared.fired.store(true, Ordering::SeqCst);
                    closer.shutdown();
                    state.deadline = None;
                    state
                } else {
                    shared
                        .cv
                        .wait_timeout(state, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU32;

    use cari_ipc::pipe::PipeServer;
    use cari_ipc::proto::{Lang, SortKey};

    use super::*;

    /// A pipe server in this process that answers each request with
    /// `script` (`None`: no answer). Returns the requests it got once the
    /// client hangs up.
    fn fake(
        mut script: impl FnMut(&Request) -> Option<Response> + Send + 'static,
    ) -> (PipeConn, JoinHandle<Vec<Request>>) {
        static N: AtomicU32 = AtomicU32::new(0);
        let sid = cari_win::current_user_sid().unwrap();
        let name = format!(
            r"\\.\pipe\cari-remote-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        );
        let server = PipeServer::bind(&name, &sid).unwrap();
        let handle = thread::spawn(move || {
            let (mut conn, _) = server.accept().unwrap();
            let mut got = Vec::new();
            while let Ok(req) = read_frame::<_, Request>(&mut conn, MAX_REQUEST) {
                if let Some(resp) = script(&req) {
                    write_frame(&mut conn, &resp, MAX_RESPONSE).unwrap();
                }
                got.push(req);
            }
            got
        });
        let conn = PipeClient::connect_unchecked(&name, Duration::from_secs(5)).unwrap();
        (conn, handle)
    }

    fn hello() -> Response {
        Response::Hello {
            version: PROTO_VERSION,
            elevated: true,
            pid: 1,
        }
    }

    fn row(i: u32) -> HitRow {
        let path = format!(r"C:\data\fail-{i:05}.txt");
        HitRow {
            name_start: 8,
            path,
            size: u64::from(i),
            mtime: 1,
            ctime: 1,
            is_dir: false,
            stale: false,
        }
    }

    fn results(seq: u64, offset: u32, next: u32, total: u64, rows: Vec<HitRow>) -> Response {
        Response::Results {
            seq,
            offset,
            next_offset: next,
            total,
            rows,
            suggestions: Vec::new(),
            elapsed_ms: 3,
            indexed: 100,
            stale: false,
        }
    }

    fn req() -> SearchReq {
        SearchReq {
            seq: 0,
            query: "fail".into(),
            page: 0,
            sort: SortKey::Path,
            descending: false,
            show_all: false,
            show_system: false,
            lang: Lang::En,
        }
    }

    fn collect(remote: &mut Remote, limit: usize) -> (Result<Searched, Failure>, Vec<String>) {
        let mut paths = Vec::new();
        let r = remote.search(req(), limit, &mut |r| {
            paths.push(r.path.clone());
            Ok(true)
        });
        (r, paths)
    }

    /// Answers searches over `n` hits where every third position is hidden
    /// from the client, at most `per_page` positions per answer.
    fn gappy(n: u32, per_page: u32) -> impl FnMut(&Request) -> Option<Response> {
        let visible = move |from: u32, to: u32| -> Vec<HitRow> {
            (from..to).filter(|p| p % 3 != 2).map(row).collect()
        };
        let total = u64::from(n - n / 3);
        move |req| match req {
            Request::Hello { .. } => Some(hello()),
            Request::Search(s) => {
                let end = s.page.min(per_page).min(n);
                Some(results(s.seq, 0, end, total, visible(0, end)))
            }
            Request::Page { seq, offset, count } => {
                let end = (*offset + (*count).min(per_page)).min(n);
                Some(results(*seq, *offset, end, total, visible(*offset, end)))
            }
            _ => None,
        }
    }

    #[test]
    fn pages_by_next_offset_until_every_row_arrived() {
        let (conn, server) = fake(gappy(30_000, 4_000));
        let mut remote = Remote::handshake(conn, REPLY_TIMEOUT).unwrap();
        assert!(remote.elevated());
        let (r, paths) = collect(&mut remote, 0);
        let want: Vec<String> = (0..30_000)
            .filter(|p| p % 3 != 2)
            .map(|p| row(p).path)
            .collect();
        assert_eq!(paths, want);
        assert_eq!(r.unwrap().total, 20_000);
        drop(remote);
        let got = server.join().unwrap();
        // The first page asks for the most allowed; each page starts at the
        // position after the last one covered, not at the row count.
        let Request::Search(s) = &got[1] else {
            panic!("{got:?}")
        };
        assert_eq!(s.page, PAGE as u32);
        let offsets: Vec<u32> = got
            .iter()
            .filter_map(|r| match r {
                Request::Page { offset, .. } => Some(*offset),
                _ => None,
            })
            .collect();
        assert_eq!(offsets, (1..8).map(|k| k * 4_000).collect::<Vec<_>>());
    }

    #[test]
    fn a_limit_stops_paging() {
        let (conn, server) = fake(gappy(30_000, 4_000));
        let mut remote = Remote::handshake(conn, REPLY_TIMEOUT).unwrap();
        let (r, paths) = collect(&mut remote, 5_000);
        assert_eq!(paths.len(), 5_000);
        assert_eq!(r.unwrap().total, 20_000);
        drop(remote);
        let got = server.join().unwrap();
        let Request::Search(s) = &got[1] else {
            panic!("{got:?}")
        };
        assert_eq!(s.page, 5_000);
        // 4,000 positions gave 2,667 rows; the page asks for the rest.
        assert!(
            matches!(
                got[2],
                Request::Page {
                    offset: 4_000,
                    count: 2_333,
                    ..
                }
            ),
            "{got:?}"
        );
        // Never more than the rows still wanted.
        let asked: u32 = got
            .iter()
            .filter_map(|r| match r {
                Request::Page { count, .. } => Some(*count),
                _ => None,
            })
            .max()
            .unwrap();
        assert!(asked <= 2_333, "{got:?}");
    }

    #[test]
    fn an_empty_error_starts_the_search_again_without_repeating_rows() {
        let mut searches = 0;
        let script = move |req: &Request| match req {
            Request::Hello { .. } => Some(hello()),
            Request::Search(s) => {
                searches += 1;
                Some(if searches == 2 {
                    // Replaced while running.
                    Response::Error {
                        seq: s.seq,
                        message: String::new(),
                    }
                } else {
                    results(s.seq, 0, 2, 4, vec![row(0), row(1)])
                })
            }
            // The first search's kept results are gone; the second
            // attempt's pages work.
            Request::Page { seq, offset, .. } if *seq >= 3 => {
                Some(results(*seq, *offset, 4, 4, vec![row(2), row(3)]))
            }
            Request::Page { seq, .. } => Some(Response::Error {
                seq: *seq,
                message: String::new(),
            }),
            _ => None,
        };
        let (conn, _server) = fake(script);
        let mut remote = Remote::handshake(conn, REPLY_TIMEOUT).unwrap();
        let (r, paths) = collect(&mut remote, 0);
        let want: Vec<String> = (0..4).map(|i| row(i).path).collect();
        assert_eq!(paths, want);
        assert_eq!(r.unwrap().total, 4);
    }

    #[test]
    fn a_server_error_is_reported() {
        let script = |req: &Request| match req {
            Request::Hello { .. } => Some(hello()),
            Request::Search(s) => Some(Response::Error {
                seq: s.seq,
                message: "Regex tidak sah".into(),
            }),
            _ => None,
        };
        let (conn, _server) = fake(script);
        let mut remote = Remote::handshake(conn, REPLY_TIMEOUT).unwrap();
        match collect(&mut remote, 10).0 {
            Err(Failure::Server(m)) => assert_eq!(m, "Regex tidak sah"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_refused_hello_is_a_server_error() {
        let script = |_: &Request| {
            Some(Response::Error {
                seq: 0,
                message: "restart Cari".into(),
            })
        };
        let (conn, _server) = fake(script);
        match Remote::handshake(conn, REPLY_TIMEOUT) {
            Err(Failure::Server(m)) => assert_eq!(m, "restart Cari"),
            other => panic!("{:?}", other.err()),
        }
        // Another protocol version: not this Cari's indexer.
        let script = |_: &Request| {
            Some(Response::Hello {
                version: PROTO_VERSION + 1,
                elevated: false,
                pid: 1,
            })
        };
        let (conn, _server) = fake(script);
        assert!(matches!(
            Remote::handshake(conn, REPLY_TIMEOUT),
            Err(Failure::Indexer(_))
        ));
    }

    #[test]
    fn a_hung_indexer_times_out() {
        let (conn, server) = fake(|_| None);
        let started = Instant::now();
        match Remote::handshake(conn, Duration::from_millis(200)) {
            Err(Failure::Indexer(e)) => assert_eq!(e.kind(), io::ErrorKind::TimedOut),
            other => panic!("{:?}", other.err()),
        }
        assert!(started.elapsed() < Duration::from_secs(5));
        // The connection was closed: the server sees the client leave.
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn a_slow_answer_within_the_timeout_is_fine() {
        let script = |req: &Request| {
            thread::sleep(Duration::from_millis(100));
            match req {
                Request::Hello { .. } => Some(hello()),
                Request::Status => Some(Response::Status {
                    volumes: Vec::new(),
                }),
                _ => None,
            }
        };
        let (conn, _server) = fake(script);
        let mut remote = Remote::handshake(conn, Duration::from_millis(400)).unwrap();
        for _ in 0..3 {
            assert_eq!(remote.status().unwrap(), Vec::new());
        }
    }

    #[test]
    fn stopping_early_asks_for_nothing_more() {
        let (conn, server) = fake(gappy(30_000, 4_000));
        let mut remote = Remote::handshake(conn, REPLY_TIMEOUT).unwrap();
        let mut n = 0;
        let r = remote.search(req(), 0, &mut |_| {
            n += 1;
            Ok(n < 10)
        });
        assert!(r.is_ok());
        assert_eq!(n, 10);
        drop(remote);
        assert_eq!(server.join().unwrap().len(), 2);
    }
}
