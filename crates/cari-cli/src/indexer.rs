//! `cari --indexer`: the long-lived indexer (spec §7.1). It owns the pipe
//! `\\.\pipe\cari-<user SID>`, keeps every volume loaded and live, and
//! answers the UI and the command line.
//!
//! **Start.** The data folder, the log and the settings come first; then
//! the pipe is bound, so a second indexer finds it taken and exits with 0
//! before loading anything. Only then are the volumes loaded (less the
//! excluded ones) and the live threads started. A client that connects
//! while the volumes load waits for its first answer.
//!
//! **Connections.** Each gets a [`ConnId`] and a thread. A reader thread
//! decodes requests into a queue; the connection thread answers them in
//! order, one response per request. A `Search` arriving makes the search
//! before it stop (its answer is then an empty `Error`), so fast typing
//! never queues up work. The client's SID comes from the pipe (the token of
//! the process on the other end), never from a message. When the
//! connection ends, its kept results are dropped ([`Service::close`]). A
//! frame that does not decode ends that connection only.
//!
//! **Requests.** `Reindex` reads the settings again and reloads every
//! volume from scratch in the background (answering `Ok` at once); the old
//! indexes are searched until the new ones replace them. `Shutdown` answers
//! `Ok`, stops the live threads (which saves every changed index) and
//! exits with 0.
//!
//! **Exclusions** (settings): excluded volumes are not loaded, excluded
//! folders are left out of walks, and every client's privacy mask hides
//! them too, which is what keeps them out of results on volumes read from
//! the `$MFT`. "Papar semua fail" turns the mask off and shows them there.
//!
//! [`PIPE_ENV`] (test-only) replaces the pipe name, alongside `CARI_ROOTS`
//! and `CARI_DATA_DIR`.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use cari_engine::live::{Live, LiveConfig};
use cari_engine::load::{self, Exclusions, LoadError, LoadedVolume};
use cari_engine::log::{Level, init_log, log};
use cari_engine::paths;
use cari_engine::privacy::PrivacyMasks;
use cari_engine::service::{ConnId, Service};
use cari_engine::settings::Settings;
use cari_ipc::pipe::{PIPE_ENV, PipeConn, PipeServer, PipeWaker, indexer_pipe_name};
use cari_ipc::proto::{
    MAX_REQUEST, MAX_RESPONSE, PROTO_VERSION, Request, Response, read_frame, write_frame,
};

/// Exit code of a normal stop, or of an indexer that found another one
/// already running.
pub const EXIT_OK: i32 = 0;
/// Exit code of a setup error (logged).
pub const EXIT_FATAL: i32 = 2;

/// Pause after an `accept` error, so a lasting one does not spin.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

/// Runs the indexer until a client asks it to stop. Returns the exit code.
pub fn run_indexer() -> i32 {
    let dir = match paths::data_dir() {
        Ok(dir) => dir,
        Err(e) => {
            // No folder for the log either.
            eprintln!("cari --indexer: data folder: {e}");
            return EXIT_FATAL;
        }
    };
    init_log(&dir, "indexer");
    let settings = load_settings(&dir);
    let sid = match cari_win::current_user_sid() {
        Ok(sid) => sid,
        Err(e) => return fatal(&format!("current user unknown: {e}")),
    };
    let name = indexer_pipe_name(&sid);
    let server = match PipeServer::bind(&name, &sid) {
        Ok(server) => server,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            log(Level::Info, &format!("already running on {name}; exiting"));
            return EXIT_OK;
        }
        Err(e) => return fatal(&format!("cannot create the pipe {name}: {e}")),
    };
    let elevated = cari_win::is_elevated();
    log(
        Level::Info,
        &format!(
            "started on {name} ({}){}",
            if elevated { "elevated" } else { "not elevated" },
            if std::env::var_os(PIPE_ENV).is_some() {
                " [test pipe]"
            } else {
                ""
            }
        ),
    );

    apply_exclusions(&settings);
    let volumes = load_volumes(false);
    let svc = Service::with_privacy(volumes, dir.clone(), masks());
    let live = Live::start(Arc::clone(&svc), LiveConfig::default());
    let ctx = Arc::new(Ctx {
        svc,
        data_dir: dir,
        elevated,
        stop: AtomicBool::new(false),
        waker: server.waker(),
        reindexing: Arc::new(AtomicBool::new(false)),
    });
    serve(&server, &ctx);
    drop(server);
    live.stop();
    log(Level::Info, "stopped");
    EXIT_OK
}

fn fatal(msg: &str) -> i32 {
    log(Level::Error, msg);
    eprintln!("cari --indexer: {msg}");
    EXIT_FATAL
}

/// The settings in `dir`; an unusable file is logged and the defaults used.
fn load_settings(dir: &Path) -> Settings {
    let (settings, warning) = Settings::load(dir);
    if let Some(w) = warning {
        log(Level::Warn, &w);
    }
    settings
}

/// Makes the settings' exclusions the process's. Folders are resolved to
/// their full long names (an 8.3 or relative path would otherwise match
/// nothing); one that does not exist is kept as an absolute path.
fn apply_exclusions(s: &Settings) {
    let folders = s
        .excluded_folder_paths()
        .iter()
        .filter_map(|p| resolve(p))
        .collect();
    let volumes = s
        .excluded_volumes
        .iter()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .collect();
    load::set_exclusions(Exclusions { volumes, folders });
}

fn resolve(p: &Path) -> Option<PathBuf> {
    match std::fs::canonicalize(p) {
        Ok(full) => Some(strip_verbatim(&full)),
        Err(_) => std::path::absolute(p).ok(),
    }
}

/// `\\?\C:\x` → `C:\x`, `\\?\UNC\srv\share` → `\\srv\share`.
fn strip_verbatim(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p.to_path_buf()
    }
}

/// Privacy masks that also hide the excluded folders, for every client.
fn masks() -> PrivacyMasks {
    PrivacyMasks::with_paths(|root, sid| {
        let mut p = cari_win::default_hidden_prefixes(root, sid);
        let root_key = root.to_lowercase();
        p.hide.extend(
            load::excluded_folders()
                .iter()
                .map(|f| f.display().to_string())
                .filter(|f| f.to_lowercase().starts_with(&root_key)),
        );
        p
    })
}

/// Loads every volume (`rescan`: from scratch) and logs what went wrong.
fn load_volumes(rescan: bool) -> Vec<LoadedVolume> {
    let (volumes, errors) = load::load_all(rescan);
    log_load(&volumes, &errors);
    volumes
}

fn log_load(volumes: &[LoadedVolume], errors: &[(String, LoadError)]) {
    for v in volumes {
        let root = &v.index.info().root;
        log(
            Level::Info,
            &format!(
                "{root}: {} entries, {:?}{}",
                v.index.live_len(),
                v.mode,
                if v.stale { ", stale" } else { "" }
            ),
        );
        for w in &v.warnings {
            log(Level::Warn, &format!("{root}: {w}"));
        }
        if let Some(e) = &v.save_error {
            log(Level::Warn, &format!("{root}: index not saved: {e}"));
        }
    }
    for (root, e) in errors {
        log(Level::Error, &format!("{root}: not loaded: {e}"));
    }
}

/// What every connection shares.
struct Ctx {
    svc: Arc<Service>,
    data_dir: PathBuf,
    elevated: bool,
    /// A client asked the indexer to stop.
    stop: AtomicBool,
    waker: PipeWaker,
    /// A reindex is running.
    reindexing: Arc<AtomicBool>,
}

impl Ctx {
    fn request_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.waker.wake();
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }
}

/// Accepts connections until a client asks the indexer to stop.
fn serve(server: &PipeServer, ctx: &Arc<Ctx>) {
    let mut last = 0u64;
    let mut last_error = String::new();
    while !ctx.stopping() {
        match server.accept() {
            Ok((conn, client_sid)) => {
                last += 1;
                let id = ConnId(last);
                let ctx = Arc::clone(ctx);
                let spawned = thread::Builder::new()
                    .name(format!("cari-conn-{last}"))
                    .spawn(move || connection(&ctx, conn, &client_sid, id));
                if let Err(e) = spawned {
                    log(Level::Error, &format!("connection thread: {e}"));
                }
            }
            Err(_) if ctx.stopping() => break,
            Err(e) => {
                // Logged once while it repeats.
                let text = e.to_string();
                if text != last_error {
                    log(Level::Warn, &format!("accept: {text}"));
                    last_error = text;
                }
                thread::sleep(ACCEPT_RETRY);
            }
        }
    }
}

/// The cancel flag of a connection's latest search.
type Current = Arc<Mutex<Arc<AtomicBool>>>;

fn current_flag(c: &Current) -> Arc<AtomicBool> {
    Arc::clone(&c.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Serves one connection until it ends.
fn connection(ctx: &Ctx, mut conn: PipeConn, client_sid: &str, id: ConnId) {
    let reader = match conn.try_clone() {
        Ok(r) => r,
        Err(e) => {
            log(Level::Warn, &format!("connection {}: {e}", id.0));
            return;
        }
    };
    let current: Current = Arc::new(Mutex::new(Arc::new(AtomicBool::new(false))));
    let (tx, rx) = mpsc::channel::<(Request, Arc<AtomicBool>)>();
    let reading = {
        let current = Arc::clone(&current);
        thread::Builder::new()
            .name(format!("cari-conn-{}-read", id.0))
            .spawn(move || read_requests(reader, &current, &tx))
    };
    let reading = match reading {
        Ok(h) => h,
        Err(e) => {
            log(
                Level::Error,
                &format!("connection {}: reader thread: {e}", id.0),
            );
            return;
        }
    };

    for (req, cancel) in rx {
        let stop_after = matches!(req, Request::Shutdown);
        let resp = answer(ctx, client_sid, id, req, &cancel);
        if let Err(e) = write_frame(&mut conn, &resp, MAX_RESPONSE) {
            if e.kind() == io::ErrorKind::InvalidInput {
                log(Level::Error, &format!("connection {}: {e}", id.0));
            }
            break;
        }
        if stop_after {
            log(Level::Info, "shutdown requested");
            ctx.request_stop();
            break;
        }
    }
    // The reader may still wait for a client that stopped talking.
    current_flag(&current).store(true, Ordering::Relaxed);
    conn.shutdown();
    let _ = reading.join();
    ctx.svc.close(id);
}

/// Reads requests into `tx` until the connection ends or a frame is bad. A
/// search makes the search before it stop.
fn read_requests(
    mut reader: PipeConn,
    current: &Current,
    tx: &mpsc::Sender<(Request, Arc<AtomicBool>)>,
) {
    while let Ok(req) = read_frame::<_, Request>(&mut reader, MAX_REQUEST) {
        let flag = if matches!(req, Request::Search(_)) {
            let fresh = Arc::new(AtomicBool::new(false));
            let old = std::mem::replace(
                &mut *current.lock().unwrap_or_else(PoisonError::into_inner),
                Arc::clone(&fresh),
            );
            old.store(true, Ordering::Relaxed);
            fresh
        } else {
            current_flag(current)
        };
        if tx.send((req, flag)).is_err() {
            break;
        }
    }
    // Client gone, or a frame that does not decode: the stream position is
    // lost, so the connection ends; a search still running stops.
    current_flag(current).store(true, Ordering::Relaxed);
    reader.shutdown();
}

fn answer(ctx: &Ctx, client_sid: &str, id: ConnId, req: Request, cancel: &AtomicBool) -> Response {
    match req {
        Request::Hello { .. } => Response::Hello {
            version: PROTO_VERSION,
            elevated: ctx.elevated,
            pid: std::process::id(),
        },
        Request::Search(r) if cancel.load(Ordering::Relaxed) => Response::Error {
            seq: r.seq,
            message: String::new(),
        },
        Request::Search(r) => ctx.svc.search(client_sid, id, &r, cancel),
        Request::Page { seq, offset, count } => ctx.svc.page(client_sid, id, seq, offset, count),
        Request::Status => ctx.svc.status(),
        Request::Reindex => {
            start_reindex(ctx);
            Response::Ok
        }
        Request::Shutdown => Response::Ok,
    }
}

/// Reloads every volume from scratch in the background, with the settings
/// read again; does nothing while a reindex runs.
fn start_reindex(ctx: &Ctx) {
    if ctx.reindexing.swap(true, Ordering::SeqCst) {
        return;
    }
    let svc = Arc::clone(&ctx.svc);
    let dir = ctx.data_dir.clone();
    let running = Arc::clone(&ctx.reindexing);
    let spawned = thread::Builder::new()
        .name("cari-reindex".into())
        .spawn(move || {
            log(Level::Info, "reindex started");
            apply_exclusions(&load_settings(&dir));
            let volumes = load_volumes(true);
            svc.set_volumes(volumes);
            running.store(false, Ordering::SeqCst);
            log(Level::Info, "reindex done");
        });
    if let Err(e) = spawned {
        ctx.reindexing.store(false, Ordering::SeqCst);
        log(Level::Error, &format!("reindex thread: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verbatim_prefix_is_stripped() {
        assert_eq!(
            strip_verbatim(Path::new(r"\\?\C:\x\y")),
            PathBuf::from(r"C:\x\y")
        );
        assert_eq!(
            strip_verbatim(Path::new(r"\\?\UNC\srv\share\d")),
            PathBuf::from(r"\\srv\share\d")
        );
        assert_eq!(strip_verbatim(Path::new(r"D:\a")), PathBuf::from(r"D:\a"));
    }

    #[test]
    fn missing_excluded_folder_stays_absolute() {
        let p = resolve(Path::new("no-such-folder-cari-xyz")).unwrap();
        assert!(p.is_absolute());
        assert!(p.ends_with("no-such-folder-cari-xyz"));
    }
}
