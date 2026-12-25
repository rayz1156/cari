//! Where Cari keeps its index files.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

/// Test-only override of the data folder. Tests set it so they never touch
/// the user's real index files; it is not a user setting.
pub const DATA_DIR_ENV: &str = "CARI_DATA_DIR";
/// A file of this name beside `cari.exe` makes the exe's folder the data
/// folder (portable mode).
pub const PORTABLE_MARKER: &str = "cari.portable";

/// The data folder, created if missing. In order:
/// 1. `CARI_DATA_DIR`, when set and not empty (test-only, see
///    [`DATA_DIR_ENV`]);
/// 2. the exe's own folder, when `cari.portable` exists beside it;
/// 3. `%LOCALAPPDATA%\Cari\`.
pub fn data_dir() -> io::Result<PathBuf> {
    let dir = data_dir_path()?;
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// The folder [`data_dir`] gives, without creating it: for code that only
/// looks (`cari buang` must not leave a folder behind).
pub fn data_dir_path() -> io::Result<PathBuf> {
    resolve_data_dir(
        std::env::var_os(DATA_DIR_ENV),
        std::env::current_exe().ok(),
        std::env::var_os("LOCALAPPDATA"),
    )
}

/// The data folder of the installed copy, which is never portable:
/// `CARI_DATA_DIR` when set (test-only, see [`DATA_DIR_ENV`]), else
/// `%LOCALAPPDATA%\Cari\`. Not created.
pub fn installed_data_dir() -> io::Result<PathBuf> {
    resolve_data_dir(
        std::env::var_os(DATA_DIR_ENV),
        None,
        std::env::var_os("LOCALAPPDATA"),
    )
}

/// [`data_dir`]'s choice, from its inputs, without touching the disk except
/// to look for the portable marker.
fn resolve_data_dir(
    override_dir: Option<OsString>,
    exe: Option<PathBuf>,
    local_app_data: Option<OsString>,
) -> io::Result<PathBuf> {
    if let Some(dir) = override_dir.filter(|d| !d.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    if let Some(folder) = exe.as_deref().and_then(Path::parent)
        && folder.join(PORTABLE_MARKER).is_file()
    {
        return Ok(folder.to_path_buf());
    }
    match local_app_data.filter(|d| !d.is_empty()) {
        Some(base) => Ok(PathBuf::from(base).join("Cari")),
        None => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "LOCALAPPDATA is not set",
        )),
    }
}

/// The index file of the volume with this serial: `index-0000ABCD.bin`
/// (8 uppercase hex digits) in the data folder, which is created.
pub fn index_path(serial: u32) -> io::Result<PathBuf> {
    Ok(index_path_in(&data_dir()?, serial))
}

/// The indexer's own folder inside the data folder: its log, and (when
/// elevated, protected) its index files.
pub const INDEXER_DIR: &str = "indexer";

/// The indexer's own folder for a data folder: `<data>\indexer`, unless
/// the data folder's volume keeps no access control lists (FAT or exFAT,
/// say a portable copy on a USB stick), where a protected folder cannot
/// exist; then `%LOCALAPPDATA%\Cari\indexer`. With the test override
/// ([`DATA_DIR_ENV`]) set, always inside the data folder, so tests never
/// touch the real one.
pub fn indexer_dir(data_dir: &Path) -> PathBuf {
    let keeps_acls = cari_win::userfile::has_persistent_acls(data_dir).unwrap_or(true);
    let overridden = std::env::var_os(DATA_DIR_ENV).is_some_and(|d| !d.is_empty());
    choose_indexer_dir(
        data_dir,
        keeps_acls || overridden,
        std::env::var_os("LOCALAPPDATA"),
    )
}

/// [`indexer_dir`]'s choice, from its inputs.
fn choose_indexer_dir(
    data_dir: &Path,
    keeps_acls: bool,
    local_app_data: Option<OsString>,
) -> PathBuf {
    match local_app_data.filter(|d| !d.is_empty()) {
        Some(base) if !keeps_acls => PathBuf::from(base).join("Cari").join(INDEXER_DIR),
        _ => data_dir.join(INDEXER_DIR),
    }
}

/// Log of an indexer that is not elevated, in the data folder; an indexer
/// that fails at start (elevated or not) also writes why here, for the
/// window to show. Anyone running as the user can write it, so nothing
/// elevated ever reads it.
pub const USER_LOG_FILE: &str = "cari-indexer-user.log";

/// What marks an indexer's reason for failing at start in
/// [`USER_LOG_FILE`].
const FATAL_MARK: &str = "FATAL";

/// The line an indexer (process `pid`) that fails at start writes to
/// [`USER_LOG_FILE`].
pub fn fatal_line(pid: u32, reason: &str) -> String {
    format!("{FATAL_MARK} pid {pid}: {reason}")
}

/// The reason the indexer `pid` logged with [`fatal_line`], the last one
/// when several, in the text of [`USER_LOG_FILE`].
pub fn find_fatal(log: &str, pid: u32) -> Option<String> {
    let mark = format!("{FATAL_MARK} pid {pid}: ");
    log.lines().rev().find_map(|l| {
        l.find(&mark)
            .map(|at| l[at + mark.len()..].trim().to_string())
    })
}

/// [`index_path`] inside a given folder.
pub fn index_path_in(dir: &Path, serial: u32) -> PathBuf {
    dir.join(format!("index-{serial:08X}.bin"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A unique temp directory, removed on drop.
    struct Temp(PathBuf);

    impl Temp {
        fn new(tag: &str) -> Temp {
            let p = std::env::temp_dir().join(format!("cari-paths-{tag}-{}", std::process::id()));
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

    #[test]
    fn the_installed_copy_is_never_portable() {
        let t = Temp::new("installed");
        std::fs::write(t.0.join(PORTABLE_MARKER), b"").unwrap();
        let local = Some(OsString::from(r"C:\L"));
        // An exe beside the marker is portable...
        let portable = resolve_data_dir(None, Some(t.0.join("cari.exe")), local.clone());
        assert_eq!(portable.unwrap(), t.0);
        // ...but installed_data_dir passes no exe.
        let installed = resolve_data_dir(None, None, local).unwrap();
        assert_eq!(installed, Path::new(r"C:\L\Cari"));
    }

    #[test]
    fn index_file_name_is_eight_uppercase_hex_digits() {
        let p = index_path_in(Path::new(r"D:\data"), 0xAB_CDEF);
        assert_eq!(p, Path::new(r"D:\data\index-00ABCDEF.bin"));
    }

    #[test]
    fn override_wins_over_everything() {
        let t = Temp::new("override");
        std::fs::write(t.0.join(PORTABLE_MARKER), b"").unwrap();
        let got = resolve_data_dir(
            Some(r"E:\test-data".into()),
            Some(t.0.join("cari.exe")),
            Some(r"C:\Users\X\AppData\Local".into()),
        )
        .unwrap();
        assert_eq!(got, Path::new(r"E:\test-data"));
    }

    #[test]
    fn portable_marker_selects_the_exe_folder() {
        let t = Temp::new("portable");
        std::fs::write(t.0.join(PORTABLE_MARKER), b"").unwrap();
        let got = resolve_data_dir(
            Some("".into()),
            Some(t.0.join("cari.exe")),
            Some(r"C:\Users\X\AppData\Local".into()),
        )
        .unwrap();
        assert_eq!(got, t.0);
    }

    #[test]
    fn local_app_data_is_the_default() {
        let t = Temp::new("default");
        let got = resolve_data_dir(
            None,
            Some(t.0.join("cari.exe")),
            Some(r"C:\Users\X\AppData\Local".into()),
        )
        .unwrap();
        assert_eq!(got, Path::new(r"C:\Users\X\AppData\Local\Cari"));
    }

    #[test]
    fn the_indexer_folder_leaves_a_volume_without_acls() {
        let local = Some(OsString::from(r"C:\Users\X\AppData\Local"));
        assert_eq!(
            choose_indexer_dir(Path::new(r"E:\Cari"), true, local.clone()),
            Path::new(r"E:\Cari\indexer")
        );
        assert_eq!(
            choose_indexer_dir(Path::new(r"E:\Cari"), false, local),
            Path::new(r"C:\Users\X\AppData\Local\Cari\indexer")
        );
        assert_eq!(
            choose_indexer_dir(Path::new(r"E:\Cari"), false, None),
            Path::new(r"E:\Cari\indexer"),
            "nowhere else to go"
        );
    }

    #[test]
    fn the_fatal_reason_of_one_indexer_is_found() {
        let log = format!(
            "{}\r\nsomething else\r\n{}\r\n{}\r\n",
            fatal_line(7, "old"),
            fatal_line(8, "other process"),
            fatal_line(7, "cannot create the pipe"),
        );
        assert_eq!(
            find_fatal(&log, 7).as_deref(),
            Some("cannot create the pipe")
        );
        assert_eq!(find_fatal(&log, 8).as_deref(), Some("other process"));
        assert_eq!(find_fatal(&log, 9), None);
    }

    #[test]
    fn no_local_app_data_is_an_error() {
        assert!(resolve_data_dir(None, None, None).is_err());
        assert!(resolve_data_dir(None, None, Some("".into())).is_err());
    }
}
