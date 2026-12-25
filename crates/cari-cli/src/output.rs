//! What the commands print: result lines (plain or NDJSON), the search
//! summary, status lines and load problems. Text comes from
//! [`cari_core::i18n`].
//!
//! Results go to stdout through [`Out`], which treats a closed pipe (the
//! reader exited, as `head` does) as the end of output, not an error.
//! Everything else goes to stderr through [`err_line`], which ignores write
//! failures: there is nowhere left to report them.

use std::io::{self, BufWriter, Write};
use std::time::Duration;

use cari_core::VolumeIndex;
use cari_core::i18n::{Lang, Msg, t};
use cari_core::model::{FsKind, flags};
use cari_engine::load::{LoadError, LoadedVolume, Mode};
use chrono::{DateTime, Datelike, SecondsFormat};

/// FILETIME ticks (100 ns) per second.
const TICKS_PER_SEC: i64 = 10_000_000;
/// Seconds from 1601-01-01 (FILETIME epoch) to 1970-01-01 (Unix epoch).
const FILETIME_TO_UNIX_SECS: i64 = 11_644_473_600;

/// Buffered stdout that stops quietly once the reader has gone.
pub struct Out<W: Write> {
    w: BufWriter<W>,
    closed: bool,
}

impl<W: Write> Out<W> {
    pub fn new(w: W) -> Out<W> {
        Out {
            w: BufWriter::new(w),
            closed: false,
        }
    }

    /// Writes `line` and a newline. A closed pipe ends output: this and
    /// later calls do nothing and succeed. Other errors are returned.
    pub fn line(&mut self, line: &str) -> io::Result<()> {
        if self.closed {
            return Ok(());
        }
        let r = self
            .w
            .write_all(line.as_bytes())
            .and_then(|()| self.w.write_all(b"\n"));
        self.absorb_broken_pipe(r)
    }

    pub fn flush(&mut self) -> io::Result<()> {
        if self.closed {
            return Ok(());
        }
        let r = self.w.flush();
        self.absorb_broken_pipe(r)
    }

    fn absorb_broken_pipe(&mut self, r: io::Result<()>) -> io::Result<()> {
        match r {
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                self.closed = true;
                Ok(())
            }
            r => r,
        }
    }
}

/// One line on stderr. A failure to write it is ignored.
pub fn err_line(line: &str) {
    let _ = writeln!(io::stderr().lock(), "{line}");
}

/// `t(lang, m)` with each `(placeholder, value)` substituted; placeholders
/// are named without braces. One pass over the template: text inside a
/// value is never substituted, and unknown placeholders stay as written.
pub fn msg(lang: Lang, m: Msg, args: &[(&str, &str)]) -> String {
    let mut rest = t(lang, m);
    let mut out = String::with_capacity(rest.len());
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let value = after.find('}').and_then(|close| {
            let name = &after[..close];
            let (_, v) = args.iter().find(|(k, _)| *k == name)?;
            Some((*v, close))
        });
        match value {
            Some((v, close)) => {
                out.push_str(v);
                rest = &after[close + 1..];
            }
            None => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// A FILETIME as RFC 3339 UTC to the second, e.g. `2026-12-24T08:30:00Z`.
/// `None` for zero or less (the time is unknown) and past the year 9999,
/// which RFC 3339 cannot write.
pub fn rfc3339(filetime: i64) -> Option<String> {
    if filetime <= 0 {
        return None;
    }
    let secs = filetime.div_euclid(TICKS_PER_SEC) - FILETIME_TO_UNIX_SECS;
    let nanos = filetime.rem_euclid(TICKS_PER_SEC) * 100;
    let nanos = u32::try_from(nanos).ok()?;
    DateTime::from_timestamp(secs, nanos)
        .filter(|d| d.year() <= 9999)
        .map(|d| d.to_rfc3339_opts(SecondsFormat::Secs, true))
}

/// One NDJSON result line: `path`, `name`, `size`, `modified`, `created`
/// (RFC 3339 UTC, or null), `is_dir` and `stale` (the volume's flag).
pub fn json_hit(ix: &VolumeIndex, idx: u32, stale: bool) -> String {
    let e = ix.entry(idx);
    serde_json::json!({
        "path": ix.full_path(idx),
        "name": ix.name(idx),
        "size": e.size,
        "modified": rfc3339(e.mtime),
        "created": rfc3339(e.ctime),
        "is_dir": e.flags & flags::DIR != 0,
        "stale": stale,
    })
    .to_string()
}

/// The search summary: shown and total counts, search time, and a note when
/// some volume's index may be out of date.
pub fn summary(lang: Lang, shown: usize, total: usize, took: Duration, stale: bool) -> String {
    let mut s = msg(
        lang,
        Msg::Summary,
        &[
            ("n", &shown.to_string()),
            ("total", &total.to_string()),
            ("ms", &took.as_millis().to_string()),
        ],
    );
    if stale {
        s.push_str(t(lang, Msg::SummaryStale));
    }
    s
}

/// The "did you mean" lines: a heading, then one indented name per line.
/// Empty when there are no names.
pub fn suggestions(lang: Lang, names: &[String]) -> Vec<String> {
    if names.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![t(lang, Msg::DidYouMean).to_string()];
    lines.extend(names.iter().map(|n| format!("  {n}")));
    lines
}

/// How long ago, roughly: seconds below a minute, minutes below an hour,
/// hours below a day, else days.
pub fn age(lang: Lang, d: Duration) -> String {
    let secs = d.as_secs();
    let (m, n) = match secs {
        0..60 => (Msg::AgeSeconds, secs),
        60..3600 => (Msg::AgeMinutes, secs / 60),
        3600..86_400 => (Msg::AgeHours, secs / 3600),
        _ => (Msg::AgeDays, secs / 86_400),
    };
    msg(lang, m, &[("n", &n.to_string())])
}

/// A status line: `root  fs  entries  mode  stale  index-age`, separated by
/// two spaces. `index_age` is `None` when there is no index file.
pub fn status_line(lang: Lang, v: &LoadedVolume, index_age: Option<Duration>) -> String {
    let info = v.index.info();
    let fs = match &info.fs {
        FsKind::Ntfs => "NTFS",
        FsKind::Other(name) => name.as_str(),
    };
    let entries = msg(
        lang,
        Msg::Entries,
        &[("n", &v.index.live_len().to_string())],
    );
    let mode = t(
        lang,
        if v.mode == Mode::Fast {
            Msg::ModeFast
        } else {
            Msg::ModeSlow
        },
    );
    let stale = t(lang, if v.stale { Msg::Stale } else { Msg::Current });
    let age = match index_age {
        Some(d) => msg(lang, Msg::IndexAge, &[("age", &age(lang, d))]),
        None => t(lang, Msg::NoIndexFile).to_string(),
    };
    [info.root.as_str(), fs, &entries, mode, stale, &age].join("  ")
}

/// Stderr lines for what went wrong while loading: each volume's warnings
/// and save error, then the volumes that could not be loaded.
pub fn load_problems(
    lang: Lang,
    volumes: &[LoadedVolume],
    errors: &[(String, LoadError)],
) -> Vec<String> {
    let mut lines = Vec::new();
    for v in volumes {
        let root = v.index.info().root.as_str();
        for w in &v.warnings {
            lines.push(msg(lang, Msg::Warning, &[("root", root), ("detail", w)]));
        }
        if let Some(e) = &v.save_error {
            lines.push(msg(
                lang,
                Msg::ErrSave,
                &[("root", root), ("detail", &e.to_string())],
            ));
        }
    }
    for (root, e) in errors {
        lines.push(msg(
            lang,
            Msg::ErrLoad,
            &[("root", root), ("detail", &e.to_string())],
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A writer that fails every write with `kind`.
    struct Failing(io::ErrorKind);

    impl Write for Failing {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(self.0.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(self.0.into())
        }
    }

    #[test]
    fn broken_pipe_ends_output_quietly() {
        let mut out = Out::new(Failing(io::ErrorKind::BrokenPipe));
        // Larger than the buffer, so the write reaches the pipe.
        let long = "x".repeat(64 * 1024);
        assert!(out.line(&long).is_ok());
        assert!(out.line("more").is_ok());
        assert!(out.flush().is_ok());
    }

    #[test]
    fn other_write_errors_are_returned() {
        let mut out = Out::new(Failing(io::ErrorKind::PermissionDenied));
        let long = "x".repeat(64 * 1024);
        assert!(out.line(&long).is_err());
    }

    #[test]
    fn filetime_to_rfc3339() {
        // 2026-12-24T08:30:00Z
        let unix = 1_798_101_000_i64;
        let ft = (unix + FILETIME_TO_UNIX_SECS) * TICKS_PER_SEC + 1234;
        assert_eq!(rfc3339(ft).as_deref(), Some("2026-12-24T08:30:00Z"));
        // Zero or negative: the time is unknown.
        assert_eq!(rfc3339(0), None);
        assert_eq!(rfc3339(-5), None);
        assert_eq!(rfc3339(1).as_deref(), Some("1601-01-01T00:00:00Z"));
        assert_eq!(rfc3339(i64::MAX), None);
    }

    #[test]
    fn placeholders_in_values_are_not_substituted_again() {
        let s = msg(
            Lang::En,
            Msg::Warning,
            &[("root", r"C:\{detail}\"), ("detail", "{root} gone")],
        );
        assert_eq!(s, r"C:\{detail}\: warning: {root} gone");
        // Unknown placeholders and stray braces stay as they are.
        let s = msg(Lang::En, Msg::ErrOutput, &[("root", "x")]);
        assert_eq!(s, "Could not write the results: {detail}");
    }

    #[test]
    fn summary_in_both_languages() {
        let d = Duration::from_millis(12);
        assert_eq!(summary(Lang::En, 3, 7, d, false), "3 of 7 results (12 ms)");
        assert_eq!(
            summary(Lang::Ms, 3, 7, d, true),
            "3 daripada 7 hasil (12 ms) · mod perlahan, hasil mungkin lapuk"
        );
    }

    #[test]
    fn suggestion_lines() {
        assert!(suggestions(Lang::En, &[]).is_empty());
        assert_eq!(
            suggestions(Lang::Ms, &["laporan.pdf".into()]),
            ["Mungkin maksud anda:", "  laporan.pdf"]
        );
    }

    #[test]
    fn ages() {
        let s = Duration::from_secs;
        assert_eq!(age(Lang::En, s(59)), "59 s");
        assert_eq!(age(Lang::En, s(60)), "1 min");
        assert_eq!(age(Lang::Ms, s(7200)), "2 jam");
        assert_eq!(age(Lang::Ms, s(3 * 86_400 + 5)), "3 hari");
    }
}
