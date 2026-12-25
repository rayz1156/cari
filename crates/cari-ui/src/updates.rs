//! The window's side of the silent update (spec §7.8): a portable
//! `cari.exe` updates itself here, once a day at most; the installed copy
//! is updated by its elevated indexer, and the window only reads what the
//! indexer put on disk, with no network at all. Either way the one sign of
//! it is the status line's [`Msg::UiUpdated`](cari_core::i18n::Msg::UiUpdated).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use cari_engine::log::{Level, log};
use cari_engine::paths::indexer_dir;
use cari_update::{
    Fetch, Outcome, STATE_FILE, Severity, UpdateConfig, UpdateState, Version, embedded_config,
    run_check, spawn_loop,
};

pub use cari_update::{EVERY, FIRST_AFTER, SKIPPED_NOT_WRITABLE, UpdateThread};

/// Who updates the running exe.
pub enum UpdateSource {
    /// A portable copy: this window checks and swaps the exe.
    SelfUpdate(UpdateConfig),
    /// The installed copy: its indexer updates it and records the version
    /// in `state_file`; `exe` is the path the window was started from.
    InstalledByIndexer { state_file: PathBuf, exe: PathBuf },
}

/// Whether a window started from `exe` may write in the exe's folder and
/// the data folder for the update (cleanup, state file, swap). Not when it
/// is `elevated` and portable: those folders are the user's, and elevated
/// code never writes where a normal user can plant a link. The installed
/// copy only reads the indexer's protected state file.
pub fn may_self_update(exe: &Path, elevated: bool) -> bool {
    !elevated || cari_win::install::is_installed_copy(exe)
}

/// Where the update of `exe` (the path captured at start) comes from, with
/// `data_dir` the window's data folder. `None` in a build without a
/// release repository and key, and in an `elevated` portable window
/// ([`may_self_update`]): such a window never updates.
pub fn update_source(exe: &Path, data_dir: &Path, elevated: bool) -> Option<UpdateSource> {
    update_source_with(exe, data_dir, elevated, embedded_config)
}

/// [`update_source`] with the release config taken from `embedded`.
fn update_source_with(
    exe: &Path,
    data_dir: &Path,
    elevated: bool,
    embedded: impl FnOnce(PathBuf, PathBuf) -> Option<UpdateConfig>,
) -> Option<UpdateSource> {
    if cari_win::install::is_installed_copy(exe) {
        return Some(UpdateSource::InstalledByIndexer {
            state_file: indexer_dir(data_dir).join(STATE_FILE),
            exe: exe.to_path_buf(),
        });
    }
    if !may_self_update(exe, elevated) {
        return None;
    }
    embedded(exe.to_path_buf(), data_dir.join(STATE_FILE)).map(UpdateSource::SelfUpdate)
}

/// What the start-up log says about updates (F27); `elevated` as given to
/// [`update_source`].
pub fn describe(src: Option<&UpdateSource>, elevated: bool) -> &'static str {
    match src {
        None if elevated => "update: off (window elevated)",
        None => "update: off (this build has no release key)",
        Some(UpdateSource::SelfUpdate(_)) => "update: on (this copy updates itself)",
        Some(UpdateSource::InstalledByIndexer { .. }) => {
            "update: by the indexer (installed copy, no network here)"
        }
    }
}

/// Starts the update thread: after `first_after`, then every `every`, a
/// self-update runs [`run_check`] while `enabled` holds; the installed copy
/// reads the indexer's state file instead. `notify` gets each version put
/// on disk, once. Dropping the thread stops it.
pub fn start(
    src: UpdateSource,
    enabled: Arc<AtomicBool>,
    current: Version,
    fetch: Box<dyn Fetch>,
    notify: Box<dyn Fn(Version) + Send>,
    first_after: Duration,
    every: Duration,
) -> UpdateThread {
    match src {
        UpdateSource::SelfUpdate(cfg) => spawn_loop(first_after, every, move |now| {
            if !enabled.load(Ordering::SeqCst) {
                return;
            }
            let outcome = run_check(&cfg, fetch.as_ref(), now);
            if let Some((level, line)) = outcome_line(&outcome) {
                log(level, &line);
            }
            if let Outcome::Installed(v) = outcome {
                notify(v);
            }
        }),
        UpdateSource::InstalledByIndexer { state_file, exe } => {
            // No request is ever made here.
            drop(fetch);
            let mut told: Option<Version> = None;
            spawn_loop(first_after, every, move |_| {
                let pending = UpdateState::load(&state_file).pending_version(&exe);
                if let Some(v) = pending.filter(|&v| v > current && told != Some(v)) {
                    log(Level::Info, &format!("update: the indexer installed {v}"));
                    told = Some(v);
                    notify(v);
                }
            })
        }
    }
}

/// The log line of a check's outcome ([`cari_update::outcome_line`]) at
/// the log's level; `None` for [`Outcome::NotDue`].
pub fn outcome_line(outcome: &Outcome) -> Option<(Level, String)> {
    cari_update::outcome_line(outcome).map(|(severity, line)| (level_of(severity), line))
}

/// The log level of an update outcome's [`Severity`].
pub fn level_of(severity: Severity) -> Level {
    match severity {
        Severity::Info => Level::Info,
        Severity::Warn => Level::Warn,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Mutex;
    use std::time::Instant;

    use cari_update::SkipReason;
    use cari_update::testing::{FakeFetch, PAYLOAD, REPO, TEST_PUB};

    use super::*;

    /// A temporary folder, removed on drop.
    struct Temp(PathBuf);

    impl Temp {
        fn new(tag: &str) -> Temp {
            let p =
                std::env::temp_dir().join(format!("cari-ui-updates-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(p.join("app")).unwrap();
            Temp(p)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// One [`FakeFetch`] the test keeps counting while the thread owns it.
    struct Shared(Arc<FakeFetch>);

    impl Fetch for Shared {
        fn get(&self, url: &str, max: usize) -> Result<Vec<u8>, cari_update::UpdateError> {
            self.0.get(url, max)
        }
    }

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    /// A portable 1.1.0 `cari.exe` that the fixtures' 1.2.0 release updates.
    fn self_update(dir: &Temp) -> UpdateSource {
        let exe = dir.0.join("app").join("cari.exe");
        fs::write(&exe, b"the running exe").unwrap();
        UpdateSource::SelfUpdate(UpdateConfig {
            repo: REPO.into(),
            public_key: TEST_PUB.into(),
            current: v("1.1.0"),
            target_exe: exe,
            state_file: dir.0.join(STATE_FILE),
        })
    }

    /// The versions `notify` got.
    type Seen = Arc<Mutex<Vec<Version>>>;

    /// The versions `notify` got, and the callback that records them.
    fn recorder() -> (Seen, Box<dyn Fn(Version) + Send>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let into = Arc::clone(&seen);
        (seen, Box::new(move |v| into.lock().unwrap().push(v)))
    }

    /// Waits up to 5 s for `done`.
    fn wait_for(done: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < until, "timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    const TICK: Duration = Duration::from_millis(50);

    #[test]
    fn self_update_notifies_once() {
        let dir = Temp::new("once");
        let src = self_update(&dir);
        let fetch = Arc::new(FakeFetch::release_1_2_0());
        let (seen, notify) = recorder();
        let enabled = Arc::new(AtomicBool::new(true));
        let thread = start(
            src,
            enabled,
            v("1.1.0"),
            Box::new(Shared(Arc::clone(&fetch))),
            notify,
            Duration::ZERO,
            TICK,
        );
        wait_for(|| !seen.lock().unwrap().is_empty());
        // At least two more ticks, which are not due (24 h).
        std::thread::sleep(TICK * 4);
        thread.stop().expect("the update loop did not panic");
        assert_eq!(*seen.lock().unwrap(), [v("1.2.0")]);
        assert_eq!(fetch.calls(), 3, "JSON, signature and exe, once");
        assert_eq!(
            fs::read(dir.0.join("app").join("cari.exe")).unwrap(),
            PAYLOAD
        );
    }

    #[test]
    fn disabled_updates_make_no_request() {
        let dir = Temp::new("disabled");
        let fetch = Arc::new(FakeFetch::release_1_2_0());
        let (seen, notify) = recorder();
        let thread = start(
            self_update(&dir),
            Arc::new(AtomicBool::new(false)),
            v("1.1.0"),
            Box::new(Shared(Arc::clone(&fetch))),
            notify,
            Duration::ZERO,
            TICK,
        );
        std::thread::sleep(TICK * 4);
        thread.stop().expect("the update loop did not panic");
        assert_eq!(fetch.calls(), 0);
        assert!(seen.lock().unwrap().is_empty());
        assert!(!dir.0.join(STATE_FILE).exists(), "no check recorded");
    }

    /// F28: the opt-out is read on every tick, with a state file that makes
    /// the check due when it is turned back on.
    #[test]
    fn the_opt_out_is_read_on_every_tick() {
        let dir = Temp::new("toggle");
        let fetch = Arc::new(FakeFetch::release_1_2_0());
        let (seen, notify) = recorder();
        let enabled = Arc::new(AtomicBool::new(false));
        let thread = start(
            self_update(&dir),
            Arc::clone(&enabled),
            v("1.1.0"),
            Box::new(Shared(Arc::clone(&fetch))),
            notify,
            Duration::ZERO,
            TICK,
        );
        std::thread::sleep(TICK * 3);
        assert_eq!(fetch.calls(), 0);
        enabled.store(true, Ordering::SeqCst);
        wait_for(|| !seen.lock().unwrap().is_empty());
        thread.stop().expect("the update loop did not panic");
        assert_eq!(fetch.calls(), 3);
    }

    /// What the indexer's [`UpdateState`] holds after it installed
    /// `version` at `exe`, as TOML (its fields are private).
    fn indexer_state(exe: &Path, version: &str) -> String {
        let meta = fs::metadata(exe).unwrap();
        let modified = meta
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!(
            "last_check = 1800000000\nlast_ok = true\npending = \"{version}\"\n\
             pending_exe = '{}'\npending_len = {}\npending_modified = {modified}\n",
            exe.display(),
            meta.len()
        )
    }

    #[test]
    fn installed_copy_reads_state_without_network() {
        let dir = Temp::new("installed");
        let exe = dir.0.join("app").join("cari.exe");
        fs::write(&exe, b"installed exe").unwrap();
        let state_file = dir.0.join(STATE_FILE);
        fs::write(&state_file, indexer_state(&exe, "9.9.9")).unwrap();
        assert_eq!(
            UpdateState::load(&state_file).pending_version(&exe),
            Some(v("9.9.9")),
            "the fixture is a state the indexer writes"
        );
        let fetch = Arc::new(FakeFetch::release_1_2_0());
        let (seen, notify) = recorder();
        let thread = start(
            UpdateSource::InstalledByIndexer {
                state_file,
                exe: exe.clone(),
            },
            Arc::new(AtomicBool::new(true)),
            v("1.1.0"),
            Box::new(Shared(Arc::clone(&fetch))),
            notify,
            Duration::ZERO,
            TICK,
        );
        wait_for(|| !seen.lock().unwrap().is_empty());
        std::thread::sleep(TICK * 3);
        thread.stop().expect("the update loop did not panic");
        assert_eq!(*seen.lock().unwrap(), [v("9.9.9")], "once");
        assert_eq!(fetch.calls(), 0);
    }

    /// Runs the installed copy's loop on `state_file` for `exe` at
    /// version `current` for a few ticks, and returns what `notify` got.
    /// A panic on the loop thread fails the test. Each test pairs a case
    /// that is ignored with one that is noticed in the same time.
    fn installed_notices(state_file: &Path, exe: &Path, current: &str) -> Vec<Version> {
        let fetch = Arc::new(FakeFetch::release_1_2_0());
        let (seen, notify) = recorder();
        let thread = start(
            UpdateSource::InstalledByIndexer {
                state_file: state_file.to_path_buf(),
                exe: exe.to_path_buf(),
            },
            Arc::new(AtomicBool::new(true)),
            v(current),
            Box::new(Shared(Arc::clone(&fetch))),
            notify,
            Duration::ZERO,
            TICK,
        );
        std::thread::sleep(TICK * 4);
        thread.stop().expect("the update loop did not panic");
        assert_eq!(fetch.calls(), 0);
        seen.lock().unwrap().clone()
    }

    #[test]
    fn installed_copy_ignores_a_pending_version_of_another_exe() {
        let dir = Temp::new("installed-other");
        let exe = dir.0.join("app").join("cari.exe");
        fs::write(&exe, b"installed exe").unwrap();
        let other = dir.0.join("other.exe");
        // A copy keeps the write time, so only the path tells them apart.
        fs::copy(&exe, &other).unwrap();
        let (a, b) = (fs::metadata(&exe).unwrap(), fs::metadata(&other).unwrap());
        assert_eq!(a.len(), b.len());
        assert_eq!(a.modified().unwrap(), b.modified().unwrap());
        let state_file = dir.0.join(STATE_FILE);
        fs::write(&state_file, indexer_state(&exe, "9.9.9")).unwrap();
        // Newer, and readable for the exe it names: only the exe differs.
        assert_eq!(
            UpdateState::load(&state_file).pending_version(&exe),
            Some(v("9.9.9"))
        );
        assert_eq!(installed_notices(&state_file, &exe, "1.1.0"), [v("9.9.9")]);
        assert_eq!(installed_notices(&state_file, &other, "1.1.0"), []);
    }

    #[test]
    fn installed_copy_ignores_a_pending_version_not_newer() {
        let dir = Temp::new("installed-old");
        let exe = dir.0.join("app").join("cari.exe");
        fs::write(&exe, b"installed exe").unwrap();
        let state_file = dir.0.join(STATE_FILE);
        fs::write(&state_file, indexer_state(&exe, "1.1.0")).unwrap();
        // The same exe, readable: only the version is not newer.
        assert_eq!(
            UpdateState::load(&state_file).pending_version(&exe),
            Some(v("1.1.0"))
        );
        assert_eq!(installed_notices(&state_file, &exe, "1.0.0"), [v("1.1.0")]);
        assert_eq!(installed_notices(&state_file, &exe, "1.1.0"), []);
    }

    /// The installed copy's branch: only the path is compared, so nothing
    /// is read or written in Program Files.
    #[test]
    fn update_source_of_the_installed_copy_reads_the_indexer_state() {
        let Ok(exe) = cari_win::install::installed_exe() else {
            return;
        };
        let data = Path::new(r"C:\nowhere\Cari");
        match update_source(&exe, data, true) {
            Some(UpdateSource::InstalledByIndexer {
                state_file,
                exe: got,
            }) => {
                assert_eq!(state_file, indexer_dir(data).join(STATE_FILE));
                assert_eq!(got, exe);
            }
            _ => panic!("the installed exe is not read as the installed copy"),
        }
        assert_eq!(
            describe(update_source(&exe, data, true).as_ref(), true),
            "update: by the indexer (installed copy, no network here)"
        );
    }

    #[test]
    fn update_source_is_none_in_dev_build() {
        let dir = Temp::new("dev");
        let exe = dir.0.join("app").join("cari.exe");
        let src = update_source(&exe, &dir.0, false);
        if option_env!("CARI_UPDATE_REPO").is_none() {
            assert!(src.is_none());
            assert_eq!(
                describe(src.as_ref(), false),
                "update: off (this build has no release key)"
            );
        }
    }

    /// Final review I1: an elevated portable window neither updates nor
    /// cleans up, even in a release build that has a key.
    #[test]
    fn elevated_portable_window_never_self_updates() {
        let dir = Temp::new("elevated");
        let exe = dir.0.join("app").join("cari.exe");
        let config = |exe: PathBuf, state_file: PathBuf| {
            Some(UpdateConfig {
                repo: REPO.into(),
                public_key: TEST_PUB.into(),
                current: v("1.1.0"),
                target_exe: exe,
                state_file,
            })
        };
        assert!(may_self_update(&exe, false));
        assert!(!may_self_update(&exe, true));
        assert!(matches!(
            update_source_with(&exe, &dir.0, false, config),
            Some(UpdateSource::SelfUpdate(_))
        ));
        let src = update_source_with(&exe, &dir.0, true, |_, _| {
            panic!("an elevated portable window reads no release config")
        });
        assert!(src.is_none());
        assert_eq!(
            describe(src.as_ref(), true),
            "update: off (window elevated)"
        );
    }

    /// The installed copy may run elevated: it only reads.
    #[test]
    fn elevated_installed_copy_still_reads_the_indexer_state() {
        let Ok(exe) = cari_win::install::installed_exe() else {
            return;
        };
        assert!(may_self_update(&exe, true));
    }

    #[test]
    fn outcome_lines_name_each_outcome_but_not_due() {
        assert_eq!(outcome_line(&Outcome::NotDue), None);
        assert_eq!(
            outcome_line(&Outcome::Skipped(SkipReason::NotWritable)),
            Some((Level::Info, SKIPPED_NOT_WRITABLE.to_string()))
        );
        assert_eq!(
            outcome_line(&Outcome::Installed(v("1.2.0"))).unwrap().1,
            "update: installed 1.2.0"
        );
        assert_eq!(
            outcome_line(&Outcome::Failed("x".into())),
            Some((Level::Warn, "update: failed: x".to_string()))
        );
    }
}
