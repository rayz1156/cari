#![cfg(windows)]

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use cari_fallback::watch::{DirWatcher, Watch};

struct Temp(PathBuf);

impl Temp {
    fn new() -> Temp {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("cari-watch-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Temp(dir)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Every changed path reported within `within`.
fn collect(w: &mut DirWatcher, within: Duration) -> Vec<String> {
    let end = Instant::now() + within;
    let mut out = Vec::new();
    while Instant::now() < end {
        match w.next(Duration::from_millis(50)).expect("watch") {
            Watch::Changed(paths) => out.extend(paths),
            Watch::Overflow => panic!("overflow"),
            Watch::Timeout => {}
        }
    }
    out
}

#[test]
fn reports_changes_below_the_root_relative_to_it() {
    let t = Temp::new();
    fs::create_dir(t.0.join("sub")).unwrap();
    let mut w = DirWatcher::open(&t.0).expect("open");
    fs::write(t.0.join(r"sub\baru.txt"), "x").unwrap();
    let seen = collect(&mut w, Duration::from_millis(400));
    assert!(
        seen.iter().any(|p| p.eq_ignore_ascii_case(r"sub\baru.txt")),
        "{seen:?}"
    );
}

#[test]
fn times_out_when_nothing_changes() {
    let t = Temp::new();
    let mut w = DirWatcher::open(&t.0).expect("open");
    let start = Instant::now();
    assert!(matches!(
        w.next(Duration::from_millis(60)).expect("watch"),
        Watch::Timeout
    ));
    assert!(start.elapsed() >= Duration::from_millis(50));
}

#[test]
fn missing_root_is_an_error() {
    let t = Temp::new();
    assert!(DirWatcher::open(&t.0.join("tiada")).is_err());
}
