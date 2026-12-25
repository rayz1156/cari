//! The window's backend against a real `cari --indexer`: it connects as
//! the window does (the server must be this test's `cari.exe`), searches
//! over the pipe, and when the indexer is killed reports the loss and
//! falls back to its own index. Every process gets a pipe, roots and data
//! folder of its own; no real volume or indexer is touched.
#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cari_engine::live::LiveConfig;
use cari_engine::load;
use cari_engine::privacy::PrivacyMasks;
use cari_engine::settings::Settings;
use cari_ipc::pipe::PipeClient;
use cari_ipc::proto::{Lang, Request, Response, SearchReq, SortKey};
use cari_ui::backend::{BackendDeps, BackendHandle, Event, LocalParts, Mode};

const EXE: &str = env!("CARGO_BIN_EXE_cari");

struct Temp(PathBuf);

impl Temp {
    fn new(tag: &str) -> Temp {
        let p = std::env::temp_dir().join(format!("cari-uib-{tag}-{}", std::process::id()));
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

struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn search(seq: u64, q: &str) -> Request {
    Request::Search(SearchReq {
        seq,
        query: q.to_string(),
        page: 100,
        sort: SortKey::Name,
        descending: false,
        show_all: false,
        show_system: false,
        lang: Lang::En,
    })
}

/// The next event other than a Status or Ok answer, within `limit`.
fn next(backend: &BackendHandle, limit: Duration) -> Event {
    let deadline = Instant::now() + limit;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match backend.wait(left) {
            Some(Event::Response(Response::Ok | Response::Status { .. })) => {}
            Some(e) => return e,
            None => panic!("no event within {limit:?}"),
        }
    }
}

/// The names in the results of search `seq`.
fn names(ev: Event, seq: u64) -> Vec<String> {
    match ev {
        Event::Response(Response::Results { seq: s, rows, .. }) if s == seq => {
            let mut n: Vec<String> = rows
                .iter()
                .map(|r| r.path[r.name_start as usize..].to_string())
                .collect();
            n.sort();
            n
        }
        other => panic!("expected the results of search {seq}, got {other:?}"),
    }
}

/// Local mode over `root` only.
fn local_over(root: &Path, data: &Path) -> cari_ui::backend::LoadLocalFn {
    let root = root.to_path_buf();
    let data = data.to_path_buf();
    Arc::new(move |_s: &Settings| {
        let (volumes, errors) = load::load_roots_in(&data, std::slice::from_ref(&root), false);
        assert!(errors.is_empty(), "{errors:?}");
        let roots: Vec<String> = volumes
            .iter()
            .map(|v| v.index.info().root.clone())
            .collect();
        Ok(LocalParts {
            volumes,
            index_dir: data.clone(),
            live: LiveConfig {
                volumes_fn: Some(Arc::new(move || roots.clone())),
                ..LiveConfig::default()
            },
            masks: PrivacyMasks::with_paths(|_, _| cari_win::HiddenPaths::default()),
            hold: None,
        })
    })
}

#[test]
fn the_backend_searches_the_indexer_and_falls_back_to_local_when_it_dies() {
    let ix_roots = Temp::new("ix-roots");
    let ix_data = Temp::new("ix-data");
    let ui_roots = Temp::new("ui-roots");
    let ui_data = Temp::new("ui-data");
    for name in ["laporan-a.pdf", "laporan-b.docx", "nota.txt"] {
        std::fs::write(ix_roots.0.join(name), b"isi").unwrap();
    }
    std::fs::write(ui_roots.0.join("laporan-tempatan.txt"), b"isi").unwrap();
    let pipe = format!(r"\\.\pipe\cari-test-uib-{}", std::process::id());
    let mut indexer = Proc(
        Command::new(EXE)
            .arg("--indexer")
            .env("CARI_ROOTS", &ix_roots.0)
            .env("CARI_DATA_DIR", &ix_data.0)
            .env("CARI_PIPE", &pipe)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    // Wait for the pipe, as a window started after the indexer would.
    let started = Instant::now();
    while PipeClient::connect_expecting(&pipe, Duration::from_millis(500), &[PathBuf::from(EXE)])
        .is_err()
    {
        assert!(
            indexer.0.try_wait().unwrap().is_none(),
            "the indexer exited"
        );
        assert!(started.elapsed() < Duration::from_secs(60), "no indexer");
        std::thread::sleep(Duration::from_millis(100));
    }

    let deps = BackendDeps {
        connect: Arc::new(|name, timeout| {
            PipeClient::connect_expecting(name, timeout, &[PathBuf::from(EXE)])
        }),
        load_local: local_over(&ui_roots.0, &ui_data.0),
        pipe_name: pipe.clone(),
        may_launch: false,
        retry_every: Duration::from_millis(200),
        ..BackendDeps::real()
    };
    let wake: cari_ui::backend::WakeFn = Arc::new(|| {});
    let mut backend = BackendHandle::start(Settings::default(), deps, wake).unwrap();
    assert_eq!(
        next(&backend, Duration::from_secs(10)),
        Event::Ready {
            mode: Mode::Slow,
            restart: false
        }
    );
    backend.send(search(1, "laporan"));
    assert_eq!(
        names(next(&backend, Duration::from_secs(10)), 1),
        ["laporan-a.pdf", "laporan-b.docx"]
    );

    drop(indexer);
    assert_eq!(next(&backend, Duration::from_secs(10)), Event::Lost);
    assert_eq!(
        next(&backend, Duration::from_secs(20)),
        Event::Ready {
            mode: Mode::Local,
            restart: true
        }
    );
    backend.send(search(2, "laporan"));
    assert_eq!(
        names(next(&backend, Duration::from_secs(10)), 2),
        ["laporan-tempatan.txt"]
    );
}
