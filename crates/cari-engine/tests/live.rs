//! Loading every real volume twice. Run elevated for the fast path:
//!
//! `cargo test -p cari-engine --release -- --ignored --nocapture`
//!
//! Index files go to `CARI_DATA_DIR` when it is set, else to a folder in
//! `%TEMP%`, never to the real data folder.
#![cfg(windows)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use cari_engine::load::{LoadedVolume, Mode, load_all_in};

fn data_dir() -> PathBuf {
    let dir = std::env::var_os("CARI_DATA_DIR")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("cari-live-test"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn report(label: &str, took: Duration, volumes: &[LoadedVolume], dir: &std::path::Path) {
    println!("{label}: {took:?}");
    for v in volumes {
        let info = v.index.info();
        let file = cari_engine::paths::index_path_in(dir, info.serial);
        let size = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
        println!(
            "  {}  {:?}  {} entries  {:?}  stale={}  file {:.1} MB  save_error={:?}  warnings={:?}",
            info.root,
            info.fs,
            v.index.live_len(),
            v.mode,
            v.stale,
            size as f64 / 1e6,
            v.save_error,
            v.warnings
        );
    }
}

#[test]
#[ignore = "reads every volume; run elevated for the fast path"]
fn load_all_twice() {
    let dir = data_dir();
    println!("data folder {}", dir.display());

    let t = Instant::now();
    let (first, errors) = load_all_in(&dir, false);
    report("first load", t.elapsed(), &first, &dir);
    for (root, e) in &errors {
        println!("  error {root}: {e}");
    }
    assert!(!first.is_empty(), "no volume loaded");

    let t = Instant::now();
    let (second, errors) = load_all_in(&dir, false);
    let took = t.elapsed();
    report("second load", took, &second, &dir);
    for (root, e) in &errors {
        println!("  error {root}: {e}");
    }

    let all_fast = second.iter().all(|v| v.mode == Mode::Fast);
    let entries: usize = second.iter().map(|v| v.index.live_len()).sum();
    if cari_win::is_elevated() && all_fast && entries <= 2_000_000 {
        // Spec: restart from a saved index plus USN catch-up < 1 s, for the
        // 2 million entries the performance targets are set at.
        assert!(took < Duration::from_secs(1), "second load took {took:?}");
    } else {
        println!(
            "second load {took:?} for {entries} entries (1 s target checked only when \
             elevated, all fast and <= 2,000,000 entries)"
        );
    }
}
