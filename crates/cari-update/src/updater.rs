//! One update check from the rate limit to the installed exe, and the loop
//! that repeats it.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::swap::{dir_writable, install};
use crate::verify::decode_key;
use crate::{Fetch, MAX_EXE, UpdateError, UpdateState, Version, parse_latest, verify_release};

/// The largest release JSON.
pub const MAX_JSON: usize = 1 << 20;
/// The largest `.minisig`.
pub const MAX_SIG: usize = 4096;
/// Followed by `owner/name/releases/latest`.
pub const API_BASE: &str = "https://api.github.com/repos/";

/// How long dropping an [`UpdateThread`] waits for a check in progress.
const STOP_WAIT: Duration = Duration::from_secs(1);

/// How long after the start the first check waits (window and indexer).
pub const FIRST_AFTER: Duration = Duration::from_secs(120);
/// How often the update thread looks again (the state file's rate limit
/// decides whether a check is due).
pub const EVERY: Duration = Duration::from_secs(3600);

/// The log line of a check skipped because the exe's folder cannot be
/// written (F34).
pub const SKIPPED_NOT_WRITABLE: &str = "update: skipped (folder not writable)";

/// What to update, from where, and where the rate limit is kept.
#[derive(Clone)]
pub struct UpdateConfig {
    /// "owner/name" on GitHub.
    pub repo: String,
    /// The text of the minisign `.pub` file.
    pub public_key: String,
    /// The running version.
    pub current: Version,
    pub target_exe: PathBuf,
    pub state_file: PathBuf,
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    NotDue,
    UpToDate,
    Installed(Version),
    Skipped(SkipReason),
    /// The [`UpdateError`] text, for the caller to log.
    Failed(String),
}

#[derive(Debug, PartialEq)]
pub enum SkipReason {
    /// Nothing can be created in the exe's folder.
    NotWritable,
    /// Another process is swapping the exe.
    Busy,
}

/// How serious a logged outcome is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Info,
    Warn,
}

/// The log line of a check's outcome; `None` for [`Outcome::NotDue`],
/// which happens every tick.
pub fn outcome_line(outcome: &Outcome) -> Option<(Severity, String)> {
    Some(match outcome {
        Outcome::NotDue => return None,
        Outcome::UpToDate => (Severity::Info, "update: up to date".to_string()),
        Outcome::Installed(v) => (Severity::Info, format!("update: installed {v}")),
        Outcome::Skipped(SkipReason::NotWritable) => {
            (Severity::Info, SKIPPED_NOT_WRITABLE.to_string())
        }
        Outcome::Skipped(SkipReason::Busy) => (
            Severity::Info,
            "update: skipped (another update in progress)".to_string(),
        ),
        Outcome::Failed(e) => (Severity::Warn, format!("update: failed: {e}")),
    })
}

/// Checks for a newer release and installs it, at most as often as the state
/// file allows. `now` is in Unix seconds.
pub fn run_check(cfg: &UpdateConfig, fetch: &dyn Fetch, now: i64) -> Outcome {
    run_check_above(cfg, fetch, now, None)
}

/// [`run_check`], where the release must also be newer than `installed`:
/// the version another process already put at the target (the elevated
/// indexers read it from [`crate::swap::INSTALLED_VERSION_FILE`]). One not
/// newer is [`Outcome::UpToDate`], with nothing downloaded but the JSON.
pub fn run_check_above(
    cfg: &UpdateConfig,
    fetch: &dyn Fetch,
    now: i64,
    installed: Option<Version>,
) -> Outcome {
    let mut state = UpdateState::load(&cfg.state_file);
    if !state.is_due(now) {
        return Outcome::NotDue;
    }
    // Recorded as failed before anything else, so that a process killed
    // half-way, or a state file that cannot be written, never leads to a
    // request on every tick.
    state.last_check = Some(now);
    state.last_ok = false;
    if let Err(e) = state.save(&cfg.state_file) {
        return Outcome::Failed(UpdateError::Io(e.to_string()).to_string());
    }
    let outcome = check(cfg, fetch, &mut state, installed);
    state.last_ok = !matches!(
        outcome,
        Outcome::Failed(_) | Outcome::Skipped(SkipReason::Busy)
    );
    // If this fails the failed record stays, and the check is repeated sooner.
    let _ = state.save(&cfg.state_file);
    outcome
}

fn check(
    cfg: &UpdateConfig,
    fetch: &dyn Fetch,
    state: &mut UpdateState,
    installed: Option<Version>,
) -> Outcome {
    let folder = match cfg.target_exe.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    if !dir_writable(folder) {
        return Outcome::Skipped(SkipReason::NotWritable);
    }
    let floor = state.pending_version(&cfg.target_exe).max(installed);
    match update(cfg, fetch, floor) {
        Ok(Some(version)) => {
            state.set_pending(version, &cfg.target_exe);
            Outcome::Installed(version)
        }
        Ok(None) => Outcome::UpToDate,
        Err(UpdateError::Busy) => Outcome::Skipped(SkipReason::Busy),
        Err(e) => Outcome::Failed(e.to_string()),
    }
}

/// The version installed; `None` when there is nothing newer than the
/// running version and `pending` (the newest known to be on disk).
fn update(
    cfg: &UpdateConfig,
    fetch: &dyn Fetch,
    pending: Option<Version>,
) -> Result<Option<Version>, UpdateError> {
    let url = format!("{API_BASE}{}/releases/latest", cfg.repo);
    let release = parse_latest(&fetch.get(&url, MAX_JSON)?, &cfg.repo)?;
    if release.version < cfg.current {
        return Err(UpdateError::Downgrade {
            offered: release.version,
            have: cfg.current,
        });
    }
    if release.version <= pending.unwrap_or(cfg.current).max(cfg.current) {
        return Ok(None);
    }
    let sig = String::from_utf8(fetch.get(&release.sig_url, MAX_SIG)?)
        .map_err(|_| UpdateError::BadSignature("not text".into()))?;
    let exe = fetch.get(&release.exe_url, MAX_EXE)?;
    verify_release(&exe, &sig, &cfg.public_key, release.version)?;
    install(&cfg.target_exe, &exe)?;
    Ok(Some(release.version))
}

/// The build's config: `None` when `CARI_UPDATE_REPO` was not set at compile
/// time or `keys/minisign.pub` is not a minisign public key.
pub fn embedded_config(target_exe: PathBuf, state_file: PathBuf) -> Option<UpdateConfig> {
    config_from(
        option_env!("CARI_UPDATE_REPO"),
        include_str!("../../../keys/minisign.pub"),
        target_exe,
        state_file,
    )
}

fn config_from(
    repo: Option<&str>,
    public_key: &str,
    target_exe: PathBuf,
    state_file: PathBuf,
) -> Option<UpdateConfig> {
    let repo = repo.filter(|repo| !repo.is_empty())?;
    decode_key(public_key).ok()?;
    Some(UpdateConfig {
        repo: repo.to_owned(),
        public_key: public_key.to_owned(),
        current: Version::parse(env!("CARGO_PKG_VERSION"))?,
        target_exe,
        state_file,
    })
}

/// A thread that repeats a tick; dropping it stops it.
pub struct UpdateThread {
    stop: Option<mpsc::Sender<()>>,
    done: mpsc::Receiver<()>,
    thread: Option<thread::JoinHandle<()>>,
}

/// Calls `tick` with the time in Unix seconds after `first_after`, then
/// `every` so often. Whether a check is due is [`run_check`]'s business.
pub fn spawn_loop(
    first_after: Duration,
    every: Duration,
    mut tick: impl FnMut(i64) + Send + 'static,
) -> UpdateThread {
    let (stop, stopped) = mpsc::channel();
    let (finished, done) = mpsc::channel();
    let thread = thread::spawn(move || {
        // Held until the thread ends, which is what `drop` waits for.
        let _finished = finished;
        let mut wait = first_after;
        while stopped.recv_timeout(wait) == Err(RecvTimeoutError::Timeout) {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            tick(now);
            wait = every;
        }
    });
    UpdateThread {
        stop: Some(stop),
        done,
        thread: Some(thread),
    }
}

impl UpdateThread {
    /// Stops the thread and waits for it however long it takes, giving
    /// back its panic if it had one. `drop` waits at most 1 s and ignores
    /// a panic; tests stop the thread this way so a panic in a tick fails
    /// them.
    pub fn stop(mut self) -> thread::Result<()> {
        self.stop = None;
        self.thread.take().map_or(Ok(()), |t| t.join())
    }
}

impl Drop for UpdateThread {
    /// Waits at most 1 s; a longer download is left to end by itself or with
    /// the process.
    fn drop(&mut self) {
        self.stop = None;
        if self.done.recv_timeout(STOP_WAIT) == Err(RecvTimeoutError::Disconnected)
            && let Some(thread) = self.thread.take()
        {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::mpsc;
    use std::time::Instant;

    use super::*;
    use crate::swap::tests::{DenyWrite, TempDir};
    use crate::testing::{EXE_URL, FakeFetch, LATEST_URL, PAYLOAD, REPO, SIG_URL, TEST_PUB};

    const NOW: i64 = 1_800_000_000;
    const HOUR: i64 = 3600;
    const OLD: &[u8] = b"the running exe";

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    /// A 1.1.0 `cari.exe` in `<temp>\app`, its state file in `<temp>`.
    fn setup(name: &str) -> (TempDir, UpdateConfig) {
        let dir = TempDir::new(&format!("updater-{name}"));
        fs::create_dir(dir.0.join("app")).unwrap();
        let cfg = UpdateConfig {
            repo: REPO.into(),
            public_key: TEST_PUB.into(),
            current: v("1.1.0"),
            target_exe: dir.file("app\\cari.exe", OLD),
            state_file: dir.0.join("update-state.toml"),
        };
        (dir, cfg)
    }

    fn state(cfg: &UpdateConfig) -> UpdateState {
        UpdateState::load(&cfg.state_file)
    }

    fn app_names(dir: &TempDir) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir.0.join("app"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// The check failed, left the folder alone and is retried in 6 h.
    fn assert_failed(dir: &TempDir, cfg: &UpdateConfig, outcome: Outcome) -> String {
        let Outcome::Failed(text) = outcome else {
            panic!("{outcome:?}");
        };
        assert_eq!(fs::read(&cfg.target_exe).unwrap(), OLD);
        assert_eq!(app_names(dir), ["cari.exe"]);
        let state = state(cfg);
        assert_eq!((state.last_check, state.last_ok), (Some(NOW), false));
        assert_eq!(state.pending, None);
        text
    }

    #[test]
    fn newer_signed_release_is_installed() {
        let (_dir, cfg) = setup("newer");
        let fetch = FakeFetch::release_1_2_0();
        assert_eq!(run_check(&cfg, &fetch, NOW), Outcome::Installed(v("1.2.0")));
        assert_eq!(fs::read(&cfg.target_exe).unwrap(), PAYLOAD);
        let state = state(&cfg);
        assert_eq!(state.pending.as_deref(), Some("1.2.0"));
        assert_eq!(state.pending_version(&cfg.target_exe), Some(v("1.2.0")));
        assert_eq!((state.last_check, state.last_ok), (Some(NOW), true));
        assert_eq!(fetch.calls(), 3);
    }

    #[test]
    fn not_due_makes_no_request() {
        let (_dir, cfg) = setup("not-due");
        let fetch = FakeFetch::release_1_2_0();
        run_check(&cfg, &fetch, NOW);
        assert_eq!(
            run_check(&cfg, &fetch, NOW + 24 * HOUR - 1),
            Outcome::NotDue
        );
        assert_eq!(fetch.calls(), 3);
    }

    #[test]
    fn read_only_folder_is_skipped_without_network() {
        let (dir, cfg) = setup("read-only");
        let fetch = FakeFetch::release_1_2_0();
        let denied = DenyWrite::new(&dir.0.join("app"));
        let outcome = run_check(&cfg, &fetch, NOW);
        drop(denied);
        assert_eq!(outcome, Outcome::Skipped(SkipReason::NotWritable));
        assert_eq!(fetch.calls(), 0);
        let state = state(&cfg);
        assert_eq!((state.last_check, state.last_ok), (Some(NOW), true));
        assert_eq!(run_check(&cfg, &fetch, NOW + HOUR), Outcome::NotDue);
    }

    #[test]
    fn older_signed_release_is_not_installed() {
        let (dir, mut cfg) = setup("older");
        cfg.current = v("1.3.0");
        let fetch = FakeFetch::release_1_2_0();
        let text = assert_failed(&dir, &cfg, run_check(&cfg, &fetch, NOW));
        assert_eq!(text, "offered version 1.2.0 is older than 1.3.0");
        assert_eq!(fetch.calls(), 1);
    }

    #[test]
    fn the_running_version_is_up_to_date() {
        let (_dir, mut cfg) = setup("same");
        cfg.current = v("1.2.0");
        let fetch = FakeFetch::release_1_2_0();
        assert_eq!(run_check(&cfg, &fetch, NOW), Outcome::UpToDate);
        assert_eq!(fetch.calls(), 1);
        assert!(state(&cfg).last_ok);
        assert_eq!(fs::read(&cfg.target_exe).unwrap(), OLD);
        // After a check that worked, the next is due only at 24 h.
        assert_eq!(
            run_check(&cfg, &fetch, NOW + 24 * HOUR - 1),
            Outcome::NotDue
        );
        assert_eq!(run_check(&cfg, &fetch, NOW + 24 * HOUR), Outcome::UpToDate);
    }

    #[test]
    fn pending_version_is_not_downloaded_again() {
        let (_dir, cfg) = setup("pending");
        let fetch = FakeFetch::release_1_2_0();
        run_check(&cfg, &fetch, NOW);
        assert_eq!(run_check(&cfg, &fetch, NOW + 24 * HOUR), Outcome::UpToDate);
        assert_eq!(fetch.calls(), 4, "only the JSON the second time");
        assert_eq!(state(&cfg).pending.as_deref(), Some("1.2.0"));
    }

    #[test]
    fn pending_of_a_replaced_exe_is_downloaded_again() {
        let (_dir, cfg) = setup("replaced");
        let fetch = FakeFetch::release_1_2_0();
        run_check(&cfg, &fetch, NOW);
        fs::write(&cfg.target_exe, OLD).unwrap();
        assert_eq!(
            run_check(&cfg, &fetch, NOW + 24 * HOUR),
            Outcome::Installed(v("1.2.0"))
        );
        assert_eq!(fs::read(&cfg.target_exe).unwrap(), PAYLOAD);
    }

    /// Another user's indexer installed 1.3.0; a "latest" 1.2.0 (a
    /// withdrawn release) is not installed over it.
    #[test]
    fn a_newer_installed_record_blocks_a_downgrade() {
        let (_dir, cfg) = setup("record-newer");
        let fetch = FakeFetch::release_1_2_0();
        assert_eq!(
            run_check_above(&cfg, &fetch, NOW, Some(v("1.3.0"))),
            Outcome::UpToDate
        );
        assert_eq!(fetch.calls(), 1, "only the JSON");
        assert_eq!(fs::read(&cfg.target_exe).unwrap(), OLD);
    }

    #[test]
    fn an_installed_record_equal_to_the_offer_downloads_nothing() {
        let (_dir, cfg) = setup("record-equal");
        let fetch = FakeFetch::release_1_2_0();
        assert_eq!(
            run_check_above(&cfg, &fetch, NOW, Some(v("1.2.0"))),
            Outcome::UpToDate
        );
        assert_eq!(fetch.calls(), 1);
        assert_eq!(fs::read(&cfg.target_exe).unwrap(), OLD);
        // An older record does not stop a newer release.
        let (_dir, cfg) = setup("record-older");
        assert_eq!(
            run_check_above(&cfg, &fetch, NOW, Some(v("1.0.0"))),
            Outcome::Installed(v("1.2.0"))
        );
    }

    #[test]
    fn truncated_exe_fails_signature() {
        let (dir, cfg) = setup("truncated");
        let mut fetch = FakeFetch::release_1_2_0();
        fetch
            .bodies
            .insert(EXE_URL.into(), PAYLOAD[..PAYLOAD.len() / 2].to_vec());
        let text = assert_failed(&dir, &cfg, run_check(&cfg, &fetch, NOW));
        assert!(text.starts_with("bad signature"), "{text}");
        assert_eq!(run_check(&cfg, &fetch, NOW + 6 * HOUR - 1), Outcome::NotDue);
        assert_ne!(run_check(&cfg, &fetch, NOW + 6 * HOUR), Outcome::NotDue);
    }

    #[test]
    fn oversized_downloads_are_refused() {
        for (url, max) in [
            (LATEST_URL, MAX_JSON),
            (SIG_URL, MAX_SIG),
            (EXE_URL, MAX_EXE),
        ] {
            let (dir, cfg) = setup("oversized");
            let mut fetch = FakeFetch::release_1_2_0();
            fetch.bodies.insert(url.into(), vec![b' '; max + 1]);
            let text = assert_failed(&dir, &cfg, run_check(&cfg, &fetch, NOW));
            assert_eq!(text, "download is larger than allowed", "{url}");
        }
    }

    #[test]
    fn network_error_is_recorded() {
        let (dir, cfg) = setup("offline");
        let fetch = FakeFetch::default();
        let text = assert_failed(&dir, &cfg, run_check(&cfg, &fetch, NOW));
        assert_eq!(text, "server answered HTTP 404");
    }

    #[test]
    fn another_update_in_progress_is_busy_and_retried() {
        let (dir, cfg) = setup("busy");
        let fetch = FakeFetch::release_1_2_0();
        let held = std::os::windows::fs::OpenOptionsExt::share_mode(
            fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false),
            0,
        )
        .open(dir.0.join("app\\cari.update.lock"))
        .unwrap();
        assert_eq!(
            run_check(&cfg, &fetch, NOW),
            Outcome::Skipped(SkipReason::Busy)
        );
        drop(held);
        assert_eq!(fs::read(&cfg.target_exe).unwrap(), OLD);
        let state = state(&cfg);
        assert_eq!((state.last_check, state.last_ok), (Some(NOW), false));
    }

    #[test]
    fn no_request_when_the_check_cannot_be_recorded() {
        let (dir, mut cfg) = setup("no-state");
        // A file where the state file's folder should be.
        cfg.state_file = dir.file("blocker", b"").join("update-state.toml");
        let fetch = FakeFetch::release_1_2_0();
        let outcome = run_check(&cfg, &fetch, NOW);
        assert!(matches!(outcome, Outcome::Failed(_)), "{outcome:?}");
        assert_eq!(fetch.calls(), 0);
    }

    #[test]
    fn embedded_config_is_none_in_a_dev_build() {
        let got = embedded_config("cari.exe".into(), "state.toml".into());
        // A release build has both the repository and the real key.
        if option_env!("CARI_UPDATE_REPO").is_none() {
            assert!(got.is_none());
        }
    }

    #[test]
    fn config_needs_a_repository_and_a_key() {
        let config = |repo, key| config_from(repo, key, "cari.exe".into(), "s.toml".into());
        let cfg = config(Some(REPO), TEST_PUB).unwrap();
        assert_eq!(cfg.repo, REPO);
        assert_eq!(cfg.current, v(env!("CARGO_PKG_VERSION")));
        assert_eq!(cfg.target_exe, std::path::Path::new("cari.exe"));
        assert_eq!(cfg.state_file, std::path::Path::new("s.toml"));
        assert!(config(None, TEST_PUB).is_none());
        assert!(config(Some(""), TEST_PUB).is_none());
        let placeholder = include_str!("../../../keys/minisign.pub");
        if placeholder.contains("PLACEHOLDER") {
            assert!(config(Some(REPO), placeholder).is_none());
        }
    }

    #[test]
    fn loop_ticks_until_dropped() {
        let (tx, rx) = mpsc::channel();
        let thread = spawn_loop(Duration::ZERO, Duration::from_millis(10), move |now| {
            let _ = tx.send(now);
        });
        for _ in 0..3 {
            assert!(rx.recv_timeout(Duration::from_secs(5)).unwrap() > 1_700_000_000);
        }
        drop(thread);
        // The thread has ended, so its sender is gone.
        while rx.try_recv().is_ok() {}
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    #[test]
    fn loop_waits_before_the_first_tick_and_stops_at_once() {
        let (tx, rx) = mpsc::channel::<i64>();
        let hour = Duration::from_secs(3600);
        let thread = spawn_loop(hour, hour, move |now| {
            let _ = tx.send(now);
        });
        let started = Instant::now();
        drop(thread);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_err());
    }

    #[test]
    fn stop_gives_back_a_panic_in_a_tick() {
        let (ticked, ran) = mpsc::channel();
        let thread = spawn_loop(Duration::ZERO, Duration::from_millis(10), move |_| {
            let _ = ticked.send(());
            panic!("tick failed")
        });
        ran.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(thread.stop().is_err());
        let fine = spawn_loop(Duration::ZERO, Duration::from_millis(10), |_| {});
        std::thread::sleep(Duration::from_millis(30));
        assert!(fine.stop().is_ok());
    }
}
