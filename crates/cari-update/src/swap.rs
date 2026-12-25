//! Replaces an exe that may be running, and removes what that leaves behind.
//! Beside `<stem>.exe` it uses `<stem>.new.exe`, `<stem>.old.exe`,
//! `<stem>.old-<unix secs>.exe` and `<stem>.update.lock`. In the protected
//! install folder, [`INSTALLED_VERSION_FILE`] records the version of the
//! exe there, for every user's indexer.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, GENERIC_WRITE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, DELETE, FILE_FLAG_DELETE_ON_CLOSE, FILE_SHARE_NONE, MOVEFILE_REPLACE_EXISTING,
    MOVEFILE_WRITE_THROUGH, MoveFileExW, OPEN_ALWAYS,
};
use windows::core::PCWSTR;

use crate::{UpdateError, Version};

/// The record of the installed exe's version, beside it in the protected
/// install folder (`<Program Files>\Cari`): written by whoever puts an exe
/// there (the installer role, an indexer's update), read by every user's
/// indexer before it downloads, so none installs a version not newer than
/// what another user's indexer installed.
pub const INSTALLED_VERSION_FILE: &str = "cari.installed-version";
/// A larger record is not one Cari wrote.
const MAX_RECORD: u64 = 64;

/// The version in `dir`'s [`INSTALLED_VERSION_FILE`]. Missing is
/// [`io::ErrorKind::NotFound`]; a record that is not a version is
/// [`io::ErrorKind::InvalidData`].
pub fn read_installed_version(dir: &Path) -> io::Result<Version> {
    use std::io::Read;
    let mut text = String::new();
    File::open(dir.join(INSTALLED_VERSION_FILE))?
        .take(MAX_RECORD + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > MAX_RECORD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "record too large",
        ));
    }
    Version::parse(text.trim()).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("not a version: {:?}", text.trim()),
        )
    })
}

/// Records `version` as the exe's in `dir`: written beside the record,
/// flushed, then renamed over it with `MOVEFILE_WRITE_THROUGH`.
pub fn write_installed_version(dir: &Path, version: Version) -> io::Result<()> {
    let record = dir.join(INSTALLED_VERSION_FILE);
    let tmp = dir.join(format!(
        "{INSTALLED_VERSION_FILE}.{}.tmp",
        std::process::id()
    ));
    let written = (|| {
        let mut file = File::create(&tmp)?;
        file.write_all(version.to_string().as_bytes())?;
        file.sync_all()?;
        drop(file);
        replace_file(&tmp, &record)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// Puts `bytes` at `target`, which may be a running exe or not exist yet.
/// The exe it replaces stays beside it under an old name until [`cleanup`].
/// [`UpdateError::Busy`] when another process is swapping or cleaning it.
pub fn install(target: &Path, bytes: &[u8]) -> Result<(), UpdateError> {
    install_with(target, bytes, &move_file)
}

/// Removes the old exes beside `target`, a `.new.exe` an interrupted
/// install left, and a temporary file an interrupted
/// [`write_installed_version`] left ([`is_record_tmp_name`]). Never
/// `target` itself; files in use stay for next time, and nothing goes
/// while an install holds the lock or while `target` is missing (after a
/// failed rollback the old exe is the only copy). Returns how many went.
pub fn cleanup(target: &Path) -> usize {
    if !matches!(target.try_exists(), Ok(true)) {
        return 0;
    }
    let Ok(entries) = fs::read_dir(folder(target)) else {
        return 0;
    };
    let new = sibling(target, ".new.exe");
    let leftovers: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .filter(|name| {
            is_old_name(target, name)
                || is_record_tmp_name(name)
                || new.file_name().is_some_and(|n| same(n, name))
        })
        .map(|name| target.with_file_name(name))
        .collect();
    if leftovers.is_empty() {
        return 0;
    }
    // Under the lock, so an install's rollback never loses its old exe.
    let Ok(_lock) = lock(target) else {
        return 0;
    };
    leftovers
        .iter()
        .filter(|path| fs::remove_file(path).is_ok())
        .count()
}

/// Whether a file can be created and deleted in `dir`.
pub fn dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!("cari.probe-{}.tmp", std::process::id()));
    let _ = fs::remove_file(&probe);
    // Opened with DELETE access, so it can be deleted; it goes on drop.
    open_probe(&probe).is_ok_and(|file| {
        drop(file);
        !matches!(probe.try_exists(), Ok(true))
    })
}

/// Creates the probe file `path`, which goes with its last handle even
/// when the process dies before [`dir_writable`] deletes it.
fn open_probe(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .access_mode(GENERIC_WRITE.0 | DELETE.0)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE.0)
        .open(path)
}

/// Whether `name` is exactly the temporary name [`write_installed_version`]
/// uses: `cari.installed-version.<digits>.tmp`, in any case.
pub fn is_record_tmp_name(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    name.to_lowercase()
        .strip_prefix(&format!("{INSTALLED_VERSION_FILE}."))
        .and_then(|rest| rest.strip_suffix(".tmp"))
        .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether `name` is exactly a name [`install`] gives the exe it replaces at
/// `target`: `<stem>.old.exe` or `<stem>.old-<digits>.exe`, in any case.
pub fn is_old_name(target: &Path, name: &OsStr) -> bool {
    let (Some(stem), Some(name)) = (target.file_stem().and_then(OsStr::to_str), name.to_str())
    else {
        return false;
    };
    let name = name.to_lowercase();
    let Some(middle) = name
        .strip_prefix(&stem.to_lowercase())
        .and_then(|rest| rest.strip_prefix(".old"))
        .and_then(|rest| rest.strip_suffix(".exe"))
    else {
        return false;
    };
    middle.is_empty()
        || middle
            .strip_prefix('-')
            .is_some_and(|secs| !secs.is_empty() && secs.bytes().all(|b| b.is_ascii_digit()))
}

/// [`install`] with the rename passed in, so a test can make one fail.
fn install_with(
    target: &Path,
    bytes: &[u8],
    rename: &dyn Fn(&Path, &Path) -> io::Result<()>,
) -> Result<(), UpdateError> {
    let _lock = lock(target)?;
    let new = sibling(target, ".new.exe");
    let result = write_new(&new, bytes).and_then(|()| swap_in(target, &new, rename));
    if result.is_err() {
        let _ = fs::remove_file(&new);
    }
    result.map_err(|e| UpdateError::Io(e.to_string()))
}

fn write_new(new: &Path, bytes: &[u8]) -> io::Result<()> {
    match fs::remove_file(new) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut file = OpenOptions::new().write(true).create_new(true).open(new)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn swap_in(
    target: &Path,
    new: &Path,
    rename: &dyn Fn(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    if !target.try_exists()? {
        return rename(new, target);
    }
    let old = free_old_name(target);
    rename(target, &old)?;
    rename(new, target).map_err(|e| match rename(&old, target) {
        Ok(()) => e,
        Err(restore) => io::Error::other(format!(
            "{e}; the previous exe stays at {} ({restore})",
            old.display()
        )),
    })
}

/// `<stem>.old.exe`, removing the previous one; a timestamped name when that
/// one is still in use.
fn free_old_name(target: &Path) -> PathBuf {
    let old = sibling(target, ".old.exe");
    match fs::remove_file(&old) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            let secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            sibling(target, &format!(".old-{secs}.exe"))
        }
        _ => old,
    }
}

/// Holds `<stem>.update.lock` until dropped; the file goes with the handle.
/// [`UpdateError::Busy`] while another process holds it, or while the lock
/// file it held is still being deleted (ACCESS_DENIED).
fn lock(target: &Path) -> Result<File, UpdateError> {
    open_lock(&sibling(target, ".update.lock")).map_err(|e| {
        let code = e.code();
        if code == ERROR_SHARING_VIOLATION.to_hresult() || code == ERROR_ACCESS_DENIED.to_hresult()
        {
            UpdateError::Busy
        } else {
            UpdateError::Io(e.to_string())
        }
    })
}

fn open_lock(path: &Path) -> windows::core::Result<File> {
    let path = wide(path);
    // SAFETY: `path` is NUL-terminated and outlives the call.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(path.as_ptr()),
            GENERIC_WRITE.0 | DELETE.0,
            FILE_SHARE_NONE,
            None,
            OPEN_ALWAYS,
            FILE_FLAG_DELETE_ON_CLOSE,
            None,
        )
    }?;
    // SAFETY: a new handle that nothing else owns.
    Ok(File::from(unsafe {
        OwnedHandle::from_raw_handle(handle.0)
    }))
}

/// Renames, never over an existing file, and returns once it is on disk.
fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    let (from, to) = (wide(from), wide(to));
    // SAFETY: both are NUL-terminated and outlive the call.
    unsafe {
        MoveFileExW(
            PCWSTR(from.as_ptr()),
            PCWSTR(to.as_ptr()),
            MOVEFILE_WRITE_THROUGH,
        )
    }?;
    Ok(())
}

/// Renames over an existing file, and returns once it is on disk.
fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    let (from, to) = (wide(from), wide(to));
    // SAFETY: both are NUL-terminated and outlive the call.
    unsafe {
        MoveFileExW(
            PCWSTR(from.as_ptr()),
            PCWSTR(to.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }?;
    Ok(())
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

fn folder(target: &Path) -> &Path {
    match target.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    }
}

/// `<stem><suffix>` beside `target`.
fn sibling(target: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(target.file_stem().unwrap_or_default());
    name.push(suffix);
    target.with_file_name(name)
}

fn same(a: &OsStr, b: &OsStr) -> bool {
    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::Cell;
    use std::ffi::OsStr;
    use std::fs;
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};

    use super::*;

    pub(crate) struct TempDir(pub(crate) PathBuf);

    impl TempDir {
        pub(crate) fn new(name: &str) -> TempDir {
            let dir = std::env::temp_dir().join(format!("cari-swap-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }

        pub(crate) fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, bytes).unwrap();
            path
        }

        pub(crate) fn names(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn system32(name: &str) -> PathBuf {
        PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join("System32")
            .join(name)
    }

    /// A copy of PING.EXE that stays alive for about 30 s; killed on drop.
    /// (timeout.exe exits at once when stdin is redirected.)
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
            running.assert_alive();
            running
        }

        fn assert_alive(&mut self) {
            assert!(
                self.0.try_wait().unwrap().is_none(),
                "the stand-in exe exited"
            );
        }

        fn kill(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            self.kill();
        }
    }

    #[test]
    fn installed_version_record_round_trips() {
        let dir = TempDir::new("record");
        let v = |s| Version::parse(s).unwrap();
        let missing = read_installed_version(&dir.0).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        write_installed_version(&dir.0, v("1.2.0")).unwrap();
        assert_eq!(read_installed_version(&dir.0).unwrap(), v("1.2.0"));
        // Replaced in place, nothing left beside it.
        write_installed_version(&dir.0, v("1.10.3")).unwrap();
        assert_eq!(read_installed_version(&dir.0).unwrap(), v("1.10.3"));
        assert_eq!(dir.names(), [INSTALLED_VERSION_FILE]);
        for bad in [&b"garbage"[..], b"1.2", &[b'1'; 100]] {
            dir.file(INSTALLED_VERSION_FILE, bad);
            let e = read_installed_version(&dir.0).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{bad:?}");
        }
    }

    #[test]
    fn install_replaces_and_keeps_old() {
        let dir = TempDir::new("replace");
        let target = dir.file("t.exe", b"v1");
        install(&target, b"v2").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"v2");
        assert_eq!(fs::read(dir.0.join("t.old.exe")).unwrap(), b"v1");
        assert_eq!(dir.names(), ["t.exe", "t.old.exe"]);
    }

    #[test]
    fn install_creates_a_missing_target() {
        let dir = TempDir::new("missing");
        let target = dir.0.join("t.exe");
        install(&target, b"v1").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"v1");
        assert_eq!(dir.names(), ["t.exe"]);
    }

    #[test]
    fn install_replaces_a_stale_new_and_old() {
        let dir = TempDir::new("stale");
        let target = dir.file("t.exe", b"v2");
        dir.file("t.new.exe", b"junk");
        dir.file("t.old.exe", b"v1");
        install(&target, b"v3").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"v3");
        assert_eq!(fs::read(dir.0.join("t.old.exe")).unwrap(), b"v2");
        assert_eq!(dir.names(), ["t.exe", "t.old.exe"]);
    }

    #[test]
    fn install_over_a_running_exe() {
        let dir = TempDir::new("running");
        let target = dir.0.join("t.exe");
        let mut running = Running::start(&target);
        let old_bytes = fs::read(&target).unwrap();
        let new_bytes = fs::read(system32("where.exe")).unwrap();

        install(&target, &new_bytes).unwrap();

        running.assert_alive();
        assert_eq!(fs::read(&target).unwrap(), new_bytes);
        assert_eq!(fs::read(dir.0.join("t.old.exe")).unwrap(), old_bytes);
    }

    #[test]
    fn an_old_exe_in_use_gets_a_timestamped_name() {
        let dir = TempDir::new("twice");
        let target = dir.0.join("t.exe");
        let mut running = Running::start(&target);
        install(&target, b"v2").unwrap();
        install(&target, b"v3").unwrap();

        running.assert_alive();
        assert_eq!(fs::read(&target).unwrap(), b"v3");
        let names = dir.names();
        assert_eq!(names.len(), 3, "{names:?}");
        let stamped = names
            .iter()
            .find(|n| *n != "t.exe" && *n != "t.old.exe")
            .unwrap();
        assert!(stamped.starts_with("t.old-"), "{stamped}");
        assert!(is_old_name(&target, OsStr::new(stamped)), "{stamped}");
        assert_eq!(fs::read(dir.0.join(stamped)).unwrap(), b"v2");
    }

    #[test]
    fn cleanup_removes_leftovers_but_not_in_use_ones() {
        let dir = TempDir::new("cleanup-running");
        let target = dir.0.join("t.exe");
        let mut running = Running::start(&target);
        install(&target, &fs::read(system32("where.exe")).unwrap()).unwrap();

        assert_eq!(cleanup(&target), 0);
        running.assert_alive();
        assert!(dir.0.join("t.old.exe").exists());

        running.kill();
        assert_eq!(cleanup(&target), 1);
        assert_eq!(dir.names(), ["t.exe"]);
    }

    #[test]
    fn cleanup_removes_only_the_exact_leftover_names() {
        let dir = TempDir::new("cleanup-names");
        let target = dir.file("cari.exe", b"v");
        for name in ["cari.old.exe", "Cari.OLD-1766700000.exe", "cari.new.exe"] {
            dir.file(name, b"x");
        }
        let kept = [
            "cari.older.exe",
            "cari.old-.exe",
            "cari.old-1a.exe",
            "cari.old (1).exe",
            "cari.old.exe.bak",
            "other.old.exe",
        ];
        for name in kept {
            dir.file(name, b"x");
        }
        assert_eq!(cleanup(&target), 3);
        let mut expected: Vec<&str> = kept.to_vec();
        expected.push("cari.exe");
        expected.sort();
        assert_eq!(dir.names(), expected);
    }

    #[test]
    fn cleanup_removes_a_leftover_record_tmp_file_only() {
        let dir = TempDir::new("cleanup-record");
        let target = dir.file("cari.exe", b"v");
        dir.file(INSTALLED_VERSION_FILE, b"1.2.0");
        dir.file("cari.installed-version.4242.tmp", b"1.3.0");
        let kept = [
            "cari.installed-version.tmp",
            "cari.installed-version.42a.tmp",
            "cari.installed-version.42.tmp.bak",
            "other.installed-version.42.tmp",
        ];
        for name in kept {
            dir.file(name, b"x");
        }
        assert_eq!(cleanup(&target), 1);
        let mut expected: Vec<&str> = kept.to_vec();
        expected.extend(["cari.exe", INSTALLED_VERSION_FILE]);
        expected.sort();
        assert_eq!(dir.names(), expected);
        assert_eq!(
            read_installed_version(&dir.0).unwrap(),
            Version::parse("1.2.0").unwrap()
        );
    }

    #[test]
    fn cleanup_never_deletes_the_target_named_like_old() {
        let dir = TempDir::new("cleanup-target");
        let target = dir.file("x.old.exe", b"v");
        assert_eq!(cleanup(&target), 0);
        assert_eq!(dir.names(), ["x.old.exe"]);
    }

    /// Final review M2: after a failed rollback the old exe is the only
    /// copy, so nothing goes while the target is missing.
    #[test]
    fn cleanup_keeps_everything_when_the_target_is_missing() {
        let dir = TempDir::new("cleanup-missing");
        let target = dir.0.join("t.exe");
        dir.file("t.old.exe", b"v1");
        dir.file("t.old-1766700000.exe", b"v0");
        dir.file("t.new.exe", b"v2");
        assert_eq!(cleanup(&target), 0);
        assert_eq!(
            dir.names(),
            ["t.new.exe", "t.old-1766700000.exe", "t.old.exe"]
        );
    }

    #[test]
    fn second_rename_failure_restores_the_target() {
        let dir = TempDir::new("rollback");
        let target = dir.file("t.exe", b"v1");
        let calls = Cell::new(0);
        let result = install_with(&target, b"v2", &|from, to| {
            calls.set(calls.get() + 1);
            if calls.get() == 2 {
                return Err(io::Error::other("locked"));
            }
            fs::rename(from, to)
        });
        assert!(matches!(result, Err(UpdateError::Io(_))), "{result:?}");
        assert_eq!(fs::read(&target).unwrap(), b"v1");
        assert_eq!(dir.names(), ["t.exe"]);
    }

    #[test]
    fn first_rename_failure_leaves_no_new_exe() {
        let dir = TempDir::new("locked-target");
        let target = dir.file("t.exe", b"v1");
        let result = install_with(&target, b"v2", &|_, _| Err(io::Error::other("locked")));
        assert!(matches!(result, Err(UpdateError::Io(_))), "{result:?}");
        assert_eq!(fs::read(&target).unwrap(), b"v1");
        assert_eq!(dir.names(), ["t.exe"]);
    }

    #[test]
    fn locked_update_is_busy_not_an_error() {
        let dir = TempDir::new("busy");
        let target = dir.file("t.exe", b"v1");
        dir.file("t.new.exe", b"theirs");
        let held = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(dir.0.join("t.update.lock"))
            .unwrap();

        let result = install(&target, b"v2");
        assert!(matches!(result, Err(UpdateError::Busy)), "{result:?}");
        assert_eq!(cleanup(&target), 0);
        assert_eq!(fs::read(&target).unwrap(), b"v1");
        assert_eq!(fs::read(dir.0.join("t.new.exe")).unwrap(), b"theirs");
        drop(held);
    }

    /// Final review M2: a lock file another process is deleting
    /// (delete-pending answers ACCESS_DENIED) is a quiet retry too.
    #[test]
    fn a_delete_pending_lock_is_busy() {
        const SHARE_ALL: u32 = 7;
        let dir = TempDir::new("busy-pending");
        let target = dir.file("t.exe", b"v1");
        let lock_path = dir.0.join("t.update.lock");
        let keep = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(SHARE_ALL)
            .open(&lock_path)
            .unwrap();
        let doomed = fs::OpenOptions::new()
            .read(true)
            .access_mode(DELETE.0)
            .share_mode(SHARE_ALL)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE.0)
            .open(&lock_path)
            .unwrap();
        drop(doomed);
        // Still there, delete-pending while `keep` is open.
        let e = open_lock(&lock_path).unwrap_err();
        assert_eq!(e.code(), ERROR_ACCESS_DENIED.to_hresult(), "{e}");

        let result = install(&target, b"v2");
        assert!(matches!(result, Err(UpdateError::Busy)), "{result:?}");
        assert_eq!(fs::read(&target).unwrap(), b"v1");
        drop(keep);
    }

    /// Final review M2: the probe goes with its handle, so a process that
    /// dies between create and delete leaves nothing behind.
    #[test]
    fn the_probe_goes_when_the_process_ends() {
        const CHILD: &str = "CARI_SWAP_PROBE_CHILD";
        if let Some(dir) = std::env::var_os(CHILD) {
            let file = open_probe(&Path::new(&dir).join("cari.probe-child.tmp")).unwrap();
            // No destructor runs: the system closes the handle.
            std::mem::forget(file);
            std::process::exit(0);
        }
        let dir = TempDir::new("probe-child");
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "swap::tests::the_probe_goes_when_the_process_ends",
                "--test-threads=1",
            ])
            .env(CHILD, &dir.0)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(
            dir.names(),
            Vec::<String>::new(),
            "the probe was left behind"
        );
    }

    /// Denies the current user creating files in `0` until dropped.
    pub(crate) struct DenyWrite(PathBuf, String);

    impl DenyWrite {
        pub(crate) fn new(dir: &Path) -> DenyWrite {
            let user = format!(
                "{}\\{}",
                std::env::var("USERDOMAIN").unwrap(),
                std::env::var("USERNAME").unwrap()
            );
            let denied = DenyWrite(dir.to_path_buf(), user);
            icacls(dir, "/deny", &format!("{}:(WD,AD)", denied.1));
            denied
        }
    }

    impl Drop for DenyWrite {
        fn drop(&mut self) {
            icacls(&self.0, "/remove:d", &self.1);
        }
    }

    fn icacls(dir: &Path, verb: &str, what: &str) {
        let status = Command::new(system32("icacls.exe"))
            .arg(dir)
            .args([verb, what])
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "icacls {verb}");
    }

    #[test]
    fn read_only_dir_is_not_writable() {
        let dir = TempDir::new("readonly");
        assert!(dir_writable(&dir.0));
        assert_eq!(
            dir.names(),
            Vec::<String>::new(),
            "the probe was left behind"
        );
        let denied = DenyWrite::new(&dir.0);
        assert!(!dir_writable(&dir.0));
        drop(denied);
        assert!(dir_writable(&dir.0));
    }
}
