//! `cari --indexer` end to end, unelevated: the indexer walks temporary
//! folders (`CARI_ROOTS`, slow mode), keeps its files in a temporary data
//! folder (`CARI_DATA_DIR`) and listens on a pipe of its own (`CARI_PIPE`),
//! so no test touches a real volume, `%LOCALAPPDATA%` or a real indexer.
#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use cari_cli::indexer::{
    Tick, UPDATE_OFF_NOT_INSTALLED, UPDATE_SKIPPED_NO_STATE_FOLDER, UPDATE_SKIPPED_UNPROTECTED,
    start_updates, update_plan_with, update_tick,
};
use cari_ipc::pipe::{PipeClient, PipeConn};
use cari_ipc::proto::{
    Lang, MAX_REQUEST, MAX_RESPONSE, PROTO_VERSION, Request, Response, SearchReq, SortKey,
    read_frame, write_frame,
};
use cari_update::swap::{read_installed_version, write_installed_version};
use cari_update::testing::{FakeFetch, PAYLOAD, REPO, TEST_PUB};
use cari_update::{Fetch, Outcome, STATE_FILE, UpdateConfig, UpdateError, Version};

/// Whether this test process runs elevated. These tests point Cari at a
/// temporary pipe and data folder through the CARI_* test hooks, which an
/// elevated Cari ignores on purpose, so they can only run unelevated (an
/// elevated CI runner such as GitHub's windows-latest skips them).
fn elevated_skip(test: &str) -> bool {
    if cari_win::is_elevated() {
        eprintln!(
            "{test}: skipped in an elevated process (the CARI_* test hooks are ignored there)"
        );
        return true;
    }
    false
}

const EXE: &str = env!("CARGO_BIN_EXE_cari");

/// A unique temp directory, removed on drop.
struct Temp(PathBuf);

impl Temp {
    fn new(tag: &str) -> Temp {
        let p = std::env::temp_dir().join(format!("cari-ix-{tag}-{}", std::process::id()));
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

/// A folder tree, a second root, an empty data folder and a pipe name of
/// their own.
struct Fixture {
    root: Temp,
    other: Temp,
    data: Temp,
    pipe: String,
}

impl Fixture {
    fn new(tag: &str) -> Fixture {
        static N: AtomicU32 = AtomicU32::new(0);
        let root = Temp::new(&format!("{tag}-root"));
        let other = Temp::new(&format!("{tag}-other"));
        let data = Temp::new(&format!("{tag}-data"));
        let sub = root.0.join("Dokumen");
        std::fs::create_dir_all(&sub).unwrap();
        for (dir, name) in [
            (&root.0, "laporan-2026.pdf"),
            (&root.0, "Laporan Akhir.docx"),
            (&sub, "laporan_lama.txt"),
            (&sub, "laporan.docx"),
            (&root.0, "nota.txt"),
            (&other.0, "resit-kedai.pdf"),
        ] {
            std::fs::write(dir.join(name), b"isi").unwrap();
        }
        let n = N.fetch_add(1, Ordering::Relaxed);
        let pipe = format!(r"\\.\pipe\cari-test-{}-{tag}-{n}", std::process::id());
        Fixture {
            root,
            other,
            data,
            pipe,
        }
    }

    fn roots(&self) -> String {
        format!("{};{}", self.root.0.display(), self.other.0.display())
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(EXE);
        c.args(args)
            .env("CARI_ROOTS", self.roots())
            .env("CARI_DATA_DIR", &self.data.0)
            .env("CARI_PIPE", &self.pipe)
            .env("CARI_LANG", "en")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        c
    }

    fn start(&self) -> Indexer {
        Indexer(self.command(&["--indexer"]).spawn().unwrap())
    }

    fn start_with(&self, key: &str, value: &str) -> Indexer {
        Indexer(
            self.command(&["--indexer"])
                .env(key, value)
                .spawn()
                .unwrap(),
        )
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.data.0.join("cari-indexer-user.log")).unwrap_or_default()
    }
}

/// A running indexer, killed on drop.
struct Indexer(Child);

impl Indexer {
    fn wait(&mut self, limit: Duration) -> Option<ExitStatus> {
        let started = Instant::now();
        loop {
            if let Some(s) = self.0.try_wait().unwrap() {
                return Some(s);
            }
            if started.elapsed() > limit {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Indexer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Connects as the UI does: the server must be this test's `cari.exe`.
/// Retries for a while: the indexer may still be starting.
fn connect(name: &str) -> PipeConn {
    let started = Instant::now();
    loop {
        match PipeClient::connect_expecting(name, Duration::from_secs(2), &[PathBuf::from(EXE)]) {
            Ok(c) => return c,
            Err(e) if started.elapsed() < Duration::from_secs(30) => {
                assert_ne!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("no indexer on {name}: {e}"),
        }
    }
}

fn ask(c: &mut PipeConn, req: &Request) -> Response {
    write_frame(c, req, MAX_REQUEST).unwrap();
    read_frame(c, MAX_RESPONSE).unwrap()
}

fn hello(c: &mut PipeConn) -> Response {
    ask(
        c,
        &Request::Hello {
            version: PROTO_VERSION,
        },
    )
}

fn search_req(seq: u64, query: &str, page: u32) -> Request {
    Request::Search(SearchReq {
        seq,
        query: query.into(),
        page,
        sort: SortKey::Name,
        descending: false,
        show_all: false,
        show_system: false,
        lang: Lang::En,
    })
}

/// (total, paths of the first page, next_offset) of a search.
fn search(c: &mut PipeConn, seq: u64, query: &str, page: u32) -> (u64, Vec<String>, u32) {
    match ask(c, &search_req(seq, query, page)) {
        Response::Results {
            seq: s,
            total,
            rows,
            next_offset,
            ..
        } => {
            assert_eq!(s, seq);
            (
                total,
                rows.into_iter().map(|r| r.path).collect(),
                next_offset,
            )
        }
        other => panic!("search {query:?}: {other:?}"),
    }
}

/// Searches until `query` has `want` hits (the live thread may need a
/// moment), and returns the paths.
fn search_until(c: &mut PipeConn, query: &str, want: u64) -> Vec<String> {
    let started = Instant::now();
    let mut seq = 1000;
    loop {
        seq += 1;
        let (total, paths, _) = search(c, seq, query, 100);
        if total == want {
            return paths;
        }
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "{query:?}: {total} hits, want {want}: {paths:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn names(paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .map(|p| p.rsplit('\\').next().unwrap().to_string())
        .collect()
}

fn shutdown(ix: &mut Indexer, c: &mut PipeConn) {
    assert_eq!(ask(c, &Request::Shutdown), Response::Ok);
    let status = ix.wait(Duration::from_secs(15)).expect("still running");
    assert_eq!(status.code(), Some(0));
}

#[test]
fn indexer_answers_hello_and_search() {
    if elevated_skip("indexer_answers_hello_and_search") {
        return;
    }
    let f = Fixture::new("hello");
    let mut ix = f.start();
    let mut c = connect(&f.pipe);

    match hello(&mut c) {
        Response::Hello {
            version,
            elevated,
            pid,
        } => {
            assert_eq!(version, PROTO_VERSION);
            assert_eq!(elevated, cari_win::is_elevated());
            assert_eq!(pid, ix.0.id());
        }
        other => panic!("{other:?}"),
    }

    let (total, paths, next) = search(&mut c, 1, "laporan", 100);
    assert_eq!(total, 4);
    assert_eq!(next, 4);
    let mut got = names(&paths);
    got.sort();
    assert_eq!(
        got,
        [
            "Laporan Akhir.docx",
            "laporan-2026.pdf",
            "laporan.docx",
            "laporan_lama.txt"
        ]
    );
    assert!(paths.iter().all(|p| Path::new(p).is_file()), "{paths:?}");

    // Paging from next_offset.
    let (total, first, next) = search(&mut c, 2, "laporan", 1);
    assert_eq!((total, first.len(), next), (4, 1, 1));
    match ask(
        &mut c,
        &Request::Page {
            seq: 2,
            offset: next,
            count: 10,
        },
    ) {
        Response::Results {
            seq,
            offset,
            next_offset,
            rows,
            ..
        } => {
            assert_eq!((seq, offset, next_offset, rows.len()), (2, 1, 4, 3));
            assert!(!rows.iter().any(|r| r.path == first[0]));
        }
        other => panic!("{other:?}"),
    }

    // A second connection keeps results of its own.
    let mut c2 = connect(&f.pipe);
    assert!(matches!(hello(&mut c2), Response::Hello { .. }));
    assert_eq!(search(&mut c2, 2, "resit", 10).0, 1);
    match ask(
        &mut c,
        &Request::Page {
            seq: 2,
            offset: 0,
            count: 10,
        },
    ) {
        Response::Results { total, rows, .. } => assert_eq!((total, rows.len()), (4, 4)),
        other => panic!("{other:?}"),
    }

    // A query that does not parse: an error in the request's language.
    match ask(&mut c, &search_req(3, "\"abc", 10)) {
        Response::Error { seq, message } => {
            assert_eq!(seq, 3);
            assert!(message.contains("Unclosed quote"), "{message}");
        }
        other => panic!("{other:?}"),
    }

    match ask(&mut c, &Request::Status) {
        Response::Status { volumes } => {
            assert_eq!(volumes.len(), 2);
            assert!(volumes.iter().all(|v| !v.fast && v.entries > 0));
        }
        other => panic!("{other:?}"),
    }

    shutdown(&mut ix, &mut c);
}

#[test]
fn second_indexer_exits_0_immediately() {
    if elevated_skip("second_indexer_exits_0_immediately") {
        return;
    }
    let f = Fixture::new("second");
    let mut first = f.start();
    let mut c = connect(&f.pipe);
    assert!(matches!(hello(&mut c), Response::Hello { .. }));

    let started = Instant::now();
    let mut second = f.start();
    let status = second
        .wait(Duration::from_secs(10))
        .expect("the second indexer kept running");
    assert_eq!(status.code(), Some(0));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );

    // The first one still serves.
    assert_eq!(search(&mut c, 1, "nota", 10).0, 1);
    shutdown(&mut first, &mut c);
    assert!(f.log().contains("already running"), "{}", f.log());
}

#[test]
fn an_indexer_that_cannot_start_says_why_in_the_user_log() {
    let f = Fixture::new("fatal");
    // Longer than a pipe name may be (256 characters).
    let bad = format!(r"\\.\pipe\{}", "x".repeat(300));
    let mut ix = f.start_with("CARI_PIPE", &bad);
    let pid = ix.0.id();
    let status = ix
        .wait(Duration::from_secs(10))
        .expect("the indexer kept running");
    assert_eq!(status.code(), Some(cari_cli::indexer::EXIT_SETUP));
    let reason = cari_engine::paths::find_fatal(&f.log(), pid)
        .unwrap_or_else(|| panic!("no reason logged for {pid}: {}", f.log()));
    assert!(reason.contains("cannot create the pipe"), "{reason}");
}

#[test]
fn shutdown_saves_and_exits() {
    if elevated_skip("shutdown_saves_and_exits") {
        return;
    }
    let f = Fixture::new("shutdown");
    let mut ix = f.start();
    let mut c = connect(&f.pipe);
    assert!(matches!(hello(&mut c), Response::Hello { .. }));

    // A change the live thread picks up after the first save.
    std::fs::write(f.root.0.join("baru-zq7.txt"), b"baru").unwrap();
    search_until(&mut c, "baru-zq7", 1);
    shutdown(&mut ix, &mut c);

    // The pipe is gone.
    let e = PipeClient::connect_unchecked(&f.pipe, Duration::from_millis(200))
        .err()
        .expect("the pipe is still there");
    assert!(
        matches!(
            e.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::TimedOut
        ),
        "{e}"
    );
    // The command line loads the saved index as it is (slow mode does not
    // walk again), so it finds the file only if the indexer saved it.
    let out = f
        .command(&["cari", "baru-zq7"])
        .stdout(Stdio::piped())
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("baru-zq7.txt"), "stdout: {stdout:?}");
    assert!(f.log().contains("stopped"), "{}", f.log());
}

/// The indexer's hidden session window (class `CariIndexerSession`) in
/// process `pid`, once it exists.
fn session_window(pid: u32) -> windows_sys::Win32::Foundation::HWND {
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowExW, GetWindowThreadProcessId};
    let class: Vec<u16> = "CariIndexerSession".encode_utf16().chain([0]).collect();
    let started = Instant::now();
    loop {
        let mut after = std::ptr::null_mut();
        loop {
            // SAFETY: the class name is NUL-terminated; null parent means
            // top-level windows.
            after = unsafe {
                FindWindowExW(
                    std::ptr::null_mut(),
                    after,
                    class.as_ptr(),
                    std::ptr::null(),
                )
            };
            if after.is_null() {
                break;
            }
            let mut owner = 0u32;
            // SAFETY: `after` is a window handle; `owner` a valid out pointer.
            unsafe { GetWindowThreadProcessId(after, &mut owner) };
            if owner == pid {
                return after;
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "no session window in process {pid}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn session_end_saves_and_exits() {
    if elevated_skip("session_end_saves_and_exits") {
        return;
    }
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SMTO_NORMAL, SendMessageTimeoutW, WM_ENDSESSION, WM_QUERYENDSESSION,
    };
    let f = Fixture::new("logoff");
    let mut ix = f.start();
    let mut c = connect(&f.pipe);
    assert!(matches!(hello(&mut c), Response::Hello { .. }));
    std::fs::write(f.root.0.join("logoff-zq8.txt"), b"baru").unwrap();
    search_until(&mut c, "logoff-zq8", 1);

    let hwnd = session_window(ix.0.id());
    let mut agreed = 0usize;
    // SAFETY: a window of another process; `agreed` is a valid out pointer.
    let sent = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_QUERYENDSESSION,
            0,
            0,
            SMTO_NORMAL,
            5000,
            &mut agreed,
        )
    };
    assert_ne!(sent, 0, "WM_QUERYENDSESSION not answered");
    assert_eq!(agreed, 1, "the indexer must let the session end");
    let mut ignored = 0usize;
    // The window answers once the index is saved (or the process is gone).
    // SAFETY: as above.
    unsafe { SendMessageTimeoutW(hwnd, WM_ENDSESSION, 1, 0, SMTO_NORMAL, 10_000, &mut ignored) };
    let status = ix.wait(Duration::from_secs(15)).expect("still running");
    assert_eq!(status.code(), Some(0), "{}", f.log());

    let out = f
        .command(&["cari", "logoff-zq8"])
        .stdout(Stdio::piped())
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("logoff-zq8.txt"), "stdout: {stdout:?}");
    assert!(f.log().contains("session end"), "{}", f.log());
}

#[test]
fn shutdown_behind_an_unwritable_answer_still_stops() {
    if elevated_skip("shutdown_behind_an_unwritable_answer_still_stops") {
        return;
    }
    let f = Fixture::new("exitbusy");
    let mut ix = f.start();
    let mut c = connect(&f.pipe);
    assert!(matches!(hello(&mut c), Response::Hello { .. }));
    // A search in flight, then Shutdown, then the client is gone before
    // either is answered (the window's Exit): the search's answer cannot be
    // written, which ends the connection before the Shutdown's turn.
    write_frame(&mut c, &search_req(1, "laporan", 100), MAX_REQUEST).unwrap();
    write_frame(&mut c, &Request::Shutdown, MAX_REQUEST).unwrap();
    drop(c);
    let status = ix.wait(Duration::from_secs(15));
    assert_eq!(
        status.and_then(|s| s.code()),
        Some(0),
        "the indexer kept running: {}",
        f.log()
    );
}

#[test]
fn settings_invalid_file_uses_defaults_and_logs_warning() {
    if elevated_skip("settings_invalid_file_uses_defaults_and_logs_warning") {
        return;
    }
    let f = Fixture::new("badsettings");
    std::fs::write(f.data.0.join("settings.toml"), "hotkey = = = [").unwrap();
    let mut ix = f.start();
    let mut c = connect(&f.pipe);
    assert!(matches!(hello(&mut c), Response::Hello { .. }));
    // Defaults: nothing excluded.
    assert_eq!(search(&mut c, 1, "laporan", 10).0, 4);
    let log = f.log();
    assert!(
        log.lines()
            .any(|l| l.contains("WARN") && l.contains("settings.toml")),
        "{log}"
    );
    shutdown(&mut ix, &mut c);
    // The file is left for the user to fix.
    assert_eq!(
        std::fs::read_to_string(f.data.0.join("settings.toml")).unwrap(),
        "hotkey = = = ["
    );
}

/// Settings text excluding the second root and the `Dokumen` folder.
fn excluding(f: &Fixture) -> String {
    format!(
        "excluded_volumes = [{:?}]\nexcluded_folders = [{:?}]\n",
        format!("{}", f.other.0.display()),
        format!("{}", f.root.0.join("Dokumen").display()),
    )
}

#[test]
fn settings_exclusions_apply_and_reindex_rereads_them() {
    if elevated_skip("settings_exclusions_apply_and_reindex_rereads_them") {
        return;
    }
    let f = Fixture::new("exclude");
    std::fs::write(f.data.0.join("settings.toml"), excluding(&f)).unwrap();
    let mut ix = f.start();
    let mut c = connect(&f.pipe);
    assert!(matches!(hello(&mut c), Response::Hello { .. }));

    let mut got = names(&search_until(&mut c, "laporan", 2));
    got.sort();
    assert_eq!(got, ["Laporan Akhir.docx", "laporan-2026.pdf"]);
    assert_eq!(search(&mut c, 2, "resit", 10).0, 0);
    match ask(&mut c, &Request::Status) {
        Response::Status { volumes } => assert_eq!(volumes.len(), 1, "{volumes:?}"),
        other => panic!("{other:?}"),
    }

    // Exclusions removed: a reindex reads the settings again.
    std::fs::write(f.data.0.join("settings.toml"), "").unwrap();
    assert_eq!(ask(&mut c, &Request::Reindex), Response::Ok);
    search_until(&mut c, "laporan", 4);
    search_until(&mut c, "resit", 1);
    shutdown(&mut ix, &mut c);
}

#[test]
fn garbage_frame_drops_only_that_connection() {
    if elevated_skip("garbage_frame_drops_only_that_connection") {
        return;
    }
    use std::io::{Read, Write};

    let f = Fixture::new("garbage");
    let mut ix = f.start();
    let mut good = connect(&f.pipe);
    assert!(matches!(hello(&mut good), Response::Hello { .. }));

    let mut bad = connect(&f.pipe);
    // A frame of three junk bytes.
    bad.write_all(&[3, 0, 0, 0, 0xFF, 0xFF, 0xFF]).unwrap();
    let mut buf = [0u8; 1];
    // The indexer hangs up: end of file or an error, never a reply.
    let n = bad.read(&mut buf).unwrap_or(0);
    assert_eq!(n, 0);

    assert_eq!(search(&mut good, 1, "nota", 10).0, 1);
    let mut fresh = connect(&f.pipe);
    assert!(matches!(hello(&mut fresh), Response::Hello { .. }));
    assert_eq!(search(&mut fresh, 1, "laporan", 10).0, 4);
    shutdown(&mut ix, &mut good);
}

#[test]
fn newer_search_answers_every_request() {
    if elevated_skip("newer_search_answers_every_request") {
        return;
    }
    let f = Fixture::new("burst");
    let mut ix = f.start();
    let mut c = connect(&f.pipe);
    assert!(matches!(hello(&mut c), Response::Hello { .. }));

    // Several searches sent at once, as fast typing does: every one gets a
    // reply (results, or an empty error when a newer search cancelled it),
    // in order, and the last one has its results.
    let queries = ["l", "la", "lap", "lapo", "lapor", "laporan"];
    for (i, q) in queries.iter().enumerate() {
        write_frame(&mut c, &search_req(i as u64 + 1, q, 10), MAX_REQUEST).unwrap();
    }
    for i in 0..queries.len() {
        let r: Response = read_frame(&mut c, MAX_RESPONSE).unwrap();
        let seq = match &r {
            Response::Results { seq, .. } => *seq,
            Response::Error { seq, message } => {
                assert!(message.is_empty(), "{message}");
                *seq
            }
            other => panic!("{other:?}"),
        };
        assert_eq!(seq, i as u64 + 1);
        if i + 1 == queries.len() {
            assert!(matches!(r, Response::Results { total: 4, .. }), "{r:?}");
        }
    }
    shutdown(&mut ix, &mut c);
}

/// Whether the indexer has hung up on `c`: a read gives end of file or an
/// error, never a reply.
fn hung_up(c: &mut PipeConn) -> bool {
    use std::io::Read;
    let mut buf = [0u8; 1];
    c.read(&mut buf).unwrap_or(0) == 0
}

#[test]
fn excluded_folder_stays_out_through_live_changes_even_with_show_all() {
    if elevated_skip("excluded_folder_stays_out_through_live_changes_even_with_show_all") {
        return;
    }
    let f = Fixture::new("leak");
    let dokumen = f.root.0.join("Dokumen");
    std::fs::write(
        f.data.0.join("settings.toml"),
        format!("excluded_folders = [{:?}]\n", dokumen.display().to_string()),
    )
    .unwrap();
    let mut ix = f.start();
    let mut c = connect(&f.pipe);
    assert!(matches!(hello(&mut c), Response::Hello { .. }));
    search_until(&mut c, "laporan", 2);

    // A change inside the excluded folder, then one in the root: the root's
    // refresh lists `Dokumen` again.
    std::fs::write(dokumen.join("rahsia-zq9.txt"), b"x").unwrap();
    std::fs::write(f.root.0.join("luar-zq9.txt"), b"x").unwrap();
    search_until(&mut c, "luar-zq9", 1);
    std::thread::sleep(Duration::from_millis(500));

    for query in ["rahsia-zq9", "laporan_lama", "Dokumen"] {
        let mut req = search_req(7, query, 10);
        if let Request::Search(r) = &mut req {
            r.show_all = true;
        }
        match ask(&mut c, &req) {
            Response::Results { total, rows, .. } => assert_eq!(
                total,
                0,
                "{query}: {:?}",
                rows.iter().map(|r| &r.path).collect::<Vec<_>>()
            ),
            other => panic!("{other:?}"),
        }
    }
    shutdown(&mut ix, &mut c);
}

#[test]
fn first_request_must_be_hello() {
    if elevated_skip("first_request_must_be_hello") {
        return;
    }
    let f = Fixture::new("nohello");
    let mut ix = f.start();
    let mut c = connect(&f.pipe);
    match ask(&mut c, &Request::Status) {
        Response::Error { seq: 0, message } => assert!(!message.is_empty()),
        other => panic!("{other:?}"),
    }
    assert!(hung_up(&mut c));
    let mut good = connect(&f.pipe);
    assert!(matches!(hello(&mut good), Response::Hello { .. }));
    shutdown(&mut ix, &mut good);
}

#[test]
fn shutdown_without_hello_stops_the_indexer() {
    if elevated_skip("shutdown_without_hello_stops_the_indexer") {
        return;
    }
    // Any Cari, of whatever version, can stop this indexer: the frozen
    // Shutdown frame is accepted as the first message.
    let f = Fixture::new("stopfirst");
    let mut ix = f.start();
    let c = connect(&f.pipe);
    cari_ipc::client::shutdown_first(c, Duration::from_secs(30)).unwrap();
    let status = ix.wait(Duration::from_secs(15)).expect("still running");
    assert_eq!(status.code(), Some(0), "{}", f.log());
}

#[test]
fn hello_with_another_version_is_refused() {
    if elevated_skip("hello_with_another_version_is_refused") {
        return;
    }
    let f = Fixture::new("version");
    let mut ix = f.start();
    let mut c = connect(&f.pipe);
    match ask(
        &mut c,
        &Request::Hello {
            version: PROTO_VERSION + 1,
        },
    ) {
        Response::Error { seq: 0, message } => {
            assert!(message.contains("restart"), "{message}")
        }
        other => panic!("{other:?}"),
    }
    assert!(hung_up(&mut c));
    let mut good = connect(&f.pipe);
    assert!(matches!(hello(&mut good), Response::Hello { .. }));
    shutdown(&mut ix, &mut good);
}

#[test]
fn connection_past_the_limit_is_closed_at_once() {
    if elevated_skip("connection_past_the_limit_is_closed_at_once") {
        return;
    }
    let f = Fixture::new("limit");
    let mut ix = f.start();
    let mut held = Vec::new();
    for _ in 0..32 {
        let mut c = connect(&f.pipe);
        assert!(matches!(hello(&mut c), Response::Hello { .. }));
        held.push(c);
    }
    let mut extra = connect(&f.pipe);
    // The request may or may not be written before the hang-up.
    let _ = write_frame(
        &mut extra,
        &Request::Hello {
            version: PROTO_VERSION,
        },
        MAX_REQUEST,
    );
    assert!(hung_up(&mut extra));
    assert!(
        f.log().contains("connections; closing extras"),
        "{}",
        f.log()
    );

    // A place given back is usable again.
    drop(held.pop());
    let started = Instant::now();
    let mut c = loop {
        let mut c = connect(&f.pipe);
        if write_frame(
            &mut c,
            &Request::Hello {
                version: PROTO_VERSION,
            },
            MAX_REQUEST,
        )
        .is_ok()
            && let Ok(Response::Hello { .. }) = read_frame::<_, Response>(&mut c, MAX_RESPONSE)
        {
            break c;
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "no place freed"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    shutdown(&mut ix, &mut c);
}

#[test]
fn idle_connection_is_closed() {
    if elevated_skip("idle_connection_is_closed") {
        return;
    }
    let f = Fixture::new("idle");
    let mut ix = f.start_with("CARI_TEST_IDLE_MS", "300");
    let mut c = connect(&f.pipe);
    assert!(matches!(hello(&mut c), Response::Hello { .. }));
    std::thread::sleep(Duration::from_millis(1500));
    assert!(hung_up(&mut c));
    let mut fresh = connect(&f.pipe);
    assert!(matches!(hello(&mut fresh), Response::Hello { .. }));
    shutdown(&mut ix, &mut fresh);
}

#[test]
fn client_that_stops_reading_loses_its_connection() {
    if elevated_skip("client_that_stops_reading_loses_its_connection") {
        return;
    }
    let f = Fixture::new("noread");
    let long = "x".repeat(150);
    for i in 0..300 {
        std::fs::write(f.other.0.join(format!("isi-{i:03}-{long}.txt")), b"x").unwrap();
    }
    let mut ix = f.start_with("CARI_TEST_WRITE_TIMEOUT_MS", "500");
    let mut c = connect(&f.pipe);
    assert!(matches!(hello(&mut c), Response::Hello { .. }));
    assert_eq!(search(&mut c, 1, "isi-", 10).0, 300);

    // Asks for big pages and never reads the answers.
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for _ in 0..10_000 {
            let page = Request::Page {
                seq: 1,
                offset: 0,
                count: 300,
            };
            if write_frame(&mut c, &page, MAX_REQUEST).is_err() {
                break;
            }
        }
        let _ = done_tx.send(());
    });
    let started = Instant::now();
    while !f.log().contains("write timed out") {
        assert!(started.elapsed() < Duration::from_secs(20), "{}", f.log());
        std::thread::sleep(Duration::from_millis(50));
    }
    // The connection was closed under the client.
    assert!(done_rx.recv_timeout(Duration::from_secs(10)).is_ok());
    let mut fresh = connect(&f.pipe);
    assert!(matches!(hello(&mut fresh), Response::Hello { .. }));
    shutdown(&mut ix, &mut fresh);
}

// ----- Task 9: the elevated indexer updates the installed copy -----

fn v(s: &str) -> Version {
    Version::parse(s).unwrap()
}

#[test]
fn update_plan_cases() {
    let exe = Path::new(r"C:\Program Files\Cari\cari.exe");
    let yes = |_: &Path| true;
    let no = |_: &Path| false;
    let protected = |_: &Path| Ok(true);
    let open = |_: &Path| Ok(false);
    let unreadable = |_: &Path| Err(std::io::Error::other("no such folder"));
    type Installed<'a> = &'a dyn Fn(&Path) -> bool;
    type Protected<'a> = &'a dyn Fn(&Path) -> std::io::Result<bool>;
    let cases: [(&str, bool, Installed, Protected, bool); 5] = [
        ("not elevated", false, &yes, &protected, false),
        ("elevated, another exe", true, &no, &protected, false),
        ("installed, folder not protected", true, &yes, &open, false),
        (
            "installed, folder unreadable",
            true,
            &yes,
            &unreadable,
            false,
        ),
        ("all hold", true, &yes, &protected, true),
    ];
    for (name, elevated, installed, prot, want) in cases {
        let got = update_plan_with(exe, elevated, installed, prot);
        assert_eq!(got.is_some(), want, "{name}");
        if want {
            assert_eq!(got.as_deref(), Some(exe), "{name}");
        }
    }
    // The folder checked is the exe's own.
    let seen = std::sync::Mutex::new(None);
    let record = |dir: &Path| {
        *seen.lock().unwrap() = Some(dir.to_path_buf());
        Ok(true)
    };
    update_plan_with(exe, true, &yes, &record);
    assert_eq!(
        seen.lock().unwrap().as_deref(),
        Some(Path::new(r"C:\Program Files\Cari"))
    );
}

/// A 1.1.0 "installed" `cari.exe` in `<temp>\app`, the state file in a
/// `<temp>\indexer` folder that exists (the protected folder, held by the
/// indexer), and the settings in `<temp>`.
fn installed_setup(tag: &str) -> (Temp, UpdateConfig) {
    let dir = Temp::new(&format!("upd-{tag}"));
    std::fs::create_dir_all(dir.0.join("app")).unwrap();
    std::fs::create_dir_all(dir.0.join("indexer")).unwrap();
    let exe = dir.0.join("app").join("cari.exe");
    std::fs::write(&exe, b"the running exe").unwrap();
    let cfg = UpdateConfig {
        repo: REPO.into(),
        public_key: TEST_PUB.into(),
        current: v("1.1.0"),
        target_exe: exe,
        state_file: dir.0.join("indexer").join(STATE_FILE),
    };
    (dir, cfg)
}

fn set_auto_update(data: &Path, on: bool) {
    std::fs::write(data.join("settings.toml"), format!("auto_update = {on}\n")).unwrap();
}

const NOW: i64 = 1_800_000_000;
const DAY: i64 = 86_400;

fn protected(_: &Path) -> std::io::Result<bool> {
    Ok(true)
}

/// F28: the clock moves a day between ticks, so each check is due and only
/// the opt-out can stop it.
#[test]
fn opt_out_is_read_from_settings_each_tick() {
    let (dir, cfg) = installed_setup("optout");
    let fetch = FakeFetch::release_1_2_0();
    // No settings file: auto_update is on by default.
    assert_eq!(
        update_tick(&cfg, &dir.0, &fetch, &protected, NOW),
        Tick::Checked(Outcome::Installed(v("1.2.0")))
    );
    assert_eq!(fetch.calls(), 3);
    assert_eq!(std::fs::read(&cfg.target_exe).unwrap(), PAYLOAD);
    // I2: the swap is recorded beside the exe, for every user's indexer.
    assert_eq!(
        read_installed_version(install_dir(&cfg)).unwrap(),
        v("1.2.0")
    );

    set_auto_update(&dir.0, false);
    let state = std::fs::read(&cfg.state_file).unwrap();
    assert_eq!(
        update_tick(&cfg, &dir.0, &fetch, &protected, NOW + DAY),
        Tick::OptedOut
    );
    assert_eq!(fetch.calls(), 3, "no fetch after the opt-out");
    assert_eq!(
        std::fs::read(&cfg.state_file).unwrap(),
        state,
        "no check recorded"
    );

    // Turned on again, the next tick checks (the 1.2.0 on disk is pending).
    set_auto_update(&dir.0, true);
    assert_eq!(
        update_tick(&cfg, &dir.0, &fetch, &protected, NOW + DAY),
        Tick::Checked(Outcome::UpToDate)
    );
    assert_eq!(fetch.calls(), 4);

    // An invalid settings file is the default: on.
    std::fs::write(dir.0.join("settings.toml"), "auto_update = = [").unwrap();
    assert_eq!(
        update_tick(&cfg, &dir.0, &fetch, &protected, NOW + 2 * DAY),
        Tick::Checked(Outcome::UpToDate)
    );
    assert_eq!(fetch.calls(), 5);
}

fn install_dir(cfg: &UpdateConfig) -> &Path {
    cfg.target_exe.parent().unwrap()
}

/// I2: another user's indexer installed 1.3.0 (recorded in the protected
/// install folder); this one, still at 1.1.0 with no pending version of
/// its own, is offered 1.2.0 as "latest" (a withdrawn release) and does
/// not install it over 1.3.0.
#[test]
fn another_users_newer_install_blocks_a_downgrade() {
    let (dir, cfg) = installed_setup("record-newer");
    write_installed_version(install_dir(&cfg), v("1.3.0")).unwrap();
    let fetch = FakeFetch::release_1_2_0();
    assert_eq!(
        update_tick(&cfg, &dir.0, &fetch, &protected, NOW),
        Tick::Checked(Outcome::UpToDate)
    );
    assert_eq!(fetch.calls(), 1, "only the JSON");
    assert_eq!(std::fs::read(&cfg.target_exe).unwrap(), b"the running exe");
    assert_eq!(
        read_installed_version(install_dir(&cfg)).unwrap(),
        v("1.3.0")
    );
}

#[test]
fn installed_record_equal_to_the_offer_downloads_nothing() {
    let (dir, cfg) = installed_setup("record-equal");
    write_installed_version(install_dir(&cfg), v("1.2.0")).unwrap();
    let fetch = FakeFetch::release_1_2_0();
    assert_eq!(
        update_tick(&cfg, &dir.0, &fetch, &protected, NOW),
        Tick::Checked(Outcome::UpToDate)
    );
    assert_eq!(fetch.calls(), 1, "no signature or exe download");
    assert_eq!(std::fs::read(&cfg.target_exe).unwrap(), b"the running exe");
}

/// An unreadable record falls back to the running and pending versions.
#[test]
fn unreadable_installed_record_falls_back() {
    let (dir, cfg) = installed_setup("record-bad");
    std::fs::write(
        install_dir(&cfg).join(cari_update::swap::INSTALLED_VERSION_FILE),
        b"not a version",
    )
    .unwrap();
    let fetch = FakeFetch::release_1_2_0();
    assert_eq!(
        update_tick(&cfg, &dir.0, &fetch, &protected, NOW),
        Tick::Checked(Outcome::Installed(v("1.2.0")))
    );
    assert_eq!(
        read_installed_version(install_dir(&cfg)).unwrap(),
        v("1.2.0")
    );
}

/// I1: the per-tick read refuses a settings "file" that is not an
/// ordinary disk file (here a folder): defaults, so the update still runs,
/// and no hang.
#[test]
fn settings_that_are_not_a_file_mean_the_default() {
    let (dir, cfg) = installed_setup("settings-folder");
    std::fs::create_dir(dir.0.join("settings.toml")).unwrap();
    let fetch = FakeFetch::release_1_2_0();
    assert_eq!(
        update_tick(&cfg, &dir.0, &fetch, &protected, NOW),
        Tick::Checked(Outcome::Installed(v("1.2.0")))
    );
}

/// One [`FakeFetch`] the test keeps counting while the thread owns it.
struct Shared(Arc<FakeFetch>);

impl Fetch for Shared {
    fn get(&self, url: &str, max: usize) -> Result<Vec<u8>, UpdateError> {
        self.0.get(url, max)
    }
}

/// The thread reads the opt-out on every tick: off from the start, no
/// request; turned on while it runs, the update happens.
#[test]
fn update_thread_follows_the_opt_out_while_it_runs() {
    let (dir, cfg) = installed_setup("thread");
    set_auto_update(&dir.0, false);
    let fetch = Arc::new(FakeFetch::release_1_2_0());
    let tick = Duration::from_millis(50);
    let thread = start_updates(
        cfg.clone(),
        dir.0.clone(),
        Box::new(Shared(Arc::clone(&fetch))),
        Box::new(protected),
        Duration::ZERO,
        tick,
    );
    std::thread::sleep(tick * 4);
    assert_eq!(fetch.calls(), 0);
    set_auto_update(&dir.0, true);
    let until = Instant::now() + Duration::from_secs(5);
    while fetch.calls() < 3 {
        assert!(Instant::now() < until, "no update after turning it on");
        std::thread::sleep(Duration::from_millis(10));
    }
    thread.stop().expect("the update loop did not panic");
    assert_eq!(std::fs::read(&cfg.target_exe).unwrap(), PAYLOAD);
}

/// `install_dir_is_protected` is asked again before every check.
#[test]
fn unprotected_install_folder_is_not_updated() {
    let (dir, cfg) = installed_setup("unprotected");
    let fetch = FakeFetch::release_1_2_0();
    let asked = std::sync::atomic::AtomicUsize::new(0);
    let open = |d: &Path| {
        asked.fetch_add(1, Ordering::SeqCst);
        assert_eq!(d, cfg.target_exe.parent().unwrap());
        Ok(false)
    };
    let unreadable = |_: &Path| Err(std::io::Error::other("gone"));
    assert_eq!(
        update_tick(&cfg, &dir.0, &fetch, &open, NOW),
        Tick::Refused(UPDATE_SKIPPED_UNPROTECTED)
    );
    assert_eq!(
        update_tick(&cfg, &dir.0, &fetch, &open, NOW + 1),
        Tick::Refused(UPDATE_SKIPPED_UNPROTECTED)
    );
    assert_eq!(asked.load(Ordering::SeqCst), 2);
    assert_eq!(
        update_tick(&cfg, &dir.0, &fetch, &unreadable, NOW + 2),
        Tick::Refused(UPDATE_SKIPPED_UNPROTECTED)
    );
    assert_eq!(fetch.calls(), 0);
    assert!(!cfg.state_file.exists());
    assert_eq!(std::fs::read(&cfg.target_exe).unwrap(), b"the running exe");
}

/// Fail-closed: `UpdateState::save` would create a missing folder, which
/// for the elevated indexer would be an unprotected one. A missing state
/// folder stops the check instead.
#[test]
fn missing_state_folder_is_not_created() {
    let (dir, cfg) = installed_setup("nofolder");
    std::fs::remove_dir(dir.0.join("indexer")).unwrap();
    let fetch = FakeFetch::release_1_2_0();
    assert_eq!(
        update_tick(&cfg, &dir.0, &fetch, &protected, NOW),
        Tick::Refused(UPDATE_SKIPPED_NO_STATE_FOLDER)
    );
    assert_eq!(fetch.calls(), 0);
    assert!(!dir.0.join("indexer").exists());
}

/// F27: a portable indexer says at start that it does not update, and
/// never logs anything else about updates.
#[test]
fn indexer_from_portable_path_never_checks() {
    if elevated_skip("indexer_from_portable_path_never_checks") {
        return;
    }
    let f = Fixture::new("portable");
    let mut ix = f.start();
    let mut c = connect(&f.pipe);
    assert!(matches!(hello(&mut c), Response::Hello { .. }));
    assert_eq!(search(&mut c, 1, "nota", 10).0, 1);
    shutdown(&mut ix, &mut c);
    let log = f.log();
    let lines: Vec<&str> = log.lines().filter(|l| l.contains("update:")).collect();
    assert_eq!(lines.len(), 1, "{log}");
    assert!(lines[0].ends_with(UPDATE_OFF_NOT_INSTALLED), "{log}");
}

/// The window of the installed copy runs unelevated and reads the state
/// file the elevated indexer writes: files in the protected folder inherit
/// read and execute (`FILE_GENERIC_READ` and more) for the user.
#[test]
fn protected_folder_lets_the_user_read_its_files() {
    let sid = "S-1-5-21-1-2-3-1001";
    let sddl = cari_win::secure_dir::protected_dir_sddl(sid);
    let ace = format!("(A;OICI;0x1200a9;;;{sid})");
    assert!(sddl.contains(&ace), "{sddl}");
    // FILE_GENERIC_READ = READ_CONTROL | SYNCHRONIZE | FILE_READ_DATA |
    // FILE_READ_EA | FILE_READ_ATTRIBUTES.
    const FILE_GENERIC_READ: u32 = 0x0012_0089;
    assert_eq!(
        cari_win::secure_dir::USER_READ_MASK & FILE_GENERIC_READ,
        FILE_GENERIC_READ
    );
    assert_eq!(cari_win::secure_dir::USER_READ_MASK, 0x0012_00a9);
}

/// The owner and DACL of `path` in SDDL form.
fn file_sddl(path: &Path) -> String {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{ERROR_SUCCESS, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
        SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    };
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let info = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: valid NUL-terminated path; out pointers are locals; the
    // descriptor is freed with LocalFree below.
    let rc = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            info,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    assert_eq!(
        rc,
        ERROR_SUCCESS,
        "GetNamedSecurityInfoW {}",
        path.display()
    );
    let mut text: *mut u16 = std::ptr::null_mut();
    // SAFETY: sd is a valid descriptor from the call above.
    let ok = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd,
            SDDL_REVISION_1,
            info,
            &mut text,
            std::ptr::null_mut(),
        )
    };
    assert_ne!(ok, 0);
    // SAFETY: text is a NUL-terminated wide string from the call above.
    let s = unsafe {
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
    };
    // SAFETY: both were allocated by the calls above with LocalAlloc.
    unsafe {
        LocalFree(text.cast());
        LocalFree(sd);
    }
    s
}

/// The state file the elevated indexer writes in its protected folder
/// grants the user read (inherited), and nothing more.
#[test]
#[ignore = "needs an elevated terminal"]
fn state_file_in_the_protected_folder_is_readable_by_the_user() {
    assert!(cari_win::is_elevated(), "run from an elevated terminal");
    let sid = cari_win::current_user_sid().unwrap();
    let (dir, mut cfg) = installed_setup("dacl");
    std::fs::remove_dir(dir.0.join("indexer")).unwrap();
    let held = cari_win::secure_dir::open_protected_dir(&dir.0.join("indexer"), &sid).unwrap();
    cfg.state_file = held.path().join(STATE_FILE);
    let fetch = FakeFetch::release_1_2_0();
    assert_eq!(
        update_tick(&cfg, &dir.0, &fetch, &protected, NOW),
        Tick::Checked(Outcome::Installed(v("1.2.0")))
    );
    let sddl = file_sddl(&cfg.state_file).to_uppercase();
    let sid = sid.to_uppercase();
    assert!(
        sddl.contains(&format!("(A;ID;0X1200A9;;;{sid})")),
        "user read not inherited: {sddl}"
    );
    assert!(
        !sddl.contains(&format!(";FA;;;{sid})")),
        "user has more than read: {sddl}"
    );
    held.remove_all().unwrap();
}
