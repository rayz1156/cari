# Cari Plan 3: Distribution Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Ship Cari to the public. That means four things:
- a silent, signed, once-a-day self-update;
- the "start with Windows" option, with no UAC at logon;
- an uninstall option;
- a reproducible open-source release pipeline on GitHub.

**Architecture:**
- **`cari-update` (new crate).** It holds the update logic:
  - pure parts: version parsing, release JSON parsing, minisign verification bound to the version, the rate-limit state, and the atomic exe swap;
  - one `Fetch` trait, with a WinHTTP implementation that is the only network code in the binary.
- **Who updates which copy:**
  - A portable `cari.exe` updates itself from the UI process.
  - The installed copy `<Program Files>\Cari\cari.exe` is updated only by the elevated indexer that runs from it.
  - A UI that runs from the installed copy never touches the network.
- **Start with Windows (`cari-shell::autostart`, `cari-win::install`):**
  - one elevated helper run (`cari.exe --autostart-on`, a single UAC) copies the exe to Program Files and registers a Task Scheduler task for the user;
  - the UI then writes the HKCU Run entry itself;
  - later, the UI starts the indexer through that task, so no UAC appears.
- **Release pipeline:** GitHub Actions builds on `windows-latest` with the same gnu target, checks size and imports, signs with minisign from an Actions secret, and creates a draft release.

**Tech Stack:**
- Rust 2024 on `x86_64-pc-windows-gnu` (static CRT, msvcrt-only).
- `windows` 0.62: `Win32_Networking_WinHttp`, `Win32_System_TaskScheduler`, `Win32_System_Com`, `Win32_System_Registry`, `Win32_UI_Shell`.
- `windows-sys` 0.59 in `cari-win`.
- `minisign-verify` 0.2, `serde_json`, `toml` 0.9.
- GitHub Actions with MSYS2 binutils, and the minisign CLI.

**Spec:** `docs/superpowers/specs/2026-12-24-cari-windows-design.md`. Read these sections before starting:
- §4 (anti-goals: no notices, no UAC per boot, no data sent out);
- §7.1 (start with Windows);
- §7.8 (silent update);
- §7.9 (settings, "Buang");
- §7.11-1 (the Program Files copy) and §7.11-2/3;
- §7.12 (licence and distribution);
- §8 (size, 0 UAC per logon).

Plan 2 (`docs/superpowers/plans/2026-12-25-cari-pelan-2-ui-pengindeks.md`) and its ledger (`.superpowers/sdd/2026-12-25-cari-pelan-2-ui-pengindeks/progress.md`) still bind, especially these rulings:
- the gnu + WinLibs toolchain with `link-self-contained=yes`;
- the protected `<data>\indexer` folder;
- test hooks ignored by an elevated release build;
- `fatal_line` in `cari-indexer-user.log` as the channel for an elevated process's failure reason.

## Global Constraints

- **Target:** `x86_64-pc-windows-gnu`, `+crt-static`, `link-self-contained=yes` (already in `.cargo/config.toml`).
  - `cari.exe` must import no CRT except `msvcrt.dll`: no `ucrtbase`, `api-ms-win-crt-*`, `vcruntime*`, `libgcc*` or `libwinpthread*`.
  - Release `cari.exe` ≤ 10 MB (10,485,760 bytes).
  - Local shells need WinLibs on PATH: `export PATH="/c/Users/Hariz/AppData/Local/Microsoft/WinGet/Packages/BrechtSanders.WinLibs.POSIX.UCRT_Microsoft.Winget.Source_8wekyb3d8bbwe/mingw64/bin:$PATH"`.
- **Network:** the update check is the only network code allowed.
  - **Transport:** WinHTTP through the `windows` crate; no TLS crate, no `reqwest`/`ureq`. HTTPS only, TLS 1.2+.
  - **Hosts:** `api.github.com` for the release JSON. Asset URLs must start with `https://github.com/<repo>/releases/download/<tag>/`. WinHTTP may follow HTTPS redirects only (no HTTPS→HTTP).
  - **Identifying data:** none is sent. The User-Agent is the fixed `cari-update` with no version. No cookies, no authentication, no query string of ours.
  - **Rate limit:** at most one check per 24 h after a check that worked, and one per 6 h after a failed one. Opt-out comes from `settings.auto_update` (default `true`).
  - **Local builds:** a build without `CARI_UPDATE_REPO` set at compile time, or without a valid embedded key, never touches the network.
- **Signatures:**
  - Verification uses `minisign-verify` with `allow_legacy = false`.
  - The public key is embedded with `include_str!("../../../keys/minisign.pub")`.
  - The trusted comment must be exactly `cari <MAJOR.MINOR.PATCH> x86_64-pc-windows-gnu` and must name the release's tag version.
  - The version must be strictly greater than both the running version and any version already installed but not yet running (pending). Anything else is rejected as a downgrade or replay.
- **Swap:**
  - The download stays in memory: max 16 MiB for the exe, 4 KiB for the signature, 1 MiB for the JSON.
  - It is verified, then written beside the target as `<stem>.new.exe`.
  - Then two renames: target → `<stem>.old.exe`, then new → target, both with `MOVEFILE_WRITE_THROUGH`.
  - The `.old`/`.new` leftovers are removed at the next start.
  - If the exe folder is not writable, the update is skipped silently and logged.
- **Elevation:**
  - Elevated code never trusts user-writable inputs.
  - The user SID comes from the process's own token, never from arguments.
  - Elevated writes go only to `<Program Files>\Cari\` (verified protected) and to the protected `<data>\indexer\` folder (Plan 2 `secure_dir`).
  - The settings file is read only for opt-out booleans.
  - A release build that runs elevated ignores the test hooks (Plan 2 `drop_test_hooks`). The new roles call it too.
- **Start with Windows (spec §7.1, §7.11-1):**
  - Task Scheduler task at logon, run with highest privileges, `InteractiveToken`, starting `"<Program Files>\Cari\cari.exe" --indexer`.
  - HKCU Run value `Cari` = `"<Program Files>\Cari\cari.exe" --hidden`.
  - Exactly one UAC, when the option is turned on; 0 UAC at each logon (spec §8).
  - Turning it off removes the task, the Run entry and the folder.
  - The option is available only to members of Administrators (spec §7.11-2).
- **UAC:** the CLI never triggers it (spec §7.11-3). Only the UI's explicit toggle or button does.
- **Anti-goals (spec §4):** no dialog or notice to click for updates. The update notice is one status-line string: `Dikemas kini ke {version}` / `Updated to {version}`.
- **Text:** all user-facing text is in BM and EN through `cari_core::i18n` (`Msg` + `t(lang, msg)`).
- **Distribution (spec §7.12):**
  - MIT licence, GitHub Releases, builds by GitHub Actions on `windows-latest`.
  - minisign private key held as an Actions secret.
  - Third-party actions pinned to full commit SHAs.

## Review Focus

1. **The exe folder is read-only, or the exe or new file is locked (antivirus, second process).**
   - Expected: the update is skipped or fails quietly, the target exe is untouched, and no `*.new.exe` is left behind. The next try respects the rate limit.
   - Tests: Task 3 (`second_rename_failure_restores_the_target`, `locked_update_is_busy_not_an_error`) and Task 4 (`read_only_folder_is_skipped_without_network`).
2. **Downgrade or replay.** An older signed release is served as "latest", or a valid signature carries another version's trusted comment.
   - Expected: rejected, nothing is written, and the state records a failed check.
   - Tests: Task 2 (`signature_for_another_version_is_rejected`) and Task 4 (`older_signed_release_is_not_installed`, `pending_version_is_not_downloaded_again`).
3. **Hostile or broken network.** Examples: a captive-portal HTML body, a truncated or oversized download, a redirect away from HTTPS, an asset URL on another host.
   - Expected: a failed check, nothing written, retry after 6 h.
   - Tests: Task 2 (`html_body_is_bad_json`, `asset_on_another_host_is_refused`), Task 4 (`truncated_exe_fails_signature`, `failure_retries_after_six_hours`) and Task 5 (`http_url_is_refused`, `read_capped_refuses_oversize`).
4. **UAC refused, or the elevated helper fails, while turning start-with-Windows on or off.**
   - Expected: the checkbox shows the real state again, a BM/EN notice appears, and no half state remains (task without Run entry, or Run entry without task). The next start fixes any half state.
   - Tests: Task 8 (`refused_uac_reverts_the_checkbox`, `half_state_is_reconciled_at_start`).
5. **Turning off or uninstalling while the indexer, or another user's Cari, runs from Program Files.**
   - Expected: the user's indexer is stopped first. The folder is removed, or its deletion is scheduled for reboot. Another user's task keeps the exe in place.
   - Tests: Task 7 (`off_keeps_the_exe_while_another_users_task_remains`, `exe_in_use_is_deleted_at_reboot`).

---

## File Structure

```
Cargo.toml                              [workspace.package] version; members crates/*
LICENSE                                 NEW MIT
about.toml, about.hbs                   NEW cargo-about config (third-party licences in releases)
keys/minisign.pub                       NEW public key (placeholder until owner step M1)
.github/workflows/ci.yml                NEW push/PR: fmt, clippy, test, release build checks
.github/workflows/release.yml           NEW tag v*: build, check, sign, draft release
scripts/check-exe.ps1                   NEW size + import check (local and CI)
scripts/semak-admin.ps1                 MODIFY: Plan 3 elevated tests
docs/manual-checklist-pelan-3.md        NEW owner steps and manual checks
crates/cari-core/src/persist.rs         MODIFY: remove_stale_tmp (carry M6)
crates/cari-core/src/i18n.rs            MODIFY: new Msg entries
crates/cari-fallback/src/lib.rs         MODIFY: cancel inside a listing (carry M7)
crates/cari-ntfs/src/volume.rs          MODIFY: cancel between MFT blocks (carry M7)
crates/cari-engine/src/load.rs          MODIFY: pass cancel to the scan; call remove_stale_tmp
crates/cari-update/src/                 NEW
  lib.rs        re-exports, UpdateError
  version.rs    Version
  release.rs    parse_latest
  verify.rs     verify_release, trusted_comment
  state.rs      UpdateState, is_due
  swap.rs       install, cleanup, dir_writable
  updater.rs    Fetch, UpdateConfig, run_check, embedded_config
  http.rs       [windows] WinHttp, split_https_url, read_capped
crates/cari-update/tests/data/          NEW test keypair + signed fixtures
crates/cari-win/src/install.rs          NEW installed_exe, is_installed_copy, install_dir_is_protected
crates/cari-win/src/secure_dir.rs       MODIFY: ProtectedDir::remove_all
crates/cari-ipc/src/pipe.rs             MODIFY: INSTALLED_EXE const → cari_win::install::installed_exe()
crates/cari-shell/src/autostart.rs      NEW Task Scheduler, Run entry, launch_indexer
crates/cari-shell/src/elevate.rs        MODIFY: run_elevated_and_wait
crates/cari-cli/src/autostart.rs        NEW elevated roles --autostart-on/--autostart-off/--uninstall
crates/cari-cli/src/main.rs             MODIFY: roles, --hidden, `buang` subcommand
crates/cari-cli/src/indexer.rs          MODIFY: update thread for the installed copy
crates/cari-ui/src/updates.rs           NEW update thread + notice
crates/cari-ui/src/{lib.rs,settings_view.rs,backend.rs}  MODIFY: autostart, uninstall, launch via task
```

---

### Task 1: Plan 2 carries M6 (stale temp files) and M7 (cancelled walk I/O)

**Files:**
- Modify: `crates/cari-core/src/persist.rs`, `crates/cari-fallback/src/lib.rs`, `crates/cari-ntfs/src/volume.rs` and `crates/cari-engine/src/load.rs`.
- Test: in-file `#[cfg(test)]` modules, plus `crates/cari-fallback/tests/walk.rs`.

**Interfaces:**
- Produces:

```rust
// cari-core::persist
/// Removes `index-XXXXXXXX.<pid>-<n>.tmp` files in `dir` left by other
/// processes: pid != own pid AND (`!is_alive(pid)` OR mtime older than STALE_TMP_AGE).
/// Never follows reparse points; returns how many were removed. Errors are ignored per file.
pub const STALE_TMP_AGE: Duration = Duration::from_secs(3600);
pub fn remove_stale_tmp(dir: &Path, is_alive: &dyn Fn(u32) -> bool, now: SystemTime) -> usize;
// cari-fallback
pub fn walk_with_progress(root: &Path, excluded: &[PathBuf], cancel: &AtomicBool,
                          progress: &(dyn Fn(usize) + Sync)) -> Vec<RawEntry>;
// called every WALK_CANCEL_EVERY entries; walk_cancellable = walk_with_progress(.., &|_| {})
pub const WALK_CANCEL_EVERY: usize = 1024;
// cari-ntfs
pub fn scan_mft_cancellable(&self, progress: &dyn Fn(u64, u64), cancel: &AtomicBool)
    -> Result<(Vec<RawEntry>, ScanStats), ScanError>; // new variant ScanError::Cancelled, checked before each block read;
                                                      // scan_mft_with_stats = scan_mft_cancellable(.., &AtomicBool::new(false))
```

- [ ] **Step 1: Failing tests.**
  - `stale_tmp_of_a_dead_process_is_removed`:
    - Files: `index-0000ABCD.4000000-1.tmp` (dead pid), `index-0000ABCD.<own pid>-1.tmp`, `index-0000ABCD.<live pid>-1.tmp` with fresh mtime, the same live-pid name with mtime 2 h old (use `File::set_modified`), and `index-0000ABCD.bin`.
    - Call with `is_alive = |p| p == live`.
    - Expect: only the dead-pid file and the old live-pid file are removed. The function returns 2. The `.bin` and own files remain.
  - `stale_tmp_ignores_other_names`: `notes.tmp` and `index-zz.tmp` stay.
  - `a_listing_stops_soon_after_cancel`:
    - A temp dir holding 10,000 empty files.
    - The `progress` closure sets `cancel` on its first call.
    - Expect: the result length < 2 × `WALK_CANCEL_EVERY` + 1.
  - `mft_scan_cancelled_before_a_block_is_read`:
    - Uses the existing synthetic `$MFT` scan support in `cari-ntfs` tests.
    - `cancel` is set in `progress` after the first block.
    - Expect: `Err(ScanError::Cancelled)`, and the reader thread has joined (no hang; the test finishes within 5 s).
- [ ] **Step 2: Run** `cargo test -p cari-core -p cari-fallback -p cari-ntfs`. Expected: FAIL (functions not defined).
- [ ] **Step 3: Implement.**
  - The walker checks `cancel` inside its `FindNextFileW` loop every `WALK_CANCEL_EVERY` entries, and before spawning a child directory.
  - `scan_with` takes `cancel`. It checks before each block and drops the reader channel so the reader thread exits.
  - `NtfsVolume`'s `VolumeSource::scan` in `load.rs` passes `ctl.cancel` through. Add `fn scan(&self, cancel: &AtomicBool)` to the trait and update the test fakes.
  - `load_all_at`, `load_all_also_reading` and the indexer's load call `remove_stale_tmp(dir, &cari_win::process_alive, SystemTime::now())` once per folder they read. Add `pub fn process_alive(pid: u32) -> bool` to `cari-win`: `OpenProcess(SYNCHRONIZE)` + `WaitForSingleObject(0) == WAIT_TIMEOUT`. An elevated process calls it only on its protected folder.
- [ ] **Step 4: Run** `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings`. Expected: PASS, 0 warnings.
- [ ] **Step 5: Commit** `carries: clean stale index temp files; cancel walks and MFT scans promptly`.

### Task 2: `cari-update` pure core: version, release JSON, signature

**Files:**
- Create: `crates/cari-update/{Cargo.toml,src/lib.rs,src/version.rs,src/release.rs,src/verify.rs}` and `crates/cari-update/tests/data/`. The data folder holds:
  - the test keypair `test.pub` and `test.key`;
  - fixtures: `payload.bin` (any 4 KiB); `payload-1.2.0.minisig` (trusted comment `cari 1.2.0 x86_64-pc-windows-gnu`); `payload-0.0.9.minisig` (comment `cari 0.0.9 x86_64-pc-windows-gnu`); `payload-other-key.minisig` (signed with a second throwaway key); `payload-legacy.minisig` (signed with `minisign -l`); `latest.json` (a trimmed real GitHub response with tag `v1.2.0`); `captive.html`.
- Modify: root `Cargo.toml`. Add `[workspace.package] version = "0.1.0"` and set `version.workspace = true` in every crate, so `env!("CARGO_PKG_VERSION")` is the same everywhere.

**Interfaces:**
- Produces:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version { pub major: u32, pub minor: u32, pub patch: u32 }
impl Version { pub fn parse(s: &str) -> Option<Version>; }   // "1.2.3" or "v1.2.3"; no pre-release/build suffix
impl Display for Version;                                     // "1.2.3"
pub const TARGET: &str = "x86_64-pc-windows-gnu";
pub fn trusted_comment(v: Version) -> String;                 // "cari 1.2.3 x86_64-pc-windows-gnu"
pub fn verify_release(exe: &[u8], sig: &str, public_key: &str, expected: Version) -> Result<(), UpdateError>;
    // public_key: full minisign .pub text (comment line + base64) or the bare base64 line
pub struct Release { pub version: Version, pub tag: String, pub exe_url: String, pub sig_url: String }
pub fn parse_latest(json: &[u8], repo: &str) -> Result<Release, UpdateError>;
#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    Network(String), Http(u16), TooLarge, BadJson(String), NoAsset(&'static str), BadUrl(String),
    BadKey, BadSignature(String), WrongComment { expected: String, got: String },
    Downgrade { offered: Version, have: Version }, Io(String),
}
```

  - `parse_latest` rules:
    - `draft` and `prerelease` must be false.
    - `tag_name` must parse as a `Version`.
    - Assets are matched by exact name `cari.exe` and `cari.exe.minisig`.
    - Each `browser_download_url` must start with `https://github.com/{repo}/releases/download/{tag_name}/`. `repo` is matched case-insensitively.
    - The `cari.exe` asset `size` must be ≤ 16 MiB.
- [ ] **Step 1: Make the fixtures.** Install minisign once: `winget install jedisct1.minisign --scope user`.
  - Create the keys: `minisign -G -W -p test.pub -s test.key`.
  - Sign: `minisign -S -s test.key -m payload.bin -x payload-1.2.0.minisig -t "cari 1.2.0 x86_64-pc-windows-gnu"`. Do the same for the other fixtures, including one signed with `minisign -l` (legacy) as `payload-legacy.minisig`.
  - In `tests/data/README.txt`, write that these keys are for tests only and are not the release key.
- [ ] **Step 2: Failing tests** (`#[cfg(test)]` in each module; fixtures via `include_bytes!`/`include_str!`):
  - `version_parse_cases`: `"1.2.3"` and `"v1.2.3"` → Some. `""`, `"1.2"`, `"1.2.3-rc1"`, `"1.2.3+x"`, `"a.b.c"` and `"1.2.99999999999"` → None. `Version::parse("1.10.0") > Version::parse("1.9.9")`.
  - `valid_signature_for_the_expected_version_passes`.
  - `signature_for_another_version_is_rejected`: `payload-0.0.9.minisig` with `expected = 1.2.0` → `WrongComment`.
  - `tampered_payload_is_rejected`: flip one byte → `BadSignature`.
  - `signature_from_another_key_is_rejected`.
  - `legacy_signature_is_rejected`: `payload-legacy.minisig` → `BadSignature`.
  - `placeholder_key_is_bad_key`: `"untrusted comment: placeholder\nNOT-A-KEY"` → `BadKey`.
  - `latest_json_parses`: tag `v1.2.0`, both URLs.
  - `html_body_is_bad_json`: `captive.html` → `BadJson`.
  - `draft_or_prerelease_is_refused`.
  - `missing_signature_asset_is_no_asset`.
  - `asset_on_another_host_is_refused`: the exe URL changed to `https://evil.example/cari.exe` → `BadUrl`.
  - `asset_of_another_tag_is_refused`.
- [ ] **Step 3: Run** `cargo test -p cari-update`. Expected: FAIL.
- [ ] **Step 4: Implement.** Dependencies: `minisign-verify = "0.2"`, `serde = { features = ["derive"] }`, `serde_json = "1"`, `thiserror = "2"`. `Display` of `UpdateError` is English (log only).
- [ ] **Step 5: Run** `cargo test -p cari-update`. Expected: PASS.
- [ ] **Step 6: Commit** `update: versions, release JSON and version-bound minisign verification`.

### Task 3: Atomic exe swap and leftover cleanup (`cari-update::swap`)

**Files:**
- Create: `crates/cari-update/src/swap.rs`.

**Interfaces:**
- Consumes: `UpdateError` (Task 2). Add the variant `Busy`.
- Produces:

```rust
/// Puts `bytes` at `target` (which may be a running exe). Holds `<dir>\<stem>.update.lock`
/// (share mode 0, FILE_FLAG_DELETE_ON_CLOSE) throughout; lock held elsewhere → Err(Busy).
/// Writes <stem>.new.exe (CREATE_NEW after removing a stale one), flushes (FlushFileBuffers),
/// then MoveFileExW(target → old, WRITE_THROUGH), MoveFileExW(new → target, WRITE_THROUGH).
/// old = <stem>.old.exe, or <stem>.old-<unix secs>.exe when that one cannot be deleted (in use).
/// If the second rename fails: rename old back to target, delete new, return the error.
pub fn install(target: &Path, bytes: &[u8]) -> Result<(), UpdateError>;
/// Removes <stem>.old*.exe and (only while holding the lock) <stem>.new.exe beside `target`;
/// never removes `target` itself; files in use are left for next time. Returns how many went.
pub fn cleanup(target: &Path) -> usize;
/// Whether a file can be created and deleted in `dir` (probe `<stem>.probe-<pid>.tmp`).
pub fn dir_writable(dir: &Path) -> bool;
#[cfg(test)] fn install_with(target: &Path, bytes: &[u8], rename: &dyn Fn(&Path, &Path) -> io::Result<()>) -> Result<(), UpdateError>;
```

- [ ] **Step 1: Failing tests** (temp dirs, unelevated):
  - `install_replaces_and_keeps_old`: the target holds `b"v1"`. After `install`, the target holds `b"v2"`, `<stem>.old.exe` holds `b"v1"`, and there is no `.new.exe`.
  - `install_over_a_running_exe`:
    - Copy `C:\Windows\System32\timeout.exe` to `t.exe` and start it with `/t 30 /nobreak`.
    - `install(t.exe, <bytes of where.exe>)` succeeds.
    - `t.exe` now holds the new bytes. The old image is still running, renamed to `t.old.exe`.
    - Kill the process afterwards.
  - `cleanup_removes_leftovers_but_not_in_use_ones`:
    - Run the previous scenario with the process still running.
    - `cleanup` leaves `t.old.exe` in place (it is in use) and returns 0.
    - After the kill, `cleanup` returns 1.
  - `second_rename_failure_restores_the_target`: with `install_with` and a rename that fails on its second call, the target still holds `b"v1"` and no `.new.exe` or `.old.exe` remains.
  - `locked_update_is_busy_not_an_error`: hold the lock file open with share mode 0 → `Err(Busy)`, and the target is unchanged.
  - `read_only_dir_is_not_writable`: deny the current user write on a temp dir with `icacls /deny`, then restore it in `Drop` → `dir_writable` is false.
  - `cleanup_never_deletes_the_target_named_like_old`: target `x.old.exe` → it stays.
- [ ] **Step 2: Run** `cargo test -p cari-update swap`. Expected: FAIL.
- [ ] **Step 3: Implement.** Use `windows` 0.62 (`Win32_Storage_FileSystem`, `Win32_Foundation`) for `CreateFileW`/`MoveFileExW`. Every call goes through a safe wrapper returning `io::Result`.
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit** `update: atomic exe swap with rollback and leftover cleanup`.

### Task 4: Update orchestration and rate-limit state (`cari-update::{state,updater}`)

**Files:**
- Create: `crates/cari-update/src/{state.rs,updater.rs}`.

**Interfaces:**
- Consumes: Tasks 2 and 3.
- Produces:

```rust
pub trait Fetch: Send + Sync { fn get(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, UpdateError>; }
pub const MAX_JSON: usize = 1 << 20; pub const MAX_EXE: usize = 16 << 20; pub const MAX_SIG: usize = 4096;
pub const CHECK_EVERY_S: i64 = 86_400; pub const RETRY_AFTER_FAIL_S: i64 = 21_600;
#[derive(Serialize, Deserialize, Default, Debug, Clone, PartialEq)]
pub struct UpdateState { pub last_check: Option<i64>, pub last_ok: bool, pub pending: Option<String> }
impl UpdateState {
    pub fn load(path: &Path) -> UpdateState;              // missing/garbage/>64 KiB → Default
    pub fn save(&self, path: &Path) -> io::Result<()>;    // tmp + rename
    pub fn is_due(&self, now: i64) -> bool;               // None → true; last > now+300 (clock moved back) → true;
                                                          // else now-last ≥ (last_ok ? CHECK_EVERY_S : RETRY_AFTER_FAIL_S)
    pub fn pending_version(&self) -> Option<Version>;
}
pub struct UpdateConfig { pub repo: String, pub public_key: String, pub current: Version,
                          pub target_exe: PathBuf, pub state_file: PathBuf }
#[derive(Debug, PartialEq)]
pub enum Outcome { NotDue, UpToDate, Installed(Version), Skipped(SkipReason), Failed(String) }
#[derive(Debug, PartialEq)]
pub enum SkipReason { NotWritable, Busy }
pub fn run_check(cfg: &UpdateConfig, fetch: &dyn Fetch, now: i64) -> Outcome;
/// The build's config: None when CARI_UPDATE_REPO was not set at compile time
/// (option_env!) or keys/minisign.pub does not decode as a minisign public key.
pub fn embedded_config(target_exe: PathBuf, state_file: PathBuf) -> Option<UpdateConfig>;
pub const API_BASE: &str = "https://api.github.com/repos/";  // + repo + "/releases/latest"
```

  - **`run_check` order:**
    1. Not due → `NotDue`, with no fetch.
    2. `!dir_writable(target dir)` → `Skipped(NotWritable)`, with no fetch. Save `last_check = now` and `last_ok = true`, so the skip is logged once a day.
    3. Fetch the JSON → `parse_latest`.
    4. Compute `have = max(current, pending)`. A release version ≤ `have` → `UpToDate`.
    5. Fetch the signature, then the exe. Then `verify_release` and `install`.
    6. On success: `pending = Some(version)` → `Installed`.
    - Every exit after step 2 saves `last_check = now`, with `last_ok` false on any error. `Busy` is saved as not ok.
  - The `Failed(String)` text is the `UpdateError` display. The caller logs it.
- [ ] **Step 1: Failing tests.**
  - Setup:
    - A `FakeFetch` (a map from URL to body, with a call counter).
    - The Task 2 fixtures (test key and `payload.bin` as the "exe").
    - `current = 1.1.0`.
    - The target is a temp file.
  - `newer_signed_release_is_installed`: `Installed(1.2.0)`. The target holds `payload.bin`, and the state has `pending = "1.2.0"` and `last_ok`.
  - `not_due_makes_no_request`: calls == 0.
  - `read_only_folder_is_skipped_without_network`: calls == 0 → `Skipped(NotWritable)`.
  - `older_signed_release_is_not_installed`: `current = 1.3.0` → `UpToDate`, and the target is unchanged.
  - `pending_version_is_not_downloaded_again`: `pending = "1.2.0"` and `current = 1.1.0` → `UpToDate` after only the JSON call.
  - `truncated_exe_fails_signature`: the body is cut in half → `Failed`, the target is unchanged, and `last_ok` is false.
  - `failure_retries_after_six_hours`: after a `Failed`, `is_due(now + 6 h − 1)` is false and `is_due(now + 6 h)` is true. After an `UpToDate`, it is due only at 24 h.
  - `clock_moved_back_is_due`.
  - `garbage_state_file_means_due`.
  - `embedded_config_is_none_in_a_dev_build`: `CARI_UPDATE_REPO` is unset in tests, and the placeholder key is committed (Task 5).
- [ ] **Step 2: Run** `cargo test -p cari-update`. Expected: FAIL.
- [ ] **Step 3: Implement.** Add `toml` 0.9 for the state, with the same features as `cari-engine`.
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit** `update: rate-limited check, verify and install flow`.

### Task 5: WinHTTP fetcher and embedded key (`cari-update::http`)

**Files:**
- Create: `crates/cari-update/src/http.rs` and `keys/minisign.pub`. The key file is a placeholder: `untrusted comment: placeholder - replaced by owner step M1` + `PLACEHOLDER`.
- Modify: `crates/cari-update/Cargo.toml`, adding `windows = { version = "0.62", features = ["Win32_Foundation", "Win32_Networking_WinHttp"] }`.

**Interfaces:**
- Consumes: the `Fetch` trait (Task 4).
- Produces:

```rust
pub const USER_AGENT: &str = "cari-update";
/// https only; no userinfo; port absent or 443; host [a-z0-9.-]+ (ASCII, lowercased); returns (host, path_and_query).
pub fn split_https_url(url: &str) -> Result<(String, String), UpdateError>;
/// Reads at most `max` bytes; one byte more → TooLarge.
pub fn read_capped(r: &mut dyn Read, max: usize) -> Result<Vec<u8>, UpdateError>;
pub struct WinHttp;
impl Fetch for WinHttp { /* GET; status must be 200 after redirects, else Http(code) */ }
```

  - **WinHTTP setup:**
    - `WinHttpOpen(USER_AGENT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY)`.
    - Timeouts: resolve and connect 10 s, send and receive 30 s.
    - `WINHTTP_OPTION_SECURE_PROTOCOLS` = TLS 1.2 | TLS 1.3.
    - `WINHTTP_OPTION_REDIRECT_POLICY` = `DISALLOW_HTTPS_TO_HTTP`.
    - `WINHTTP_OPTION_DISABLE_FEATURE` = `COOKIES | AUTHENTICATION`.
    - Request flag `WINHTTP_FLAG_SECURE`.
  - **Headers:** only `Accept: application/vnd.github+json` (JSON) or `application/octet-stream` (assets).
  - **Certificates:** errors are never ignored.
  - **Size:** a `Content-Length` over `max` is refused before the body is read.
  - **Handles:** closed by a `Drop` guard.
- [ ] **Step 1: Failing tests.**
  - `http_url_is_refused`: `http://api.github.com/x` → `BadUrl`.
  - `url_with_userinfo_or_port_is_refused`: `https://a@b/x` and `https://h:8443/x` → `BadUrl`.
  - `split_keeps_path_and_query`.
  - `read_capped_refuses_oversize`: 11 bytes with max 10 → `TooLarge`; 10 bytes → Ok.
  - `#[ignore = "network"] live_fetch_github_latest`: `WinHttp.get("https://api.github.com/repos/jedisct1/minisign/releases/latest", MAX_JSON)` → `parse_latest(.., "jedisct1/minisign")` reaches the asset check (`NoAsset("cari.exe")`). This proves TLS, JSON and the User-Agent.
- [ ] **Step 2: Run** `cargo test -p cari-update http`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test -p cari-update` and `cargo test -p cari-update -- --ignored live_fetch` (the implementer has network). Expected: PASS. Then run `cargo build --release` and `scripts/check-exe.ps1`: create the script now (a size check plus an `objdump -p` DLL check per Global Constraints; exit 1 on failure). Record the size in the report.
- [ ] **Step 5: Commit** `update: WinHTTP HTTPS fetcher with caps and no identifying data`.

### Task 6: Install folder, Task Scheduler task, Run entry, launch via task

**Files:**
- Create: `crates/cari-win/src/install.rs` and `crates/cari-shell/src/autostart.rs`.
- Modify: `crates/cari-ipc/src/pipe.rs` (`INSTALLED_EXE` → `cari_win::install::installed_exe()`, with `C:\Program Files\Cari\cari.exe` as the fallback on error), `crates/cari-shell/src/elevate.rs`, and both `Cargo.toml`s. The new features are `Win32_System_TaskScheduler`, `Win32_System_Variant`, `Win32_System_Ole` for `cari-shell`, and `Win32_UI_Shell` for `cari-win`.

**Interfaces:**
- Produces:

```rust
// cari-win::install
pub fn installed_exe() -> io::Result<PathBuf>;          // SHGetKnownFolderPath(FOLDERID_ProgramFiles)\Cari\cari.exe
pub fn is_installed_copy(exe: &Path) -> bool;           // full long-path compare, case-insensitive
pub fn install_dir_is_protected(dir: &Path) -> io::Result<bool>; // not a reparse point; owner ∈ {BA, SY, TrustedInstaller};
                                                                 // dacl_allows_only_admins(sddl)
/// No allow ACE granting any of WRITE_DATA|APPEND_DATA|WRITE_EA|WRITE_ATTRIBUTES|DELETE|DELETE_CHILD|
/// WRITE_DAC|WRITE_OWNER|GENERIC_WRITE|GENERIC_ALL (or FA/FW/GA/GW/WD/WO/SD/DC) to a SID other than
/// S-1-5-32-544, S-1-5-18, S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464, or
/// S-1-3-0 when inherit-only. Unparsable → false.
pub fn dacl_allows_only_admins(sddl: &str) -> bool;
// cari-shell::autostart
pub const TASK_FOLDER: &str = r"\Cari";
pub fn task_path(sid: &str) -> String;                  // \Cari\<sid>
pub fn task_xml(sid: &str, exe: &Path) -> String;       // see below
pub fn register_task(sid: &str, exe: &Path) -> io::Result<()>;  // elevated; TASK_CREATE_OR_UPDATE, TASK_LOGON_INTERACTIVE_TOKEN,
                                                                // sddl "D:P(A;;FA;;;BA)(A;;FA;;;SY)(A;;FRFX;;;<sid>)"
pub fn delete_task(sid: &str) -> io::Result<bool>;      // true = \Cari now holds no task (folder deleted too)
pub fn task_registered(sid: &str) -> bool;
pub fn run_task(sid: &str) -> io::Result<bool>;         // IRegisteredTask::Run; false = not registered
pub const RUN_VALUE: &str = "Cari";
pub fn run_command(exe: &Path) -> String;               // "\"<exe>\" --hidden"
pub fn set_run_entry(exe: &Path) -> io::Result<()>;     // HKCU\Software\Microsoft\Windows\CurrentVersion\Run
pub fn remove_run_entry() -> io::Result<()>;            // absent → Ok
pub fn run_entry() -> Option<String>;
/// The task when registered for the current user (no UAC), else launch_indexer_elevated().
pub fn launch_indexer() -> io::Result<LaunchOutcome>;
fn launch_with(task: &dyn Fn() -> io::Result<bool>, runas: &dyn Fn() -> io::Result<LaunchOutcome>) -> io::Result<LaunchOutcome>;
// cari-shell::elevate
pub enum ElevatedRun { Exited(u32), Refused, TimedOut }
pub fn run_elevated_and_wait(args: &str, timeout: Duration) -> io::Result<ElevatedRun>; // runas current exe, SW_HIDE
```

  - **`task_xml`:**
    - Task Scheduler schema 1.4.
    - `RegistrationInfo/Description`: `Cari: pengindeks fail / file indexer`.
    - `LogonTrigger` with `UserId` = sid.
    - `Principal`: `UserId` = sid, `LogonType` = `InteractiveToken`, `RunLevel` = `HighestAvailable`.
    - `Settings`:
      - `MultipleInstancesPolicy` = `IgnoreNew`;
      - `DisallowStartIfOnBatteries` = false and `StopIfGoingOnBatteries` = false;
      - `ExecutionTimeLimit` = `PT0S`;
      - `Priority` = 6;
      - `AllowHardTerminate` = true.
    - `Exec`: `Command` = the exe path XML-escaped, `Arguments` = `--indexer`.
  - **COM:** initialised MTA on the calling thread (the helper and launch threads are not the UI thread).
- [ ] **Step 1: Failing tests.**
  - `task_xml_has_logon_trigger_highest_and_exe`: parse with `contains` checks for each element above. A path with `&` is escaped.
  - `dacl_cases`:
    - Program Files' real SDDL (from `(Get-Acl $env:ProgramFiles).Sddl`, pasted as a literal) → true.
    - The same with `(A;OICI;FA;;;BU)` added → false.
    - `(A;OICI;0x1200a9;;;BU)` (read and execute) → true.
    - `(A;OICIIO;FA;;;CO)` → true.
    - Garbage → false.
  - `installed_exe_is_under_program_files`: ends with `\Cari\cari.exe`, and its parent's parent equals `%ProgramFiles%`.
  - `is_installed_copy_ignores_case_and_8dot3`: compare against `GetShortPathNameW` of a created temp path, using a temp-dir variant `is_same_file_path(a, b)` that `is_installed_copy` uses.
  - `run_entry_roundtrip`: through the seam `set_run_entry_named(name, exe)`, `remove_run_entry_named`, `run_entry_named`, with name `CariTest-<pid>`. Always removed.
  - `unregistered_task_is_not_run`: `run_task("S-1-5-21-1-2-3-999")` → `Ok(false)`, and `task_registered` is false.
  - `launch_prefers_the_task`: `launch_with` with task → `Ok(true)` gives `Started` without calling runas. With task → `Ok(false)`, runas is called once.
  - `#[ignore = "elevated"] register_run_delete_roundtrip`:
    - Register `\Cari\<own sid>` with exe `C:\Windows\System32\cmd.exe` (args replaced by a test seam to `/c exit 0`).
    - `task_registered`, then `run_task` → true, then `delete_task` → true, and `\Cari` is gone.
  - `#[ignore = "elevated"] fresh_install_dir_is_protected`: create `%ProgramFiles%\CariTest-<pid>` → `install_dir_is_protected` is true; remove it.
- [ ] **Step 2: Run** `cargo test -p cari-win -p cari-shell -p cari-ipc`. Expected: FAIL.
- [ ] **Step 3: Implement.** The UI backend's real `BackendDeps::launch_indexer_elevated` now points to `cari_shell::autostart::launch_indexer`. The field name stays; update its doc comment.
- [ ] **Step 4: Run** `cargo test --workspace`. Expected: PASS. Run the two ignored tests elevated if the implementer's shell is elevated; otherwise list them for `semak-admin.ps1` (Task 10).
- [ ] **Step 5: Commit** `autostart: install folder checks, per-user logon task, Run entry, launch via task`.

### Task 7: Elevated roles `--autostart-on`, `--autostart-off`, `--uninstall`, and `cari buang`

**Files:**
- Create: `crates/cari-cli/src/autostart.rs`.
- Modify:
  - `crates/cari-cli/src/main.rs`;
  - `crates/cari-cli/src/remote.rs` (move the stop logic behind `cari henti` into a function);
  - `crates/cari-win/src/secure_dir.rs`;
  - `crates/cari-core/src/i18n.rs`;
  - `crates/cari-cli/Cargo.toml` (add `cari-shell` and `cari-update`).
- Test: `crates/cari-cli/tests/autostart.rs` and in-file units.

**Interfaces:**
- Consumes: Task 6, `cari_update::swap::{install, cleanup}`, `cari_cli::hooks::{drop_test_hooks, protected_dir}`, `cari_engine::paths::{data_dir, fatal_line, USER_LOG_FILE}`, `cari_win::userfile::append_line_no_follow`.
- Produces:

```rust
// cari-cli::remote
pub fn stop_running_indexer(wait: Duration) -> io::Result<bool>; // true = one was running and stopped
// cari-win::secure_dir
impl ProtectedDir { pub fn remove_all(self) -> io::Result<()>; } // deletes children by path under the pinned
    // handle (no reparse following), then the folder via FileDispositionInfoEx on a handle opened with DELETE
// cari-cli::autostart
pub fn run_autostart_on() -> i32;   // exit 0 ok, 2 failed (reason via fatal_line), 3 not elevated
pub fn run_autostart_off() -> i32;
pub fn run_uninstall() -> i32;      // off + remove the protected <data>\indexer folder
pub trait TaskStore { fn register(&self, sid: &str, exe: &Path) -> io::Result<()>;
                      fn delete(&self, sid: &str) -> io::Result<bool>; fn run(&self, sid: &str) -> io::Result<bool>; }
pub enum DirRemoval { Removed, AtReboot, Kept }
pub struct OffDeps<'a> { pub stop: &'a dyn Fn() -> io::Result<bool>,
                         pub delete_at_reboot: &'a dyn Fn(&Path) -> io::Result<()> } // MoveFileExW(.., NULL, DELAY_UNTIL_REBOOT)
pub struct OnDeps<'a> { pub stop: &'a dyn Fn() -> io::Result<bool>,
                        pub protected: &'a dyn Fn(&Path) -> io::Result<bool> }    // install_dir_is_protected
pub fn turn_off(sid: &str, tasks: &dyn TaskStore, install_dir: &Path, deps: &OffDeps) -> io::Result<DirRemoval>;
pub fn turn_on(sid: &str, src_exe: &Path, tasks: &dyn TaskStore, install_dir: &Path, deps: &OnDeps) -> io::Result<()>;
```

  - **`turn_on`:**
    1. Create the install dir if missing. If it exists and `!install_dir_is_protected` → error ("folder has unsafe permissions; delete it as administrator"). The check runs again after creating it.
    2. Read `src_exe` into memory through a handle opened with `FILE_SHARE_READ` only (no write or delete sharing) that refuses reparse points (`FILE_FLAG_OPEN_REPARSE_POINT` + attribute check). Max 16 MiB.
    3. If the source is the installed copy itself, skip the copy. Otherwise `swap::install(<dir>\cari.exe, bytes)`, then `swap::cleanup`.
    4. `register` the task.
    5. `stop()` the user's running indexer (the portable one).
    6. `run` the task.
    - Never copy `cari.portable`.
  - **`turn_off`:**
    1. `stop()`.
    2. `delete` the task.
    3. If the `\Cari` folder is now empty of tasks, delete the install dir's files. A file in use → `MoveFileExW(.., NULL, MOVEFILE_DELAY_UNTIL_REBOOT)` for that file and the dir → `AtReboot`.
    4. If other users' tasks remain → `Kept`.
  - **The roles:**
    - Each calls `drop_test_hooks(true)` first and checks `is_elevated()`.
    - The SID comes from `cari_win::current_user_sid()`.
    - On error, append `fatal_line(pid, reason)` to `<data>\cari-indexer-user.log` with `append_line_no_follow`.
    - `run_uninstall` = `turn_off`, then `protected_dir(data_dir, sid)?.remove_all()`.
  - **`cari buang` / `cari uninstall` (CLI, never UAC):**
    - Not elevated: remove the HKCU Run entry. If the task or the protected folder still exists, print `Msg::UninstallNeedsAdmin` ("run `cari buang` from an administrator terminal to remove the task, Program Files copy and protected index folder") and exit 2; otherwise exit 0.
    - Elevated: `run_uninstall` + remove the Run entry, print `Msg::UninstallDone` naming the data folder the user may delete, exit 0.
  - **New `Msg` entries (BM/EN):** `UninstallNeedsAdmin`, `UninstallDone` (`{dir}`), `AutostartUnsafeDir` (`{dir}`), `AutostartNotElevated`.
  - **`main.rs`:** add the role arguments `--autostart-on`, `--autostart-off` and `--uninstall`, matched like `--indexer`.
- [ ] **Step 1: Failing tests** (with a fake `TaskStore` and temp dirs standing in for Program Files; `stop` is a counting closure):
  - `turn_on_copies_registers_stops_then_runs`: call order is register → stop → run, and the copied bytes equal the source.
  - `turn_on_refuses_an_unprotected_existing_dir`: `OnDeps::protected` returns `Ok(false)` → error `AutostartUnsafeDir`, and nothing is registered.
  - `turn_on_from_the_installed_copy_does_not_copy`.
  - `off_keeps_the_exe_while_another_users_task_remains`: `delete` → `Ok(false)` → `Kept`, and the exe still exists.
  - `exe_in_use_is_deleted_at_reboot`: a running copy (the Task 3 `timeout.exe` trick) in the dir → `AtReboot`. `OffDeps::delete_at_reboot` records the paths instead of calling the API, so the test needs no admin rights. The recorded paths are the exe, then the dir.
  - `roles_refuse_when_not_elevated`: spawn `cari --autostart-on` unelevated → exit 3, and the user log holds a FATAL line.
  - `buang_unelevated_removes_run_entry_only`: with `CARI_RUN_VALUE` set to a test value name, a hidden test hook honoured by `run_entry*` only in debug builds and dropped by `drop_test_hooks` → the Run value is gone, and the exit is 0 when nothing else exists.
  - `remove_all_deletes_a_protected_dir` (`#[ignore = "elevated"]`, in `secure_dir.rs`).
  - `msg_bm_en` for the new entries.
- [ ] **Step 2: Run** `cargo test -p cari-cli -p cari-win`. Expected: FAIL.
- [ ] **Step 3: Implement.** Add `CARI_RUN_VALUE` to the list in `drop_test_hooks`.
- [ ] **Step 4: Run** `cargo test --workspace`. Expected: PASS.
- [ ] **Step 5: Commit** `autostart: elevated on/off/uninstall roles and cari buang`.

### Task 8: UI wiring: start with Windows, uninstall, `--hidden`, portable self-update

**Files:**
- Create: `crates/cari-ui/src/updates.rs`.
- Modify: `crates/cari-ui/src/{lib.rs,settings_view.rs}`, `crates/cari-cli/src/main.rs`, `crates/cari-core/src/i18n.rs` and `crates/cari-ui/Cargo.toml` (add `cari-update`).

**Interfaces:**
- Consumes: `run_elevated_and_wait`, `autostart::{task_registered, set_run_entry, remove_run_entry, run_entry}`, `install::{installed_exe, is_installed_copy}`, `is_admin_member`, `cari_update::{run_check, embedded_config, swap::cleanup, http::WinHttp, UpdateState}`.
- Produces:

```rust
pub struct UiOptions { pub lang: Lang, pub start_hidden: bool }      // --hidden: tray only, no window at start
pub struct AutostartDeps {                                           // injected; real fns in production
    pub run_elevated: fn(&str, Duration) -> io::Result<ElevatedRun>,
    pub task_registered: fn(&str) -> bool,
    pub set_run: fn(&Path) -> io::Result<()>, pub remove_run: fn() -> io::Result<()>,
    pub run_entry: fn() -> Option<String>, pub is_admin: fn() -> bool,
}
pub enum AutostartJob { On, Off, Uninstall }
pub enum AutostartDone { Ok(AutostartJob), Refused(AutostartJob), Failed(AutostartJob, String) }
/// At start: the real state wins. task && run → true; task && !run → re-add Run (no UAC) → true;
/// !task && run → remove Run → false. Returns the value to store in settings.start_with_windows.
pub fn reconcile_autostart(sid: &str, deps: &AutostartDeps, installed: &Path) -> bool;
// updates.rs
pub enum UpdateSource { SelfUpdate(UpdateConfig), InstalledByIndexer { state_file: PathBuf } }
pub fn update_source(exe: &Path, data_dir: &Path) -> Option<UpdateSource>;
    // installed copy → InstalledByIndexer{<indexer_dir(data_dir)>\update-state.toml}; else embedded_config(exe,
    // <data>\update-state.toml).map(SelfUpdate); None in a dev build
pub struct UpdateThread; // stops on drop (channel close), joins ≤ 1 s
pub fn start(src: UpdateSource, enabled: Arc<AtomicBool>, current: Version, fetch: Box<dyn Fetch>,
             notify: Box<dyn Fn(Version) + Send>, first_after: Duration /* 120 s */, every: Duration /* 1 h */) -> UpdateThread;
```

  - **Self-update:** each tick, if `enabled` → `run_check(.., now)`. Log every outcome except `NotDue` (`Skipped(NotWritable)` at Info). `Installed(v)` → `notify(v)`.
  - **Installed by the indexer:** each tick, read the state file; `pending_version() > current` → `notify(v)` once. No network at all.
  - **`notify`:** sets the status-line notice `Msg::UiUpdated` = `Dikemas kini ke {version} · mula semula untuk guna` / `Updated to {version} · restart to use it`. It is shown in the status line until the window is next hidden. No dialog.
  - **Leftovers:** `swap::cleanup(current_exe)` runs once at UI start, before the update thread.
  - **Settings view:**
    - The start-with-Windows checkbox is disabled when `!is_admin()`, with the hint `Msg::UiAutostartNeedsAdmin`.
    - A button `Msg::UiUninstall` ("Buang Cari dari komputer ini" / "Remove Cari from this computer") arms on the first click (the label changes to `Msg::UiUninstallConfirm` for 5 s) and runs on the second.
  - **`save_settings`:**
    - If `start_with_windows` changed: save every other field now, keeping the old value for this one, then queue `AutostartJob` on a helper thread: `run_elevated("--autostart-on" | "--autostart-off", 120 s)`.
    - On `Exited(0)`: `set_run(installed_exe)` or `remove_run()`, set and save `start_with_windows`, and show `Msg::UiAutostartOn` / `Msg::UiAutostartOff`.
    - On `Refused`: notice `Msg::UiLaunchRefused` (existing) and keep the old value.
    - On another exit or an error: notice `Msg::UiAutostartFailed` (`{detail}`) with the FATAL reason from the user log (the existing `find_fatal`), and keep the old value.
  - **Uninstall:**
    - `Exited(0)` → `remove_run()`, then the settings view shows `Msg::UiUninstalled` (`{dir}` = the data folder) with buttons "Buka folder" (`cari_shell::open`) and "Keluar". "Keluar" exits like the tray Exit.
    - Failure → as above.
  - **`main.rs`:** `(Some("--hidden"), None)` → `ui(lang, start_hidden = true)`. The window starts hidden and the tray icon is shown.
  - **Start-up reconcile:** `reconcile_autostart` runs and its result is saved if it differs.
- [ ] **Step 1: Failing tests** (pure, with `AutostartDeps` fakes and a `FakeFetch`):
  - `refused_uac_reverts_the_checkbox`: a draft with `start_with_windows` toggled → `Refused` → the settings keep false, and the notice is the refused text in BM and EN.
  - `failed_helper_shows_the_reason`: `Exited(2)`, with a user log holding `fatal_line(pid, "boom")` → the notice contains "boom".
  - `success_writes_the_run_entry_and_saves`: `set_run` is called with the installed exe, and `settings.toml` has `start_with_windows = true`.
  - `half_state_is_reconciled_at_start`: three cases (task only, Run only, both) → Run re-added, Run removed, true.
  - `autostart_disabled_for_non_admins`: `SettingsDraft` built with `is_admin = false` → the checkbox is not editable (render with `egui::Context::run` and check `ui.is_enabled` through a test helper), or test a pure `fn autostart_editable(is_admin) -> bool`.
  - `uninstall_needs_two_clicks`: the first click arms and nothing runs; the second click within 5 s runs `Uninstall`; a second click after 5 s only re-arms.
  - `self_update_notifies_once`: the thread with `first_after = 0` and `every = 50 ms` against the Task 4 fixtures → `notify(1.2.0)` is called once over 3 ticks (the later ticks are `NotDue`).
  - `disabled_updates_make_no_request`: `enabled = false` → calls == 0.
  - `installed_copy_reads_state_without_network`: `UpdateSource::InstalledByIndexer` with `pending = "9.9.9"` → notify(9.9.9), and fetch calls == 0.
  - `update_source_is_none_in_dev_build`.
  - `hidden_start_shows_no_window`: extend the `CARI_UI_SMOKE` test. `cari --hidden` with `CARI_UI_SMOKE=1` exits 0, and the smoke hook reports `visible=false` on stdout (debug builds only).
- [ ] **Step 2: Run** `cargo test -p cari-ui -p cari-cli`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --workspace`, `cargo build --release` and `scripts/check-exe.ps1`. Expected: PASS, ≤ 10 MB, msvcrt only. Record the size.
- [ ] **Step 5: Commit** `ui: start with Windows, uninstall, hidden start, portable self-update`.

### Task 9: Indexer updates the installed copy

**Files:**
- Modify: `crates/cari-cli/src/indexer.rs` and `crates/cari-cli/tests/indexer.rs`.

**Interfaces:**
- Consumes: `cari_update::{run_check, embedded_config, swap::cleanup, http::WinHttp}`, `install::{is_installed_copy, install_dir_is_protected}`, `Settings::load`, and the indexer's `ProtectedDir`.
- Produces:
  - `fn update_plan(exe: &Path, elevated: bool, protected: &dyn Fn(&Path) -> io::Result<bool>) -> Option<PathBuf>`. It returns the target exe only when all of these hold: elevated, `is_installed_copy(exe)`, and the install dir is protected. Otherwise `None`: the UI handles portable copies.
  - **The update thread:**
    - Same timings as Task 8 (first check at 120 s, then hourly).
    - Each tick re-reads `settings.toml` only for `auto_update` (opt-out; a missing or invalid file means `true`, the default).
    - It checks `install_dir_is_protected` again before every `run_check`.
    - State file: `<protected indexer dir>\update-state.toml`. The UI reads it (user has read access).
    - Fetcher: `WinHttp`.
    - Every outcome except `NotDue` is logged to the indexer log.
    - The running indexer is not restarted: the new copy runs at the next logon, or when the UI next starts the task.
    - The thread stops with the indexer (same stop flag as `Live`).
  - **Leftovers:** at indexer start, when `update_plan` is Some, call `swap::cleanup(exe)`.
- [ ] **Step 1: Failing tests.**
  - `update_plan_cases`, a table:
    - not elevated → None;
    - elevated, but the exe is not the installed copy → None;
    - installed copy, but the dir is not protected → None;
    - all hold → Some.
    - Use a seam `update_plan_with(exe, elevated, is_installed: &dyn Fn(&Path)->bool, protected)`.
  - `opt_out_is_read_from_settings_each_tick`: with a `FakeFetch` and a temp state file, `auto_update = false` written between ticks → no fetch after the change.
  - `indexer_from_portable_path_never_checks`: spawn the built `cari --indexer` with the test hooks. Its log after start contains no `update` line. Match the log tag `update:` that the thread uses.
- [ ] **Step 2: Run** `cargo test -p cari-cli`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --workspace`. Expected: PASS.
- [ ] **Step 5: Commit** `indexer: verified silent update of the Program Files copy`.

### Task 10: Licence, CI, signed releases, README, owner checklist

**Files:**
- Create:
  - `LICENSE` (MIT, `Copyright (c) 2026 Dr Hariz`);
  - `about.toml` and `about.hbs`;
  - `.github/workflows/ci.yml` and `.github/workflows/release.yml`;
  - `docs/manual-checklist-pelan-3.md`.
- Modify: `scripts/semak-admin.ps1` and `README.md` (BM and EN).

**Workflow decisions:**
- **Both workflows:**
  - `runs-on: windows-latest`, `defaults: run: shell: pwsh`, `permissions: contents: read` (release: `contents: write` on the publishing job only).
  - Every `uses:` is pinned to a full 40-character commit SHA with the version in a comment. Look the SHAs up at implementation time with `gh api repos/<owner>/<action>/commits/<tag> --jq .sha`.
- **MinGW on `windows-latest`:**
  - `msys2/setup-msys2` with `msystem: MINGW64`, `update: false`, `install: mingw-w64-x86_64-binutils`, `path-type: inherit`, and `id: msys2`.
  - Then append `${{ steps.msys2.outputs.msys2-location }}\mingw64\bin` to `$env:GITHUB_PATH`.
  - Then `dlltool --version` and `as --version`, so the job fails early when binutils is missing.
  - Only binutils is installed: rustc links with its bundled self-contained linker (`link-self-contained=yes`), so the exe stays on msvcrt.
- **Rust:** `rustup show` installs the `stable-x86_64-pc-windows-gnu` toolchain from `rust-toolchain.toml`. Add `rustup component add clippy rustfmt`. Cache with `Swatinem/rust-cache` (pinned).
- **`ci.yml`** (on push to `main` and pull requests):
  - `cargo fmt --all --check`;
  - `cargo clippy --workspace --all-targets --locked -- -D warnings`;
  - `cargo test --workspace --locked`;
  - `cargo build --release --locked`;
  - `scripts/check-exe.ps1 target\release\cari.exe`.
  - Runner limits: if a test cannot work on the runner (no desktop OpenGL for the UI smoke test, no interactive clipboard), skip it only when `GITHUB_ACTIONS == "true"`, print `skipped on CI: <reason>`, and list it in README. Mark only tests that were seen to fail on the runner. Every skipped test must still run locally.
- **`release.yml`** (on push of tags `v*`):
  - Job `build` (no secrets):
    - check that the tag equals `v` + the workspace version (`cargo metadata --format-version 1 --no-deps`); fail otherwise;
    - build release with `CARI_UPDATE_REPO: ${{ github.repository }}` in `env`;
    - `scripts/check-exe.ps1`;
    - `cargo about generate about.hbs -o THIRD_PARTY_LICENSES.html`, with `cargo-about` installed `--locked`, version pinned at implementation time;
    - SHA256 of `cari.exe` into `SHA256SUMS.txt`;
    - upload the artifact.
  - Job `sign-and-draft`:
    - `needs: build`, `environment: release` (a protected environment: the owner approves; only tags `v*`), `permissions: contents: write`.
    - Download the artifact.
    - Download the minisign Windows zip from `https://github.com/jedisct1/minisign/releases/download/0.12/minisign-0.12-win64.zip`, check its SHA256 against a value pinned in the workflow (recorded at implementation time), and unzip it.
    - Write `${{ secrets.MINISIGN_SECRET_KEY }}` to `$env:RUNNER_TEMP\minisign.key`.
    - `minisign -S -s <key> -m cari.exe -x cari.exe.minisig -t "cari <ver> x86_64-pc-windows-gnu"`.
    - Delete the key file in an `always()` step.
    - Verify with `minisign -V -p keys/minisign.pub -m cari.exe`. This fails if the committed public key does not match the secret, or is still the placeholder.
    - `gh release create $tag --draft --verify-tag --generate-notes cari.exe cari.exe.minisig SHA256SUMS.txt THIRD_PARTY_LICENSES.html` with `GH_TOKEN: ${{ github.token }}`.
  - Draft releases are not served by `releases/latest`. The owner publishes the draft after the manual check, and only then does auto-update see it.
- **`about.toml` accepted licences:** `MIT`, `Apache-2.0`, `Apache-2.0 WITH LLVM-exception`, `BSD-2-Clause`, `BSD-3-Clause`, `ISC`, `Zlib`, `Unicode-3.0`, `BSL-1.0`, `OFL-1.1`, `Ubuntu-font-1.0`, `MPL-2.0`. If `cargo about` reports any other licence, stop and report it; do not add it silently.

- [ ] **Step 1:** Write `LICENSE`, `about.toml`/`about.hbs` and both workflows. Run `cargo about generate about.hbs -o target\tpl.html` locally. Expected: exit 0.
- [ ] **Step 2:** Validate the workflows. Run `actionlint` if available (`winget install rhysd.actionlint`), otherwise parse them with PowerShell `ConvertFrom-Yaml` from the `powershell-yaml` module. Expected: 0 errors. Check that every `uses:` line matches `@[0-9a-f]{40}`, with `Select-String`.
- [ ] **Step 3:** Run the CI commands locally exactly as the workflow does, from a fresh shell where only WinLibs binutils is on PATH. Expected: all green and the exe check passes.
- [ ] **Step 4:** Add to `scripts/semak-admin.ps1` the elevated ignored tests from Tasks 6 and 7 (`cargo test -p cari-shell -- --ignored register_run_delete_roundtrip fresh_install_dir_is_protected`, `cargo test -p cari-win -- --ignored remove_all_deletes_a_protected_dir`). Run the PowerShell parser on it. Expected: 0 errors.
- [ ] **Step 5: README** (BM and EN). Add:
  - "Mula bersama Windows" / "Start with Windows" (what it installs, the one UAC, how to turn it off);
  - "Kemas kini" / "Updates" (daily, signed, opt-out, what is sent: one HTTPS GET to api.github.com with User-Agent `cari-update`, nothing else);
  - "Buang" / "Uninstall" (the button, `cari buang`, then delete `%LOCALAPPDATA%\Cari` or the portable folder yourself);
  - "Sahkan muat turun" / "Verify a download": `minisign -Vm cari.exe -P <key from keys/minisign.pub>`;
  - the SmartScreen note (spec §5);
  - the licence;
  - the CI-skipped tests.
- [ ] **Step 6: `docs/manual-checklist-pelan-3.md`.** Owner steps, each with exact commands and the expected result:
  - **M1 Keypair:**
    - `winget install jedisct1.minisign`, then `minisign -G -W -p keys\minisign.pub -s %USERPROFILE%\cari-minisign.key`.
    - Commit `keys/minisign.pub`.
    - Keep the `.key` offline in two places (e.g. a password manager and a USB stick). Never commit it.
    - Rationale for `-W`: the key lives only in the Actions secret and offline backups; a password would sit in the same secret store.
  - **M2 GitHub:**
    - Create the public repo `cari` and push `main`.
    - Settings → Secrets → Actions: `MINISIGN_SECRET_KEY` = the contents of the `.key`.
    - Settings → Environments: `release`, with the owner as required reviewer and a deployment tag rule `v*`.
  - **M3 First release:**
    - Set the workspace version to `0.2.0`, commit, `git tag v0.2.0`, `git push origin v0.2.0`.
    - Approve the `release` environment.
    - Check the draft's four assets, download `cari.exe` and verify it with minisign.
    - Publish the draft.
  - **M4 Update end-to-end:**
    - Put v0.2.0 in a writable folder and run it.
    - Release v0.2.1 (M3 steps).
    - Delete `%LOCALAPPDATA%\Cari\update-state.toml` and restart Cari. Within 3 min the status line says "Dikemas kini ke 0.2.1", and `cari.old.exe` exists.
    - Restart: `cari --version` prints 0.2.1, and `cari.old.exe` is gone.
  - **M5 Read-only folder:** copy v0.2.0 into a folder where the user has no write access, then run it. No update happens, and the log has `update: skipped (folder not writable)`.
  - **E1–E6 Elevated checks:**
    - E1: turning start-with-Windows on gives exactly one UAC. Task Scheduler shows `\Cari\<SID>`, `<Program Files>\Cari\cari.exe` exists, and HKCU Run holds `Cari`.
    - E2: sign out and in. No UAC, the tray icon appears and the indexer is in fast mode (`cari status`).
    - E3: release v0.2.2 and delete `<data>\indexer\update-state.toml`. Restart the indexer task: Task Scheduler → Run, after `cari henti`. Within 3 min, the Program Files copy is 0.2.2 (`& "$env:ProgramFiles\Cari\cari.exe" --version`) and the UI status line shows the notice.
    - E4: turning the option off removes the task, the Run value and the folder. The folder goes at reboot if it was in use.
    - E5: `cari buang` from an admin terminal also removes `<data>\indexer`. Unelevated, it prints the admin message and exits 2.
    - E6: `scripts\semak-admin.ps1` passes.
- [ ] **Step 7: Run** `cargo test --workspace`. Expected: PASS.
- [ ] **Step 8: Commit** `dist: MIT licence, CI and signed draft releases, README and owner checklist`.

---

## Decisions recorded (owner said "pick the most recommended"; spec gaps resolved here)

1. **Task name:** the spec says `"Cari"`. This plan registers `\Cari\<user SID>`, one task per user inside a `Cari` folder, so two administrators on one PC can each enable the option without overwriting each other. The Program Files copy is shared, and it is removed only when no user's task remains.
2. **Swap timing:** the swap happens right after verification, not at close (§7.8 step 3). Windows allows renaming a running exe, and swapping at once survives crashes. The new version runs at the next start. The download stays in memory rather than in a temporary folder, so the elevated indexer never writes in the user's writable `%TEMP%`.
3. **Downgrade and replay protection:** the signed trusted comment binds the version and target, and it must match the tag and be newer than both the running version and the pending one.
4. **Who updates:** the elevated indexer updates the installed copy, and the UI updates a portable copy. A UI that runs from the installed copy reads the indexer's state file for the notice and makes no network call.
5. **Run entry target:** it points at the installed copy with `--hidden` (tray only), so logon shows no window. The spec did not say which exe or whether a window opens.
6. **Uninstall:** the settings view also gets a "Buang Cari" button, and the CLI gets `cari buang`. Both also delete the protected `<data>\indexer` folder, which the user cannot delete (Plan 2 made it admin-owned). Deleting the data folder and the portable exe stays with the user (§7.9).
7. **Portable mode with autostart:** the installed copy uses `%LOCALAPPDATA%\Cari`. The `cari.portable` marker is never copied.
8. **Non-admin accounts:** the option is disabled, with a hint (§7.11-2: they cannot get an elevated task).
9. **Repository owner:** the CI sets `CARI_UPDATE_REPO` at compile time from `github.repository`. Local and dev builds never use the network.
10. **Draft releases:** the owner publishes them after checking; auto-update sees only published releases.
11. **Retry timing:** a failed check is retried after 6 h; a working one waits 24 h.
12. **Program Files path:** resolved with `FOLDERID_ProgramFiles` instead of the hard-coded `C:\`. The pipe server check uses the same function.
13. **Starting the indexer:** the UI starts it through the task when one is registered (no UAC), otherwise through `runas` as before.
14. **minisign key:** created without a password (`-W`), held only as an Actions secret and in offline backups.
15. **Accepted residual risk:** the elevated `--autostart-on` copies the exe the user approved in UAC. It reads it through a deny-write, no-reparse handle. A same-user attacker able to swap that file during the prompt could equally raise a UAC prompt for their own exe, so this adds no new privilege path.
