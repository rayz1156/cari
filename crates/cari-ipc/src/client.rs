//! A client's connection to the indexer, shared by the command line and
//! the search window: the `Hello` handshake and the answer timeouts.
//!
//! The `Hello` gets [`HELLO_TIMEOUT`] (an indexer still loading its volumes
//! answers it only once they are loaded) and every answer after it gets
//! [`REPLY_TIMEOUT`]. When an answer is late the connection is shut
//! ([`PipeConn::shutdown`]), so the blocked read fails with `TimedOut`
//! instead of hanging.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::pipe::PipeConn;
use crate::proto::{
    MAX_REQUEST, MAX_RESPONSE, PROTO_VERSION, Request, Response, read_frame, write_frame,
};

/// How long to look for a running indexer.
pub const CONNECT_TIMEOUT: Duration = Duration::from_millis(300);
/// Longest wait for the answer to `Hello`, which the indexer sends once
/// its volumes are loaded.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest wait for one answer after the `Hello`: a search over millions
/// of entries can take seconds.
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(30);

/// Why the handshake failed.
#[derive(Debug)]
pub enum HandshakeError {
    /// No answer (timed out, or the connection broke).
    NoAnswer(io::Error),
    /// An answer this version cannot use: another protocol version, a
    /// refusal, or a frame it cannot read.
    OldIndexer,
}

/// A connection to the indexer, past the `Hello`.
pub struct Session {
    conn: PipeConn,
    watchdog: Watchdog,
    reply_timeout: Duration,
    elevated: bool,
}

impl Session {
    /// Says `Hello` on `conn`, waiting at most `hello_timeout` for its
    /// answer and `reply_timeout` for each answer from then on.
    pub fn handshake(
        conn: PipeConn,
        hello_timeout: Duration,
        reply_timeout: Duration,
    ) -> Result<Session, HandshakeError> {
        let closer = conn.try_clone().map_err(HandshakeError::NoAnswer)?;
        let mut session = Session {
            conn,
            watchdog: Watchdog::start(closer).map_err(HandshakeError::NoAnswer)?,
            reply_timeout,
            elevated: false,
        };
        let hello = Request::Hello {
            version: PROTO_VERSION,
        };
        match session.ask_within(&hello, hello_timeout) {
            Ok(Response::Hello {
                version, elevated, ..
            }) if version == PROTO_VERSION => {
                session.elevated = elevated;
                Ok(session)
            }
            Ok(_) => Err(HandshakeError::OldIndexer),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => Err(HandshakeError::OldIndexer),
            Err(e) => Err(HandshakeError::NoAnswer(e)),
        }
    }

    /// Whether the indexer runs elevated (fast mode).
    pub fn elevated(&self) -> bool {
        self.elevated
    }

    /// Sends `req` and reads its answer, within the reply timeout. After an
    /// `Err` the connection must not be used again.
    pub fn ask(&mut self, req: &Request) -> io::Result<Response> {
        self.ask_within(req, self.reply_timeout)
    }

    /// Sends `req` and reads its answer, within `timeout`.
    pub fn ask_within(&mut self, req: &Request, timeout: Duration) -> io::Result<Response> {
        self.watchdog.arm(timeout);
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

    /// The connection, for a caller that writes requests and reads answers
    /// on threads of its own (and so keeps its own time).
    pub fn into_conn(self) -> PipeConn {
        self.conn
    }
}

/// Asks the indexer on `conn` to stop with a `Shutdown` as the very first
/// message, no `Hello` (see [`Request::Shutdown`]): any indexer of this
/// version or a later one accepts it, so it stops an indexer whose `Hello`
/// did not match. Waits up to `timeout` for its `Ok`.
///
/// `Ok(())` once the indexer agreed; it then saves, drops its pipe and
/// exits. Another answer (an older indexer refuses anything but `Hello`)
/// gives `InvalidData`; no answer, the error of the read.
pub fn shutdown_first(conn: PipeConn, timeout: Duration) -> io::Result<()> {
    let closer = conn.try_clone()?;
    let mut session = Session {
        conn,
        watchdog: Watchdog::start(closer)?,
        reply_timeout: timeout,
        elevated: false,
    };
    match session.ask_within(&Request::Shutdown, timeout)? {
        Response::Ok => Ok(()),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the indexer refused to stop: {other:?}"),
        )),
    }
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
    fn start(closer: PipeConn) -> io::Result<Watchdog> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            cv: Condvar::new(),
            fired: AtomicBool::new(false),
        });
        let thread = {
            let shared = Arc::clone(&shared);
            thread::Builder::new()
                .name("cari-reply-watch".into())
                .spawn(move || watch(&shared, &closer))?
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

    /// Starts the clock: the answer must come within `timeout`.
    fn arm(&self, timeout: Duration) {
        self.lock().deadline = Some(Instant::now() + timeout);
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

/// The watchdog thread. `State::deadline` holds when time runs out.
fn watch(shared: &Shared, closer: &PipeConn) {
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
            Some(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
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
