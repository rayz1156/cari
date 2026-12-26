//! `cari.exe` with no arguments opens the search window. `CARI_UI_SMOKE=1`
//! closes it by itself (after the first frame, or with
//! `CARI_UI_SMOKE_QUERY` once that query's first results are drawn), so no
//! test leaves a window open. Every process gets a pipe, roots and data
//! folder of its own: no test reaches a real indexer or volume.
#![cfg(windows)]

use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use cari_ipc::pipe::PipeClient;
use cari_ipc::proto::{
    MAX_REQUEST, MAX_RESPONSE, PROTO_VERSION, Request, Response, read_frame, write_frame,
};

/// GitHub's windows-latest runner has no desktop OpenGL 2.0 ("egui_glow
/// requires opengl 2.0+"), so no window can open there. The smoke tests
/// skip only when GITHUB_ACTIONS=true and still run locally.
fn ci_skip(test: &str) -> bool {
    if std::env::var_os("GITHUB_ACTIONS").is_some_and(|v| v == "true") {
        eprintln!("{test}: skipped on CI: the runner has no desktop OpenGL 2.0");
        return true;
    }
    false
}

const EXE: &str = env!("CARGO_BIN_EXE_cari");

/// A unique temp directory, removed on drop.
struct Temp(PathBuf);

impl Temp {
    fn new(tag: &str) -> Temp {
        let p = std::env::temp_dir().join(format!("cari-ui-{tag}-{}", std::process::id()));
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

/// A child process, killed on drop.
struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn pipe_name(tag: &str) -> String {
    format!(r"\\.\pipe\cari-test-ui-{}-{tag}", std::process::id())
}

/// Runs the window until it exits (at most `limit`); returns its status,
/// stdout and stderr. Panics if it is still open after `limit`.
fn run_window(mut cmd: Command, limit: Duration) -> (ExitStatus, String, String) {
    let child = cmd
        .env("CARI_UI_SMOKE", "1")
        .env("CARI_LANG", "en")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut proc = Proc(child);
    // Read as it comes, so a full pipe never holds the window up.
    let out = drain(proc.0.stdout.take().unwrap());
    let err = drain(proc.0.stderr.take().unwrap());
    let started = Instant::now();
    let status = loop {
        if let Some(s) = proc.0.try_wait().unwrap() {
            break s;
        }
        assert!(
            started.elapsed() < limit,
            "the window did not close within {limit:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    (status, out.join().unwrap(), err.join().unwrap())
}

/// Reads `r` to the end on a thread of its own.
fn drain(mut r: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = r.read_to_string(&mut s);
        s
    })
}

#[test]
fn window_opens_and_closes_with_exit_0_and_no_stdout() {
    if ci_skip("window_opens_and_closes_with_exit_0_and_no_stdout") {
        return;
    }
    let data = Temp::new("smoke-data");
    let mut cmd = Command::new(EXE);
    cmd.env("CARI_DATA_DIR", &data.0)
        .env("CARI_ROOTS", &data.0)
        .env("CARI_PIPE", pipe_name("plain"));
    let (status, out, err) = run_window(cmd, Duration::from_secs(20));
    assert_eq!(status.code(), Some(0), "stderr: {err}");
    assert_eq!(out, "");
}

/// `cari --hidden` (the logon Run entry) starts with no window, only the
/// tray icon; the smoke hook says so on stderr and exits. The window's log
/// says updates are off in a build without a release key (F27).
#[test]
fn hidden_start_shows_no_window() {
    if ci_skip("hidden_start_shows_no_window") {
        return;
    }
    let data = Temp::new("hidden-data");
    let mut cmd = Command::new(EXE);
    cmd.arg("--hidden")
        .env("CARI_DATA_DIR", &data.0)
        .env("CARI_ROOTS", &data.0)
        .env("CARI_PIPE", pipe_name("hidden"));
    let (status, out, err) = run_window(cmd, Duration::from_secs(20));
    assert_eq!(status.code(), Some(0), "stderr: {err}");
    assert_eq!(out, "");
    assert!(
        err.contains("cari-ui smoke: visible=false"),
        "stderr: {err}"
    );
    let log = std::fs::read_to_string(data.0.join("cari-ui.log")).unwrap_or_default();
    if option_env!("CARI_UPDATE_REPO").is_none() {
        assert!(log.contains("update: off"), "log: {log}");
    }
}

/// A `--hidden` window waits in the tray, and a second launch shows it, as
/// the tray icon or the hotkey would.
#[test]
fn a_hidden_start_is_shown_by_a_second_launch() {
    if ci_skip("a_hidden_start_is_shown_by_a_second_launch") {
        return;
    }
    let data = Temp::new("hidden-show-data");
    let pipe = pipe_name("hidden-show");
    let mut child = Command::new(EXE)
        .arg("--hidden")
        .env("CARI_UI_SMOKE", "1")
        .env("CARI_UI_SMOKE_STAY", "1")
        .env("CARI_LANG", "en")
        .env("CARI_DATA_DIR", &data.0)
        .env("CARI_ROOTS", &data.0)
        .env("CARI_PIPE", &pipe)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let err = child.stderr.take().unwrap();
    let mut hidden = Proc(child);
    let (tx, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(err).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    wait_for_line(&lines, "cari-ui smoke: tray ready", Duration::from_secs(40));
    // Another `--hidden` (a second logon entry) leaves it hidden (F23).
    let mut again = Command::new(EXE);
    again
        .arg("--hidden")
        .env("CARI_DATA_DIR", &data.0)
        .env("CARI_ROOTS", &data.0)
        .env("CARI_PIPE", &pipe);
    let (status, _, err) = run_window(again, Duration::from_secs(15));
    assert_eq!(status.code(), Some(0), "stderr: {err}");
    assert!(
        lines.recv_timeout(Duration::from_secs(1)).is_err(),
        "the hidden window was shown"
    );
    let mut cmd = Command::new(EXE);
    cmd.env("CARI_DATA_DIR", &data.0)
        .env("CARI_ROOTS", &data.0)
        .env("CARI_PIPE", &pipe);
    let (status, _, err) = run_window(cmd, Duration::from_secs(15));
    assert_eq!(status.code(), Some(0), "stderr: {err}");
    wait_for_line(&lines, "cari-ui smoke: shown", Duration::from_secs(10));
    assert_eq!(exit_code(&mut hidden, Duration::from_secs(15)), Some(0));
}

/// Waits until the indexer on `pipe` answers Hello.
fn wait_for_indexer(pipe: &str, indexer: &mut Proc) {
    let started = Instant::now();
    loop {
        if let Ok(mut conn) =
            PipeClient::connect_expecting(pipe, Duration::from_secs(2), &[PathBuf::from(EXE)])
        {
            let hello = Request::Hello {
                version: PROTO_VERSION,
            };
            write_frame(&mut conn, &hello, MAX_REQUEST).unwrap();
            let r: Response = read_frame(&mut conn, MAX_RESPONSE).unwrap();
            assert!(matches!(r, Response::Hello { .. }), "{r:?}");
            return;
        }
        assert!(
            indexer.0.try_wait().unwrap().is_none(),
            "the indexer exited early"
        );
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the indexer did not answer"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn the_window_shows_the_indexers_results_for_a_typed_query() {
    if ci_skip("the_window_shows_the_indexers_results_for_a_typed_query") {
        return;
    }
    let roots = Temp::new("ix-roots");
    let ix_data = Temp::new("ix-data");
    let ui_roots = Temp::new("ui-roots");
    let ui_data = Temp::new("ui-data");
    let sub = roots.0.join("Dokumen");
    std::fs::create_dir_all(&sub).unwrap();
    for (dir, name) in [
        (&roots.0, "laporan-2026.pdf"),
        (&roots.0, "Laporan Akhir.docx"),
        (&sub, "laporan.docx"),
        (&roots.0, "nota.txt"),
    ] {
        std::fs::write(dir.join(name), b"isi").unwrap();
    }
    let pipe = pipe_name("query");
    let mut indexer = Proc(
        Command::new(EXE)
            .arg("--indexer")
            .env("CARI_ROOTS", &roots.0)
            .env("CARI_DATA_DIR", &ix_data.0)
            .env("CARI_PIPE", &pipe)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_for_indexer(&pipe, &mut indexer);

    // The window's own roots are empty: its rows can only come over the
    // pipe.
    let mut cmd = Command::new(EXE);
    cmd.env("CARI_DATA_DIR", &ui_data.0)
        .env("CARI_ROOTS", &ui_roots.0)
        .env("CARI_PIPE", &pipe)
        .env("CARI_UI_SMOKE_QUERY", "laporan");
    let (status, out, err) = run_window(cmd, Duration::from_secs(40));
    assert_eq!(status.code(), Some(0), "stderr: {err}");
    assert_eq!(out, "");
    assert!(
        err.contains("cari-ui smoke: 3 rows (Some(Slow))"),
        "stderr: {err}"
    );
}

#[test]
fn without_an_indexer_the_window_searches_its_own_index() {
    if ci_skip("without_an_indexer_the_window_searches_its_own_index") {
        return;
    }
    let roots = Temp::new("local-roots");
    let data = Temp::new("local-data");
    std::fs::write(roots.0.join("laporan.txt"), b"isi").unwrap();
    std::fs::write(roots.0.join("nota.txt"), b"isi").unwrap();
    let mut cmd = Command::new(EXE);
    cmd.env("CARI_DATA_DIR", &data.0)
        .env("CARI_ROOTS", &roots.0)
        .env("CARI_PIPE", pipe_name("local"))
        .env("CARI_UI_SMOKE_QUERY", "laporan");
    let (status, out, err) = run_window(cmd, Duration::from_secs(40));
    assert_eq!(status.code(), Some(0), "stderr: {err}");
    assert_eq!(out, "");
    assert!(
        err.contains("cari-ui smoke: 1 rows (Some(Local))"),
        "stderr: {err}"
    );
}

/// A window that hides itself and waits for the tray to show it
/// (`CARI_UI_SMOKE_STAY`). Its stderr lines arrive on the channel as they
/// are written; stdout is collected.
fn staying_window(
    pipe: &str,
    data: &Temp,
) -> (
    Proc,
    mpsc::Receiver<String>,
    std::thread::JoinHandle<String>,
) {
    let mut child = Command::new(EXE)
        .env("CARI_UI_SMOKE", "1")
        .env("CARI_UI_SMOKE_STAY", "1")
        .env("CARI_LANG", "en")
        .env("CARI_DATA_DIR", &data.0)
        .env("CARI_ROOTS", &data.0)
        .env("CARI_PIPE", pipe)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let out = drain(child.stdout.take().unwrap());
    let err = child.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(err).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    (Proc(child), rx, out)
}

/// Waits for a line containing `want`; returns the lines read meanwhile
/// (with it last) or panics after `limit`.
fn wait_for_line(lines: &mpsc::Receiver<String>, want: &str, limit: Duration) -> Vec<String> {
    let until = Instant::now() + limit;
    let mut seen = Vec::new();
    loop {
        let left = until.saturating_duration_since(Instant::now());
        match lines.recv_timeout(left) {
            Ok(l) => {
                let done = l.contains(want);
                seen.push(l);
                if done {
                    return seen;
                }
            }
            Err(_) => panic!("no {want:?} within {limit:?}; stderr so far: {seen:?}"),
        }
    }
}

/// Waits up to `limit` for the process to end; its exit code.
fn exit_code(proc: &mut Proc, limit: Duration) -> Option<i32> {
    let until = Instant::now() + limit;
    loop {
        if let Some(s) = proc.0.try_wait().unwrap() {
            return s.code();
        }
        assert!(Instant::now() < until, "still running after {limit:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_second_launch_shows_the_hidden_first_window_and_exits_0() {
    if ci_skip("a_second_launch_shows_the_hidden_first_window_and_exits_0") {
        return;
    }
    let data = Temp::new("second-data");
    let pipe = pipe_name("second");
    let (mut first, lines, first_out) = staying_window(&pipe, &data);
    wait_for_line(&lines, "cari-ui smoke: tray ready", Duration::from_secs(40));

    // Had it opened a window of its own, it would wait to be shown (and
    // say "tray ready") instead of exiting.
    let mut cmd = Command::new(EXE);
    cmd.env("CARI_UI_SMOKE_STAY", "1")
        .env("CARI_DATA_DIR", &data.0)
        .env("CARI_ROOTS", &data.0)
        .env("CARI_PIPE", &pipe);
    let started = Instant::now();
    let (status, out, err) = run_window(cmd, Duration::from_secs(15));
    assert_eq!(status.code(), Some(0), "stderr: {err}");
    assert_eq!(out, "");
    assert!(
        !err.contains("tray ready"),
        "the second launch opened a window: {err}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "took {:?}",
        started.elapsed()
    );

    // The hidden first window was shown, then left by the tray's Exit path.
    wait_for_line(&lines, "cari-ui smoke: shown", Duration::from_secs(10));
    assert_eq!(exit_code(&mut first, Duration::from_secs(15)), Some(0));
    assert_eq!(first_out.join().unwrap(), "");
}

#[test]
fn two_launches_at_once_leave_one_window() {
    if ci_skip("two_launches_at_once_leave_one_window") {
        return;
    }
    let data = Temp::new("race-data");
    let pipe = pipe_name("race");
    let (mut a, a_lines, _a_out) = staying_window(&pipe, &data);
    let (mut b, b_lines, _b_out) = staying_window(&pipe, &data);
    // The one that lost the race shows the other's window and exits; the
    // other is shown and exits too.
    assert_eq!(exit_code(&mut a, Duration::from_secs(40)), Some(0));
    assert_eq!(exit_code(&mut b, Duration::from_secs(40)), Some(0));
    let a_err: Vec<String> = a_lines.try_iter().collect();
    let b_err: Vec<String> = b_lines.try_iter().collect();
    let shown = |e: &[String]| e.iter().any(|l| l.contains("cari-ui smoke: shown"));
    assert!(
        shown(&a_err) != shown(&b_err),
        "exactly one window: a {a_err:?}, b {b_err:?}"
    );
}

/// The tray windows of class `class` that belong to process `pid`.
fn tray_windows_of(class: &str, pid: u32) -> Vec<isize> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowExW, GetWindowThreadProcessId};
    let class: Vec<u16> = class.encode_utf16().chain([0]).collect();
    let mut found = Vec::new();
    let mut after = std::ptr::null_mut();
    loop {
        // SAFETY: `class` is NUL-terminated; `after` is a window this loop
        // found (or none).
        let hwnd = unsafe {
            FindWindowExW(
                std::ptr::null_mut(),
                after,
                class.as_ptr(),
                std::ptr::null(),
            )
        };
        if hwnd.is_null() {
            return found;
        }
        after = hwnd;
        let mut owner = 0u32;
        // SAFETY: a plain query on the found window.
        unsafe { GetWindowThreadProcessId(hwnd, &mut owner) };
        if owner == pid {
            found.push(hwnd as isize);
        }
    }
}

/// A WM_CLOSE from outside (a tool that closes windows, an installer) to
/// the tray's hidden window: Cari ends cleanly, the way the menu's Exit
/// ends it, instead of staying behind with no way to reach it. (`taskkill`
/// without `/F` would do this for a visible window; it posts nothing to a
/// window that is hidden, as Cari's are.)
#[test]
fn a_close_from_outside_ends_a_hidden_window_cleanly() {
    if ci_skip("a_close_from_outside_ends_a_hidden_window_cleanly") {
        return;
    }
    use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
    let data = Temp::new("close-data");
    let pipe = pipe_name("close");
    let (mut window, lines, out) = staying_window(&pipe, &data);
    wait_for_line(&lines, "cari-ui smoke: tray ready", Duration::from_secs(40));
    // Only this test's own child: its tray window, by class and process.
    let (class, _) = cari_ui::instance_names(Some(&pipe));
    let trays = tray_windows_of(&class, window.0.id());
    assert_eq!(trays.len(), 1, "one tray window for {class}");
    // SAFETY: posting to a window of our child process.
    let posted = unsafe { PostMessageW(trays[0] as _, WM_CLOSE, 0, 0) };
    assert_ne!(posted, 0);
    assert_eq!(exit_code(&mut window, Duration::from_secs(15)), Some(0));
    assert_eq!(out.join().unwrap(), "");
}
