#![cfg(windows)]

use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use cari_ipc::pipe::{PipeClient, PipeServer, pipe_exists, pipe_name};
use cari_ipc::proto::{
    MAX_REQUEST, MAX_RESPONSE, PROTO_VERSION, Request, Response, read_frame, write_frame,
};

const TIMEOUT: Duration = Duration::from_secs(5);

/// A pipe name no other test (or test run) uses.
fn unique_name() -> String {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    pipe_name(&format!("test-{}-{n}", std::process::id()))
}

fn me() -> String {
    cari_win::current_user_sid().unwrap()
}

/// Answers every `Hello` on one connection with a `Hello` until the client
/// hangs up.
fn serve_hellos(mut conn: cari_ipc::pipe::PipeConn) {
    while let Ok(Request::Hello { version }) = read_frame(&mut conn, MAX_REQUEST) {
        let reply = Response::Hello {
            version,
            elevated: false,
            pid: std::process::id(),
        };
        if write_frame(&mut conn, &reply, MAX_RESPONSE).is_err() {
            break;
        }
    }
}

/// A server thread that accepts and drops connections until stopped. A
/// client that hangs up at once may never be returned by `accept`, so tests
/// with such clients stop the server instead of waiting for an accept.
struct Acceptor {
    waker: cari_ipc::pipe::PipeWaker,
    thread: thread::JoinHandle<()>,
}

impl Acceptor {
    fn stop(self) {
        self.waker.wake();
        self.thread.join().unwrap();
    }
}

fn accept_until_woken(server: PipeServer) -> Acceptor {
    let waker = server.waker();
    let thread = thread::spawn(move || while server.accept().is_ok() {});
    Acceptor { waker, thread }
}

fn hello(conn: &mut cari_ipc::pipe::PipeConn) -> Response {
    let req = Request::Hello {
        version: PROTO_VERSION,
    };
    write_frame(conn, &req, MAX_REQUEST).unwrap();
    read_frame(conn, MAX_RESPONSE).unwrap()
}

#[test]
fn pipe_name_has_the_cari_prefix() {
    assert_eq!(pipe_name("S-1-5-18"), r"\\.\pipe\cari-S-1-5-18");
}

#[test]
fn roundtrip_hello() {
    let name = unique_name();
    let server = PipeServer::bind(&name, &me()).unwrap();
    let t = thread::spawn(move || {
        let (conn, _) = server.accept().unwrap();
        serve_hellos(conn);
    });
    let mut conn = PipeClient::connect_unchecked(&name, TIMEOUT).unwrap();
    match hello(&mut conn) {
        Response::Hello { version, pid, .. } => {
            assert_eq!(version, PROTO_VERSION);
            assert_eq!(pid, std::process::id());
        }
        other => panic!("unexpected {other:?}"),
    }
    drop(conn);
    t.join().unwrap();
}

#[test]
fn client_sid_is_current_user() {
    let name = unique_name();
    let server = PipeServer::bind(&name, &me()).unwrap();
    let t = thread::spawn(move || server.accept().map(|(_, sid)| sid));
    let _conn = PipeClient::connect_unchecked(&name, TIMEOUT).unwrap();
    assert_eq!(t.join().unwrap().unwrap(), me());
}

#[test]
fn second_bind_fails_already_exists() {
    let name = unique_name();
    let _first = PipeServer::bind(&name, &me()).unwrap();
    let err = PipeServer::bind(&name, &me()).err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
}

#[test]
fn bind_again_after_drop() {
    let name = unique_name();
    drop(PipeServer::bind(&name, &me()).unwrap());
    PipeServer::bind(&name, &me()).unwrap();
}

#[test]
fn pipe_exists_while_bound_and_connects_nothing() {
    let name = unique_name();
    assert!(!pipe_exists(&name).unwrap());
    let server = PipeServer::bind(&name, &me()).unwrap();
    assert!(pipe_exists(&name).unwrap());
    // Asking made no connection: the instance is still free.
    assert!(pipe_exists(&name).unwrap());
    let t = thread::spawn(move || {
        let r = server.accept().map(|(_, sid)| sid);
        (server, r)
    });
    let conn = PipeClient::connect_unchecked(&name, TIMEOUT).unwrap();
    let (server, r) = t.join().unwrap();
    assert_eq!(r.unwrap(), me());
    drop(conn);
    drop(server);
    assert!(!pipe_exists(&name).unwrap());
}

#[test]
fn bind_refuses_a_malformed_sid() {
    let name = unique_name();
    let err = PipeServer::bind(&name, "S-1-5-18)(A;;GA;;;WD")
        .err()
        .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
}

#[test]
fn connect_times_out_when_no_server() {
    let name = unique_name();
    let start = Instant::now();
    let err = PipeClient::connect_unchecked(&name, Duration::from_millis(200))
        .err()
        .unwrap();
    let took = start.elapsed();
    assert!(
        matches!(
            err.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::NotFound
        ),
        "{err:?}"
    );
    assert!(took >= Duration::from_millis(150), "gave up after {took:?}");
    assert!(took < Duration::from_secs(2), "took {took:?}");
}

#[test]
fn connect_waits_for_a_server_that_starts_late() {
    let name = unique_name();
    let late = name.clone();
    let t = thread::spawn(move || {
        thread::sleep(Duration::from_millis(150));
        let server = PipeServer::bind(&late, &me()).unwrap();
        let (conn, _) = server.accept().unwrap();
        serve_hellos(conn);
    });
    let mut conn = PipeClient::connect_unchecked(&name, TIMEOUT).unwrap();
    assert!(matches!(hello(&mut conn), Response::Hello { .. }));
    drop(conn);
    t.join().unwrap();
}

#[test]
fn checked_connect_refuses_foreign_server() {
    let name = unique_name();
    let server = PipeServer::bind(&name, &me()).unwrap();
    let t = accept_until_woken(server);
    let allowed = [PathBuf::from(r"C:\nowhere\cari.exe")];
    let err = PipeClient::connect_expecting(&name, TIMEOUT, &allowed)
        .err()
        .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
    t.stop();
}

#[test]
fn checked_connect_accepts_its_own_exe() {
    let name = unique_name();
    let server = PipeServer::bind(&name, &me()).unwrap();
    let t = thread::spawn(move || {
        let (conn, _) = server.accept().unwrap();
        serve_hellos(conn);
    });
    let mut conn = PipeClient::connect(&name, TIMEOUT).unwrap();
    assert!(matches!(hello(&mut conn), Response::Hello { .. }));
    drop(conn);
    t.join().unwrap();
}

#[test]
fn checked_connect_ignores_case_and_verbatim_prefix() {
    let name = unique_name();
    let server = PipeServer::bind(&name, &me()).unwrap();
    let t = accept_until_woken(server);
    let exe = std::env::current_exe().unwrap();
    let upper = PathBuf::from(exe.to_string_lossy().to_uppercase());
    let verbatim = PathBuf::from(format!(r"\\?\{}", exe.display()));
    PipeClient::connect_expecting(&name, TIMEOUT, &[upper, verbatim]).unwrap();
    t.stop();
}

#[test]
fn dacl_denies_other_sid() {
    // An elevated server also lets Administrators in (see `pipe_sddl`), so
    // an elevated test process would be let in too.
    if cari_win::is_elevated() {
        eprintln!(
            "dacl_denies_other_sid: skipped in an elevated process (Administrators are allowed)"
        );
        return;
    }
    let name = unique_name();
    let _server = PipeServer::bind(&name, "S-1-5-21-1-2-3-1001").unwrap();
    let err = PipeClient::connect_unchecked(&name, TIMEOUT).err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
}

#[test]
fn serves_clients_one_after_another() {
    let name = unique_name();
    let server = PipeServer::bind(&name, &me()).unwrap();
    let t = thread::spawn(move || {
        for _ in 0..5 {
            let (conn, _) = server.accept().unwrap();
            serve_hellos(conn);
        }
    });
    for _ in 0..5 {
        let mut conn = PipeClient::connect_unchecked(&name, TIMEOUT).unwrap();
        assert!(matches!(hello(&mut conn), Response::Hello { .. }));
    }
    t.join().unwrap();
}

#[test]
fn serves_clients_at_the_same_time() {
    const CLIENTS: usize = 8;
    let name = unique_name();
    let server = PipeServer::bind(&name, &me()).unwrap();
    let t = thread::spawn(move || {
        let mut workers = Vec::new();
        for _ in 0..CLIENTS {
            let (conn, _) = server.accept().unwrap();
            workers.push(thread::spawn(move || serve_hellos(conn)));
        }
        for w in workers {
            w.join().unwrap();
        }
    });
    // Every client stays connected until all have had an answer, so the
    // server must hold several connections at once.
    let mut conns: Vec<_> = (0..CLIENTS)
        .map(|_| {
            let mut c = PipeClient::connect_unchecked(&name, TIMEOUT).unwrap();
            assert!(matches!(hello(&mut c), Response::Hello { .. }));
            c
        })
        .collect();
    for c in &mut conns {
        assert!(matches!(hello(c), Response::Hello { .. }));
    }
    drop(conns);
    t.join().unwrap();
}

#[test]
fn accepts_from_several_threads() {
    let name = unique_name();
    let server = std::sync::Arc::new(PipeServer::bind(&name, &me()).unwrap());
    let acceptors: Vec<_> = (0..3)
        .map(|_| {
            let server = server.clone();
            thread::spawn(move || {
                let (conn, _) = server.accept().unwrap();
                serve_hellos(conn);
            })
        })
        .collect();
    let mut conns: Vec<_> = (0..3)
        .map(|_| PipeClient::connect_unchecked(&name, TIMEOUT).unwrap())
        .collect();
    for c in &mut conns {
        assert!(matches!(hello(c), Response::Hello { .. }));
    }
    drop(conns);
    for a in acceptors {
        a.join().unwrap();
    }
}

#[test]
fn waker_interrupts_a_blocked_accept() {
    let name = unique_name();
    let server = PipeServer::bind(&name, &me()).unwrap();
    let waker = server.waker();
    let t = thread::spawn(move || {
        let err = server.accept().err().unwrap();
        // Later calls give up at once too.
        let again = server.accept().err().unwrap();
        (err.kind(), again.kind())
    });
    thread::sleep(Duration::from_millis(100));
    waker.wake();
    assert_eq!(
        t.join().unwrap(),
        (io::ErrorKind::Interrupted, io::ErrorKind::Interrupted)
    );
}

#[test]
fn waker_stops_every_blocked_accept() {
    let name = unique_name();
    let server = std::sync::Arc::new(PipeServer::bind(&name, &me()).unwrap());
    let waker = server.waker();
    let acceptors: Vec<_> = (0..3)
        .map(|_| {
            let server = server.clone();
            thread::spawn(move || server.accept().err().map(|e| e.kind()))
        })
        .collect();
    thread::sleep(Duration::from_millis(100));
    waker.wake();
    for a in acceptors {
        assert_eq!(a.join().unwrap(), Some(io::ErrorKind::Interrupted));
    }
}

#[test]
fn clone_reads_while_the_original_writes() {
    let name = unique_name();
    let server = PipeServer::bind(&name, &me()).unwrap();
    let t = thread::spawn(move || {
        let (mut conn, _) = server.accept().unwrap();
        let mut reader = conn.try_clone().unwrap();
        // The reader blocks waiting for the client while the original
        // writes; synchronous I/O on one file object would serialise the two
        // and hang here.
        let r = thread::spawn(move || {
            let mut b = [0u8; 4];
            reader.read_exact(&mut b).unwrap();
            b
        });
        thread::sleep(Duration::from_millis(50));
        conn.write_all(b"ping").unwrap();
        r.join().unwrap()
    });
    let mut conn = PipeClient::connect_unchecked(&name, TIMEOUT).unwrap();
    let mut b = [0u8; 4];
    conn.read_exact(&mut b).unwrap();
    assert_eq!(&b, b"ping");
    conn.write_all(b"pong").unwrap();
    assert_eq!(&t.join().unwrap(), b"pong");
}

#[test]
fn server_drop_delivers_pending_data_then_eof() {
    let name = unique_name();
    let server = PipeServer::bind(&name, &me()).unwrap();
    let t = thread::spawn(move || {
        let (mut conn, _) = server.accept().unwrap();
        conn.write_all(&vec![7u8; 200_000]).unwrap();
    });
    let mut conn = PipeClient::connect_unchecked(&name, TIMEOUT).unwrap();
    let mut all = Vec::new();
    conn.read_to_end(&mut all).unwrap();
    assert_eq!(all.len(), 200_000);
    t.join().unwrap();
}

#[test]
fn shutdown_unblocks_a_stuck_reader() {
    let name = unique_name();
    let server = PipeServer::bind(&name, &me()).unwrap();
    // The server accepts and then never writes.
    let (tx, rx) = std::sync::mpsc::channel();
    let t = thread::spawn(move || {
        let (conn, _) = server.accept().unwrap();
        rx.recv().ok();
        drop(conn);
    });
    let conn = PipeClient::connect_unchecked(&name, TIMEOUT).unwrap();
    let mut reader = conn.try_clone().unwrap();
    let r = thread::spawn(move || {
        let mut b = [0u8; 1];
        reader.read(&mut b)
    });
    thread::sleep(Duration::from_millis(100));
    conn.shutdown();
    let err = r.join().unwrap().err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted, "{err}");
    // Later I/O fails at once instead of blocking.
    let mut again = conn.try_clone().unwrap();
    assert!(again.read(&mut [0u8; 1]).is_err());
    tx.send(()).unwrap();
    t.join().unwrap();
}

#[test]
fn shutdown_before_the_read_starts_still_fails_it() {
    let name = unique_name();
    let server = PipeServer::bind(&name, &me()).unwrap();
    let t = accept_until_woken(server);
    let mut conn = PipeClient::connect_unchecked(&name, TIMEOUT).unwrap();
    conn.shutdown();
    let err = conn.read(&mut [0u8; 1]).err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted, "{err}");
    drop(conn);
    t.stop();
}
