//! `cari.exe` with no arguments opens the search window. `CARI_UI_SMOKE=1`
//! closes it after the first frame, so the test leaves no window open.
#![cfg(windows)]

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn window_opens_and_closes_with_exit_0_and_no_stdout() {
    let data = std::env::temp_dir().join(format!("cari-ui-smoke-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    std::fs::create_dir_all(&data).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_cari"))
        .env("CARI_UI_SMOKE", "1")
        .env("CARI_DATA_DIR", &data)
        .env("CARI_ROOTS", &data)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let started = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break Some(s);
        }
        if started.elapsed() > Duration::from_secs(10) {
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let Some(status) = status else {
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&data);
        panic!("the window did not close within 10 s");
    };
    let mut out = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    let _ = std::fs::remove_dir_all(&data);

    assert_eq!(status.code(), Some(0), "stderr: {err}");
    assert_eq!(out, "");
}
