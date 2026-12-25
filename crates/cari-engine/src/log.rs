//! The local log, `cari.log` in the data folder. It never leaves the
//! machine.
//!
//! When a line would take the file past [`MAX_BYTES`], `cari.log.1` becomes
//! `cari.log.2` (replacing it), `cari.log` becomes `cari.log.1`, and a new
//! `cari.log` is started, so at most three files of about 1 MB are kept.
//!
//! Logging never fails the caller: a log that cannot be written is
//! skipped. Before [`init_log`], [`log`] does nothing.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

/// File name of the log, in the data folder.
pub const LOG_FILE: &str = "cari.log";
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
    dir: PathBuf,
    /// Written on every line: which part of Cari, and its process id.
    tag: String,
    max_bytes: u64,
    file: Option<File>,
}

impl Logger {
    /// A logger for `cari.log` in `dir`, for the role `role` ("indexer",
    /// "ui", ...). The file is opened on the first line.
    pub fn new(dir: &Path, role: &str) -> Logger {
        Logger {
            dir: dir.to_path_buf(),
            tag: format!("{role} {}", std::process::id()),
            max_bytes: MAX_BYTES,
            file: None,
        }
    }

    fn path(&self, n: u32) -> PathBuf {
        match n {
            0 => self.dir.join(LOG_FILE),
            n => self.dir.join(format!("{LOG_FILE}.{n}")),
        }
    }

    /// Appends one line. Line breaks inside `msg` are written as spaces,
    /// so one call is one line.
    pub fn write(&mut self, level: Level, msg: &str) -> io::Result<()> {
        let msg = msg.replace(['\r', '\n'], " ");
        let line = format!(
            "{} [{}] {} {msg}\r\n",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
            self.tag,
            level.label()
        );
        // The size is read from the file each time: another process (the UI
        // and the indexer share the folder) may have written or rotated it.
        let len = match self.file()?.metadata() {
            Ok(m) => m.len(),
            Err(_) => 0,
        };
        if len > 0 && len + line.len() as u64 > self.max_bytes {
            self.rotate();
        }
        self.file()?.write_all(line.as_bytes())
    }

    fn file(&mut self) -> io::Result<&mut File> {
        if self.file.is_none() {
            std::fs::create_dir_all(&self.dir)?;
            let f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.path(0))?;
            self.file = Some(f);
        }
        // Set just above.
        self.file
            .as_mut()
            .ok_or_else(|| io::Error::other("log file not open"))
    }

    /// Shifts the files by one. A failed rename (another process holds the
    /// file without sharing) leaves things as they are: the file then grows
    /// a little past the limit until the next try.
    fn rotate(&mut self) {
        self.file = None;
        let _ = std::fs::rename(self.path(1), self.path(2));
        let _ = std::fs::rename(self.path(0), self.path(1));
    }
}

static LOGGER: Mutex<Option<Logger>> = Mutex::new(None);

/// Starts logging to `cari.log` in `dir` for role `role`; replaces an
/// earlier start.
pub fn init_log(dir: &Path, role: &str) {
    *LOGGER.lock().unwrap_or_else(PoisonError::into_inner) = Some(Logger::new(dir, role));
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
        let mut l = Logger::new(&dir.0, "test");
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
        let mut l = Logger::new(&dir.0, "indexer");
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
        let mut l = Logger::new(&file, "test");
        assert!(l.write(Level::Info, "lost").is_err());
    }
}
