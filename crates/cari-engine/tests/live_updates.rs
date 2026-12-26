//! Live updates on temp folders walked as volumes (slow mode), plus one
//! elevated test of the fast path on the system drive.
#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use cari_engine::live::{Live, LiveConfig};
use cari_engine::load::{load_root_in, load_roots_in};
use cari_engine::paths;
use cari_engine::service::{ConnId, Service};
use cari_ipc::proto::{Lang, Response, SearchReq, SortKey};

const SID: &str = "S-1-5-21-9-9-9-500";

/// A unique temp directory, removed on drop.
struct Temp(PathBuf);

impl Temp {
    fn new(tag: &str) -> Temp {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("cari-liveup-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Temp(p)
    }

    /// The root as the index records it.
    fn root(&self) -> String {
        format!("{}\\", self.0.display())
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn config() -> LiveConfig {
    LiveConfig {
        poll_volumes: Duration::from_millis(100),
        ..LiveConfig::default()
    }
}

/// A service over `roots`, each walked as a volume, with its data folder.
fn service(roots: &[&Temp]) -> (Arc<Service>, Temp) {
    let data = Temp::new("data");
    let roots: Vec<PathBuf> = roots.iter().map(|t| t.0.clone()).collect();
    let (vols, errors) = load_roots_in(&data.0, &roots, false);
    assert!(errors.is_empty(), "{errors:?}");
    (Service::new(vols, data.0.clone()), data)
}

/// Every root `roots` lists, fixed for the test's lifetime.
fn fixed(roots: Vec<String>) -> Arc<Mutex<Vec<String>>> {
    Arc::new(Mutex::new(roots))
}

fn config_with(roots: &Arc<Mutex<Vec<String>>>) -> LiveConfig {
    let roots = Arc::clone(roots);
    LiveConfig {
        volumes_fn: Some(Arc::new(move || roots.lock().unwrap().clone())),
        ..config()
    }
}

/// Tries a search gives up after when every try raced a volume set change.
const FIND_TRIES: usize = 5;

/// Names of the rows `query` finds, every file shown.
///
/// A search that races a change of the volume set (a volume added, removed or
/// swapped by the live manager) answers `Error` with an empty message; that is
/// retried, up to `FIND_TRIES` times.
fn find(svc: &Service, query: &str) -> Vec<String> {
    let req = SearchReq {
        seq: 1,
        query: query.to_string(),
        page: 100,
        sort: SortKey::Name,
        descending: false,
        show_all: true,
        show_system: true,
        lang: Lang::En,
    };
    for _ in 0..FIND_TRIES {
        match svc.search(SID, ConnId(1), &req, &AtomicBool::new(false)) {
            Response::Results { rows, .. } => {
                return rows
                    .into_iter()
                    .map(|r| r.path[r.name_start as usize..].to_string())
                    .collect();
            }
            Response::Error { message, .. } if message.is_empty() => {
                std::thread::sleep(Duration::from_millis(10));
            }
            other => panic!("expected results, got {other:?}"),
        }
    }
    panic!("search raced a volume set change {FIND_TRIES} times in a row")
}

/// Polls until `done` holds, up to `within`; returns the time taken.
fn wait_for(within: Duration, mut done: impl FnMut() -> bool) -> Option<Duration> {
    let start = Instant::now();
    while start.elapsed() < within {
        if done() {
            return Some(start.elapsed());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    done().then(|| start.elapsed())
}

fn roots_in_status(svc: &Service) -> Vec<String> {
    match svc.status() {
        Response::Status { volumes } => volumes.into_iter().map(|v| v.root).collect(),
        other => panic!("expected status, got {other:?}"),
    }
}

#[test]
fn slow_live_sees_create_within_1s() {
    let root = Temp::new("create");
    let (svc, _data) = service(&[&root]);
    let live = Live::start(Arc::clone(&svc), config_with(&fixed(vec![root.root()])));
    assert!(find(&svc, "baru.txt").is_empty());

    std::fs::write(root.0.join("baru.txt"), "x").unwrap();
    let took = wait_for(Duration::from_secs(3), || {
        find(&svc, "baru.txt") == ["baru.txt"]
    });
    live.stop();
    let took = took.expect("baru.txt never found");
    assert!(took < Duration::from_secs(1), "found after {took:?}");
}

#[test]
fn slow_live_sees_create_in_new_subfolder() {
    let root = Temp::new("subdir");
    let (svc, _data) = service(&[&root]);
    let live = Live::start(Arc::clone(&svc), config_with(&fixed(vec![root.root()])));

    std::fs::create_dir_all(root.0.join(r"projek\dalam")).unwrap();
    std::fs::write(root.0.join(r"projek\dalam\nota.txt"), "x").unwrap();
    let took = wait_for(Duration::from_secs(3), || {
        find(&svc, "nota.txt") == ["nota.txt"]
    });
    live.stop();
    let took = took.expect("nota.txt never found");
    assert!(took < Duration::from_secs(1), "found after {took:?}");
}

#[test]
fn slow_live_sees_delete_and_rename_within_1s() {
    let root = Temp::new("delren");
    std::fs::create_dir(root.0.join("sub")).unwrap();
    std::fs::write(root.0.join(r"sub\buang.txt"), "x").unwrap();
    std::fs::write(root.0.join(r"sub\lama.txt"), "x").unwrap();
    let (svc, _data) = service(&[&root]);
    assert_eq!(find(&svc, "buang.txt"), ["buang.txt"]);
    let live = Live::start(Arc::clone(&svc), config_with(&fixed(vec![root.root()])));

    std::fs::remove_file(root.0.join(r"sub\buang.txt")).unwrap();
    std::fs::rename(root.0.join(r"sub\lama.txt"), root.0.join(r"sub\baharu.txt")).unwrap();
    let took = wait_for(Duration::from_secs(3), || {
        find(&svc, "buang.txt").is_empty()
            && find(&svc, "lama.txt").is_empty()
            && find(&svc, "baharu.txt") == ["baharu.txt"]
    });
    live.stop();
    let took = took.expect("delete or rename never seen");
    assert!(took < Duration::from_secs(1), "seen after {took:?}");
}

fn modified(p: &Path) -> SystemTime {
    std::fs::metadata(p).unwrap().modified().unwrap()
}

#[test]
fn stop_returns_within_2s_and_saves_dirty() {
    let root = Temp::new("save");
    let (svc, data) = service(&[&root]);
    let serial = {
        let set = svc.volumes();
        let v = set[0].read().unwrap();
        v.index().info().serial
    };
    let file = paths::index_path_in(&data.0, serial);
    let before = modified(&file);
    let live = Live::start(Arc::clone(&svc), config_with(&fixed(vec![root.root()])));

    // Coarse file-time resolution: make sure a later save shows.
    std::thread::sleep(Duration::from_millis(50));
    std::fs::write(root.0.join("kotor.txt"), "x").unwrap();
    wait_for(Duration::from_secs(3), || {
        find(&svc, "kotor.txt") == ["kotor.txt"]
    })
    .expect("kotor.txt never found");

    let start = Instant::now();
    live.stop();
    let took = start.elapsed();
    assert!(took < Duration::from_secs(2), "stop took {took:?}");
    assert!(modified(&file) > before, "the index file was not saved");

    // The saved file holds the change.
    let (again, errors) = load_roots_in(&data.0, std::slice::from_ref(&root.0), false);
    assert!(errors.is_empty(), "{errors:?}");
    let ix = &again[0].index;
    assert!(ix.iter_live().any(|s| ix.name(s) == "kotor.txt"));
}

#[test]
fn clean_volume_is_not_saved_on_stop() {
    let root = Temp::new("clean");
    let (svc, data) = service(&[&root]);
    let serial = svc.volumes()[0].read().unwrap().index().info().serial;
    let file = paths::index_path_in(&data.0, serial);
    let before = modified(&file);
    let live = Live::start(Arc::clone(&svc), config_with(&fixed(vec![root.root()])));
    std::thread::sleep(Duration::from_millis(50));
    live.stop();
    assert_eq!(modified(&file), before);
}

#[test]
fn periodic_save_writes_dirty_volumes() {
    let root = Temp::new("periodic");
    let (svc, data) = service(&[&root]);
    let serial = svc.volumes()[0].read().unwrap().index().info().serial;
    let file = paths::index_path_in(&data.0, serial);
    let before = modified(&file);
    let cfg = LiveConfig {
        save_every: Duration::from_millis(300),
        ..config_with(&fixed(vec![root.root()]))
    };
    let live = Live::start(Arc::clone(&svc), cfg);
    std::thread::sleep(Duration::from_millis(50));
    std::fs::write(root.0.join("berkala.txt"), "x").unwrap();
    let saved = wait_for(Duration::from_secs(3), || modified(&file) > before);
    live.stop();
    saved.expect("never saved by the timer");
}

#[test]
fn removed_root_disappears() {
    let keep = Temp::new("keep");
    let gone = Temp::new("gone");
    std::fs::write(keep.0.join("tinggal.txt"), "x").unwrap();
    std::fs::write(gone.0.join("hilang.txt"), "x").unwrap();
    let (svc, _data) = service(&[&keep, &gone]);
    let roots = fixed(vec![keep.root(), gone.root()]);
    let live = Live::start(Arc::clone(&svc), config_with(&roots));
    assert_eq!(find(&svc, "hilang.txt"), ["hilang.txt"]);

    let _ = std::fs::remove_dir_all(&gone.0);
    *roots.lock().unwrap() = vec![keep.root()];
    let gone_root = gone.root();
    let took = wait_for(Duration::from_secs(3), || {
        !roots_in_status(&svc)
            .iter()
            .any(|r| r.eq_ignore_ascii_case(&gone_root))
    });
    assert!(took.is_some(), "{:?} still in status", gone.root());
    assert!(find(&svc, "hilang.txt").is_empty());
    assert_eq!(find(&svc, "tinggal.txt"), ["tinggal.txt"]);

    // The remaining volume is still live.
    std::fs::write(keep.0.join("lagi.txt"), "x").unwrap();
    let seen = wait_for(Duration::from_secs(3), || {
        find(&svc, "lagi.txt") == ["lagi.txt"]
    });
    live.stop();
    seen.expect("lagi.txt never found");
}

#[test]
fn new_root_is_loaded_and_live() {
    let first = Temp::new("first");
    let added = Temp::new("added");
    std::fs::write(added.0.join("pasang.txt"), "x").unwrap();
    let (svc, _data) = service(&[&first]);
    let roots = fixed(vec![first.root()]);
    let live = Live::start(Arc::clone(&svc), config_with(&roots));
    assert!(find(&svc, "pasang.txt").is_empty());

    roots.lock().unwrap().push(added.root());
    let loaded = wait_for(Duration::from_secs(5), || {
        find(&svc, "pasang.txt") == ["pasang.txt"]
    });
    assert!(loaded.is_some(), "the new root was not loaded");
    // Give its live thread a moment to start, then change it.
    let live_flag = wait_for(Duration::from_secs(3), || match svc.status() {
        Response::Status { volumes } => volumes.iter().all(|v| v.live),
        _ => false,
    });
    assert!(live_flag.is_some(), "volumes not marked live");
    std::fs::write(added.0.join("kemudian.txt"), "x").unwrap();
    let seen = wait_for(Duration::from_secs(3), || {
        find(&svc, "kemudian.txt") == ["kemudian.txt"]
    });
    live.stop();
    seen.expect("kemudian.txt never found");
}

#[test]
fn volumes_are_marked_live_while_running() {
    let root = Temp::new("flag");
    let (svc, _data) = service(&[&root]);
    let live = Live::start(Arc::clone(&svc), config_with(&fixed(vec![root.root()])));
    let on = match svc.status() {
        Response::Status { volumes } => volumes.iter().all(|v| v.live),
        _ => false,
    };
    live.stop();
    assert!(on, "not live after start");
}

/// Elevated: the system drive in fast mode, changes through the USN journal.
#[test]
#[ignore = "needs an elevated terminal"]
fn fast_live_sees_create_within_1s() {
    let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    let root = format!("{drive}\\");
    let data = Temp::new("fastdata");
    let loaded = load_root_in(&data.0, &root, false).expect("load the system drive");
    assert_eq!(loaded.mode, cari_engine::load::Mode::Fast, "not elevated?");
    let entries = loaded.index.live_len();
    let svc = Service::new(vec![loaded], data.0.clone());
    let live = Live::start(Arc::clone(&svc), config_with(&fixed(vec![root])));

    static NEXT: AtomicU32 = AtomicU32::new(0);
    let name = format!(
        "cari-live-{}-{}.txt",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let file = std::env::temp_dir().join(&name);
    std::fs::write(&file, "x").unwrap();
    let took = wait_for(Duration::from_secs(5), || {
        find(&svc, &name) == [name.clone()]
    });
    let _ = std::fs::remove_file(&file);
    let stop = Instant::now();
    live.stop();
    let stopped = stop.elapsed();
    println!("found after {took:?}; stop took {stopped:?} for {entries} entries");
    let took = took.expect("never found");
    assert!(took < Duration::from_secs(1), "found after {took:?}");
    // The blocked journal read is cancelled; the save included. The 2 s
    // target holds for the 2 million entries the performance targets are
    // set at; the final save grows with the index, so a larger system
    // drive gets 0.5 s more per million entries above that.
    let extra_millions = entries.saturating_sub(2_000_000) as f64 / 1_000_000.0;
    let limit = Duration::from_secs(2) + Duration::from_secs_f64(0.5 * extra_millions);
    assert!(
        stopped < limit,
        "stop took {stopped:?} for {entries} entries (limit {limit:?})"
    );
}
