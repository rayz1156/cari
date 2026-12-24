//! The `cari` binary end to end, on a temporary folder tree.
//!
//! `CARI_ROOTS` replaces the machine's volumes with the given folders (walked,
//! slow mode) and `CARI_DATA_DIR` keeps index files out of the real data
//! folder, so no test touches a real volume or `%LOCALAPPDATA%`.
#![cfg(windows)]

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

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

/// A fixture tree (`root`) and an empty data folder (`data`).
struct Fixture {
    root: Temp,
    data: Temp,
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
        Fixture { root, data }
    }

    fn command(&self, lang: &str, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_cari"));
        c.args(args)
            .env("CARI_ROOTS", &self.root.0)
            .env("CARI_DATA_DIR", &self.data.0)
            .env("CARI_LANG", lang);
        c
    }

    fn run(&self, lang: &str, args: &[&str]) -> Output {
        self.command(lang, args).output().unwrap()
    }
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
    let f = Fixture::new("plain");
    let o = f.run("en", &["search", "nota"]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let lines: Vec<String> = stdout(&o).lines().map(str::to_string).collect();
    assert_eq!(lines, [root_str(&f.root.0.join("nota.txt"))]);
    let err = stderr(&o);
    assert!(err.contains("1 of 1 results"), "{err}");
    assert!(!err.contains("slow mode"), "{err}");

    let o = f.run("ms", &["cari", "nota"]);
    assert!(stderr(&o).contains("1 daripada 1 hasil"), "{}", stderr(&o));
}

#[test]
fn second_run_uses_the_saved_index_and_says_it_may_be_stale() {
    let f = Fixture::new("stale");
    assert_eq!(f.run("en", &["cari", "nota"]).status.code(), Some(0));
    let o = f.run("en", &["cari", "nota"]);
    assert_eq!(o.status.code(), Some(0));
    assert!(
        stderr(&o).contains("slow mode, results may be stale"),
        "{}",
        stderr(&o)
    );
    let o = f.run("ms", &["cari", "nota"]);
    assert!(
        stderr(&o).contains("mod perlahan, hasil mungkin lapuk"),
        "{}",
        stderr(&o)
    );
    let o = f.run("en", &["cari", "nota", "--json"]);
    assert_eq!(json_lines(&o)[0]["stale"], true);
}

#[test]
fn limit_sort_and_desc() {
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
    let f = Fixture::new("status");
    let o = f.run("en", &["status"]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let out = stdout(&o);
    assert!(out.contains(&root_str(&f.root.0)), "{out}");
    assert!(out.contains("slow"), "{out}");
    let o = f.run("ms", &["status"]);
    assert!(stdout(&o).contains("perlahan"), "{}", stdout(&o));
    // The index file exists now, and the saved index is stale.
    assert!(stdout(&o).contains("lapuk"), "{}", stdout(&o));
}

#[test]
fn reindex_walks_again() {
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
