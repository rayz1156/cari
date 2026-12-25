//! The local logs. They never leave the machine.
//!
//! Each role writes its own file, so no two processes share one: the
//! indexer writes [`LOG_FILE`] in its own folder (`<data>\indexer`), the UI
//! writes [`UI_LOG_FILE`] in the data folder, and the CLI does not log.
//!
//! When a line would take the file past [`MAX_BYTES`], `<file>.1` becomes
//! `<file>.2` (replacing it), the file becomes `<file>.1`, and a new file
//! is started, so at most three files of about 1 MB are kept. Rotation
//! runs under the logger's lock. Before each line the open file is checked
//! against the path: if the path now names another file (or none), the
//! log is opened again.
//!
//! Logging never fails the caller: a log that cannot be written is
//! skipped. Before [`init_log`], [`log`] does nothing.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

/// File name of the indexer's log, in its own folder.
pub const LOG_FILE: &str = "cari.log";
/// File name of the UI's log, in the data folder.
pub const UI_LOG_FILE: &str = "cari-ui.log";
/// Size at which the log is rotated.
pub const MAX_BYTES: u64 = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

impl Level {
    fn label(self) -> &'static str {
        match self {
            Level::Info => "INFO",
            Level::Warn => "WARN",
            Level::Error => "ERROR",
        }
    }
}

/// Writes lines to one log file, rotating it.
pub struct Logger {
    file_path: PathBuf,
    /// Written on every line: which part of Cari, and its process id.
    tag: String,
    max_bytes: u64,
    file: Option<File>,
}

impl Logger {
    /// A logger writing to `file_path`, for the role `role` ("indexer",
    /// "ui", ...). The file is opened on the first line.
    pub fn new(file_path: &Path, role: &str) -> Logger {
        Logger {
            file_path: file_path.to_path_buf(),
            tag: format!("{role} {}", std::process::id()),
            max_bytes: MAX_BYTES,
            file: None,
        }
    }

    fn path(&self, n: u32) -> PathBuf {
        match n {
            0 => self.file_path.clone(),
            n => {
                let mut name = self.file_path.clone().into_os_string();
                name.push(format!(".{n}"));
                PathBuf::from(name)
            }
        }
    }

    /// Appends one line. Line breaks inside `msg` are written as spaces,
    /// so one call is one line.
    pub fn write(&mut self, level: Level, msg: &str) -> io::Result<()> {
        let msg = msg.replace(['\r', '\n'], " ");
        let line = format!("{} [{}] {} {msg}\r\n", timestamp(), self.tag, level.label());
        if !self.still_at_path() {
            self.file = None;
        }
        let len = match self.file()?.metadata() {
            Ok(m) => m.len(),
            Err(_) => 0,
        };
        if len > 0 && len + line.len() as u64 > self.max_bytes {
            self.rotate();
        }
        self.file()?.write_all(line.as_bytes())
    }

    /// Whether the open file (if any) is still the one at the path.
    #[cfg(windows)]
    fn still_at_path(&self) -> bool {
        use cari_win::secure_dir::{file_identity, path_identity};
        let Some(open) = &self.file else {
            return true;
        };
        match (file_identity(open), path_identity(&self.file_path)) {
            (Ok(a), Ok(b)) => (a.volume, a.index) == (b.volume, b.index),
            _ => false,
        }
    }

    #[cfg(not(windows))]
    fn still_at_path(&self) -> bool {
        true
    }

    fn file(&mut self) -> io::Result<&mut File> {
        if self.file.is_none() {
            if let Some(dir) = self.file_path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let mut options = OpenOptions::new();
            options.create(true).append(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                options.custom_flags(cari_win::secure_dir::FILE_FLAG_OPEN_REPARSE_POINT);
            }
            let f = options.open(self.path(0))?;
            // A second name means someone linked the log elsewhere: do not
            // write through it.
            #[cfg(windows)]
            if cari_win::secure_dir::file_identity(&f)?.links != 1 {
                return Err(io::Error::other("log file has more than one name"));
            }
            self.file = Some(f);
        }
        // Set just above.
        self.file
            .as_mut()
            .ok_or_else(|| io::Error::other("log file not open"))
    }

    /// Shifts the files by one. A failed rename (another program holds the
    /// file without sharing) leaves things as they are: the file then grows
    /// a little past the limit until the next try.
    fn rotate(&mut self) {
        self.file = None;
        let _ = std::fs::rename(self.path(1), self.path(2));
        let _ = std::fs::rename(self.path(0), self.path(1));
    }
}

static LOGGER: Mutex<Option<Logger>> = Mutex::new(None);

/// The local time as the log writes it.
pub fn timestamp() -> String {
    chrono::Local::now()
        .format("%Y-%m-%d %H:%M:%S%.3f")
        .to_string()
}

/// Starts logging to `file_path` for role `role`; replaces an earlier
/// start.
pub fn init_log(file_path: &Path, role: &str) {
    *LOGGER.lock().unwrap_or_else(PoisonError::into_inner) = Some(Logger::new(file_path, role));
}

/// Writes one line to the log started by [`init_log`].
pub fn log(level: Level, msg: &str) {
    if let Some(l) = LOGGER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_mut()
    {
        let _ = l.write(level, msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);

    impl Temp {
        fn new(tag: &str) -> Temp {
            let p = std::env::temp_dir().join(format!("cari-log-{tag}-{}", std::process::id()));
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

    fn size(p: &Path) -> u64 {
        std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
    }

    #[test]
    fn log_rotates_at_1mb() {
        let dir = Temp::new("rotate");
        let mut l = Logger::new(&dir.0.join("cari.log"), "test");
        let filler = "x".repeat(1000);
        let log0 = dir.0.join("cari.log");
        let log1 = dir.0.join("cari.log.1");
        let log2 = dir.0.join("cari.log.2");

        // Just under 1 MB: one file.
        let mut lines = 0u32;
        while size(&log0) + 2_000 < MAX_BYTES {
            l.write(Level::Info, &format!("first {lines} {filler}"))
                .unwrap();
            lines += 1;
        }
        assert!(!log1.exists());
        // Past 1 MB: rotated once.
        for i in 0..10 {
            l.write(Level::Warn, &format!("second {i} {filler}"))
                .unwrap();
        }
        assert!(log1.exists() && !log2.exists());
        let first = std::fs::read_to_string(&log1).unwrap();
        assert!(first.contains("INFO first 0 "), "the oldest lines moved");
        assert!(
            std::fs::read_to_string(&log0)
                .unwrap()
                .contains("WARN second 9 ")
        );
        assert!(size(&log1) <= MAX_BYTES);

        // Two more megabytes: three files, never a fourth, none over 1 MB.
        for i in 0..2_200 {
            l.write(Level::Error, &format!("third {i} {filler}"))
                .unwrap();
        }
        assert!(log2.exists());
        assert!(!dir.0.join("cari.log.3").exists());
        for p in [&log0, &log1, &log2] {
            assert!(size(p) <= MAX_BYTES, "{} is {} bytes", p.display(), size(p));
        }
        assert!(
            std::fs::read_to_string(&log0)
                .unwrap()
                .contains("third 2199 ")
        );
        assert!(
            !std::fs::read_to_string(&log2)
                .unwrap()
                .contains("INFO first 0 ")
        );
    }

    #[test]
    fn one_call_is_one_line() {
        let dir = Temp::new("line");
        let mut l = Logger::new(&dir.0.join("cari.log"), "indexer");
        l.write(Level::Warn, "a\r\nb\nc").unwrap();
        let text = std::fs::read_to_string(dir.0.join("cari.log")).unwrap();
        assert_eq!(text.lines().count(), 1);
        let line = text.lines().next().unwrap();
        assert!(
            line.contains(&format!("[indexer {}] WARN a  b c", std::process::id())),
            "{line}"
        );
    }

    #[test]
    fn unwritable_dir_is_an_error_not_a_panic() {
        let dir = Temp::new("bad");
        let file = dir.0.join("not-a-folder");
        std::fs::write(&file, b"x").unwrap();
        let mut l = Logger::new(&file.join("cari.log"), "test");
        assert!(l.write(Level::Info, "lost").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn a_replaced_log_is_opened_again() {
        let dir = Temp::new("reopen");
        let path = dir.0.join("cari.log");
        let mut l = Logger::new(&path, "test");
        l.write(Level::Info, "before").unwrap();
        // Another writer moved the file away and started a new one.
        std::fs::rename(&path, dir.0.join("old.log")).unwrap();
        std::fs::write(&path, b"").unwrap();
        l.write(Level::Info, "after").unwrap();
        let now = std::fs::read_to_string(&path).unwrap();
        assert!(
            now.contains("INFO after") && !now.contains("before"),
            "{now}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_hard_linked_log_is_not_written() {
        let dir = Temp::new("hardlink");
        let victim = dir.0.join("victim.txt");
        std::fs::write(&victim, b"keep").unwrap();
        let path = dir.0.join("cari.log");
        std::fs::hard_link(&victim, &path).unwrap();
        let mut l = Logger::new(&path, "test");
        assert!(l.write(Level::Info, "x").is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
    }
}
