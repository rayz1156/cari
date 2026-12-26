//! The `cari` binary end to end, on a temporary folder tree.
//!
//! `CARI_ROOTS` replaces the machine's volumes with the given folders (walked,
//! slow mode), `CARI_DATA_DIR` keeps index files out of the real data
//! folder and `CARI_PIPE` gives each test a pipe of its own, so no test
//! touches a real volume, `%LOCALAPPDATA%` or a real indexer. Tests that
//! want an indexer start `cari --indexer` with the same variables.
#![cfg(windows)]

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

/// A unique temp directory, removed on drop.
struct Temp(PathBuf);

impl Temp {
    fn new(tag: &str) -> Temp {
        let p = std::env::temp_dir().join(format!("cari-cli-{tag}-{}", std::process::id()));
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

/// A fixture tree (`root`), an empty data folder (`data`) and a pipe name
/// of its own.
struct Fixture {
    root: Temp,
    data: Temp,
    pipe: String,
}

const LAPORAN: [&str; 4] = [
    "laporan-2026.pdf",
    "Laporan Akhir.docx",
    "laporan_lama.txt",
    "laporan.docx",
];

impl Fixture {
    fn new(tag: &str) -> Fixture {
        let root = Temp::new(&format!("{tag}-root"));
        let data = Temp::new(&format!("{tag}-data"));
        let sub = root.0.join("Dokumen");
        std::fs::create_dir_all(&sub).unwrap();
        for (dir, name) in [
            (&root.0, LAPORAN[0]),
            (&root.0, LAPORAN[1]),
            (&sub, LAPORAN[2]),
            (&sub, LAPORAN[3]),
            (&root.0, "nota.txt"),
            (&sub, "gambar.png"),
        ] {
            std::fs::write(dir.join(name), b"isi").unwrap();
        }
        let pipe = format!(r"\\.\pipe\cari-cli-test-{}-{tag}", std::process::id());
        Fixture { root, data, pipe }
    }

    fn command(&self, lang: &str, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_cari"));
        c.args(args)
            .env("CARI_ROOTS", &self.root.0)
            .env("CARI_DATA_DIR", &self.data.0)
            .env("CARI_PIPE", &self.pipe)
            .env("CARI_LANG", lang);
        c
    }

    fn run(&self, lang: &str, args: &[&str]) -> Output {
        self.command(lang, args).output().unwrap()
    }

    /// The root as the index records it: the folder with a backslash.
    fn root_name(&self) -> String {
        format!("{}\\", self.root.0.display())
    }

    /// Starts `cari --indexer` on this fixture's pipe, folders and data,
    /// and waits until it answers.
    fn start_indexer(&self) -> Indexer {
        let child = self
            .command("en", &["--indexer"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let ix = Indexer(child);
        let started = Instant::now();
        loop {
            let o = self.run("en", &["status"]);
            if stdout(&o).starts_with("indexer: running") {
                return ix;
            }
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "the indexer never answered: {}",
                stdout(&o)
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// A running indexer, killed on drop.
struct Indexer(Child);

impl Indexer {
    fn kill(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }

    /// The exit code once the indexer has exited, within `limit`.
    fn exited_within(&mut self, limit: Duration) -> Option<Option<i32>> {
        let started = Instant::now();
        loop {
            if let Some(s) = self.0.try_wait().unwrap() {
                return Some(s.code());
            }
            if started.elapsed() > limit {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Indexer {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Whether this test process runs elevated. These tests point Cari at a
/// temporary data folder through the CARI_* test hooks, which an elevated
/// Cari ignores on purpose, so they can only run unelevated (an elevated
/// CI runner such as GitHub's windows-latest skips them).
fn elevated_skip(test: &str) -> bool {
    if cari_win::is_elevated() {
        eprintln!(
            "{test}: skipped in an elevated process (the CARI_* test hooks are ignored there)"
        );
        return true;
    }
    false
}

fn stdout(o: &Output) -> String {
    String::from_utf8(o.stdout.clone()).unwrap()
}

fn stderr(o: &Output) -> String {
    String::from_utf8(o.stderr.clone()).unwrap()
}

fn json_lines(o: &Output) -> Vec<serde_json::Value> {
    stdout(o)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{l:?}: {e}")))
        .collect()
}

fn names(lines: &[serde_json::Value]) -> BTreeSet<String> {
    lines
        .iter()
        .map(|v| v["name"].as_str().unwrap().to_string())
        .collect()
}

fn root_str(p: &Path) -> String {
    p.display().to_string()
}

#[test]
fn json_lists_every_match() {
    if elevated_skip("json_lists_every_match") {
        return;
    }
    let f = Fixture::new("json");
    let o = f.run("en", &["cari", "laporan", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let lines = json_lines(&o);
    let want: BTreeSet<String> = LAPORAN.iter().map(|s| s.to_string()).collect();
    assert_eq!(names(&lines), want);
    // No summary in JSON mode.
    assert!(!stderr(&o).contains("results"), "{}", stderr(&o));

    let hit = lines
        .iter()
        .find(|v| v["name"] == "laporan_lama.txt")
        .unwrap();
    let path = hit["path"].as_str().unwrap();
    assert_eq!(
        Path::new(path),
        f.root.0.join("Dokumen").join("laporan_lama.txt")
    );
    assert_eq!(hit["size"], 3);
    assert_eq!(hit["is_dir"], false);
    // Fresh walk: not stale.
    assert_eq!(hit["stale"], false);
    for key in ["modified", "created"] {
        let t = hit[key].as_str().unwrap();
        assert!(
            chrono::DateTime::parse_from_rfc3339(t).is_ok() && t.ends_with('Z'),
            "{key}: {t}"
        );
    }
}

#[test]
fn plain_output_is_one_path_per_line_with_a_summary() {
    if elevated_skip("plain_output_is_one_path_per_line_with_a_summary") {
        return;
    }
    let f = Fixture::new("plain");
    let o = f.run("en", &["search", "nota"]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let lines: Vec<String> = stdout(&o).lines().map(str::to_string).collect();
    assert_eq!(lines, [root_str(&f.root.0.join("nota.txt"))]);
    let err = stderr(&o);
    assert!(err.contains("1 of 1 results"), "{err}");
    assert!(!err.contains("may be stale"), "{err}");

    let o = f.run("ms", &["cari", "nota"]);
    assert!(stderr(&o).contains("1 daripada 1 hasil"), "{}", stderr(&o));
}

#[test]
fn second_run_uses_the_saved_index_and_says_it_may_be_stale() {
    if elevated_skip("second_run_uses_the_saved_index_and_says_it_may_be_stale") {
        return;
    }
    let f = Fixture::new("stale");
    assert_eq!(f.run("en", &["cari", "nota"]).status.code(), Some(0));
    let o = f.run("en", &["cari", "nota"]);
    assert_eq!(o.status.code(), Some(0));
    // The note names the stale volume.
    let note = format!(" · {} may be stale", f.root_name());
    assert!(stderr(&o).trim_end().ends_with(&note), "{}", stderr(&o));
    let o = f.run("ms", &["cari", "nota"]);
    let note = format!(" · {} mungkin lapuk", f.root_name());
    assert!(stderr(&o).trim_end().ends_with(&note), "{}", stderr(&o));
    let o = f.run("en", &["cari", "nota", "--json"]);
    assert_eq!(json_lines(&o)[0]["stale"], true);
}

#[test]
fn limit_sort_and_desc() {
    if elevated_skip("limit_sort_and_desc") {
        return;
    }
    let f = Fixture::new("limit");
    let o = f.run(
        "en",
        &[
            "cari", "laporan", "--json", "--sort", "name", "--desc", "--limit", "2",
        ],
    );
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let got: Vec<String> = json_lines(&o)
        .iter()
        .map(|v| v["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(got, ["laporan_lama.txt", "laporan.docx"]);

    let o = f.run("en", &["cari", "laporan", "--limit", "1"]);
    assert_eq!(stdout(&o).lines().count(), 1);
    assert!(stderr(&o).contains("1 of 4 results"), "{}", stderr(&o));
}

#[test]
fn no_hits_exits_1() {
    if elevated_skip("no_hits_exits_1") {
        return;
    }
    let f = Fixture::new("none");
    let o = f.run("en", &["cari", "zzzz"]);
    assert_eq!(o.status.code(), Some(1), "{}", stderr(&o));
    assert!(stdout(&o).is_empty());
}

#[test]
fn bad_query_exits_2_with_a_message() {
    let f = Fixture::new("bad");
    let o = f.run("en", &["cari", "\"abc"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(stderr(&o).contains("Unclosed quote"), "{}", stderr(&o));
    let o = f.run("ms", &["cari", "size:>abc"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(stderr(&o).contains("Saiz tidak sah"), "{}", stderr(&o));
}

#[test]
fn bad_arguments_exit_2() {
    let f = Fixture::new("args");
    assert_eq!(f.run("en", &["cari"]).status.code(), Some(2));
    assert_eq!(
        f.run("en", &["cari", "x", "--sort", "colour"])
            .status
            .code(),
        Some(2)
    );
    assert_eq!(f.run("en", &["bogus"]).status.code(), Some(2));
}

#[test]
fn suggestions_when_nothing_matches() {
    if elevated_skip("suggestions_when_nothing_matches") {
        return;
    }
    let f = Fixture::new("suggest");
    let o = f.run("ms", &["cari", "laporam"]);
    assert_eq!(o.status.code(), Some(1));
    let err = stderr(&o);
    assert!(err.contains("Mungkin maksud anda"), "{err}");
    assert!(err.contains("  laporan.docx"), "{err}");

    let o = f.run("en", &["cari", "laporam"]);
    assert!(stderr(&o).contains("Did you mean"), "{}", stderr(&o));
    // Not in JSON mode, which writes nothing to stderr but warnings.
    let o = f.run("en", &["cari", "laporam", "--json"]);
    assert!(!stderr(&o).contains("Did you mean"), "{}", stderr(&o));
}

#[test]
fn status_lists_the_root() {
    if elevated_skip("status_lists_the_root") {
        return;
    }
    let f = Fixture::new("status");
    let o = f.run("en", &["status"]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let out = stdout(&o);
    assert_eq!(out.lines().next(), Some("indexer: not running"), "{out}");
    assert!(out.contains(&root_str(&f.root.0)), "{out}");
    assert!(out.contains("slow"), "{out}");
    let o = f.run("ms", &["status"]);
    assert_eq!(
        stdout(&o).lines().next(),
        Some("pengindeks: tidak berjalan"),
        "{}",
        stdout(&o)
    );
    assert!(stdout(&o).contains("perlahan"), "{}", stdout(&o));
    // The index file exists now, and the saved index is stale.
    assert!(stdout(&o).contains("lapuk"), "{}", stdout(&o));
}

#[test]
fn reindex_walks_again() {
    if elevated_skip("reindex_walks_again") {
        return;
    }
    let f = Fixture::new("reindex");
    assert_eq!(f.run("en", &["status"]).status.code(), Some(0));
    std::fs::write(f.root.0.join("baharu.txt"), b"x").unwrap();
    // A saved index is used as is: the new file is missing.
    assert_eq!(f.run("en", &["cari", "baharu"]).status.code(), Some(1));
    for cmd in ["indeks-semula", "reindex"] {
        let o = f.run("en", &[cmd]);
        assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
        assert!(stdout(&o).contains(&root_str(&f.root.0)), "{}", stdout(&o));
    }
    assert_eq!(f.run("en", &["cari", "baharu"]).status.code(), Some(0));
}

#[test]
fn unreadable_root_alone_is_an_error() {
    let f = Fixture::new("missing");
    let mut c = f.command("en", &["cari", "nota"]);
    c.env("CARI_ROOTS", f.root.0.join("no-such-folder"));
    let o = c.output().unwrap();
    assert_eq!(o.status.code(), Some(2), "{}", stderr(&o));
    assert!(!stderr(&o).is_empty());
}

#[test]
fn one_unreadable_root_does_not_stop_the_others() {
    if elevated_skip("one_unreadable_root_does_not_stop_the_others") {
        return;
    }
    let f = Fixture::new("partial");
    let roots = std::env::join_paths([f.root.0.clone(), f.root.0.join("no-such-folder")]).unwrap();
    let mut c = f.command("en", &["cari", "nota"]);
    c.env("CARI_ROOTS", roots);
    let o = c.output().unwrap();
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert!(stderr(&o).contains("no-such-folder"), "{}", stderr(&o));
}

#[test]
fn closed_stdout_does_not_panic() {
    if elevated_skip("closed_stdout_does_not_panic") {
        return;
    }
    let f = Fixture::new("pipe");
    let many = f.root.0.join("banyak");
    std::fs::create_dir_all(&many).unwrap();
    for i in 0..3000 {
        std::fs::write(
            many.join(format!("fail-yang-agak-panjang-namanya-{i:05}.txt")),
            b"",
        )
        .unwrap();
    }
    let mut child = f
        .command("en", &["cari", "fail-yang", "--limit", "0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Read one byte, then hang up, like `| head -c 1`.
    let mut out = child.stdout.take().unwrap();
    let mut byte = [0u8; 1];
    out.read_exact(&mut byte).unwrap();
    drop(out);
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    let status = child.wait().unwrap();
    assert!(!err.contains("panicked"), "{err}");
    assert_eq!(status.code(), Some(0), "{err}");
}

#[test]
fn other_users_recycle_bin_is_hidden_unless_semua() {
    if elevated_skip("other_users_recycle_bin_is_hidden_unless_semua") {
        return;
    }
    let f = Fixture::new("privacy");
    // Not a real account: real SIDs have large random sub-authorities.
    let bin = f.root.0.join("$Recycle.Bin").join("S-1-5-21-1-2-3-1001");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("rahsia.txt"), b"x").unwrap();

    let o = f.run("en", &["cari", "rahsia"]);
    assert_eq!(o.status.code(), Some(1), "{}", stderr(&o));
    assert!(stdout(&o).is_empty(), "{}", stdout(&o));
    // Not leaked through "did you mean" either.
    assert!(!stderr(&o).contains("rahsia.txt"), "{}", stderr(&o));

    let o = f.run("en", &["cari", "rahsia", "--json"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(stdout(&o).lines().count(), 0, "{}", stdout(&o));

    for flag in ["--semua", "--all"] {
        let o = f.run("en", &["cari", "rahsia", flag, "--json"]);
        assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
        assert_eq!(
            names(&json_lines(&o)),
            BTreeSet::from(["rahsia.txt".to_string()])
        );
    }
}

#[test]
fn system_files_are_suggested_only_with_sistem() {
    if elevated_skip("system_files_are_suggested_only_with_sistem") {
        return;
    }
    let f = Fixture::new("system");
    let file = f.root.0.join("failsistem.txt");
    std::fs::write(&file, b"x").unwrap();
    let ok = Command::new("attrib")
        .arg("+s")
        .arg(&file)
        .status()
        .unwrap();
    assert!(ok.success());

    let o = f.run("en", &["cari", "failsistemm"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(!stderr(&o).contains("failsistem.txt"), "{}", stderr(&o));

    let o = f.run("en", &["cari", "failsistemm", "--sistem"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("  failsistem.txt"), "{}", stderr(&o));
    let o = f.run("en", &["cari", "failsistem", "--system"]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
}

// ------------------------------------------------------------ with an indexer

#[test]
fn cli_uses_indexer_when_running() {
    if elevated_skip("cli_uses_indexer_when_running") {
        return;
    }
    let f = Fixture::new("ix-uses");
    let _ix = f.start_indexer();

    let o = f.run("en", &["status"]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let out = stdout(&o);
    let lines: Vec<&str> = out.lines().collect();
    assert!(lines[0].starts_with("indexer: running ("), "{out}");
    assert_eq!(lines.len(), 2, "{out}");
    assert!(lines[1].starts_with(&f.root_name()), "{out}");
    assert!(lines[1].contains(" entries  slow  current"), "{out}");
    let o = f.run("ms", &["status"]);
    assert!(
        stdout(&o).starts_with("pengindeks: berjalan ("),
        "{}",
        stdout(&o)
    );

    let o = f.run("en", &["cari", "laporan"]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert_eq!(stdout(&o).lines().count(), 4, "{}", stdout(&o));
    assert!(stderr(&o).contains("4 of 4 results"), "{}", stderr(&o));

    // Errors, no hits and suggestions as without an indexer.
    let o = f.run("en", &["cari", "\"abc"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(stderr(&o).contains("Unclosed quote"), "{}", stderr(&o));
    let o = f.run("ms", &["cari", "laporam"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("  laporan.docx"), "{}", stderr(&o));

    // `indeks-semula` is handed to the indexer, which keeps answering.
    let o = f.run("en", &["indeks-semula"]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert!(
        stdout(&o).starts_with("indexer: running ("),
        "{}",
        stdout(&o)
    );
    assert!(stderr(&o).contains("rebuilding"), "{}", stderr(&o));
    let o = f.run("en", &["cari", "nota"]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
}

#[test]
fn cli_sees_new_file_via_indexer_without_reindex() {
    if elevated_skip("cli_sees_new_file_via_indexer_without_reindex") {
        return;
    }
    let f = Fixture::new("ix-new");
    let _ix = f.start_indexer();
    std::fs::write(f.root.0.join("baharu-sekali.txt"), b"x").unwrap();
    // The indexer picks the change up within moments; give it 5 s.
    let started = Instant::now();
    let o = loop {
        let o = f.run("en", &["cari", "baharu-sekali"]);
        if o.status.code() == Some(0) || started.elapsed() > Duration::from_secs(5) {
            break o;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert_eq!(
        stdout(&o).trim_end(),
        root_str(&f.root.0.join("baharu-sekali.txt"))
    );
    // Kept current: no stale note.
    assert!(!stderr(&o).contains("may be stale"), "{}", stderr(&o));
}

#[test]
fn closed_stdout_on_the_indexer_path_does_not_panic() {
    if elevated_skip("closed_stdout_on_the_indexer_path_does_not_panic") {
        return;
    }
    let f = Fixture::new("ix-pipe");
    let many = f.root.0.join("banyak");
    std::fs::create_dir_all(&many).unwrap();
    for i in 0..3000 {
        std::fs::write(
            many.join(format!("fail-yang-agak-panjang-namanya-{i:05}.txt")),
            b"",
        )
        .unwrap();
    }
    let _ix = f.start_indexer();
    let mut child = f
        .command("en", &["cari", "fail-yang", "--limit", "0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Read one byte, then hang up, like `| head -c 1`.
    let mut out = child.stdout.take().unwrap();
    let mut byte = [0u8; 1];
    out.read_exact(&mut byte).unwrap();
    drop(out);
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    let status = child.wait().unwrap();
    assert!(!err.contains("panicked"), "{err}");
    assert_eq!(status.code(), Some(0), "{err}");
    // Answered by the indexer, which is current: loaded here, from the
    // index file it saved, the results would carry the stale note.
    assert!(err.contains("of 3000 results"), "{err}");
    assert!(!err.contains("stale"), "{err}");
}

#[test]
fn cli_falls_back_when_indexer_killed() {
    if elevated_skip("cli_falls_back_when_indexer_killed") {
        return;
    }
    let f = Fixture::new("ix-killed");
    let mut ix = f.start_indexer();
    assert_eq!(f.run("en", &["cari", "laporan"]).status.code(), Some(0));
    ix.kill();

    let started = Instant::now();
    let o = f.run("en", &["cari", "laporan"]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert_eq!(stdout(&o).lines().count(), 4, "{}", stdout(&o));
    // Loaded here, from the index file the indexer saved: stale.
    let note = format!("{} may be stale", f.root_name());
    assert!(stderr(&o).contains(&note), "{}", stderr(&o));
    assert!(started.elapsed() < Duration::from_secs(20));

    let o = f.run("en", &["status"]);
    assert_eq!(
        stdout(&o).lines().next(),
        Some("indexer: not running"),
        "{}",
        stdout(&o)
    );
}

#[test]
fn json_identical_between_paths() {
    if elevated_skip("json_identical_between_paths") {
        return;
    }
    let f = Fixture::new("ix-json");
    let args = ["cari", "laporan", "--json", "--sort", "path"];
    let via_indexer = {
        let _ix = f.start_indexer();
        let o = f.run("en", &args);
        assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
        o
    };
    // Loaded here: no indexer, and an empty data folder of its own, so the
    // folder is walked afresh (not stale) as the indexer's was.
    let data = Temp::new("ix-json-local-data");
    let mut c = f.command("en", &args);
    c.env("CARI_DATA_DIR", &data.0)
        .env("CARI_PIPE", format!("{}-none", f.pipe));
    let local = c.output().unwrap();
    assert_eq!(local.status.code(), Some(0), "{}", stderr(&local));

    assert_eq!(json_lines(&via_indexer).len(), 4);
    // Byte for byte, in the same order.
    assert_eq!(stdout(&via_indexer), stdout(&local));
}

#[test]
fn limit_pages_through_results() {
    if elevated_skip("limit_pages_through_results") {
        return;
    }
    let f = Fixture::new("ix-limit");
    let many = f.root.0.join("banyak");
    std::fs::create_dir_all(&many).unwrap();
    for i in 0..25_000 {
        std::fs::write(many.join(format!("berkas-{i:05}.txt")), b"").unwrap();
    }
    let _ix = f.start_indexer();

    let o = f.run("en", &["cari", "berkas-", "--limit", "0"]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let lines: Vec<String> = stdout(&o).lines().map(str::to_string).collect();
    assert_eq!(lines.len(), 25_000);
    assert_eq!(lines.iter().collect::<BTreeSet<_>>().len(), 25_000);
    assert!(
        stderr(&o).contains("25000 of 25000 results"),
        "{}",
        stderr(&o)
    );

    let o = f.run("en", &["cari", "berkas-", "--limit", "12345", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let names: Vec<String> = json_lines(&o)
        .iter()
        .map(|v| v["name"].as_str().unwrap().to_string())
        .collect();
    let want: Vec<String> = (0..12_345).map(|i| format!("berkas-{i:05}.txt")).collect();
    assert_eq!(names, want);
}

#[test]
fn the_settings_language_wins_over_windows() {
    let f = Fixture::new("lang-settings");
    std::fs::write(f.data.0.join("settings.toml"), "lang = \"ms\"\n").unwrap();
    // CARI_LANG stands for the Windows language here.
    let o = f.run("en", &["henti"]);
    assert_eq!(stderr(&o).trim_end(), "Pengindeks tidak berjalan.");
    std::fs::write(f.data.0.join("settings.toml"), "lang = \"en\"\n").unwrap();
    let o = f.run("ms", &["henti"]);
    assert_eq!(stderr(&o).trim_end(), "The indexer is not running.");
}

// ------------------------------------------------------------ henti / stop

#[test]
fn henti_stops_the_indexer_within_3s_and_it_saves() {
    if elevated_skip("henti_stops_the_indexer_within_3s_and_it_saves") {
        return;
    }
    let f = Fixture::new("ix-henti");
    let mut ix = f.start_indexer();
    // A change the indexer sees live; only its save on stop keeps it.
    std::fs::write(f.root.0.join("simpan-henti.txt"), b"x").unwrap();
    let started = Instant::now();
    while f.run("en", &["cari", "simpan-henti"]).status.code() != Some(0) {
        assert!(started.elapsed() < Duration::from_secs(10), "never seen");
        std::thread::sleep(Duration::from_millis(50));
    }

    let started = Instant::now();
    let o = f.run("en", &["henti"]);
    assert_eq!(o.status.code(), Some(0), "{}{}", stdout(&o), stderr(&o));
    assert_eq!(stdout(&o).trim_end(), "Indexer stopped.");
    let code = ix
        .exited_within(Duration::from_secs(3).saturating_sub(started.elapsed()))
        .expect("the indexer still runs 3 s after `cari henti`");
    assert_eq!(code, Some(0));
    assert!(started.elapsed() < Duration::from_secs(3));

    // Loaded here from the index file the indexer saved as it stopped.
    let o = f.run("en", &["status"]);
    assert_eq!(stdout(&o).lines().next(), Some("indexer: not running"));
    let o = f.run("en", &["cari", "simpan-henti"]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert!(stderr(&o).contains("may be stale"), "{}", stderr(&o));
}

#[test]
fn stop_is_the_english_name_and_speaks_malay_too() {
    if elevated_skip("stop_is_the_english_name_and_speaks_malay_too") {
        return;
    }
    let f = Fixture::new("ix-stop");
    let mut ix = f.start_indexer();
    let o = f.run("ms", &["stop"]);
    assert_eq!(o.status.code(), Some(0), "{}{}", stdout(&o), stderr(&o));
    assert_eq!(stdout(&o).trim_end(), "Pengindeks dihentikan.");
    assert_eq!(ix.exited_within(Duration::from_secs(3)), Some(Some(0)));
}

#[test]
fn henti_without_an_indexer_exits_1() {
    let f = Fixture::new("ix-henti-none");
    let o = f.run("en", &["henti"]);
    assert_eq!(o.status.code(), Some(1), "{}{}", stdout(&o), stderr(&o));
    assert_eq!(stderr(&o).trim_end(), "The indexer is not running.");
    assert!(stdout(&o).is_empty());
}

#[test]
fn henti_refuses_a_pipe_that_is_not_the_cari_indexer() {
    // This test executable owns the pipe: the exe check refuses it, so
    // henti neither asks it to stop nor calls it "not running".
    let f = Fixture::new("ix-henti-foreign");
    let sid = cari_win::current_user_sid().unwrap();
    let server = cari_ipc::pipe::PipeServer::bind(&f.pipe, &sid).unwrap();
    let accepting = std::thread::spawn(move || {
        let _ = server.accept();
        std::thread::sleep(Duration::from_secs(2));
    });
    let o = f.run("en", &["henti"]);
    assert_eq!(o.status.code(), Some(2), "{}{}", stdout(&o), stderr(&o));
    assert!(
        stderr(&o).contains("not the Cari indexer"),
        "{}",
        stderr(&o)
    );
    assert!(stdout(&o).is_empty());
    accepting.join().unwrap();
}

#[test]
fn loading_cleans_stale_temp_files_in_the_folder_it_writes_only() {
    if elevated_skip("loading_cleans_stale_temp_files_in_the_folder_it_writes_only") {
        return;
    }
    let f = Fixture::new("stale-tmp");
    let also_read = f.data.0.join("indexer");
    std::fs::create_dir_all(&also_read).unwrap();
    // No process has this id.
    let name = "index-0000ABCD.4000000-1.tmp";
    let (written, read_only) = (f.data.0.join(name), also_read.join(name));
    std::fs::write(&written, b"x").unwrap();
    std::fs::write(&read_only, b"x").unwrap();
    let out = f.run("en", &["status"]);
    assert!(out.status.success(), "{out:?}");
    assert!(!written.exists(), "stale file left");
    assert!(read_only.exists(), "a folder that is only read was changed");
}
