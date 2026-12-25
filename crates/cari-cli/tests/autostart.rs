//! The elevated roles and `cari buang`, from an ordinary (not elevated)
//! terminal.
//!
//! An elevated test run would make these do the real thing (install into
//! Program Files, delete the real task), so they skip themselves when the
//! test process is elevated. `CARI_DATA_DIR`, `CARI_TASK_FOLDER` and
//! `CARI_RUN_VALUE` keep them off the real data folder, tasks and Run
//! entry.
#![cfg(windows)]

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

/// A unique temp folder, removed on drop.
struct Temp(PathBuf);

impl Temp {
    fn new(tag: &str) -> Temp {
        let p =
            std::env::temp_dir().join(format!("cari-cli-autostart-{tag}-{}", std::process::id()));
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

/// Whether this test process runs elevated; the tests then skip.
fn elevated_skip(test: &str) -> bool {
    if cari_win::is_elevated() {
        eprintln!("{test}: skipped in an elevated terminal (it would change this machine)");
        return true;
    }
    false
}

fn cari(data: &Temp, tag: &str, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_cari"));
    c.args(args)
        .env("CARI_DATA_DIR", &data.0)
        .env(
            "CARI_PIPE",
            format!(r"\\.\pipe\cari-autostart-test-{}-{tag}", std::process::id()),
        )
        .env("CARI_TASK_FOLDER", format!("{tag}-{}", std::process::id()))
        .env("CARI_RUN_VALUE", run_value(tag))
        .env("CARI_LANG", "en")
        .stdin(Stdio::null());
    c
}

fn run_value(tag: &str) -> String {
    format!("CariTest-{tag}-{}", std::process::id())
}

const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

/// Sets the Run value `name` (to a command that does nothing) and removes
/// it however the test ends.
struct RunValue(String);

impl RunValue {
    fn set(name: String) -> RunValue {
        let out = Command::new("reg")
            .args(["add", RUN_KEY, "/v", &name, "/t", "REG_SZ"])
            .args(["/d", r#""C:\Nowhere\cari.exe" --hidden"#, "/f"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        RunValue(name)
    }

    fn exists(&self) -> bool {
        Command::new("reg")
            .args(["query", RUN_KEY, "/v", &self.0])
            .output()
            .unwrap()
            .status
            .success()
    }
}

impl Drop for RunValue {
    fn drop(&mut self) {
        let _ = Command::new("reg")
            .args(["delete", RUN_KEY, "/v", &self.0, "/f"])
            .output();
    }
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn roles_refuse_when_not_elevated() {
    if elevated_skip("roles_refuse_when_not_elevated") {
        return;
    }
    for role in ["--autostart-on", "--autostart-off", "--uninstall"] {
        let data = Temp::new(&format!("role{role}"));
        let child = cari(&data, "role", &[role])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id();
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(3), "{role}: {}", text(&out));
        let log = std::fs::read_to_string(data.0.join("cari-indexer-user.log")).unwrap();
        let reason = cari_engine::paths::find_fatal(&log, pid)
            .unwrap_or_else(|| panic!("{role}: no FATAL line for pid {pid} in {log:?}"));
        assert!(reason.contains("Administrator rights"), "{reason}");
        assert!(reason.contains("Hak pentadbir"), "{reason}");
        // Nothing was installed or made.
        assert!(!data.0.join("indexer").exists());
    }
}

#[test]
fn buang_unelevated_removes_run_entry_only() {
    if elevated_skip("buang_unelevated_removes_run_entry_only") {
        return;
    }
    let data = Temp::new("buang");
    let value = RunValue::set(run_value("buang"));
    assert!(value.exists());
    let out = cari(&data, "buang", &["buang"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(!value.exists(), "the Run value is still there");
    // The English alias does the same, with no value left to remove.
    let out = cari(&data, "buang", &["uninstall"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));

    // A protected index folder left behind needs an administrator.
    let value = RunValue::set(run_value("buang"));
    std::fs::create_dir(data.0.join("indexer")).unwrap();
    let out = cari(&data, "buang", &["buang"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(!value.exists(), "the Run value is still there");
    let said = text(&out);
    assert!(said.contains("administrator terminal"), "{said}");
    assert!(said.contains("adds it again"), "{said}");
    // The folder is not touched without rights.
    assert!(data.0.join("indexer").exists());
}

#[test]
fn buang_unelevated_leaves_no_data_folder_behind() {
    if elevated_skip("buang_unelevated_leaves_no_data_folder_behind") {
        return;
    }
    let base = Temp::new("buang-clean");
    let never = Temp(base.0.join("never-made"));
    let out = cari(&never, "buang-clean", &["buang"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(!never.0.exists(), "buang made {}", never.0.display());
    // It still names the folder the user may delete.
    assert!(text(&out).contains("never-made"), "{}", text(&out));
}
