//! The elevated roles behind start with Windows and uninstall (spec §7.1,
//! §7.9, §7.11-1): `cari.exe --autostart-on`, `--autostart-off` and
//! `--uninstall`, which the window starts through one UAC prompt, and the
//! work `cari buang` does from an administrator terminal.
//!
//! Turning on copies the running exe to `<Program Files>\Cari\cari.exe`
//! (a folder only administrators can change), registers the user's logon
//! task for it, stops the user's portable indexer and starts the installed
//! one through the task. Turning off stops the indexer, deletes the task
//! and, once no user's task is left, the folder; an exe still running
//! there is deleted at the next reboot. Uninstalling also deletes the
//! protected `<data>\indexer` folder.
//!
//! The roles trust nothing the user can write: the SID comes from the
//! process's own token, the exe from the process itself, and an elevated
//! release build drops the test hooks first. A role that fails says why
//! with [`fatal_line`] in the data folder's [`USER_LOG_FILE`], where the
//! window that started it finds the line by the role's pid.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use cari_core::i18n::{Lang, Msg, t};
use cari_engine::paths::{self, USER_LOG_FILE, fatal_line};
use cari_update::MAX_EXE;
use cari_win::install::is_same_file_path;

use crate::hooks;
use crate::output::both;
use crate::remote::{STOP_WAIT, stop_running_indexer};

/// The role did its work.
pub const EXIT_OK: i32 = 0;
/// The role failed; the reason is in the user log ([`fatal_line`]).
pub const EXIT_FAILED: i32 = 2;
/// The role was started without administrator rights.
pub const EXIT_NOT_ELEVATED: i32 = 3;

/// The installed exe's name in the install folder.
const EXE_NAME: &str = "cari.exe";

/// The per-user logon tasks (`cari_shell::autostart` in the roles, a fake
/// in tests).
pub trait TaskStore {
    /// Registers (or replaces) the task of user `sid` to start `exe`.
    fn register(&self, sid: &str, exe: &Path) -> io::Result<()>;
    /// Deletes the task of user `sid`. `true` when no user's task is left.
    fn delete(&self, sid: &str) -> io::Result<bool>;
    /// Starts the task of user `sid`. `false` when it is not registered.
    fn run(&self, sid: &str) -> io::Result<bool>;
}

/// The Task Scheduler tasks of [`cari_shell::autostart`].
pub struct SchedulerTasks;

impl TaskStore for SchedulerTasks {
    fn register(&self, sid: &str, exe: &Path) -> io::Result<()> {
        cari_shell::autostart::register_task(sid, exe)
    }
    fn delete(&self, sid: &str) -> io::Result<bool> {
        cari_shell::autostart::delete_task(sid)
    }
    fn run(&self, sid: &str) -> io::Result<bool> {
        cari_shell::autostart::run_task(sid)
    }
}

/// What became of the install folder when start with Windows was turned
/// off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirRemoval {
    /// The folder and its files are gone.
    Removed,
    /// Something in it was in use; it goes at the next reboot.
    AtReboot,
    /// Another user's task still runs the exe: the folder stays.
    Kept,
}

/// What [`turn_off`] calls outside the folder and the tasks.
pub struct OffDeps<'a> {
    /// Stops the user's running indexer; `true` when one ran.
    pub stop: &'a dyn Fn() -> io::Result<bool>,
    /// Deletes a file or an empty folder at the next reboot
    /// ([`delete_at_reboot`] in the roles).
    pub delete_at_reboot: &'a dyn Fn(&Path) -> io::Result<()>,
}

/// What [`turn_on`] calls outside the folder and the tasks.
pub struct OnDeps<'a> {
    /// Stops the user's running indexer; `true` when one ran.
    pub stop: &'a dyn Fn() -> io::Result<bool>,
    /// Whether only administrators can change the folder
    /// ([`cari_win::install::install_dir_is_protected`] in the roles).
    pub protected: &'a dyn Fn(&Path) -> io::Result<bool>,
    /// Whether the opened source is the image this process runs from, the
    /// one approved in UAC ([`is_running_image`] in the roles).
    pub is_running_image: &'a dyn Fn(&File) -> io::Result<bool>,
    /// Called once the exe was copied, before the task is registered and
    /// started (the roles drop the installed indexer's update record, F9).
    pub after_copy: &'a dyn Fn(),
}

/// The install folder exists with permissions that let others change it.
#[derive(Debug)]
pub struct UnsafeDir(pub PathBuf);

impl std::fmt::Display for UnsafeDir {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let dir = self.0.display().to_string();
        let text = |lang| t(lang, Msg::AutostartUnsafeDir).replacen("{dir}", &dir, 1);
        write!(f, "{} / {}", text(Lang::En), text(Lang::Ms))
    }
}

impl std::error::Error for UnsafeDir {}

/// Turns start with Windows on for user `sid`, from the exe `src_exe`:
/// installs it as `<install_dir>\cari.exe`, registers the task, stops the
/// user's running (portable) indexer and starts the installed one through
/// the task.
///
/// The install folder is made when missing; made or found, it must be one
/// only administrators can change ([`UnsafeDir`] otherwise, before
/// anything is written or registered). Only the exe is copied, never a
/// `cari.portable` beside it, and only when the file opened at `src_exe` is
/// the image this process runs from (a file put at that path since is
/// refused). When `src_exe` is the installed exe itself, or the installed
/// exe is newer than this build ([`newer_installed`]), nothing is copied.
/// An indexer that cannot be stopped does not stop the
/// rest: the task's indexer then finds the pipe taken and exits, and the
/// installed one starts at the next logon.
pub fn turn_on(
    sid: &str,
    src_exe: &Path,
    tasks: &dyn TaskStore,
    install_dir: &Path,
    deps: &OnDeps,
) -> io::Result<()> {
    match fs::symlink_metadata(install_dir) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir_all(install_dir)?,
        Err(e) => return Err(e),
    }
    if !(deps.protected)(install_dir)? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            UnsafeDir(install_dir.to_path_buf()),
        ));
    }
    let target = install_dir.join(EXE_NAME);
    if !is_same_file_path(src_exe, &target) && !newer_installed(install_dir, &target) {
        let bytes = read_exe(src_exe, deps.is_running_image)?;
        cari_update::swap::install(&target, &bytes).map_err(|e| {
            io::Error::other(both(
                Msg::AutostartInstallFailed,
                &[
                    ("path", &target.display().to_string()),
                    ("detail", &e.to_string()),
                ],
            ))
        })?;
        cari_update::swap::cleanup(&target);
        // The copied exe is this process's image: this build's version. A
        // record that cannot be written leaves the indexers to compare
        // with their own versions, which they log.
        if let Some(version) = cari_update::Version::parse(env!("CARGO_PKG_VERSION")) {
            let _ = cari_update::swap::write_installed_version(install_dir, version);
        }
        (deps.after_copy)();
    }
    tasks.register(sid, &target)?;
    let _ = (deps.stop)();
    tasks.run(sid)?;
    Ok(())
}

/// Whether `target` exists and the install folder's record names a newer
/// version than this build (final review M1): an older copy turning start
/// with Windows on then leaves the newer installed exe and its record as
/// they are, and only registers and starts the task.
fn newer_installed(install_dir: &Path, target: &Path) -> bool {
    let this = cari_update::Version::parse(env!("CARGO_PKG_VERSION"));
    let installed = cari_update::swap::read_installed_version(install_dir).ok();
    fs::symlink_metadata(target).is_ok_and(|m| m.is_file())
        && matches!((installed, this), (Some(i), Some(this)) if i > this)
}

/// Turns start with Windows off for user `sid`: stops the user's running
/// indexer, deletes the task and, when no user's task is left, the install
/// folder.
///
/// Nothing changes when the indexer cannot be stopped. While another
/// user's task remains, the exe stays ([`DirRemoval::Kept`]). A file still
/// in use is deleted at the next reboot, and the folder after it
/// ([`DirRemoval::AtReboot`]); the exe is first renamed to an old name
/// ([`cari_update::swap::is_old_name`]), so an exe installed again before
/// the reboot is not the one the reboot deletes.
pub fn turn_off(
    sid: &str,
    tasks: &dyn TaskStore,
    install_dir: &Path,
    deps: &OffDeps,
) -> io::Result<DirRemoval> {
    // Review M3, left as is: an indexer that does not stop (hung, or a
    // pipe squatted by another program) blocks turning off and uninstall,
    // so that nothing changes; the role's FATAL line names the cause.
    (deps.stop)()?;
    if !tasks.delete(sid)? {
        return Ok(DirRemoval::Kept);
    }
    remove_install_dir(install_dir, deps)
}

/// Deletes the install folder `dir` and what is in it, scheduling what is
/// in use for the next reboot. Links and junctions are removed themselves,
/// never followed.
fn remove_install_dir(dir: &Path, deps: &OffDeps) -> io::Result<DirRemoval> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(DirRemoval::Removed),
        Err(e) => return Err(e),
    };
    let target = dir.join(EXE_NAME);
    let mut later = false;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        let removed = if kind.is_symlink() {
            fs::remove_dir(&path).or_else(|_| fs::remove_file(&path))
        } else if kind.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        if removed.is_ok() {
            continue;
        }
        // A running exe can be renamed but not deleted. Review M4, left as
        // is: when the rename or the scheduling fails, the task is already
        // gone and the folder half emptied; the role fails, and running it
        // again (or the window's reconcile) finishes the job.
        let doomed = if is_same_file_path(&path, &target) {
            let old = free_old_name(&target);
            fs::rename(&path, &old)?;
            old
        } else {
            path
        };
        (deps.delete_at_reboot)(&doomed)?;
        later = true;
    }
    if !later && fs::remove_dir(dir).is_ok() {
        return Ok(DirRemoval::Removed);
    }
    (deps.delete_at_reboot)(dir)?;
    Ok(DirRemoval::AtReboot)
}

/// `<stem>.old-<unix secs>.exe` beside `target`, one that does not exist.
fn free_old_name(target: &Path) -> PathBuf {
    let stem = target
        .file_stem()
        .map_or_else(|| "cari".into(), |s| s.to_string_lossy().into_owned());
    let mut secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    loop {
        let old = target.with_file_name(format!("{stem}.old-{secs}.exe"));
        if fs::symlink_metadata(&old).is_err() {
            return old;
        }
        secs += 1;
    }
}

/// Reads the exe at `src`, at most [`MAX_EXE`] bytes, through a handle that
/// lets nobody write, rename or delete it meanwhile and that refuses a
/// reparse point, once `is_image` says the opened file is the running
/// image.
fn read_exe(src: &Path, is_image: &dyn Fn(&File) -> io::Result<bool>) -> io::Result<Vec<u8>> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
    };
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(src)?;
    let meta = file.metadata()?;
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !meta.is_file() {
        return Err(io::Error::other(both(
            Msg::AutostartSourceNotFile,
            &[("path", &src.display().to_string())],
        )));
    }
    // The handle blocks renames from here on, so the file cannot be
    // swapped after this check.
    if !is_image(&file)? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            both(
                Msg::AutostartSourceNotImage,
                &[("path", &src.display().to_string())],
            ),
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_EXE as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_EXE {
        return Err(io::Error::other(both(
            Msg::AutostartSourceTooLarge,
            &[
                ("path", &src.display().to_string()),
                ("max", &MAX_EXE.to_string()),
            ],
        )));
    }
    Ok(bytes)
}

/// A file's identity: its volume's serial number and its file index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileId {
    volume: u32,
    index: u64,
}

/// The identity of the file open as `file`.
pub fn file_id(file: &File) -> io::Result<FileId> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    // SAFETY: plain data; zeroes are a valid value.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is open for the call; `info` is writable.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(FileId {
        volume: info.dwVolumeSerialNumber,
        index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    })
}

/// The identity of the image this process runs from, found through the
/// current name of the mapped image (which follows a rename), not the path
/// it was started by. The name is read again after the open: a rename in
/// between is refused (T7), so the identity is the mapped image's.
pub fn running_image_id() -> io::Result<FileId> {
    image_id_by_name(&mapped_image_name)
}

/// The identity of the file `name` gives, if `name` still gives the same
/// path once it is open.
fn image_id_by_name(name: &dyn Fn() -> io::Result<OsString>) -> io::Result<FileId> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    let before = name()?;
    // `\Device\HarddiskVolumeN\...`, opened through the NT namespace.
    let mut path = OsString::from(r"\\?\GLOBALROOT");
    path.push(&before);
    let image = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(PathBuf::from(path))?;
    if name()? != before {
        return Err(io::Error::other(
            "the running image was renamed while it was checked",
        ));
    }
    file_id(&image)
}

/// The NT path of this process's mapped exe image, as it is named now.
fn mapped_image_name() -> io::Result<OsString> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::ProcessStatus::K32GetMappedFileNameW;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut buf = vec![0u16; 32_768];
    // SAFETY: a null name gives this process's exe module, mapped for the
    // process's life; `buf` is writable for its length.
    let len = unsafe {
        K32GetMappedFileNameW(
            GetCurrentProcess(),
            GetModuleHandleW(std::ptr::null()) as *const _,
            buf.as_mut_ptr(),
            buf.len() as u32,
        )
    } as usize;
    if len == 0 || len >= buf.len() {
        return Err(io::Error::last_os_error());
    }
    Ok(OsString::from_wide(&buf[..len]))
}

/// Whether `file` is the image this process runs from.
pub fn is_running_image(file: &File) -> io::Result<bool> {
    Ok(file_id(file)? == running_image_id()?)
}

/// Deletes `path` (a file, or a folder empty by then) at the next reboot.
/// Needs an elevated token.
pub fn delete_at_reboot(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW};
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: `wide` is NUL-terminated; a null new name means delete.
    if unsafe { MoveFileExW(wide.as_ptr(), std::ptr::null(), MOVEFILE_DELAY_UNTIL_REBOOT) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Stops the user's running indexer for a role.
fn stop_indexer() -> io::Result<bool> {
    stop_running_indexer(STOP_WAIT)
}

/// The install folder, `<Program Files>\Cari`.
fn install_dir() -> io::Result<PathBuf> {
    let exe = cari_win::install::installed_exe()?;
    exe.parent().map(Path::to_path_buf).ok_or_else(|| {
        io::Error::other(both(
            Msg::AutostartNoFolder,
            &[("path", &exe.display().to_string())],
        ))
    })
}

/// `--autostart-on`. Exit [`EXIT_OK`], [`EXIT_FAILED`] or
/// [`EXIT_NOT_ELEVATED`].
pub fn run_autostart_on() -> i32 {
    role(autostart_on)
}

/// `--autostart-off`. Exit codes as [`run_autostart_on`].
pub fn run_autostart_off() -> i32 {
    role(|sid| autostart_off(sid).map(|_| ()))
}

/// `--uninstall`: [`turn_off`], then the protected `<data>\indexer`
/// folder ([`uninstall`]). Exit codes as [`run_autostart_on`].
pub fn run_uninstall() -> i32 {
    role(|sid| uninstall(sid).map(|_| ()))
}

/// Runs a role's `work` for the user of this process's token, elevated
/// only. The test hooks go first (an elevated release build ignores
/// them).
fn role(work: impl FnOnce(&str) -> io::Result<()>) -> i32 {
    let elevated = cari_win::is_elevated();
    // SAFETY: called first thing from `main`, before any thread starts.
    for name in unsafe { hooks::drop_test_hooks(elevated) } {
        eprintln!("cari: {name} ignored (elevated) / {name} diabaikan (dinaikkan)");
    }
    if !elevated {
        let reason = format!(
            "{} / {}",
            t(Lang::En, Msg::AutostartNotElevated),
            t(Lang::Ms, Msg::AutostartNotElevated)
        );
        return fail(&reason, EXIT_NOT_ELEVATED);
    }
    let result = cari_win::current_user_sid()
        .map_err(|e| io::Error::other(both(Msg::AutostartNoUser, &[("detail", &e.to_string())])))
        .and_then(|sid| work(&sid));
    match result {
        Ok(()) => EXIT_OK,
        Err(e) => fail(&e.to_string(), EXIT_FAILED),
    }
}

/// Reports a role's failure on stderr and, for the window that started
/// it, as a [`fatal_line`] in the data folder's [`USER_LOG_FILE`] (the
/// user's file: appended to without following links, never read here).
fn fail(reason: &str, code: i32) -> i32 {
    eprintln!("cari: {reason}");
    if let Ok(dir) = paths::data_dir() {
        let line = format!(
            "{} {}",
            cari_engine::log::timestamp(),
            fatal_line(std::process::id(), reason)
        );
        if let Err(e) = cari_win::userfile::append_line_no_follow(&dir.join(USER_LOG_FILE), &line) {
            eprintln!("cari: cannot write {USER_LOG_FILE}: {e}");
        }
    }
    code
}

/// Reports something that went wrong without failing the role, on stderr
/// and in the data folder's [`USER_LOG_FILE`].
fn note(reason: &str) {
    eprintln!("cari: {reason}");
    if let Ok(dir) = paths::data_dir() {
        let line = format!("{} cari: {reason}", cari_engine::log::timestamp());
        let _ = cari_win::userfile::append_line_no_follow(&dir.join(USER_LOG_FILE), &line);
    }
}

/// Start with Windows on, from this exe, for user `sid`.
fn autostart_on(sid: &str) -> io::Result<()> {
    let src = std::env::current_exe()?;
    let dir = install_dir()?;
    let protected = |d: &Path| cari_win::install::install_dir_is_protected(d);
    let after_copy = || {
        if let Err(e) = forget_pending_update(sid) {
            note(&e.to_string());
        }
    };
    turn_on(
        sid,
        &src,
        &SchedulerTasks,
        &dir,
        &OnDeps {
            stop: &stop_indexer,
            protected: &protected,
            is_running_image: &is_running_image,
            after_copy: &after_copy,
        },
    )
}

/// The installed indexer's record of an update it put on disk no longer
/// holds once another exe is copied over it (F9): the record goes, so the
/// next check compares with the exe that runs.
fn forget_pending_update(sid: &str) -> io::Result<()> {
    let data = paths::installed_data_dir()?;
    if !paths::indexer_dir(&data).is_dir() {
        return Ok(());
    }
    let own = hooks::protected_dir(&data, sid)
        .map_err(|e| io::Error::other(hooks::protected_dir_problem(&data, &e)))?;
    forget_state_in(own.path())
}

/// Removes the update record from the indexer folder `own`; one that is
/// not there is fine.
fn forget_state_in(own: &Path) -> io::Result<()> {
    let state = own.join(cari_update::STATE_FILE);
    match fs::remove_file(&state) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(io::Error::new(
            e.kind(),
            both(
                Msg::AutostartStateNotReset,
                &[
                    ("path", &state.display().to_string()),
                    ("detail", &e.to_string()),
                ],
            ),
        )),
        _ => Ok(()),
    }
}

/// Start with Windows off for user `sid`.
fn autostart_off(sid: &str) -> io::Result<DirRemoval> {
    turn_off(
        sid,
        &SchedulerTasks,
        &install_dir()?,
        &OffDeps {
            stop: &stop_indexer,
            delete_at_reboot: &delete_at_reboot,
        },
    )
}

/// The data folders whose protected `indexer` folder Cari may have made
/// for this user: this exe's (portable or not) and the installed copy's.
/// Neither is created.
pub fn data_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for dir in [paths::data_dir_path(), paths::installed_data_dir()]
        .into_iter()
        .flatten()
    {
        if !dirs.iter().any(|d| is_same_file_path(d, &dir)) {
            dirs.push(dir);
        }
    }
    dirs
}

/// Everything elevated `cari buang` and `--uninstall` remove for user
/// `sid`: start with Windows ([`turn_off`]), then each protected
/// `<data>\indexer` folder of [`data_dirs`]. The data folders themselves
/// (settings, the user's log) stay. Needs an elevated token.
pub fn uninstall(sid: &str) -> io::Result<DirRemoval> {
    let removal = autostart_off(sid)?;
    for data in data_dirs() {
        if fs::symlink_metadata(paths::indexer_dir(&data)).is_ok() {
            hooks::protected_dir(&data, sid)
                .map_err(|e| io::Error::other(hooks::protected_dir_problem(&data, &e)))?
                .remove_all()?;
        }
    }
    Ok(removal)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::process::{Child, Command, Stdio};

    use cari_update::swap::INSTALLED_VERSION_FILE;

    use super::*;

    const SID: &str = "S-1-5-21-1-2-3-1001";

    /// A unique temp folder, removed on drop.
    struct Temp(PathBuf);

    impl Temp {
        fn new(tag: &str) -> Temp {
            let p =
                std::env::temp_dir().join(format!("cari-autostart-{tag}-{}", std::process::id()));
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

    /// Records every call, in order, in `log`.
    struct FakeTasks<'a> {
        log: &'a RefCell<Vec<String>>,
        registered: RefCell<Option<PathBuf>>,
        /// What `delete` answers: whether no user's task is left.
        last_task: bool,
    }

    impl<'a> FakeTasks<'a> {
        fn new(log: &'a RefCell<Vec<String>>, last_task: bool) -> FakeTasks<'a> {
            FakeTasks {
                log,
                registered: RefCell::new(None),
                last_task,
            }
        }
    }

    impl TaskStore for FakeTasks<'_> {
        fn register(&self, sid: &str, exe: &Path) -> io::Result<()> {
            assert_eq!(sid, SID);
            self.log.borrow_mut().push("register".into());
            *self.registered.borrow_mut() = Some(exe.to_path_buf());
            Ok(())
        }
        fn delete(&self, sid: &str) -> io::Result<bool> {
            assert_eq!(sid, SID);
            self.log.borrow_mut().push("delete".into());
            Ok(self.last_task)
        }
        fn run(&self, sid: &str) -> io::Result<bool> {
            assert_eq!(sid, SID);
            self.log.borrow_mut().push("run".into());
            Ok(true)
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A source folder with a stand-in exe and the portable marker.
    fn source(tmp: &Temp, bytes: &[u8]) -> PathBuf {
        let dir = tmp.0.join("portable");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(paths::PORTABLE_MARKER), b"").unwrap();
        let exe = dir.join("cari.exe");
        fs::write(&exe, bytes).unwrap();
        exe
    }

    #[test]
    fn turn_on_copies_registers_stops_then_runs() {
        let tmp = Temp::new("on");
        let src = source(&tmp, b"MZ cari 1.2.0");
        let install = tmp.0.join("Program Files").join("Cari");
        let log = RefCell::new(Vec::new());
        let tasks = FakeTasks::new(&log, true);
        let stop = || {
            log.borrow_mut().push("stop".into());
            Ok(true)
        };
        let checked = RefCell::new(Vec::new());
        let protected = |dir: &Path| {
            checked.borrow_mut().push(dir.to_path_buf());
            Ok(true)
        };
        let after_copy = || log.borrow_mut().push("after_copy".into());
        let deps = OnDeps {
            stop: &stop,
            protected: &protected,
            is_running_image: &|_| Ok(true),
            after_copy: &after_copy,
        };
        turn_on(SID, &src, &tasks, &install, &deps).unwrap();
        assert_eq!(*log.borrow(), ["after_copy", "register", "stop", "run"]);
        assert_eq!(
            fs::read(install.join("cari.exe")).unwrap(),
            b"MZ cari 1.2.0"
        );
        assert_eq!(
            tasks.registered.borrow().as_deref(),
            Some(install.join("cari.exe").as_path())
        );
        // The folder made was checked; the portable marker stays behind.
        assert_eq!(*checked.borrow(), std::slice::from_ref(&install));
        assert_eq!(names(&install), ["cari.exe", INSTALLED_VERSION_FILE]);
        // I2: the version of the copied exe, this build's, for every
        // user's indexer.
        assert_eq!(
            cari_update::swap::read_installed_version(&install)
                .unwrap()
                .to_string(),
            env!("CARGO_PKG_VERSION")
        );

        // Again, over an older installed exe: replaced, nothing left over.
        fs::write(&src, b"MZ cari 1.3.0").unwrap();
        turn_on(SID, &src, &tasks, &install, &deps).unwrap();
        assert_eq!(
            fs::read(install.join("cari.exe")).unwrap(),
            b"MZ cari 1.3.0"
        );
        assert_eq!(names(&install), ["cari.exe", INSTALLED_VERSION_FILE]);
    }

    #[test]
    fn turn_on_refuses_an_unprotected_existing_dir() {
        let tmp = Temp::new("unsafe");
        let src = source(&tmp, b"MZ");
        let install = tmp.0.join("Cari");
        fs::create_dir_all(&install).unwrap();
        let log = RefCell::new(Vec::new());
        let tasks = FakeTasks::new(&log, true);
        let stop = || {
            log.borrow_mut().push("stop".into());
            Ok(true)
        };
        let deps = OnDeps {
            stop: &stop,
            protected: &|_| Ok(false),
            is_running_image: &|_| Ok(true),
            after_copy: &|| {},
        };
        let err = turn_on(SID, &src, &tasks, &install, &deps).unwrap_err();
        let unsafe_dir = err
            .get_ref()
            .and_then(|e| e.downcast_ref::<UnsafeDir>())
            .expect("UnsafeDir");
        assert_eq!(unsafe_dir.0, install);
        let text = err.to_string();
        assert!(text.contains("unsafe permissions"), "{text}");
        assert!(text.contains("tidak selamat"), "{text}");
        assert!(log.borrow().is_empty(), "{:?}", log.borrow());
        assert!(names(&install).is_empty());

        // A folder that could not be checked is no better.
        let deps = OnDeps {
            stop: &stop,
            protected: &|_| Err(io::Error::other("no ACL")),
            is_running_image: &|_| Ok(true),
            after_copy: &|| {},
        };
        assert!(turn_on(SID, &src, &tasks, &install, &deps).is_err());
        assert!(log.borrow().is_empty());
    }

    #[test]
    fn turn_on_refuses_a_folder_it_made_that_is_not_protected() {
        let tmp = Temp::new("made-unsafe");
        let src = source(&tmp, b"MZ");
        let install = tmp.0.join("Cari");
        let log = RefCell::new(Vec::new());
        let tasks = FakeTasks::new(&log, true);
        let deps = OnDeps {
            stop: &|| Ok(false),
            protected: &|_| Ok(false),
            is_running_image: &|_| Ok(true),
            after_copy: &|| {},
        };
        assert!(turn_on(SID, &src, &tasks, &install, &deps).is_err());
        assert!(log.borrow().is_empty());
        assert!(!install.join("cari.exe").exists());
    }

    #[test]
    fn turn_on_from_the_installed_copy_does_not_copy() {
        let tmp = Temp::new("installed");
        let install = tmp.0.join("Cari");
        fs::create_dir_all(&install).unwrap();
        let exe = install.join("cari.exe");
        fs::write(&exe, b"MZ installed").unwrap();
        let log = RefCell::new(Vec::new());
        let tasks = FakeTasks::new(&log, true);
        let stop = || {
            log.borrow_mut().push("stop".into());
            Ok(false)
        };
        let after_copy = || log.borrow_mut().push("after_copy".into());
        let deps = OnDeps {
            stop: &stop,
            protected: &|_| Ok(true),
            is_running_image: &|_| Ok(true),
            after_copy: &after_copy,
        };
        // Named another way (case), it is still the same file.
        let src = PathBuf::from(exe.to_string_lossy().to_uppercase());
        turn_on(SID, &src, &tasks, &install, &deps).unwrap();
        assert_eq!(*log.borrow(), ["register", "stop", "run"]);
        assert_eq!(names(&install), ["cari.exe"]);
        assert_eq!(fs::read(&exe).unwrap(), b"MZ installed");
    }

    /// Final review M1: an older copy does not downgrade the shared install.
    #[test]
    fn turn_on_from_an_older_copy_keeps_the_newer_installed_exe() {
        let tmp = Temp::new("newer");
        let src = source(&tmp, b"MZ older portable");
        let install = tmp.0.join("Cari");
        fs::create_dir_all(&install).unwrap();
        let exe = install.join("cari.exe");
        fs::write(&exe, b"MZ newer installed").unwrap();
        let newer = cari_update::Version::parse("999.0.0").unwrap();
        cari_update::swap::write_installed_version(&install, newer).unwrap();
        let log = RefCell::new(Vec::new());
        let tasks = FakeTasks::new(&log, true);
        let stop = || {
            log.borrow_mut().push("stop".into());
            Ok(true)
        };
        let after_copy = || log.borrow_mut().push("after_copy".into());
        let deps = OnDeps {
            stop: &stop,
            protected: &|_| Ok(true),
            is_running_image: &|_| panic!("nothing is read when nothing is copied"),
            after_copy: &after_copy,
        };
        turn_on(SID, &src, &tasks, &install, &deps).unwrap();
        assert_eq!(*log.borrow(), ["register", "stop", "run"]);
        assert_eq!(fs::read(&exe).unwrap(), b"MZ newer installed");
        assert_eq!(
            cari_update::swap::read_installed_version(&install).unwrap(),
            newer
        );
        assert_eq!(tasks.registered.borrow().as_deref(), Some(exe.as_path()));

        // A record with no exe beside it does not stop the copy.
        fs::remove_file(&exe).unwrap();
        log.borrow_mut().clear();
        let deps = OnDeps {
            is_running_image: &|_| Ok(true),
            ..deps
        };
        turn_on(SID, &src, &tasks, &install, &deps).unwrap();
        assert_eq!(*log.borrow(), ["after_copy", "register", "stop", "run"]);
        assert_eq!(fs::read(&exe).unwrap(), b"MZ older portable");
        assert_eq!(
            cari_update::swap::read_installed_version(&install)
                .unwrap()
                .to_string(),
            env!("CARGO_PKG_VERSION")
        );
    }

    #[test]
    fn turn_on_refuses_an_oversized_source() {
        let tmp = Temp::new("big");
        let src = source(&tmp, b"");
        fs::OpenOptions::new()
            .write(true)
            .open(&src)
            .unwrap()
            .set_len(MAX_EXE as u64 + 1)
            .unwrap();
        let install = tmp.0.join("Cari");
        let log = RefCell::new(Vec::new());
        let tasks = FakeTasks::new(&log, true);
        let deps = OnDeps {
            stop: &|| Ok(false),
            protected: &|_| Ok(true),
            is_running_image: &|_| Ok(true),
            after_copy: &|| {},
        };
        assert!(turn_on(SID, &src, &tasks, &install, &deps).is_err());
        assert!(log.borrow().is_empty());
        assert!(!install.join("cari.exe").exists());
    }

    #[test]
    fn turn_on_still_starts_the_task_when_the_portable_indexer_cannot_be_stopped() {
        let tmp = Temp::new("stop-fails");
        let src = source(&tmp, b"MZ");
        let install = tmp.0.join("Cari");
        let log = RefCell::new(Vec::new());
        let tasks = FakeTasks::new(&log, true);
        let deps = OnDeps {
            stop: &|| Err(io::Error::other("busy")),
            protected: &|_| Ok(true),
            is_running_image: &|_| Ok(true),
            after_copy: &|| {},
        };
        turn_on(SID, &src, &tasks, &install, &deps).unwrap();
        assert_eq!(*log.borrow(), ["register", "run"]);
    }

    #[test]
    fn turn_on_refuses_a_file_that_is_not_the_running_image() {
        // I1: the file at the exe's path was swapped after UAC.
        let tmp = Temp::new("not-image");
        let src = source(&tmp, b"MZ planted");
        let install = tmp.0.join("Cari");
        let log = RefCell::new(Vec::new());
        let tasks = FakeTasks::new(&log, true);
        let after_copy = || log.borrow_mut().push("after_copy".into());
        let deps = OnDeps {
            stop: &|| Ok(true),
            protected: &|_| Ok(true),
            is_running_image: &|_| Ok(false),
            after_copy: &after_copy,
        };
        let err = turn_on(SID, &src, &tasks, &install, &deps).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        let text = err.to_string();
        assert!(text.contains("approved in UAC"), "{text}");
        assert!(text.contains("diluluskan dalam UAC"), "{text}");
        assert!(log.borrow().is_empty(), "{:?}", log.borrow());
        assert!(!install.join("cari.exe").exists());

        // A check that fails is a refusal too.
        let deps = OnDeps {
            is_running_image: &|_| Err(io::Error::other("no name")),
            ..deps
        };
        assert!(turn_on(SID, &src, &tasks, &install, &deps).is_err());
        assert!(log.borrow().is_empty());
    }

    #[test]
    fn file_ids_tell_the_running_image_from_other_files() {
        let tmp = Temp::new("file-id");
        let a = tmp.0.join("a.exe");
        let b = tmp.0.join("b.exe");
        fs::write(&a, b"MZ a").unwrap();
        fs::write(&b, b"MZ a").unwrap();
        let id_a = file_id(&File::open(&a).unwrap()).unwrap();
        assert_eq!(id_a, file_id(&File::open(&a).unwrap()).unwrap());
        assert_ne!(id_a, file_id(&File::open(&b).unwrap()).unwrap());

        let me = std::env::current_exe().unwrap();
        let mine = File::open(&me).unwrap();
        assert_eq!(running_image_id().unwrap(), file_id(&mine).unwrap());
        assert!(is_running_image(&mine).unwrap());
        // Same bytes are not the same file.
        let copy = tmp.0.join("copy.exe");
        fs::copy(&me, &copy).unwrap();
        assert!(!is_running_image(&File::open(&copy).unwrap()).unwrap());
        assert!(!is_running_image(&File::open(&a).unwrap()).unwrap());
    }

    /// T7: a name that changes between the read and the open is refused.
    #[test]
    fn an_image_renamed_during_the_check_is_refused() {
        let real = mapped_image_name().unwrap();
        let me = File::open(std::env::current_exe().unwrap()).unwrap();
        assert_eq!(
            image_id_by_name(&|| Ok(real.clone())).unwrap(),
            file_id(&me).unwrap()
        );
        let calls = std::cell::Cell::new(0);
        let renamed = || {
            calls.set(calls.get() + 1);
            if calls.get() == 1 {
                Ok(real.clone())
            } else {
                let mut other = real.clone();
                other.push(".old.exe");
                Ok(other)
            }
        };
        let err = image_id_by_name(&renamed).unwrap_err();
        assert!(err.to_string().contains("renamed"), "{err}");
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn the_update_record_is_forgotten() {
        let tmp = Temp::new("forget");
        let state = tmp.0.join(cari_update::STATE_FILE);
        fs::write(&state, b"pending = true").unwrap();
        forget_state_in(&tmp.0).unwrap();
        assert!(!state.exists());
        // None there is fine.
        forget_state_in(&tmp.0).unwrap();
        // One that cannot go is reported, naming the file.
        fs::create_dir(&state).unwrap();
        let text = forget_state_in(&tmp.0).unwrap_err().to_string();
        assert!(text.contains("update record"), "{text}");
        assert!(text.contains(cari_update::STATE_FILE), "{text}");
    }

    #[test]
    fn a_running_exe_can_be_read() {
        // The role reads the exe it runs from.
        let tmp = Temp::new("read-running");
        let exe = tmp.0.join("cari.exe");
        let running = Running::start(&exe);
        let bytes = read_exe(&exe, &|_| Ok(true)).unwrap();
        assert_eq!(bytes, fs::read(&exe).unwrap());
        assert_eq!(&bytes[..2], b"MZ");
        drop(running);
    }

    #[test]
    fn off_keeps_the_exe_while_another_users_task_remains() {
        let tmp = Temp::new("kept");
        let install = tmp.0.join("Cari");
        fs::create_dir_all(&install).unwrap();
        fs::write(install.join("cari.exe"), b"MZ").unwrap();
        let log = RefCell::new(Vec::new());
        let tasks = FakeTasks::new(&log, false);
        let stop = || {
            log.borrow_mut().push("stop".into());
            Ok(true)
        };
        let later = RefCell::new(Vec::new());
        let at_reboot = |p: &Path| {
            later.borrow_mut().push(p.to_path_buf());
            Ok(())
        };
        let deps = OffDeps {
            stop: &stop,
            delete_at_reboot: &at_reboot,
        };
        assert_eq!(
            turn_off(SID, &tasks, &install, &deps).unwrap(),
            DirRemoval::Kept
        );
        assert_eq!(*log.borrow(), ["stop", "delete"]);
        assert!(install.join("cari.exe").exists());
        assert!(later.borrow().is_empty());
    }

    #[test]
    fn off_removes_the_folder_with_the_last_task() {
        let tmp = Temp::new("removed");
        let install = tmp.0.join("Cari");
        fs::create_dir_all(&install).unwrap();
        fs::write(install.join("cari.exe"), b"MZ").unwrap();
        fs::write(install.join("cari.old-1700000000.exe"), b"MZ").unwrap();
        let log = RefCell::new(Vec::new());
        let tasks = FakeTasks::new(&log, true);
        let deps = OffDeps {
            stop: &|| Ok(false),
            delete_at_reboot: &|p| panic!("nothing is in use: {}", p.display()),
        };
        assert_eq!(
            turn_off(SID, &tasks, &install, &deps).unwrap(),
            DirRemoval::Removed
        );
        assert!(!install.exists());
        // Without a folder there is nothing to remove.
        assert_eq!(
            turn_off(SID, &tasks, &install, &deps).unwrap(),
            DirRemoval::Removed
        );
    }

    #[test]
    fn off_changes_nothing_when_the_indexer_cannot_be_stopped() {
        let tmp = Temp::new("off-stop-fails");
        let install = tmp.0.join("Cari");
        fs::create_dir_all(&install).unwrap();
        fs::write(install.join("cari.exe"), b"MZ").unwrap();
        let log = RefCell::new(Vec::new());
        let tasks = FakeTasks::new(&log, true);
        let deps = OffDeps {
            stop: &|| Err(io::Error::other("still running")),
            delete_at_reboot: &|_| Ok(()),
        };
        assert!(turn_off(SID, &tasks, &install, &deps).is_err());
        assert!(log.borrow().is_empty());
        assert!(install.join("cari.exe").exists());
    }

    fn system32(name: &str) -> PathBuf {
        PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join("System32")
            .join(name)
    }

    /// A copy of PING.EXE at `exe` that stays alive for about 30 s; killed
    /// on drop. (timeout.exe exits at once when stdin is redirected.)
    struct Running(Child);

    impl Running {
        fn start(exe: &Path) -> Running {
            fs::copy(system32("PING.EXE"), exe).unwrap();
            let child = Command::new(exe)
                .args(["-n", "30", "127.0.0.1"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let mut running = Running(child);
            std::thread::sleep(std::time::Duration::from_millis(500));
            assert!(
                running.0.try_wait().unwrap().is_none(),
                "the stand-in exe exited"
            );
            running
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn exe_in_use_is_deleted_at_reboot() {
        let tmp = Temp::new("in-use");
        let install = tmp.0.join("Cari");
        fs::create_dir_all(&install).unwrap();
        let exe = install.join("cari.exe");
        let mut running = Running::start(&exe);
        fs::write(install.join("cari.old.exe"), b"MZ old").unwrap();
        let log = RefCell::new(Vec::new());
        let tasks = FakeTasks::new(&log, true);
        let later = RefCell::new(Vec::new());
        let at_reboot = |p: &Path| {
            later.borrow_mut().push(p.to_path_buf());
            Ok(())
        };
        let deps = OffDeps {
            stop: &|| Ok(false),
            delete_at_reboot: &at_reboot,
        };
        let removal = turn_off(SID, &tasks, &install, &deps).unwrap();
        assert!(running.0.try_wait().unwrap().is_none(), "the exe stopped");
        assert_eq!(removal, DirRemoval::AtReboot);
        let later = later.into_inner();
        assert_eq!(later.len(), 2, "{later:?}");
        // The running exe, under an old name so that a turn-on before the
        // reboot writes a cari.exe the reboot does not delete; then the
        // folder.
        let doomed = &later[0];
        assert_eq!(doomed.parent(), Some(install.as_path()));
        assert!(
            cari_update::swap::is_old_name(&exe, doomed.file_name().unwrap()),
            "{}",
            doomed.display()
        );
        assert!(doomed.exists());
        assert!(!exe.exists());
        assert_eq!(later[1], install);
        // What was not in use went at once.
        assert!(!install.join("cari.old.exe").exists());
        drop(running);
    }

    #[test]
    fn unsafe_dir_names_the_folder_in_both_languages() {
        let text = UnsafeDir(PathBuf::from(r"C:\Program Files\Cari")).to_string();
        assert!(text.contains(r"The folder C:\Program Files\Cari has unsafe permissions"));
        assert!(text.contains(r"Folder C:\Program Files\Cari mempunyai"));
    }
}
