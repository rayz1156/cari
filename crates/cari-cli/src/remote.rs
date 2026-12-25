//! The command line's side of the pipe: asks the running indexer instead of
//! loading every volume here.
//!
//! The command line never starts an indexer (that would mean UAC, spec
//! §7.11-3); it only looks for one, for [`CONNECT_TIMEOUT`]. The handshake
//! and the answer timeouts ([`HELLO_TIMEOUT`], [`REPLY_TIMEOUT`]) are
//! [`cari_ipc::client`]'s, shared with the search window: an indexer that
//! hangs has its connection shut, and the caller loads the volumes itself,
//! as it does when no indexer runs.
//!
//! Results are paged by `next_offset` (positions the client may not see
//! are skipped, so the number of rows says nothing about where a page
//! ended). An `Error` with an empty message means the search was replaced
//! or its volumes changed: the search starts again, quietly, and its rows
//! are handed out from the start; the caller skips those it already
//! printed, by path ([`crate::output::Printed`]), since rows can move
//! between the two snapshots.

use std::io;
use std::thread;
use std::time::{Duration, Instant};

use cari_core::i18n::Msg;
pub use cari_ipc::client::{CONNECT_TIMEOUT, HELLO_TIMEOUT, REPLY_TIMEOUT};
use cari_ipc::client::{HandshakeError, Session};
use cari_ipc::pipe::{PipeClient, PipeConn, indexer_pipe_name, pipe_exists};
use cari_ipc::proto::{HitRow, Request, Response, SearchReq, VolumeStatus};

use crate::output::both;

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
    /// The indexer answered the `Hello` but speaks another version of the
    /// protocol (or refused the `Hello`): load locally instead, and say so.
    OldIndexer,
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
    session: Session,
    seq: u64,
}

impl Remote {
    /// Connects to this user's indexer (`CARI_PIPE` in tests), whose exe
    /// must be Cari's, and says `Hello`.
    pub fn connect() -> Result<Remote, Failure> {
        let sid = cari_win::current_user_sid()?;
        let conn = PipeClient::connect(&indexer_pipe_name(&sid), CONNECT_TIMEOUT)?;
        Remote::handshake(conn, HELLO_TIMEOUT, REPLY_TIMEOUT)
    }

    /// Says `Hello` on `conn`, waiting at most `hello_timeout` for its
    /// answer and `reply_timeout` for each answer from then on.
    ///
    /// An answer this version cannot use (another protocol version, a
    /// refusal, a frame it cannot read) is [`Failure::OldIndexer`]; no
    /// answer at all is [`Failure::Indexer`].
    pub fn handshake(
        conn: PipeConn,
        hello_timeout: Duration,
        reply_timeout: Duration,
    ) -> Result<Remote, Failure> {
        match Session::handshake(conn, hello_timeout, reply_timeout) {
            Ok(session) => Ok(Remote { session, seq: 0 }),
            Err(HandshakeError::OldIndexer) => Err(Failure::OldIndexer),
            Err(HandshakeError::NoAnswer(e)) => Err(Failure::Indexer(e)),
        }
    }

    /// Whether the indexer runs elevated (fast mode).
    pub fn elevated(&self) -> bool {
        self.session.elevated()
    }
    /// Runs `req` (its `seq` and `page` are set here) and hands each row,
    /// in order, to `row`, until the end of the results or until `row`
    /// returns `false`. `limit` (0: all) only sizes the pages: `row` says
    /// when enough was printed.
    ///
    /// When the search has to start again, `row` is handed the new
    /// results from the start, rows it already had included.
    pub fn search(
        &mut self,
        mut req: SearchReq,
        limit: usize,
        row: &mut dyn FnMut(&HitRow) -> io::Result<bool>,
    ) -> Result<Searched, Failure> {
        let want = if limit == 0 { usize::MAX } else { limit };
        let mut retries = 0;
        'attempt: loop {
            self.seq += 1;
            req.seq = self.seq;
            // After a restart, rows already printed come again: ask
            // for full pages.
            let want = if retries == 0 { want } else { want.max(PAGE) };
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
                        for r in &rows {
                            seen += 1;
                            if !row(r).map_err(Failure::Output)? {
                                return Ok(done.clone());
                            }
                        }
                        if seen as u64 >= total || next_offset <= offset {
                            return Ok(done.clone());
                        }
                        resp = self.ask(&Request::Page {
                            seq: req.seq,
                            offset: next_offset,
                            count: page_size(want.saturating_sub(seen).max(1)),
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

    /// Asks the indexer to stop. It answers `Ok`, then stops its live
    /// threads (saving every changed index), drops its pipe and exits.
    pub fn shutdown(&mut self) -> Result<(), Failure> {
        match self.ask(&Request::Shutdown)? {
            Response::Ok => Ok(()),
            Response::Error { message, .. } if !message.is_empty() => Err(Failure::Server(message)),
            other => Err(unexpected(&other).into()),
        }
    }

    /// Sends `req` and reads its answer, within the reply timeout.
    fn ask(&mut self, req: &Request) -> io::Result<Response> {
        self.session.ask(req)
    }
}

/// Longest wait for a stopping indexer. Saving a large index can take
/// seconds, and a reindex running when `Shutdown` came is cancelled and
/// joined before the live volumes are saved: a volume part way through
/// its `$MFT` read or walk notices the cancel only at its next check.
/// The status answer does not say whether a reindex runs, so the wait
/// is long enough for both every time.
pub const STOP_WAIT: Duration = Duration::from_secs(60);
/// How long stopping keeps trying a pipe whose every instance is taken.
pub const BUSY_WAIT: Duration = Duration::from_secs(10);

/// Why the running indexer could not be stopped.
#[derive(Debug)]
pub enum StopError {
    /// The pipe belongs to a program that is not Cari's indexer.
    NotCari(io::Error),
    /// The pipe stayed busy (every instance taken) for the whole wait: an
    /// indexer runs, but would not take this connection.
    Busy(Duration),
    /// An indexer of another version runs and would not stop; the error,
    /// when there is one, says why.
    OtherVersion(Option<io::Error>),
    /// The indexer refused, with this message (in the request's language).
    Refused(String),
    /// The answer did not come: the indexer may or may not stop.
    NoAnswer(io::Error),
    /// It agreed to stop but still ran after this wait.
    StillRunning(Duration),
    /// Whether its pipe is gone could not be checked.
    Pipe(io::Error),
}

impl std::fmt::Display for StopError {
    /// In English and Malay ([`both`]): a role writes it where the user's
    /// language is not known.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let detail = |e: &dyn std::fmt::Display| e.to_string();
        let text = match self {
            StopError::NotCari(e) => both(Msg::StopNotCari, &[("detail", &detail(e))]),
            StopError::Busy(wait) => both(
                Msg::IndexerStopBusy,
                &[("secs", &wait.as_secs().to_string())],
            ),
            StopError::OtherVersion(Some(e)) => {
                format!("{}: {e}", both(Msg::StopOtherVersion, &[]))
            }
            StopError::OtherVersion(None) => both(Msg::StopOtherVersion, &[]),
            StopError::Refused(m) => both(Msg::StopRefused, &[("detail", m)]),
            StopError::NoAnswer(e) => both(Msg::StopNoAnswer, &[("detail", &detail(e))]),
            StopError::StillRunning(wait) => both(
                Msg::ErrIndexerStillRunning,
                &[("secs", &wait.as_secs().to_string())],
            ),
            StopError::Pipe(e) => both(Msg::StopPipe, &[("detail", &detail(e))]),
        };
        f.write_str(&text)
    }
}

impl From<StopError> for io::Error {
    fn from(e: StopError) -> io::Error {
        let kind = match &e {
            StopError::NotCari(_) => io::ErrorKind::PermissionDenied,
            StopError::Busy(_) | StopError::StillRunning(_) => io::ErrorKind::TimedOut,
            _ => io::ErrorKind::Other,
        };
        io::Error::new(kind, e.to_string())
    }
}

/// Stops this user's running indexer (`CARI_PIPE` in tests) and waits up
/// to `wait` for it to be gone: `Ok(true)` once it stopped, `Ok(false)`
/// when none runs.
pub fn stop_running_indexer(wait: Duration) -> io::Result<bool> {
    let sid = cari_win::current_user_sid()?;
    stop_indexer_on(&indexer_pipe_name(&sid), BUSY_WAIT, wait).map_err(io::Error::from)
}

/// Asks the indexer on pipe `name` to stop, then waits up to `wait` until
/// its pipe is gone, which it drops only after saving its indexes, just
/// before it exits. A pipe whose every instance is taken is tried again
/// for up to `busy_wait`: busy is not gone. `Ok(false)` when no indexer
/// runs.
pub fn stop_indexer_on(name: &str, busy_wait: Duration, wait: Duration) -> Result<bool, StopError> {
    stop_connected(connect_for_stop(name, busy_wait), name, busy_wait, wait)
}

/// Connects to the indexer on pipe `name` to stop it. While the pipe exists
/// but every instance is taken (the indexer serving its limit of clients),
/// it tries again for up to `busy_wait`.
fn connect_for_stop(name: &str, busy_wait: Duration) -> Result<Remote, Failure> {
    let started = Instant::now();
    loop {
        match PipeClient::connect(name, CONNECT_TIMEOUT) {
            Ok(conn) => return Remote::handshake(conn, HELLO_TIMEOUT, REPLY_TIMEOUT),
            Err(e) if e.kind() == io::ErrorKind::TimedOut && started.elapsed() < busy_wait => {
                thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(Failure::Indexer(e)),
        }
    }
}

/// The rest of stopping, once connecting to the indexer on pipe `name`
/// gave `connected`.
fn stop_connected(
    connected: Result<Remote, Failure>,
    name: &str,
    busy_wait: Duration,
    wait: Duration,
) -> Result<bool, StopError> {
    let mut remote = match connected {
        Ok(remote) => remote,
        Err(Failure::Indexer(e)) if e.kind() == io::ErrorKind::PermissionDenied => {
            return Err(StopError::NotCari(e));
        }
        // Still busy after the wait: it runs, but would not take us.
        Err(Failure::Indexer(e)) if e.kind() == io::ErrorKind::TimedOut => {
            return Err(StopError::Busy(busy_wait));
        }
        Err(Failure::Indexer(_)) => return Ok(false),
        // Another version: the frozen Shutdown, sent without a Hello,
        // stops any indexer of this version or a later one.
        Err(Failure::OldIndexer) => {
            stop_other_version(name).map_err(|e| StopError::OtherVersion(Some(e)))?;
            wait_until_gone(name, wait)?;
            return Ok(true);
        }
        Err(Failure::Server(m)) => return Err(StopError::Refused(m)),
        Err(Failure::Output(e)) => return Err(StopError::NoAnswer(e)),
    };
    match remote.shutdown() {
        Ok(()) => {}
        Err(Failure::Server(m)) => return Err(StopError::Refused(m)),
        Err(Failure::Indexer(e) | Failure::Output(e)) => return Err(StopError::NoAnswer(e)),
        Err(Failure::OldIndexer) => return Err(StopError::OtherVersion(None)),
    }
    drop(remote);
    wait_until_gone(name, wait)?;
    Ok(true)
}

/// Asks the indexer on pipe `name`, whose `Hello` did not match, to stop
/// (`Shutdown` as the first message).
fn stop_other_version(name: &str) -> io::Result<()> {
    let conn = PipeClient::connect(name, CONNECT_TIMEOUT)?;
    cari_ipc::client::shutdown_first(conn, REPLY_TIMEOUT)
}

/// Waits up to `wait` until the pipe `name` is gone.
fn wait_until_gone(name: &str, wait: Duration) -> Result<(), StopError> {
    let started = Instant::now();
    loop {
        match pipe_exists(name) {
            Ok(false) => return Ok(()),
            Ok(true) => {}
            Err(e) => return Err(StopError::Pipe(e)),
        }
        if started.elapsed() >= wait {
            return Err(StopError::StillRunning(wait));
        }
        thread::sleep(Duration::from_millis(20));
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::thread::JoinHandle;
    use std::time::Instant;

    use cari_ipc::pipe::PipeServer;
    use cari_ipc::proto::{
        Lang, MAX_REQUEST, MAX_RESPONSE, PROTO_VERSION, SortKey, read_frame, write_frame,
    };

    use super::*;
    use crate::output::{Offer, Printed};

    /// [`Remote::handshake`] with the real timeouts.
    fn shake(conn: PipeConn) -> Result<Remote, Failure> {
        Remote::handshake(conn, HELLO_TIMEOUT, REPLY_TIMEOUT)
    }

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

    /// Searches as the command line does: each path printed once, up to
    /// `limit` (0: all).
    fn collect(remote: &mut Remote, limit: usize) -> (Result<Searched, Failure>, Vec<String>) {
        let mut paths = Vec::new();
        let mut printed = Printed::new(limit, true);
        let r = remote.search(req(), limit, &mut |r| {
            match printed.offer(&r.path) {
                Offer::Print => paths.push(r.path.clone()),
                Offer::Skip => {}
                Offer::Full => return Ok(false),
            }
            Ok(!printed.is_full())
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
        let mut remote = shake(conn).unwrap();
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
        let mut remote = shake(conn).unwrap();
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
        let mut remote = shake(conn).unwrap();
        let (r, paths) = collect(&mut remote, 0);
        let want: Vec<String> = (0..4).map(|i| row(i).path).collect();
        assert_eq!(paths, want);
        assert_eq!(r.unwrap().total, 4);
    }

    /// The search starts again after printing two rows, and by then a row
    /// was inserted before them: the second attempt's rows are shifted by
    /// one. Nothing is printed twice and the new row is not lost.
    #[test]
    fn a_restart_with_shifted_rows_neither_repeats_nor_drops() {
        let new = || HitRow {
            path: r"C:\data\aaa-new.txt".into(),
            ..row(0)
        };
        let mut searches = 0;
        let script = move |req: &Request| match req {
            Request::Hello { .. } => Some(hello()),
            Request::Search(s) => {
                searches += 1;
                Some(if searches == 1 {
                    results(s.seq, 0, 2, 4, vec![row(0), row(1)])
                } else {
                    // Five rows now; the first page covers three.
                    results(s.seq, 0, 3, 5, vec![new(), row(0), row(1)])
                })
            }
            // The first attempt's next page: the volumes were swapped.
            Request::Page { seq: 1, .. } => Some(Response::Error {
                seq: 1,
                message: String::new(),
            }),
            Request::Page { seq, offset, .. } => {
                Some(results(*seq, *offset, 5, 5, vec![row(2), row(3)]))
            }
            _ => None,
        };
        let (conn, _server) = fake(script);
        let mut remote = shake(conn).unwrap();
        let (r, paths) = collect(&mut remote, 0);
        let mut want: Vec<String> = (0..2).map(|i| row(i).path).collect();
        want.push(new().path);
        want.extend((2..4).map(|i| row(i).path));
        assert_eq!(paths, want);
        assert_eq!(r.unwrap().total, 5);
        // With a limit of 3 the third row printed is the new one, not a
        // repeat of the first.
        let mut searches = 0;
        let script = move |req: &Request| match req {
            Request::Hello { .. } => Some(hello()),
            Request::Search(s) => {
                searches += 1;
                Some(if searches == 1 {
                    results(s.seq, 0, 2, 4, vec![row(0), row(1)])
                } else {
                    results(s.seq, 0, 3, 5, vec![new(), row(0), row(1)])
                })
            }
            Request::Page { seq: 1, .. } => Some(Response::Error {
                seq: 1,
                message: String::new(),
            }),
            Request::Page { seq, offset, .. } => {
                Some(results(*seq, *offset, 5, 5, vec![row(2), row(3)]))
            }
            _ => None,
        };
        let (conn, _server) = fake(script);
        let mut remote = shake(conn).unwrap();
        let (_, paths) = collect(&mut remote, 3);
        assert_eq!(paths, want[..3].to_vec());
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
        let mut remote = shake(conn).unwrap();
        match collect(&mut remote, 10).0 {
            Err(Failure::Server(m)) => assert_eq!(m, "Regex tidak sah"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_indexer_of_another_version_is_an_old_indexer() {
        // Refused the Hello.
        let script = |_: &Request| {
            Some(Response::Error {
                seq: 0,
                message: "restart Cari".into(),
            })
        };
        let (conn, _server) = fake(script);
        assert!(matches!(shake(conn), Err(Failure::OldIndexer)));
        // Another protocol version.
        let script = |_: &Request| {
            Some(Response::Hello {
                version: PROTO_VERSION - 1,
                elevated: false,
                pid: 1,
            })
        };
        let (conn, _server) = fake(script);
        assert!(matches!(shake(conn), Err(Failure::OldIndexer)));
        // An answer that is not a Hello.
        let (conn, _server) = fake(|_| Some(Response::Ok));
        assert!(matches!(shake(conn), Err(Failure::OldIndexer)));
    }

    #[test]
    fn a_hung_indexer_times_out() {
        let (conn, server) = fake(|_| None);
        let started = Instant::now();
        match Remote::handshake(conn, Duration::from_millis(200), REPLY_TIMEOUT) {
            Err(Failure::Indexer(e)) => assert_eq!(e.kind(), io::ErrorKind::TimedOut),
            other => panic!("{:?}", other.err()),
        }
        assert!(started.elapsed() < Duration::from_secs(5));
        // The connection was closed: the server sees the client leave.
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn the_hello_and_the_requests_after_it_have_their_own_timeouts() {
        assert_eq!(HELLO_TIMEOUT, Duration::from_secs(5));
        assert_eq!(REPLY_TIMEOUT, Duration::from_secs(30));
        // A Hello answered in 300 ms is too slow for a 100 ms Hello
        // timeout, even though the reply timeout is long...
        let script = |req: &Request| {
            thread::sleep(Duration::from_millis(300));
            match req {
                Request::Hello { .. } => Some(hello()),
                Request::Status => Some(Response::Status {
                    volumes: Vec::new(),
                }),
                _ => None,
            }
        };
        let (conn, _server) = fake(script);
        assert!(matches!(
            Remote::handshake(conn, Duration::from_millis(100), Duration::from_secs(5)),
            Err(Failure::Indexer(_))
        ));
        // ...and a request answered in 300 ms is fine with a long reply
        // timeout after a long enough Hello timeout.
        let (conn, _server) = fake(script);
        let mut remote =
            Remote::handshake(conn, Duration::from_secs(5), Duration::from_secs(5)).unwrap();
        assert_eq!(remote.status().unwrap(), Vec::new());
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
        let mut remote =
            Remote::handshake(conn, Duration::from_millis(400), Duration::from_millis(400))
                .unwrap();
        for _ in 0..3 {
            assert_eq!(remote.status().unwrap(), Vec::new());
        }
    }

    #[test]
    fn stopping_early_asks_for_nothing_more() {
        let (conn, server) = fake(gappy(30_000, 4_000));
        let mut remote = shake(conn).unwrap();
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

    // Stopping the indexer.

    fn denied() -> Failure {
        Failure::Indexer(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "not the Cari indexer: C:\\x.exe",
        ))
    }

    #[test]
    fn stop_refuses_a_pipe_owned_by_another_program() {
        let r = stop_connected(Err(denied()), "unused", BUSY_WAIT, STOP_WAIT);
        assert!(matches!(r, Err(StopError::NotCari(_))), "{r:?}");
        assert_eq!(
            io::Error::from(r.unwrap_err()).kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn stop_fails_for_an_indexer_of_another_version_that_is_gone() {
        let r = stop_connected(Err(Failure::OldIndexer), "unused", BUSY_WAIT, STOP_WAIT);
        assert!(matches!(r, Err(StopError::OtherVersion(Some(_)))), "{r:?}");
    }

    /// A pipe server in this test process standing in for an indexer
    /// of another version: answers the first request with `answer`,
    /// then goes away.
    fn other_version(answer: fn(&Request) -> Response) -> (String, JoinHandle<()>) {
        static N: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            r"\\.\pipe\cari-henti-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        );
        let sid = cari_win::current_user_sid().unwrap();
        let server = PipeServer::bind(&name, &sid).unwrap();
        let t = thread::spawn(move || {
            let (mut conn, _) = server.accept().unwrap();
            let req: Request = read_frame(&mut conn, MAX_REQUEST).unwrap();
            write_frame(&mut conn, &answer(&req), MAX_RESPONSE).unwrap();
            let _ = read_frame::<_, Request>(&mut conn, MAX_REQUEST);
        });
        (name, t)
    }

    #[test]
    fn stop_stops_an_indexer_of_another_version_without_hello() {
        fn stops(req: &Request) -> Response {
            match req {
                Request::Shutdown => Response::Ok,
                other => panic!("Shutdown first expected, got {other:?}"),
            }
        }
        let (name, t) = other_version(stops);
        let r = stop_connected(Err(Failure::OldIndexer), &name, BUSY_WAIT, STOP_WAIT);
        assert!(matches!(r, Ok(true)), "{r:?}");
        t.join().unwrap();
    }

    #[test]
    fn stop_fails_when_an_older_indexer_refuses() {
        fn refuses(_: &Request) -> Response {
            Response::Error {
                seq: 0,
                message: "Hello expected first.".into(),
            }
        }
        let (name, t) = other_version(refuses);
        let r = stop_connected(Err(Failure::OldIndexer), &name, BUSY_WAIT, STOP_WAIT);
        assert!(matches!(r, Err(StopError::OtherVersion(Some(_)))), "{r:?}");
        t.join().unwrap();
    }

    fn busy_pipe_name() -> String {
        static N: AtomicU32 = AtomicU32::new(0);
        format!(
            r"\\.\pipe\cari-henti-busy-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        )
    }

    #[test]
    fn stop_waits_for_a_busy_indexer() {
        let name = busy_pipe_name();
        let sid = cari_win::current_user_sid().unwrap();
        let server = PipeServer::bind(&name, &sid).unwrap();
        // The one listening instance taken: busy until it is accepted.
        let held = PipeClient::connect_unchecked(&name, Duration::from_secs(1)).unwrap();
        let t = thread::spawn(move || {
            thread::sleep(Duration::from_millis(400));
            drop(server.accept().unwrap());
            let (mut conn, _) = server.accept().unwrap();
            let _: Request = read_frame(&mut conn, MAX_REQUEST).unwrap();
            write_frame(&mut conn, &hello(), MAX_RESPONSE).unwrap();
            let _ = read_frame::<_, Request>(&mut conn, MAX_REQUEST);
        });
        let connected = connect_for_stop(&name, Duration::from_secs(10));
        assert!(connected.is_ok(), "busy was taken for gone");
        drop(connected);
        drop(held);
        t.join().unwrap();
    }

    #[test]
    fn stop_fails_when_the_indexer_stays_busy() {
        let name = busy_pipe_name();
        let sid = cari_win::current_user_sid().unwrap();
        let _server = PipeServer::bind(&name, &sid).unwrap();
        let _held = PipeClient::connect_unchecked(&name, Duration::from_secs(1)).unwrap();
        let connected = connect_for_stop(&name, Duration::from_millis(300));
        assert!(
            matches!(&connected, Err(Failure::Indexer(e)) if e.kind() == io::ErrorKind::TimedOut),
            "busy, not gone"
        );
        let r = stop_connected(connected, &name, BUSY_WAIT, STOP_WAIT);
        assert!(matches!(r, Err(StopError::Busy(_))), "{r:?}");
    }

    #[test]
    fn stop_reports_no_indexer_when_none_answers() {
        let gone = Failure::Indexer(io::Error::from(io::ErrorKind::NotFound));
        assert!(matches!(
            stop_connected(Err(gone), "unused", BUSY_WAIT, STOP_WAIT),
            Ok(false)
        ));
    }

    #[test]
    fn stop_running_indexer_without_one_is_false() {
        // No server on this pipe: nothing runs.
        let name = busy_pipe_name();
        assert!(matches!(
            stop_indexer_on(&name, Duration::from_millis(200), STOP_WAIT),
            Ok(false)
        ));
    }

    #[test]
    fn stop_waits_long_enough_for_a_cancelled_reindex() {
        assert!(STOP_WAIT >= Duration::from_secs(60));
    }
}
