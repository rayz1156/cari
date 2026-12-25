//! Start with Windows and uninstall, as the window does them (spec §7.1,
//! §7.9, §7.11-1/2): one elevated helper run (`cari.exe --autostart-on`,
//! `--autostart-off` or `--uninstall`, a single UAC prompt) on a thread of
//! its own, then the HKCU Run entry, which needs no elevation, here.
//!
//! The settings keep the old value of `start_with_windows` until the
//! helper has done its part, so a refused UAC prompt or a failed helper
//! leaves the checkbox showing the real state. A half state (a task without
//! its Run entry, or the other way round) is put right at the next start by
//! [`reconcile_autostart`].

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use cari_core::i18n::{Lang, Msg, t};
use cari_engine::log::{Level, log};
use cari_engine::settings::Settings;
use cari_shell::ElevatedRun;

/// How long a helper run may take, UAC prompt included.
pub const HELPER_TIMEOUT: Duration = Duration::from_secs(120);
/// How long the uninstall button stays armed after its first click.
pub const ARMED_FOR: Duration = Duration::from_secs(5);
/// How much of the end of the user log is searched for the helper's reason.
const USER_LOG_TAIL: usize = 64 * 1024;

/// What start with Windows and uninstall reach the system through: the
/// real functions in the window, fakes in tests.
#[derive(Clone, Copy)]
pub struct AutostartDeps {
    /// Runs this exe elevated with the arguments and waits.
    pub run_elevated: fn(&str, Duration) -> io::Result<ElevatedRun>,
    /// Whether the logon task of a user (SID) is registered; an error when
    /// that cannot be told, which is never taken for "not registered".
    pub task_state: fn(&str) -> io::Result<bool>,
    pub set_run: fn(&Path) -> io::Result<()>,
    pub remove_run: fn() -> io::Result<()>,
    pub run_entry: fn() -> Option<String>,
    /// Whether the user is a member of Administrators (spec §7.11-2).
    pub is_admin: fn() -> bool,
}

impl AutostartDeps {
    /// The real ones, from `cari-shell`.
    pub fn real() -> AutostartDeps {
        AutostartDeps {
            run_elevated: cari_shell::run_elevated_and_wait,
            task_state: cari_shell::autostart::task_state,
            set_run: cari_shell::autostart::set_run_entry,
            remove_run: cari_shell::autostart::remove_run_entry,
            run_entry: cari_shell::autostart::run_entry,
            is_admin: cari_shell::is_admin_member,
        }
    }
}

/// A change only the elevated helper can make.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutostartJob {
    On,
    Off,
    Uninstall,
}

impl AutostartJob {
    /// The helper's command line.
    pub fn args(self) -> &'static str {
        match self {
            AutostartJob::On => "--autostart-on",
            AutostartJob::Off => "--autostart-off",
            AutostartJob::Uninstall => "--uninstall",
        }
    }
}

/// How a job ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutostartDone {
    /// Done, the Run entry included.
    Ok(AutostartJob),
    /// The user said no to UAC.
    Refused(AutostartJob),
    /// The helper failed; why, in the window's language.
    Failed(AutostartJob, String),
}

/// Whether the start-with-Windows checkbox can be changed: by members of
/// Administrators, and not while a change is under way.
pub fn autostart_editable(is_admin: bool, busy: bool) -> bool {
    is_admin && !busy
}

/// At start, the real state wins over the settings (`stored`), and a half
/// state is put right without UAC:
/// - task and Run entry: on (a Run entry that names another exe is set
///   again);
/// - task without Run entry: the Run entry is added again: on;
/// - Run entry without task, or a task whose installed exe is gone: the Run
///   entry is removed: off;
/// - neither: off.
///
/// When the task cannot be read, nothing is touched and `stored` stays.
/// Returns the value for `settings.start_with_windows`.
pub fn reconcile_autostart(
    sid: &str,
    deps: &AutostartDeps,
    installed: &Path,
    stored: bool,
) -> bool {
    let task = match (deps.task_state)(sid) {
        Ok(task) => task,
        Err(e) => {
            log(
                Level::Warn,
                &format!("start with Windows: the logon task cannot be read ({e}); left as is"),
            );
            return stored;
        }
    };
    let entry = (deps.run_entry)();
    let wanted = cari_shell::autostart::run_command(installed);
    if task && installed.is_file() {
        if entry.as_deref() != Some(wanted.as_str()) {
            match (deps.set_run)(installed) {
                Ok(()) => log(Level::Info, "start with Windows: Run entry added again"),
                Err(e) => log(
                    Level::Warn,
                    &format!("start with Windows: Run entry not added again: {e}"),
                ),
            }
        }
        return true;
    }
    if task {
        log(
            Level::Warn,
            &format!(
                "start with Windows: the task remains but {} is gone",
                installed.display()
            ),
        );
    }
    if entry.is_some() {
        match (deps.remove_run)() {
            Ok(()) => log(Level::Info, "start with Windows: stale Run entry removed"),
            Err(e) => log(
                Level::Warn,
                &format!("start with Windows: stale Run entry not removed: {e}"),
            ),
        }
    }
    false
}

/// Splits a save of `new` over `old`: the settings to save now (with the
/// old start-with-Windows value) and the job that changes that value, if
/// it changed.
pub fn split_save(old: &Settings, mut new: Settings) -> (Settings, Option<AutostartJob>) {
    if new.start_with_windows == old.start_with_windows {
        return (new, None);
    }
    let job = if new.start_with_windows {
        AutostartJob::On
    } else {
        AutostartJob::Off
    };
    new.start_with_windows = old.start_with_windows;
    (new, Some(job))
}

/// Runs `job`: the elevated helper, then on success the Run entry for
/// `installed` (turning on) or its removal. `user_log` is the data folder's
/// `cari-indexer-user.log`, where a failed helper wrote why. Blocks for as
/// long as the UAC prompt and the helper take: call it on a thread of its
/// own.
pub fn run_job(
    job: AutostartJob,
    deps: &AutostartDeps,
    installed: &Path,
    user_log: Option<&Path>,
    lang: Lang,
) -> AutostartDone {
    let failed = |detail: String| {
        log(Level::Warn, &format!("{}: failed: {detail}", job.args()));
        AutostartDone::Failed(job, detail)
    };
    match (deps.run_elevated)(job.args(), HELPER_TIMEOUT) {
        Ok(ElevatedRun::Exited { code: 0, .. }) => {
            let entry = match job {
                AutostartJob::On => (deps.set_run)(installed),
                AutostartJob::Off | AutostartJob::Uninstall => (deps.remove_run)(),
            };
            match entry {
                Ok(()) => {
                    log(Level::Info, &format!("{}: done", job.args()));
                    AutostartDone::Ok(job)
                }
                // The next start puts the half state right.
                Err(e) => failed(e.to_string()),
            }
        }
        Ok(ElevatedRun::Exited { code, pid }) => {
            let reason = user_log.and_then(|log| helper_reason(log, pid));
            failed(reason.unwrap_or_else(|| {
                t(lang, Msg::UiHelperExitCode).replace("{code}", &code.to_string())
            }))
        }
        Ok(ElevatedRun::Refused) => {
            log(Level::Info, &format!("{}: UAC refused", job.args()));
            AutostartDone::Refused(job)
        }
        Ok(ElevatedRun::TimedOut) => failed(
            t(lang, Msg::UiHelperTimedOut).replace("{secs}", &HELPER_TIMEOUT.as_secs().to_string()),
        ),
        Err(e) => failed(e.to_string()),
    }
}

/// The reason the helper `pid` logged in `user_log` (the user's own file,
/// only shown), cleaned for the window.
fn helper_reason(user_log: &Path, pid: u32) -> Option<String> {
    let bytes = std::fs::read(user_log).ok()?;
    let tail = &bytes[bytes.len().saturating_sub(USER_LOG_TAIL)..];
    let reason = cari_engine::paths::find_fatal(&String::from_utf8_lossy(tail), pid)?;
    let clean: String = reason.chars().filter(|c| !c.is_control()).collect();
    Some(match clean.char_indices().nth(400) {
        Some((at, _)) => format!("{}…", &clean[..at]),
        None => clean,
    })
}

/// What the window does with a finished job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    /// The notice to show.
    pub notice: String,
    /// Cari was removed: the settings view says so, with its two buttons.
    pub uninstalled: bool,
}

/// Applies a finished job to `settings`. A start-with-Windows change that
/// worked is saved in `data_dir`, and turning on copies the settings to the
/// installed copy's data folder `installed_data` when it has none (F25),
/// so an opt-out holds there too. Anything else leaves the settings alone.
pub fn apply_done(
    done: &AutostartDone,
    settings: &mut Settings,
    data_dir: Option<&Path>,
    installed_data: Option<&Path>,
    lang: Lang,
) -> Applied {
    let notice = |m: Msg| Applied {
        notice: t(lang, m).to_string(),
        uninstalled: false,
    };
    match done {
        AutostartDone::Ok(job @ (AutostartJob::On | AutostartJob::Off)) => {
            let on = *job == AutostartJob::On;
            settings.start_with_windows = on;
            let mut not_saved = None;
            if let Some(dir) = data_dir {
                if let Err(e) = settings.save(dir) {
                    log(Level::Warn, &format!("settings not saved: {e}"));
                    not_saved =
                        Some(t(lang, Msg::UiSaveFailed).replace("{detail}", &e.to_string()));
                }
                if on && let Some(to) = installed_data {
                    match Settings::copy_if_absent(dir, to) {
                        Ok(true) => {
                            log(Level::Info, &format!("settings copied to {}", to.display()))
                        }
                        Ok(false) => {}
                        Err(e) => log(
                            Level::Warn,
                            &format!("settings not copied to {}: {e}", to.display()),
                        ),
                    }
                }
            }
            let mut applied = notice(if on {
                Msg::UiAutostartOn
            } else {
                Msg::UiAutostartOff
            });
            // The change itself worked; the next start's reconcile puts the
            // stored value right.
            if let Some(why) = not_saved {
                applied.notice = format!("{} · {why}", applied.notice);
            }
            applied
        }
        // Not saved: nothing of Cari is to be written after it was removed.
        AutostartDone::Ok(AutostartJob::Uninstall) => {
            settings.start_with_windows = false;
            Applied {
                notice: t(lang, Msg::UiUninstalled).replace(
                    "{dir}",
                    &data_dir
                        .map(|d| d.display().to_string())
                        .unwrap_or_default(),
                ),
                uninstalled: true,
            }
        }
        AutostartDone::Refused(_) => notice(Msg::UiLaunchRefused),
        AutostartDone::Failed(job, detail) => {
            let m = match job {
                AutostartJob::Uninstall => Msg::UiUninstallFailed,
                AutostartJob::On | AutostartJob::Off => Msg::UiAutostartFailed,
            };
            Applied {
                notice: t(lang, m).replace("{detail}", detail),
                uninstalled: false,
            }
        }
    }
}

/// The uninstall button: the first click arms it for [`ARMED_FOR`] (its
/// label asks for a second click); a second click meanwhile runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UninstallButton {
    armed_at: Option<Instant>,
}

impl UninstallButton {
    /// A click at `now`; `true` when Cari is to be removed.
    pub fn click(&mut self, now: Instant) -> bool {
        if self.armed(now) {
            self.armed_at = None;
            true
        } else {
            self.armed_at = Some(now);
            false
        }
    }

    /// Whether a click at `now` would run.
    pub fn armed(&self, now: Instant) -> bool {
        self.armed_at
            .is_some_and(|at| now.saturating_duration_since(at) < ARMED_FOR)
    }

    /// When the armed label goes back, for a repaint then.
    pub fn disarms_in(&self, now: Instant) -> Option<Duration> {
        let at = self.armed_at?;
        ARMED_FOR.checked_sub(now.saturating_duration_since(at))
    }
}

/// The installed exe, `<Program Files>\Cari\cari.exe`.
pub fn installed_exe() -> io::Result<PathBuf> {
    cari_win::install::installed_exe()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::fs;

    use super::*;

    /// A unique temp folder, removed on drop.
    struct Temp(PathBuf);

    impl Temp {
        fn new(tag: &str) -> Temp {
            let p = std::env::temp_dir()
                .join(format!("cari-ui-autostart-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Temp(p)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    // The fakes are plain fn pointers, so their state is thread-local (each
    // test runs on a thread of its own).
    thread_local! {
        static RUN: RefCell<Option<io::Result<ElevatedRun>>> = const { RefCell::new(None) };
        static ARGS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
        static TASK: RefCell<Option<io::Result<bool>>> = const { RefCell::new(None) };
        static ENTRY: RefCell<Option<String>> = const { RefCell::new(None) };
        static SET: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
        static REMOVED: RefCell<usize> = const { RefCell::new(0) };
    }

    fn fake_run(args: &str, timeout: Duration) -> io::Result<ElevatedRun> {
        assert_eq!(timeout, HELPER_TIMEOUT);
        ARGS.with(|a| a.borrow_mut().push(args.to_string()));
        RUN.with(|r| r.borrow_mut().take())
            .expect("one run expected")
    }
    fn fake_task(_: &str) -> io::Result<bool> {
        TASK.with(|t| t.borrow_mut().take())
            .expect("one query expected")
    }
    fn fake_set(exe: &Path) -> io::Result<()> {
        SET.with(|s| s.borrow_mut().push(exe.to_path_buf()));
        ENTRY.with(|e| *e.borrow_mut() = Some(cari_shell::autostart::run_command(exe)));
        Ok(())
    }
    fn fake_remove() -> io::Result<()> {
        REMOVED.with(|r| *r.borrow_mut() += 1);
        ENTRY.with(|e| *e.borrow_mut() = None);
        Ok(())
    }
    fn fake_entry() -> Option<String> {
        ENTRY.with(|e| e.borrow().clone())
    }
    fn admin() -> bool {
        true
    }

    fn deps() -> AutostartDeps {
        AutostartDeps {
            run_elevated: fake_run,
            task_state: fake_task,
            set_run: fake_set,
            remove_run: fake_remove,
            run_entry: fake_entry,
            is_admin: admin,
        }
    }

    fn reset(run: Option<io::Result<ElevatedRun>>) {
        RUN.with(|r| *r.borrow_mut() = run);
        ARGS.with(|a| a.borrow_mut().clear());
        TASK.with(|t| *t.borrow_mut() = None);
        ENTRY.with(|e| *e.borrow_mut() = None);
        SET.with(|s| s.borrow_mut().clear());
        REMOVED.with(|r| *r.borrow_mut() = 0);
    }

    const SID: &str = "S-1-5-21-1-2-3-1001";

    /// The draft the user saved: start with Windows ticked, the hotkey
    /// changed too.
    fn toggled(old: &Settings) -> (Settings, Option<AutostartJob>) {
        let mut new = old.clone();
        new.start_with_windows = !old.start_with_windows;
        new.hotkey = "Ctrl+Alt+Shift+F9".into();
        split_save(old, new)
    }

    #[test]
    fn a_toggle_saves_the_rest_now_and_queues_the_job() {
        let old = Settings::default();
        let (now, job) = toggled(&old);
        assert_eq!(job, Some(AutostartJob::On));
        assert!(!now.start_with_windows, "kept until the helper is done");
        assert_eq!(now.hotkey, "Ctrl+Alt+Shift+F9");
        let on = Settings {
            start_with_windows: true,
            ..Settings::default()
        };
        assert_eq!(toggled(&on).1, Some(AutostartJob::Off));
        assert_eq!(split_save(&old, old.clone()), (old.clone(), None));
        assert_eq!(AutostartJob::On.args(), "--autostart-on");
        assert_eq!(AutostartJob::Off.args(), "--autostart-off");
        assert_eq!(AutostartJob::Uninstall.args(), "--uninstall");
    }

    #[test]
    fn refused_uac_reverts_the_checkbox() {
        let dir = Temp::new("refused");
        let old = Settings::default();
        let (mut settings, job) = toggled(&old);
        settings.save(&dir.0).unwrap();
        for lang in [Lang::Ms, Lang::En] {
            reset(Some(Ok(ElevatedRun::Refused)));
            let done = run_job(
                job.unwrap(),
                &deps(),
                Path::new(r"C:\PF\cari.exe"),
                None,
                lang,
            );
            assert_eq!(done, AutostartDone::Refused(AutostartJob::On));
            let applied = apply_done(&done, &mut settings, Some(&dir.0), None, lang);
            assert_eq!(applied.notice, t(lang, Msg::UiLaunchRefused));
            assert!(!applied.uninstalled);
            assert!(!settings.start_with_windows);
            assert!(!Settings::load(&dir.0).0.start_with_windows);
            assert!(SET.with(|s| s.borrow().is_empty()), "no Run entry");
        }
        assert!(t(Lang::Ms, Msg::UiLaunchRefused).contains("ditolak"));
        assert!(t(Lang::En, Msg::UiLaunchRefused).contains("refused"));
    }

    #[test]
    fn failed_helper_shows_the_reason() {
        let dir = Temp::new("failed");
        let log = dir.0.join(cari_engine::paths::USER_LOG_FILE);
        fs::write(
            &log,
            format!(
                "2026-12-26 10:00:00 {}\n2026-12-26 10:00:01 {}\n",
                cari_engine::paths::fatal_line(4242, "boom"),
                cari_engine::paths::fatal_line(77, "another process"),
            ),
        )
        .unwrap();
        reset(Some(Ok(ElevatedRun::Exited { code: 2, pid: 4242 })));
        let done = run_job(
            AutostartJob::On,
            &deps(),
            Path::new(r"C:\PF\cari.exe"),
            Some(&log),
            Lang::En,
        );
        assert_eq!(done, AutostartDone::Failed(AutostartJob::On, "boom".into()));
        let mut settings = Settings::default();
        let applied = apply_done(&done, &mut settings, Some(&dir.0), None, Lang::En);
        assert!(applied.notice.contains("boom"), "{}", applied.notice);
        assert!(
            applied
                .notice
                .starts_with("Start with Windows could not be changed")
        );
        assert!(!settings.start_with_windows);
        assert!(!dir.0.join("settings.toml").exists(), "nothing saved");

        // No line of its own: the exit code, and where to look.
        reset(Some(Ok(ElevatedRun::Exited { code: 3, pid: 5 })));
        let done = run_job(
            AutostartJob::Off,
            &deps(),
            Path::new("x"),
            Some(&log),
            Lang::Ms,
        );
        let AutostartDone::Failed(AutostartJob::Off, detail) = done else {
            panic!("{done:?}");
        };
        assert!(detail.contains("kod keluar 3"), "{detail}");
        assert_eq!(REMOVED.with(|r| *r.borrow()), 0, "Run entry kept");

        reset(Some(Ok(ElevatedRun::TimedOut)));
        let done = run_job(
            AutostartJob::Uninstall,
            &deps(),
            Path::new("x"),
            None,
            Lang::En,
        );
        let applied = apply_done(&done, &mut settings, None, None, Lang::En);
        assert_eq!(
            applied.notice,
            format!(
                "Cari could not be removed: no answer within {} seconds",
                HELPER_TIMEOUT.as_secs()
            )
        );

        reset(Some(Err(io::Error::other("no shell"))));
        let done = run_job(AutostartJob::On, &deps(), Path::new("x"), None, Lang::En);
        assert_eq!(
            done,
            AutostartDone::Failed(AutostartJob::On, "no shell".into())
        );
    }

    #[test]
    fn success_writes_the_run_entry_and_saves() {
        let dir = Temp::new("success");
        let data = dir.0.join("data");
        let installed_data = dir.0.join("installed-data");
        let installed = Path::new(r"C:\Program Files\Cari\cari.exe");
        let old = Settings {
            auto_update: false,
            ..Settings::default()
        };
        let (mut settings, job) = toggled(&old);
        settings.save(&data).unwrap();
        reset(Some(Ok(ElevatedRun::Exited { code: 0, pid: 9 })));
        let done = run_job(job.unwrap(), &deps(), installed, None, Lang::Ms);
        assert_eq!(done, AutostartDone::Ok(AutostartJob::On));
        assert_eq!(ARGS.with(|a| a.borrow().clone()), ["--autostart-on"]);
        assert_eq!(SET.with(|s| s.borrow().clone()), [installed.to_path_buf()]);
        let applied = apply_done(
            &done,
            &mut settings,
            Some(&data),
            Some(&installed_data),
            Lang::Ms,
        );
        assert_eq!(applied.notice, t(Lang::Ms, Msg::UiAutostartOn));
        assert!(settings.start_with_windows);
        let text = fs::read_to_string(data.join("settings.toml")).unwrap();
        assert!(text.contains("start_with_windows = true"), "{text}");
        // F25: the installed copy gets the user's choices, the opt-out too.
        let copied = Settings::load(&installed_data).0;
        assert!(copied.start_with_windows && !copied.auto_update);

        // Off removes the entry and saves false.
        reset(Some(Ok(ElevatedRun::Exited { code: 0, pid: 9 })));
        let done = run_job(AutostartJob::Off, &deps(), installed, None, Lang::En);
        assert_eq!(REMOVED.with(|r| *r.borrow()), 1);
        let applied = apply_done(
            &done,
            &mut settings,
            Some(&data),
            Some(&installed_data),
            Lang::En,
        );
        assert_eq!(applied.notice, "Cari no longer starts with Windows");
        assert!(!Settings::load(&data).0.start_with_windows);

        // The change worked but the settings could not be written: both
        // are said.
        let blocked = dir.0.join("a-file");
        fs::write(&blocked, b"not a folder").unwrap();
        let applied = apply_done(
            &AutostartDone::Ok(AutostartJob::On),
            &mut settings,
            Some(&blocked),
            None,
            Lang::En,
        );
        assert!(
            applied
                .notice
                .starts_with("Cari now starts with Windows · The settings could not be saved: "),
            "{}",
            applied.notice
        );
    }

    #[test]
    fn a_finished_uninstall_removes_the_run_entry_and_names_the_folder() {
        let dir = Temp::new("uninstall");
        reset(Some(Ok(ElevatedRun::Exited { code: 0, pid: 1 })));
        ENTRY.with(|e| *e.borrow_mut() = Some("x".into()));
        let done = run_job(
            AutostartJob::Uninstall,
            &deps(),
            Path::new("x"),
            None,
            Lang::En,
        );
        assert_eq!(done, AutostartDone::Ok(AutostartJob::Uninstall));
        assert_eq!(fake_entry(), None);
        let mut settings = Settings {
            start_with_windows: true,
            ..Settings::default()
        };
        let applied = apply_done(&done, &mut settings, Some(&dir.0), None, Lang::En);
        assert!(applied.uninstalled);
        assert!(
            applied.notice.contains(&dir.0.display().to_string()),
            "{}",
            applied.notice
        );
        assert!(!settings.start_with_windows);
        assert!(
            !dir.0.join("settings.toml").exists(),
            "nothing written after removal"
        );
    }

    #[test]
    fn half_state_is_reconciled_at_start() {
        let dir = Temp::new("reconcile");
        let installed = dir.0.join("cari.exe");
        fs::write(&installed, b"exe").unwrap();
        let wanted = cari_shell::autostart::run_command(&installed);

        // Task only: the Run entry comes back, no UAC.
        reset(None);
        TASK.with(|t| *t.borrow_mut() = Some(Ok(true)));
        assert!(reconcile_autostart(SID, &deps(), &installed, false));
        assert_eq!(fake_entry().as_deref(), Some(wanted.as_str()));
        assert_eq!(ARGS.with(|a| a.borrow().len()), 0);

        // Run entry only: it goes.
        reset(None);
        TASK.with(|t| *t.borrow_mut() = Some(Ok(false)));
        ENTRY.with(|e| *e.borrow_mut() = Some(wanted.clone()));
        assert!(!reconcile_autostart(SID, &deps(), &installed, true));
        assert_eq!(fake_entry(), None);

        // Both: on, nothing written.
        reset(None);
        TASK.with(|t| *t.borrow_mut() = Some(Ok(true)));
        ENTRY.with(|e| *e.borrow_mut() = Some(wanted.clone()));
        assert!(reconcile_autostart(SID, &deps(), &installed, false));
        assert!(SET.with(|s| s.borrow().is_empty()));
        assert_eq!(REMOVED.with(|r| *r.borrow()), 0);

        // Neither: off.
        reset(None);
        TASK.with(|t| *t.borrow_mut() = Some(Ok(false)));
        assert!(!reconcile_autostart(SID, &deps(), &installed, true));
        assert_eq!(REMOVED.with(|r| *r.borrow()), 0);
    }

    #[test]
    fn reconcile_leaves_an_unreadable_task_alone_and_a_missing_exe_off() {
        let dir = Temp::new("reconcile-edge");
        let installed = dir.0.join("cari.exe");
        let wanted = cari_shell::autostart::run_command(&installed);
        for stored in [true, false] {
            reset(None);
            TASK.with(|t| *t.borrow_mut() = Some(Err(io::Error::other("access denied"))));
            ENTRY.with(|e| *e.borrow_mut() = Some(wanted.clone()));
            assert_eq!(
                reconcile_autostart(SID, &deps(), &installed, stored),
                stored
            );
            assert_eq!(fake_entry().as_deref(), Some(wanted.as_str()), "untouched");
        }
        // The task remains but the installed exe is gone: nothing would
        // start at logon, so off, without the Run entry.
        reset(None);
        TASK.with(|t| *t.borrow_mut() = Some(Ok(true)));
        ENTRY.with(|e| *e.borrow_mut() = Some(wanted.clone()));
        assert!(!reconcile_autostart(SID, &deps(), &installed, true));
        assert_eq!(fake_entry(), None);
        assert!(SET.with(|s| s.borrow().is_empty()));
    }

    #[test]
    fn autostart_disabled_for_non_admins() {
        assert!(!autostart_editable(false, false));
        assert!(!autostart_editable(true, true), "not while a change runs");
        assert!(autostart_editable(true, false));
    }

    #[test]
    fn uninstall_needs_two_clicks() {
        let t0 = Instant::now();
        let mut b = UninstallButton::default();
        assert!(!b.armed(t0));
        assert!(!b.click(t0), "the first click only arms");
        assert!(b.armed(t0 + Duration::from_secs(4)));
        assert_eq!(
            b.disarms_in(t0 + Duration::from_secs(1)),
            Some(Duration::from_secs(4))
        );
        assert!(b.click(t0 + Duration::from_secs(4)), "the second runs");
        assert!(!b.armed(t0 + Duration::from_secs(4)), "and disarms");

        // A second click after 5 s only arms again.
        let mut b = UninstallButton::default();
        assert!(!b.click(t0));
        assert!(!b.armed(t0 + ARMED_FOR));
        assert!(!b.click(t0 + ARMED_FOR + Duration::from_millis(1)));
        assert!(b.click(t0 + ARMED_FOR + Duration::from_secs(1)));
    }
}
