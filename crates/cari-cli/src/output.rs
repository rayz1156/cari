//! What the commands print: result lines (plain or NDJSON), the search
//! summary, status lines and load problems. Text comes from
//! [`cari_core::i18n`]. The same functions serve both ways of answering (the
//! running indexer, or volumes loaded here), so the output is the same.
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
use cari_engine::load::{LoadError, LoadWarning, LoadedVolume, Mode};
use cari_ipc::proto::{HitRow, VolumeStatus};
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

    /// Whether the reader has gone: nothing more will be written.
    pub fn is_closed(&self) -> bool {
        self.closed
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

/// A warning that belongs to no volume, on stderr.
pub fn warning_line(lang: Lang, w: &LoadWarning) {
    err_line(&msg(
        lang,
        Msg::WarningLine,
        &[("detail", &w.message(lang))],
    ));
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

/// [`msg`] in English and Malay, as `"EN / MS"`: for text an elevated role
/// writes, where the user's language is not known.
pub fn both(m: Msg, args: &[(&str, &str)]) -> String {
    format!("{} / {}", msg(Lang::En, m, args), msg(Lang::Ms, m, args))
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
    json_hit_at(ix, idx, &ix.full_path(idx), stale)
}

/// [`json_hit`] when the entry's full path is already known.
pub fn json_hit_at(ix: &VolumeIndex, idx: u32, path: &str, stale: bool) -> String {
    let e = ix.entry(idx);
    json_line(
        path,
        ix.name(idx),
        e.size,
        e.mtime,
        e.ctime,
        e.flags & flags::DIR != 0,
        stale,
    )
}

/// [`json_hit`] for a row sent by the indexer.
pub fn json_row(row: &HitRow) -> String {
    let name = row.path.get(row.name_start as usize..).unwrap_or_default();
    json_line(
        &row.path, name, row.size, row.mtime, row.ctime, row.is_dir, row.stale,
    )
}

fn json_line(
    path: &str,
    name: &str,
    size: u64,
    mtime: i64,
    ctime: i64,
    is_dir: bool,
    stale: bool,
) -> String {
    serde_json::json!({
        "path": path,
        "name": name,
        "size": size,
        "modified": rfc3339(mtime),
        "created": rfc3339(ctime),
        "is_dir": is_dir,
        "stale": stale,
    })
    .to_string()
}

/// The search summary: shown and total counts, search time, and, when
/// `stale`, a note naming the volumes whose index may be out of date
/// (`stale_roots`), or a generic note when which ones is not known.
pub fn summary(
    lang: Lang,
    shown: usize,
    total: usize,
    took: Duration,
    stale: bool,
    stale_roots: &[String],
) -> String {
    let mut s = msg(
        lang,
        Msg::Summary,
        &[
            ("n", &shown.to_string()),
            ("total", &total.to_string()),
            ("ms", &took.as_millis().to_string()),
        ],
    );
    if !stale_roots.is_empty() {
        s.push_str(&msg(
            lang,
            Msg::SummaryStale,
            &[("roots", &stale_roots.join(", "))],
        ));
    } else if stale {
        s.push_str(t(lang, Msg::SummaryStaleGeneric));
    }
    s
}

/// What [`Printed::offer`] says to do with a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offer {
    /// Print it.
    Print,
    /// Already printed: skip it.
    Skip,
    /// The limit is reached: print nothing more.
    Full,
}

/// The rows a search has printed so far, by full path, so that a second
/// snapshot of the results (the search started again after the indexer
/// swapped its volumes, or the volumes loaded here after the indexer went
/// away) prints only the rows not printed yet. Rows can move between
/// snapshots, so they are matched by path, never by position.
///
/// A path is remembered as a 128-bit keyed hash, not as text, so that
/// printing millions of rows costs tens of megabytes, not hundreds; two
/// paths sharing a hash is too unlikely to matter.
pub struct Printed {
    keys: (std::hash::RandomState, std::hash::RandomState),
    paths: std::collections::HashSet<u128>,
    track: bool,
    count: usize,
    limit: usize,
}

impl Printed {
    /// `limit` 0 means no limit. With `track` false nothing is remembered
    /// (the last snapshot, which no other follows).
    pub fn new(limit: usize, track: bool) -> Printed {
        Printed {
            keys: Default::default(),
            paths: std::collections::HashSet::new(),
            track,
            count: 0,
            limit,
        }
    }

    /// Stops remembering new rows; rows already remembered are still
    /// skipped.
    pub fn stop_tracking(&mut self) {
        self.track = false;
    }

    /// Decides about the row at `path`, and counts it when it is to be
    /// printed.
    pub fn offer(&mut self, path: &str) -> Offer {
        if self.is_full() {
            return Offer::Full;
        }
        let key = self.key(path);
        if self.paths.contains(&key) {
            return Offer::Skip;
        }
        if self.track {
            self.paths.insert(key);
        }
        self.count += 1;
        Offer::Print
    }

    fn key(&self, path: &str) -> u128 {
        use std::hash::BuildHasher;
        (u128::from(self.keys.0.hash_one(path)) << 64) | u128::from(self.keys.1.hash_one(path))
    }

    /// Rows printed.
    pub fn count(&self) -> usize {
        self.count
    }

    /// Whether the limit is reached.
    pub fn is_full(&self) -> bool {
        self.limit != 0 && self.count >= self.limit
    }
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

/// The first line of `status`: whether an indexer answered, and in which
/// mode (`Some(elevated)`), or `None` when none did.
pub fn indexer_line(lang: Lang, running: Option<bool>) -> String {
    match running {
        Some(elevated) => msg(
            lang,
            Msg::IndexerRunning,
            &[("mode", t(lang, mode_msg(elevated)))],
        ),
        None => t(lang, Msg::IndexerNotRunning).to_string(),
    }
}

fn mode_msg(fast: bool) -> Msg {
    if fast { Msg::ModeFast } else { Msg::ModeSlow }
}

/// A volume loaded here, as the indexer describes its volumes.
/// `index_age` is `None` when there is no index file.
pub fn volume_status(v: &LoadedVolume, index_age: Option<Duration>) -> VolumeStatus {
    let info = v.index.info();
    VolumeStatus {
        root: info.root.clone(),
        fs: match &info.fs {
            FsKind::Ntfs => "NTFS".to_string(),
            FsKind::Other(name) => name.clone(),
        },
        entries: v.index.live_len() as u64,
        fast: v.mode == Mode::Fast,
        stale: v.stale,
        index_age_s: index_age.map(|d| d.as_secs()),
        live: false,
        warnings: v.warnings.clone(),
    }
}

/// A status line: `root  fs  entries  mode  stale  index-age`, separated by
/// two spaces.
pub fn status_line(lang: Lang, v: &VolumeStatus) -> String {
    let entries = msg(lang, Msg::Entries, &[("n", &v.entries.to_string())]);
    let mode = t(lang, mode_msg(v.fast));
    let stale = t(lang, if v.stale { Msg::Stale } else { Msg::Current });
    let age = match v.index_age_s {
        Some(s) => msg(
            lang,
            Msg::IndexAge,
            &[("age", &age(lang, Duration::from_secs(s)))],
        ),
        None => t(lang, Msg::NoIndexFile).to_string(),
    };
    [v.root.as_str(), &v.fs, &entries, mode, stale, &age].join("  ")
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
            let detail = w.message(lang);
            lines.push(msg(
                lang,
                Msg::Warning,
                &[("root", root), ("detail", &detail)],
            ));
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
    fn summary_names_the_stale_volumes() {
        let d = Duration::from_millis(12);
        assert_eq!(
            summary(Lang::En, 3, 7, d, false, &[]),
            "3 of 7 results (12 ms)"
        );
        assert_eq!(
            summary(Lang::Ms, 3, 7, d, true, &[r"G:\".to_string()]),
            r"3 daripada 7 hasil (12 ms) · G:\ mungkin lapuk"
        );
        assert_eq!(
            summary(
                Lang::En,
                1,
                1,
                d,
                true,
                &[r"E:\".to_string(), r"G:\".to_string()]
            ),
            r"1 of 1 results (12 ms) · E:\, G:\ may be stale"
        );
        // Stale, but which volumes is unknown: the note stays, unnamed.
        assert_eq!(
            summary(Lang::En, 1, 1, d, true, &[]),
            "1 of 1 results (12 ms) · results may be stale"
        );
        assert_eq!(
            summary(Lang::Ms, 1, 1, d, true, &[]),
            "1 daripada 1 hasil (12 ms) · hasil mungkin lapuk"
        );
    }

    /// Feeds `rows` to `p`; returns the rows printed.
    fn feed(p: &mut Printed, rows: &[String]) -> Vec<String> {
        let mut out = Vec::new();
        for r in rows {
            match p.offer(r) {
                Offer::Print => out.push(r.clone()),
                Offer::Skip => {}
                Offer::Full => break,
            }
        }
        out
    }

    /// Snapshot A printed `k` rows; snapshot B (the search started again,
    /// or the volumes loaded here) has a row inserted and one deleted
    /// before position `k`. Merged, nothing repeats and nothing of B is
    /// left out.
    #[test]
    fn merging_a_second_snapshot_neither_repeats_nor_drops_rows() {
        let a: Vec<String> = (0..10).map(|i| format!(r"C:\a{i}")).collect();
        let mut b = a.clone();
        b.remove(2); // a2 deleted
        b.insert(1, r"C:\x".to_string()); // x inserted
        for (k, limit) in [(5, 0), (5, 8), (0, 0), (10, 0), (3, 4), (5, 5)] {
            let mut p = Printed::new(limit, true);
            let mut out = feed(&mut p, &a[..k]);
            out.extend(feed(&mut p, &b));
            // A's first k rows, then every row of B not among them, in B's
            // order: nothing twice, and nothing of B left out.
            let mut want: Vec<String> = a[..k].to_vec();
            want.extend(b.iter().filter(|r| !a[..k].contains(r)).cloned());
            if limit > 0 {
                want.truncate(limit);
            }
            assert_eq!(out, want, "k {k} limit {limit}");
            assert_eq!(p.count(), out.len());
            assert!(out.contains(&r"C:\x".to_string()) || limit > 0 && out.len() == limit);
        }
    }

    #[test]
    fn printed_without_tracking_only_counts() {
        let mut p = Printed::new(2, false);
        assert!(matches!(p.offer("a"), Offer::Print));
        assert!(matches!(p.offer("a"), Offer::Print));
        assert!(p.is_full());
        assert!(matches!(p.offer("b"), Offer::Full));
        // Rows remembered while tracking are still skipped afterwards.
        let mut p = Printed::new(0, true);
        assert!(matches!(p.offer("a"), Offer::Print));
        p.stop_tracking();
        assert!(matches!(p.offer("a"), Offer::Skip));
        assert!(matches!(p.offer("b"), Offer::Print));
        assert!(matches!(p.offer("b"), Offer::Print));
    }

    /// The same entry printed from the index (local) and from a row sent by
    /// the indexer gives the same NDJSON line.
    #[test]
    fn json_row_matches_json_hit() {
        use cari_core::{FsKind, RawEntry, VolumeInfo};
        let raw = |frn, parent, name: &str, is_dir| RawEntry {
            frn,
            parent_frn: parent,
            name: name.into(),
            is_dir,
            size: if is_dir { 0 } else { 4_096 },
            mtime: 133_000_000_000_000_000,
            ctime: 0,
            attrs: 0,
        };
        let info = VolumeInfo {
            serial: 1,
            root: r"C:\".into(),
            fs: FsKind::Ntfs,
            root_frn: 5,
        };
        let ix = VolumeIndex::build(
            info,
            vec![
                raw(5, 5, ".", true),
                raw(30, 5, "Dokumen", true),
                raw(40, 30, "laporan 日本 🙂.pdf", false),
            ],
        );
        for frn in [30, 40] {
            let idx = ix.find(frn)[0];
            let path = ix.full_path(idx);
            let e = ix.entry(idx);
            let row = HitRow {
                name_start: path.rfind('\\').map_or(0, |i| i + 1) as u32,
                path,
                size: e.size,
                mtime: e.mtime,
                ctime: e.ctime,
                is_dir: e.flags & flags::DIR != 0,
                stale: true,
            };
            assert_eq!(json_row(&row), json_hit(&ix, idx, true));
        }
    }

    fn volume(age: Option<u64>) -> VolumeStatus {
        VolumeStatus {
            root: r"E:\".into(),
            fs: "exFAT".into(),
            entries: 10,
            fast: false,
            stale: true,
            index_age_s: age,
            live: false,
            warnings: Vec::new(),
        }
    }

    #[test]
    fn status_lines() {
        assert_eq!(
            status_line(Lang::En, &volume(Some(30))),
            r"E:\  exFAT  10 entries  slow  stale  index 30 s"
        );
        let mut v = volume(None);
        v.fast = true;
        v.stale = false;
        v.fs = "NTFS".into();
        assert_eq!(
            status_line(Lang::Ms, &v),
            r"E:\  NTFS  10 entri  laju  terkini  tiada fail indeks"
        );
    }

    #[test]
    fn indexer_lines() {
        assert_eq!(
            indexer_line(Lang::Ms, Some(true)),
            "pengindeks: berjalan (laju)"
        );
        assert_eq!(
            indexer_line(Lang::En, Some(true)),
            "indexer: running (fast)"
        );
        assert_eq!(
            indexer_line(Lang::En, Some(false)),
            "indexer: running (slow)"
        );
        assert_eq!(indexer_line(Lang::Ms, None), "pengindeks: tidak berjalan");
        assert_eq!(indexer_line(Lang::En, None), "indexer: not running");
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
