# Cari Plan 2: UI + Indexer Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Turn the Plan 1 engine into the desktop app the spec describes:
- a long-lived elevated indexer that keeps every volume live;
- an egui search window (with hotkey, tray, Explorer actions and drag-out) running as the normal user;
- a CLI that asks the indexer first.

**Architecture:** One `cari.exe` with three roles (spec §7.1):
- no arguments → UI;
- `--indexer` → indexer;
- subcommands → CLI.

The engine moves out of `cari-cli` into a new `cari-engine` crate. That crate owns loading, live updates, privacy masks and the search service. `cari-ipc` defines the protocol (postcard messages in length-prefixed frames) and the named-pipe transport. `cari-shell` wraps the Win32 shell (open, context menu, clipboard, recycle bin, drag-out, icons, tray, hotkey). `cari-ui` is the egui app. The UI talks to the indexer over the pipe. If the user refuses UAC or is not an administrator, the UI runs the same `cari-engine` service in its own process in slow mode.

**Tech Stack:**
- Rust 2024 on `x86_64-pc-windows-gnu`, with WinLibs MinGW-w64 on PATH (provides `dlltool`/`as` for raw-dylib crates).
- `eframe`/`egui` 0.38 with the `glow` renderer, without `accesskit`.
- `windows` 0.62 (COM shell APIs) and `windows-sys` (0.59 in existing crates).
- `postcard` + `serde`, `toml`, `rayon`, `fixedbitset`, `chrono`.

**Spec:** `docs/superpowers/specs/2026-12-24-cari-windows-design.md`. Read §5, §7.1, §7.2 (following changes), §7.3, §7.4, §7.6, §7.7, §7.9, §7.10, §7.11 and §8 before starting. Plan 1 (`docs/superpowers/plans/2026-12-24-cari-pelan-1-enjin-cli.md`) and its ledger (`.superpowers/sdd/2026-12-24-cari-pelan-1-enjin-cli/progress.md`) record decisions that still bind: Rulings, Carries, and the "Plan 2 item" lines.

## Global Constraints

- **Target:** `x86_64-pc-windows-gnu` with static CRT (already in `.cargo/config.toml`).
  - Building needs WinLibs on PATH: `winget install BrechtSanders.WinLibs.POSIX.UCRT --scope user`.
  - No MSVC and no VS Build Tools.
  - Release `cari.exe` ≤ 10 MB.
- **No network access anywhere** in Plan 2 (auto-update is Plan 3). No telemetry.
- **Privileges:** the UI must run as the normal user (UIPI, spec §5). Only the indexer is elevated.
  - The CLI never triggers UAC (spec §7.11-3).
  - Fast mode needs an elevated indexer (spec §7.11-2).
- **Pipe:**
  - Name `\\.\pipe\cari-<user SID>`.
  - DACL grants only that SID and SYSTEM. `PIPE_REJECT_REMOTE_CLIENTS` is set.
  - The server creates the first instance with `FILE_FLAG_FIRST_PIPE_INSTANCE`.
  - Frames are a u32 little-endian length followed by a postcard payload. Requests are ≤ 1 MiB and responses ≤ 64 MiB.
- **Privacy (spec §7.10):**
  - The indexer filters per connection by the client's SID, taken from `GetNamedPipeClientProcessId` and the process token, never from the message.
  - "Papar semua fail" (`show_all`) turns filtering off for that request.
  - Filtering fails closed.
- **Targets (spec §8):**
  - A query takes < 50 ms on 2 million entries.
  - A change is visible in results < 1 s after it happens (fast mode).
  - The window appears < 200 ms after the hotkey.
- **Text:** all user-facing text is in BM and English through `cari_core::i18n`. BM is chosen when the UI language is Malay (0x3E) or `CARI_LANG=ms`.
- **Data:**
  - Data folder and portable mode are as in Plan 1.
  - Settings are in `settings.toml` (spec §7.9).
  - The log is `cari.log`, rotated at 1 MB × 3 files, and stays local.
- **Win32 safety:** every Win32/COM call is wrapped in a safe function returning `io::Result`/`windows::core::Result`. No `unwrap()` on I/O or parse paths outside tests.
- **Console:** `cari.exe` stays a console-subsystem exe. In UI mode it calls `FreeConsole()` when `GetConsoleProcessList` reports that it is the console's only process, so a double-click shows no console window. CLI mode keeps the console.

## Review Focus

1. **Indexer dies or is killed mid-session.**
   - The UI's next query shows the bilingual label "Pengindeks terputus" and reconnects or relaunches, with no hang or panic.
   - The CLI falls back to Plan 1 local loading.
   - Tests: Task 8 and Task 10.
2. **Second launch.**
   - A second `cari.exe` with no arguments shows the first window and exits.
   - A second `--indexer` exits with code 0 because the pipe already exists.
   - Tests: Task 7 and Task 12.
3. **Pipe squatting.**
   - A non-indexer process that owns `\\.\pipe\cari-<SID>` first is refused by the client: the server's exe path must match.
   - A client of another SID is refused by the DACL.
   - Tests: Task 4.
4. **Huge result sets and fast typing** (`a`, or a regex matching millions).
   - The UI stays responsive: results are paged, and an earlier search is cancelled by the next one.
   - Memory does not grow with each keystroke.
   - Tests: Task 5 and Task 10.
5. **Volume unplugged or journal error while live.**
   - The volume disappears from results, the indexer keeps serving the others, and replugging re-indexes it.
   - Tests: Task 6.

---

## File Structure

```
Cargo.toml                          workspace (members crates/*)
crates/cari-engine/src/             NEW — engine, reused by indexer, UI fallback and CLI fallback
  lib.rs
  load.rs        (moved from cari-cli) load_all, LoadedVolume, Mode, LoadError
  paths.rs       (moved from cari-cli) data_dir
  privacy.rs     PrivacyMasks: per-SID hidden bitsets kept current
  service.rs     Service: volumes behind RwLock, search/status/reindex, paging cache
  live.rs        per-volume live threads (USN wait loop, ReadDirectoryChangesW), volume polling, save timer
  refresh.rs     refresh_dir(): re-list one directory and patch the index (slow mode)
  settings.rs    Settings (settings.toml), defaults, load/save
  log.rs         rotating cari.log
crates/cari-ipc/src/                NEW
  lib.rs
  proto.rs       Request, Response, HitRow, VolumeStatus, encode/decode, framing
  pipe.rs        [windows] PipeServer, PipeClient, client_sid, server exe check
crates/cari-shell/src/              NEW — Win32 shell bridge (windows 0.62)
  lib.rs
  actions.rs     open, open_folder_select, copy_files, recycle
  menu.rs        show_context_menu
  drag.rs        drag_out
  icons.rs       icon_for_extension → RGBA
  tray.rs        Tray thread: hidden window, Shell_NotifyIconW, RegisterHotKey, single-instance messages
  elevate.rs     launch_indexer_elevated, is_admin_member
crates/cari-ui/src/                 NEW
  lib.rs         run_ui()
  state.rs       UiState (pure: query, rows, paging, selection, sort, key handling)
  backend.rs     Backend: Pipe(PipeClient) | Local(Service); reconnect logic
  view.rs        egui drawing
  fonts.rs       Segoe UI + CJK/emoji fallback fonts from C:\Windows\Fonts
  settings_view.rs
crates/cari-cli/src/
  main.rs        role dispatch: no args → UI, --indexer → indexer, else CLI
  indexer.rs     NEW: run_indexer()
  output.rs      (existing)
crates/cari-ntfs/src/volume.rs      pipelined MFT reads (Task 13)
scripts/e2e-indexer.ps1             NEW elevated e2e (Task 14)
```

---

### Task 1: Extract `cari-engine` and document the WinLibs toolchain

**Files:**
- Create: `crates/cari-engine/{Cargo.toml,src/lib.rs}`.
- Move: `crates/cari-cli/src/{load.rs,paths.rs}` → `crates/cari-engine/src/` with `git mv`. Move `crates/cari-cli/tests/live.rs` → `crates/cari-engine/tests/live.rs`.
- Modify: `crates/cari-cli/{Cargo.toml,src/lib.rs,src/main.rs}`, `README.md`.

**Interfaces:**
- Produces:
  - `cari_engine::load::{load_all, load_all_in, load_roots_in, load_volume, LoadedVolume, Mode, LoadError, ROOTS_ENV, SAVE_AFTER_RECORDS}`.
  - `cari_engine::paths::data_dir`.
  - These keep the same signatures as Plan 1.
- `cari-cli` re-exports nothing; it imports from `cari_engine`.

- [ ] **Step 1:** Install WinLibs if `dlltool --version` fails: `winget install BrechtSanders.WinLibs.POSIX.UCRT --scope user --silent`. Open a new shell so PATH picks it up. Verify `as --version` and `dlltool --version`.
- [ ] **Step 2:** Do the moves. The crate keeps its `[target.'cfg(windows)'.dependencies]` (cari-fallback, cari-ntfs, cari-win, rayon, thiserror).
- [ ] **Step 3:** Run `cargo test --workspace`. Expected: the same 333 tests pass (counts per crate move), and clippy is clean.
- [ ] **Step 4:** In README (BM and EN), add the WinLibs prerequisite to the build section.
- [ ] **Step 5:** Commit `engine: move loading into cari-engine`.

### Task 2: `cari-ui` skeleton window and console handling

**Files:**
- Create: `crates/cari-ui/{Cargo.toml,src/lib.rs,src/fonts.rs}`.
- Modify: `crates/cari-cli/src/main.rs`.

**Interfaces:**
- Produces:
  - `cari_ui::run_ui(opts: UiOptions) -> eframe::Result<()>`.
  - `pub struct UiOptions { pub lang: Lang }` (extended later).
  - `cari_ui::fonts::install_fonts(ctx: &egui::Context) -> FontReport`.
  - `pub struct FontReport { pub loaded: Vec<String>, pub missing: Vec<String> }`.

- [ ] **Step 1: Failing tests** in `fonts.rs`.
  - `font_candidates_cover_latin_cjk_emoji`: the candidate list includes `segoeui.ttf`, one of `msyh.ttc`/`YuGothM.ttc`/`malgun.ttf`, and `seguiemj.ttf`.
  - `missing_font_files_are_reported_not_fatal`: with a fonts dir of a temp folder holding no fonts, `install_fonts_from(dir, ctx)` returns every name in `missing` and does not panic.
- [ ] **Step 2: Implement.**
  - `eframe` 0.38 with `default-features = false, features = ["glow", "default_fonts"]` (no `accesskit`, for size).
  - The window shows an empty search box.
  - Dark or light visuals follow Windows: `AppsUseLightTheme` in `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize`.
  - In `main.rs`, no arguments → `run_ui`. Before that, call `FreeConsole()` when `GetConsoleProcessList` returns 1.
  - `cari --help` and every Plan 1 subcommand behave as before.
- [ ] **Step 3: Run** `cargo test --workspace` and `cargo build --release`. Check `(Get-Item target\release\cari.exe).Length -lt 10MB`, and record the size in the report.
- [ ] **Step 4: Smoke.**
  - `cari.exe` opens a window. The implementer launches it and closes it via a test hook: env `CARI_UI_SMOKE=1` closes the window after the first frame and exits 0.
  - Add a test in `crates/cari-cli/tests/ui_smoke.rs` that runs the binary with `CARI_UI_SMOKE=1`, asserts exit 0 within 10 s, and asserts empty stdout.
- [ ] **Step 5:** Commit `ui: egui window skeleton`.

### Task 3: Protocol (`cari-ipc::proto`)

**Files:**
- Create: `crates/cari-ipc/{Cargo.toml,src/lib.rs,src/proto.rs}`.

**Interfaces:**
- Produces (all `serde` `Serialize`/`Deserialize`, `Debug`, `Clone`, `PartialEq`):

```rust
pub const PROTO_VERSION: u32 = 1;
pub const MAX_REQUEST: usize = 1 << 20;
pub const MAX_RESPONSE: usize = 64 << 20;

pub enum Request {
    Hello { version: u32 },
    Search(SearchReq),
    Page { seq: u64, offset: u32, count: u32 },
    Status,
    Reindex,
    Shutdown,
}
pub struct SearchReq {
    pub seq: u64, pub query: String, pub page: u32,
    pub sort: SortKey /* re-export cari_core::search::SortKey, add serde */, pub descending: bool,
    pub show_all: bool, pub show_system: bool, pub lang: Lang,
}
pub enum Response {
    Hello { version: u32, elevated: bool, pid: u32 },
    Results { seq: u64, offset: u32, total: u64, rows: Vec<HitRow>,
              suggestions: Vec<String>, elapsed_ms: u32, indexed: u64, stale: bool },
    Status { volumes: Vec<VolumeStatus> },
    Error { seq: u64, message: String }, // already localised by the server for the request's lang
    Ok,
}
pub struct HitRow { pub path: String, pub name_start: u32, pub size: u64,
                    pub mtime: i64, pub ctime: i64, pub is_dir: bool, pub stale: bool }
pub struct VolumeStatus { pub root: String, pub fs: String, pub entries: u64,
                          pub fast: bool, pub stale: bool, pub index_age_s: Option<u64>,
                          pub live: bool, pub warnings: Vec<String> }

pub fn write_frame<W: Write, T: Serialize>(w: &mut W, msg: &T, max: usize) -> io::Result<()>;
pub fn read_frame<R: Read, T: DeserializeOwned>(r: &mut R, max: usize) -> io::Result<T>;
```

  - `name_start` is the byte offset of the name inside `path`.
  - `Lang` and `SortKey` get `serde` derives in `cari-core`.

- [ ] **Step 1: Failing tests.**
  - `every_message_roundtrips`: each variant, including a Unicode path, survives `write_frame` then `read_frame`.
  - `oversize_frame_rejected_without_allocating`: a header claiming `MAX_REQUEST + 1` gives `InvalidData` before any body is read. Use a reader that panics if read past the header.
  - `truncated_frame_is_unexpected_eof`.
  - `garbage_payload_is_invalid_data_not_panic`: 10,000 random payloads give no panic.
  - `write_refuses_oversize`: a `Results` with rows totalling more than `max` gives `InvalidInput`, and nothing is written.
- [ ] **Step 2: Implement.**
- [ ] **Step 3: Run** `cargo test -p cari-ipc`. Expected: PASS.
- [ ] **Step 4:** Commit `ipc: protocol and framing`.

### Task 4: Named-pipe transport (`cari-ipc::pipe`)

**Files:**
- Create: `crates/cari-ipc/src/pipe.rs` and `crates/cari-ipc/tests/pipe.rs`.

**Interfaces:**
- Consumes: Task 3 framing.
- Produces:

```rust
pub fn pipe_name(sid: &str) -> String; // \\.\pipe\cari-<sid>
pub struct PipeServer { /* owns the name */ }
impl PipeServer {
    /// Fails with AlreadyExists when another process owns the name.
    pub fn bind(name: &str, allowed_sid: &str) -> io::Result<PipeServer>;
    /// Blocks until a client connects; returns the connection and the client's user SID.
    pub fn accept(&self) -> io::Result<(PipeConn, String)>;
}
pub struct PipeConn; // Read + Write, Send; try_clone() -> io::Result<PipeConn> for a reader thread
pub struct PipeClient;
impl PipeClient {
    /// Connects within `timeout`, then checks that the server process's exe path
    /// equals `std::env::current_exe()` or `C:\Program Files\Cari\cari.exe`
    /// (case-insensitive). Mismatch → PermissionDenied ("not the Cari indexer").
    pub fn connect(name: &str, timeout: Duration) -> io::Result<PipeConn>;
    /// Same without the exe check, for tests that run the server in the test exe.
    pub fn connect_unchecked(name: &str, timeout: Duration) -> io::Result<PipeConn>;
}
```

  - The pipe is message-agnostic: byte mode, `PIPE_WAIT`. Overlapped I/O is not needed; each connection runs on its own thread.
  - The DACL comes from SDDL `D:P(A;;GA;;;<sid>)(A;;GA;;;SY)` via `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
  - The client SID comes from `GetNamedPipeClientProcessId` → `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` → `OpenProcessToken` → `TokenUser` → string SID.

- [ ] **Step 1: Failing tests** in `tests/pipe.rs`, run unelevated. Use a unique name per test: `cari-test-<pid>-<n>`.
  - `roundtrip_hello`: a server thread answers `Hello` → `Hello`.
  - `client_sid_is_current_user`: `accept()`'s SID equals `cari_win::current_user_sid()`.
  - `second_bind_fails_already_exists`.
  - `connect_times_out_when_no_server`: about 200 ms, `TimedOut`/`NotFound`.
  - `checked_connect_refuses_foreign_server`: `connect_expecting(name, timeout, &[PathBuf::from(r"C:\nowhere\cari.exe")])` against a server in the test exe gives `PermissionDenied`. Add `pub fn connect_expecting(name: &str, timeout: Duration, allowed: &[PathBuf]) -> io::Result<PipeConn>` to the API; `connect` calls it with the current exe and the Program Files path.
  - `dacl_denies_other_sid`: bind with `allowed_sid = "S-1-5-21-1-2-3-1001"` (not us). Connecting must fail with `PermissionDenied`.
- [ ] **Step 2: Implement.**
- [ ] **Step 3: Run** `cargo test -p cari-ipc`. Expected: PASS.
- [ ] **Step 4:** Commit `ipc: named pipe transport with DACL and server check`.

### Task 5: Search service and privacy masks (`cari-engine::{service,privacy}`)

**Files:**
- Create: `crates/cari-engine/src/{service.rs,privacy.rs}`.
- Modify: `crates/cari-core/src/search.rs`. Slots at or beyond `hidden.len()` count as hidden (fail closed); add a test there.

**Interfaces:**
- Consumes: `load_all*`, `cari_core::{search, suggest, privacy::hidden_subtrees, query::parse}`, `cari_win::default_hidden_prefixes`.
- Produces:

```rust
pub struct Service { /* Arc-shared */ }
pub struct Volume { pub index: VolumeIndex, pub mode: Mode, pub stale: bool, pub live: bool,
                    pub warnings: Vec<String>, pub generation: u64 }
impl Service {
    pub fn new(volumes: Vec<LoadedVolume>, data_dir: PathBuf) -> Arc<Service>;
    pub fn volumes(&self) -> &[RwLock<Volume>];             // fixed set; replaced via set_volumes
    pub fn set_volumes(&self, v: Vec<LoadedVolume>);        // reindex / hotplug
    pub fn search(&self, client_sid: &str, req: &SearchReq, cancel: &AtomicBool) -> Response; // Results or Error
    pub fn page(&self, client_sid: &str, seq: u64, offset: u32, count: u32) -> Response;
    pub fn status(&self) -> Response;
    pub fn bump(&self, vol: usize);                          // index changed: generation += 1
}
pub struct PrivacyMasks; // keyed by (sid, volume) → (generation, FixedBitSet)
impl PrivacyMasks { pub fn get(&self, sid: &str, vol: usize, v: &Volume) -> Arc<FixedBitSet>; }
```

  - **Paging:** `search` keeps the full `Vec<Hit>` for the latest `seq` per client SID (one cache entry per SID) and returns the first `req.page` rows. `page` serves later rows from that cache. An unknown or stale `seq` gives `Error`.
  - **Masks:** a mask is recomputed when the volume's `generation` changed. Recompute is coalesced, so concurrent searches share one computation. Every row sent is also re-checked against the hide/allow rules by full path (belt and braces for directories moved since the last mask). A failing row is dropped, and `total` is reduced by one.
  - **Suggestions:** sent only when `total == 0`, using the same masks (Plan 1 rule), up to 5.
  - **Query errors:** `Error { message: ParseError::message(lang) }`.

- [ ] **Step 1: Failing tests.** These go in `service.rs` tests and use `load_roots_in` on temp trees, unelevated.
  - `search_returns_first_page_and_total`.
  - `page_serves_rest_without_research`. Second-page rows equal rows 100..200 of a single big search.
  - `new_search_cancels_previous`. Start a search over 200k synthetic entries (build with `VolumeIndex::build`), set `cancel`, and expect a cancelled result with no `Results`. The service returns `Error{message:""}` with the seq; document it.
  - `other_sid_bin_hidden_and_show_all_reveals`. Use the `$Recycle.Bin\S-1-5-21-1-2-3-1001\rahsia.txt` fixture: `show_all=false` gives 0 rows, and `show_all=true` gives 1.
  - `new_slot_beyond_mask_is_hidden_until_recompute`. Insert an entry under a hidden dir without bumping the generation: it is invisible. After `bump`, it is still hidden because of the mask; a visible-location insert followed by `bump` makes it visible.
  - `moved_dir_rechecked_by_path`. Move (rename) a visible dir into the bin path without bumping: rows under it are dropped by the path re-check.
  - `parse_error_is_localised`: `"\"abc"` with `Lang::Ms` gives the BM message.
  - `suggestions_respect_masks`.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.** Measure mask recompute on the 2M synthetic index from the Plan 1 perf test, and record it in the report. If it exceeds 500 ms, make recompute incremental for appended slots: a new slot's bit = parent's bit, OR its path matches a hide prefix and does not match allow. Do a full recompute only when a directory slot was renamed.
- [ ] **Step 4: Run** `cargo test --workspace`. Expected: PASS.
- [ ] **Step 5:** Commit `engine: search service with paging and per-SID privacy masks`.

### Task 6: Live updates (`cari-engine::{live,refresh}`)

**Files:**
- Create: `crates/cari-engine/src/{live.rs,refresh.rs}`.
- Modify: `crates/cari-fallback/src/lib.rs`. Add `pub fn list_dir(dir: &Path) -> io::Result<Vec<RawEntry>>`, a non-recursive listing; names, attributes, sizes and times as in `walk`; frn and parent_frn left 0 for the caller to fill.

**Interfaces:**
- Consumes: `journal::read(vol, from, wait=true)`, `apply_usn`, `PendingRenames`, `NtfsVolume::{open, stat_by_frn}`, `Service::{volumes, bump, set_volumes}`.
- Produces:

```rust
pub struct Live { /* join handles + stop flag */ }
impl Live {
    pub fn start(svc: Arc<Service>, cfg: LiveConfig) -> Live;
    pub fn stop(self);                         // stops threads, saves dirty indexes, returns after save
}
pub struct LiveConfig { pub save_every: Duration /* 600 s */, pub poll_volumes: Duration /* 5 s */,
                        pub debounce: Duration /* 200 ms */ }
pub fn refresh_dir(ix: &mut VolumeIndex, dir_slot: u32, listing: Vec<RawEntry>,
                   walk_new_dir: &mut dyn FnMut(&Path) -> Vec<RawEntry>) -> RefreshStats;
pub struct RefreshStats { pub added: usize, pub removed: usize, pub updated: usize }
```

- **Fast-mode volume thread:** loop on `journal::read(wait=true)` and apply each batch under the write lock (hold it < 5 ms per batch of ≤ 4,096 records; split larger batches). Then set `index.usn` and call `bump`.
  - On `Reset`/`Truncated`/`NotActive`: rescan in the background. Keep the old index searchable, then swap it in (spec §7.2 "pulih sendiri").
  - Waiting blocks inside `DeviceIoControl`. To stop, close the volume handle from `stop()` (CancelIoEx), so the thread exits within 1 s.
- **Slow-mode volume thread:** run `ReadDirectoryChangesW` recursively on the root with a 64 KiB buffer and collect the parent directories of changed paths. After `debounce` with no new events, resolve each directory to its slot by walking names from the root. Then `list_dir` it and call `refresh_dir`.
  - Buffer overflow (0 bytes returned) → full walk in the background, then swap.
  - Removable FAT drives also use this path.
- **`refresh_dir`:** names are compared case-insensitively. For each name:
  - in the listing but not in the index → insert, recursing through `walk_new_dir` for a new directory;
  - in the index but not in the listing → `remove_link` (descendants become orphans, as in Plan 1);
  - in both, with a different size, mtime or attributes → `update_meta`.
  - Synthetic frns are allocated from `max frn + 1`.
- **Volume poll:** every `poll_volumes`, compare `list_volumes()` roots with the service.
  - A new root → load it (Plan 1 `load_volume`) and add it.
  - A gone root → remove it from the service and stop its thread.
- **Save:** every `save_every`, each dirty volume is saved with `persist::save` (atomic, Plan 1). Also on `stop`.

- [ ] **Step 1: Failing tests** (unelevated; slow mode on temp roots):
  - `refresh_dir_adds_removes_updates`: a pure test on a built index.
  - `refresh_dir_new_directory_is_walked`.
  - `slow_live_sees_create_within_1s`: start `Live` on a `load_roots_in` temp root, create `baru.txt`, and poll `Service::search` until it is found. Assert < 1 s from the create.
  - `slow_live_sees_delete_and_rename_within_1s`.
  - `stop_returns_within_2s_and_saves_dirty`: the index file's mtime advances.
  - `removed_root_disappears`: start with two temp roots, delete one root folder and simulate the poll by injecting a `list_volumes` stub (`LiveConfig` gets `volumes_fn: Option<Arc<dyn Fn() -> Vec<String> + Send + Sync>>` for tests). The root is gone from status, and searches still answer.
  - `#[ignore] fast_live_sees_create_within_1s` (elevated, C:): create `%TEMP%\cari-live-<n>.txt` and assert it is found < 1 s.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --workspace`. Expected: PASS.
- [ ] **Step 5:** Commit `engine: live updates (USN wait loop, ReadDirectoryChangesW, hotplug, periodic save)`.

### Task 7: Indexer role (`cari --indexer`)

**Files:**
- Create: `crates/cari-cli/src/indexer.rs`, `crates/cari-engine/src/{settings.rs,log.rs}`.
- Modify: `crates/cari-cli/src/main.rs`.

**Interfaces:**
- Consumes: `Service`, `Live`, `PipeServer`, `proto`.
- Produces:
  - `pub fn run_indexer() -> i32`. Exit codes: 0 for a normal stop or "already running"; 2 for a fatal setup error (logged).
  - Settings (spec §7.9):

    ```rust
    pub struct Settings {
        pub lang: Option<String>,        // "ms" | "en" | None (auto)
        pub hotkey: String,              // default "Ctrl+Alt+Space"
        pub start_with_windows: bool,    // stored only; Plan 3
        pub auto_update: bool,           // stored only; Plan 3; default true
        pub excluded_volumes: Vec<String>,
        pub excluded_folders: Vec<String>,
        pub show_hidden_system: bool,
        pub show_all_files: bool,        // "Papar semua fail"
    }
    pub fn load(dir: &Path) -> (Settings, Option<String>); // the warning when the file was invalid → defaults
    pub fn save(&self, dir: &Path) -> io::Result<()>;      // atomic
    ```

  - Log: `pub fn init_log(dir: &Path, role: &str)`; `pub fn log(level, msg)`. Rotation is `cari.log` → `cari.log.1` → `cari.log.2` at 1 MB.

- **Behaviour:**
  - `pipe_name(current_user_sid)`. `PipeServer::bind` → `AlreadyExists` means exit 0.
  - Load with `load_all(false)`, then build `Service` and start `Live`.
  - Each connection gets one thread. A reader thread decodes requests into a queue, and a `Search` flips the current cancel flag.
  - `Shutdown` → `Live::stop` then exit 0.
  - `Reindex` → `load_all(true)` in the background, then `set_volumes`.
  - Excluded volumes and folders come from settings: volumes are skipped at load and folders are passed to the walker. In fast mode, excluded folders are added to the hidden prefixes for every SID.
  - `Hello` is answered with `elevated = cari_win::is_elevated()`.
- Tests use the hidden env `CARI_PIPE` to override the pipe name, so they never collide with a real indexer. This works alongside `CARI_ROOTS` and `CARI_DATA_DIR`.

- [ ] **Step 1: Failing tests** in `crates/cari-cli/tests/indexer.rs`, spawning the built binary with `--indexer`:
  - `indexer_answers_hello_and_search`: connect with `connect_expecting(name, 2 s, &[PathBuf::from(env!("CARGO_BIN_EXE_cari"))])`.
  - `second_indexer_exits_0_immediately`.
  - `shutdown_saves_and_exits`.
  - `settings_invalid_file_uses_defaults_and_logs_warning`.
  - `log_rotates_at_1mb` (unit test in `log.rs`).
  - `settings_roundtrip` (unit test).
- [ ] **Step 2: Implement.**
- [ ] **Step 3: Run** `cargo test --workspace`. Expected: PASS.
- [ ] **Step 4:** Commit `cli: indexer role over named pipe; settings and log`.

### Task 8: CLI asks the indexer first

**Files:**
- Modify: `crates/cari-cli/src/main.rs` and `crates/cari-cli/src/output.rs`. Add tests to `crates/cari-cli/tests/cli.rs`.

**Interfaces:**
- Consumes: `PipeClient::connect(pipe_name, 300 ms)` and `proto`.
- Produces:
  - `cari cari`, `status` and `indeks-semula` use the indexer when `connect` succeeds.
  - Otherwise they fall back to Plan 1 local loading, unchanged. The CLI never launches the indexer: no UAC (spec §7.11-3).
- **Output is identical in both paths.** The plain lines, NDJSON keys, summary and exit codes stay the same.
  - `status` adds a first line: `pengindeks: berjalan (laju)` / `indexer: running (fast)`, or `pengindeks: tidak berjalan` / `indexer: not running`.
  - The plain summary's stale note now names the stale volumes: `" · G:\\ mungkin lapuk"` / `" · G:\\ may be stale"`. This applies in both paths (Plan 1 ledger item).
- `--limit N`: the CLI requests `page = min(N, 10_000)`, then calls `Page` until N rows have arrived or the results are exhausted. `--limit 0` means all.
- A server `Error` prints its message to stderr and exits 2.

- [ ] **Step 1: Failing tests.** Spawn `cari --indexer` with `CARI_PIPE`, `CARI_ROOTS` and `CARI_DATA_DIR`, then run the CLI with the same env.
  - `cli_uses_indexer_when_running`: `status` contains "indexer: running" (with `CARI_LANG=en`).
  - `cli_sees_new_file_via_indexer_without_reindex`: create a file, wait ≤ 1 s, and `cari cari` finds it.
  - `cli_falls_back_when_indexer_killed`: kill the indexer, and the next `cari cari` still exits 0 with results (local load).
  - `json_identical_between_paths`: the same query via the indexer and via local gives the same NDJSON set, ignoring order differences only when sort is unspecified (use `--sort path`).
  - `limit_pages_through_results`: 25,000 fixture files with `--limit 0` give 25,000 lines.
- [ ] **Step 2: Implement.**
- [ ] **Step 3: Run** `cargo test --workspace`. Expected: PASS.
- [ ] **Step 4:** Commit `cli: talk to the indexer, fall back to local loading`.

### Task 9: UI state model (`cari-ui::state`)

**Files:**
- Create: `crates/cari-ui/src/state.rs`.

**Interfaces:**
- Produces a pure `UiState` with no egui or Win32 types, unit-testable:

```rust
pub struct UiState { pub query: String, pub rows: Vec<HitRow>, pub total: u64,
                     pub selected: BTreeSet<usize>, pub anchor: Option<usize>,
                     pub sort: SortKey, pub descending: bool, pub seq: u64,
                     pub status_line: String, pub banner: Option<Banner> }
pub enum Banner { SlowMode, IndexerLost, Stale(Vec<String>) }
pub enum Command { Search(SearchReq), Page { seq: u64, offset: u32, count: u32 },
                   Open(Vec<String>), OpenFolder(String), CopyFiles(Vec<String>),
                   CopyPaths(Vec<String>), Recycle(Vec<String>), Hide, ContextMenu(Vec<String>) }
pub enum Key { Enter, CtrlEnter, CtrlC, CtrlShiftC, Delete, Esc, Up, Down, ShiftUp, ShiftDown,
               PageUp, PageDown, Home, End, CtrlA }
impl UiState {
    pub fn set_query(&mut self, q: String, now: Instant) -> Option<Command>; // debounced: None until 60 ms quiet
    pub fn tick(&mut self, now: Instant) -> Option<Command>;                 // fires the debounced search
    pub fn on_results(&mut self, r: Response);   // ignores seq < self.seq; appends pages
    pub fn need_rows(&mut self, visible: Range<usize>) -> Option<Command>;   // Page when within 200 rows of loaded end
    pub fn on_key(&mut self, k: Key) -> Option<Command>;
    pub fn click(&mut self, row: usize, ctrl: bool, shift: bool);
    pub fn sort_by(&mut self, k: SortKey) -> Command;  // same key toggles descending; new search
}
```

  - The status line uses BM/EN i18n: `"{shown} daripada {total} hasil · {indexed} fail diindeks · {ms} ms"`.
  - `page` size is 1,000.

- [ ] **Step 1: Failing tests.**
  - `debounce_fires_once_after_quiet`.
  - `stale_results_ignored`: results for seq 1 arriving after seq 2 was sent are dropped.
  - `page_requested_near_end_only_once`.
  - `keys_map_to_commands`. Enter → `Open` of the selected rows' paths; CtrlEnter → `OpenFolder` of the first; CtrlC → `CopyFiles`; CtrlShiftC → `CopyPaths` (newline-joined by the caller); Delete → `Recycle`; Esc → `Hide`.
  - `shift_click_selects_range`.
  - `ctrl_click_toggles`.
  - `sort_toggle_desc`.
  - `memory_bounded`: typing 500 queries leaves only the latest result set in `rows`.
- [ ] **Step 2: Implement.**
- [ ] **Step 3: Run** `cargo test -p cari-ui`. Expected: PASS.
- [ ] **Step 4:** Commit `ui: state model`.

### Task 10: UI window, backend and fallback (`cari-ui::{view,backend}`)

**Files:**
- Create: `crates/cari-ui/src/{view.rs,backend.rs,settings_view.rs}`.
- Modify: `lib.rs`.

**Interfaces:**
- Consumes: `UiState`, `PipeClient`, `Service`/`Live` (local fallback), `cari_shell::elevate::{launch_indexer_elevated, is_admin_member}`, `Settings`.
- Produces:
  - `Backend::connect_or_start(settings: &Settings) -> Backend` with this order:
    1. connect to an existing indexer (300 ms);
    2. otherwise, if `is_admin_member()`, `launch_indexer_elevated()` and retry connecting for up to 10 s;
    3. otherwise, or on UAC refusal, `Local` (in-process `Service` + `Live`, slow mode) and set `Banner::SlowMode`.
  - Searches run on a backend worker thread (channel in and out). The UI thread never blocks on I/O.
  - When the pipe breaks, set `Banner::IndexerLost` and retry connecting every 2 s. If 3 tries fail, switch to `Local`.
- **View (spec §7.6 layout):**
  - Query box with focus on show.
  - Virtual table with `egui_extras::TableBuilder` and `.rows()`, only the visible rows. Columns: Nama (with icon placeholder until Task 11), Laluan, Saiz (KB/MB, BM decimal comma), Diubah (relative: "2 hari", else "12 Dis"). Dicipta is optional and hidden by default.
  - Clicking a header sorts.
  - Bottom status line.
  - The banner line for slow mode: "Mod perlahan: jalankan sebagai pentadbir untuk kelajuan penuh", with a button that launches the indexer elevated (spec §7.3, never a pop-up).
  - ⚙ opens the settings view (all `Settings` fields; hotkey edited as text, validated by `parse_hotkey` from Task 12).
- [ ] **Step 1: Failing tests.**
  - `backend_local_when_no_indexer_and_not_admin`: inject `is_admin_member = false` via a `BackendDeps` struct of function pointers.
  - `backend_switches_to_local_after_pipe_loss`: a fake server that closes the connection.
  - `size_and_date_formatting_bm_en`: `1536` → "1,5 KB" / "1.5 KB"; a date 2 days ago → "2 hari" / "2 days".
  - `CARI_UI_SMOKE=1` smoke test from Task 2 still passes, now with a fake indexer on `CARI_PIPE` answering one search. `CARI_UI_SMOKE_QUERY=laporan` types the query, and the process exits 0 after the first Results are drawn.
- [ ] **Step 2: Implement.**
- [ ] **Step 3: Run** `cargo test --workspace` and `cargo build --release`. Check the size is ≤ 10 MB.
- [ ] **Step 4:** Commit `ui: search window, backend with pipe and local fallback`.

### Task 11: Shell actions, context menu, drag-out, icons (`cari-shell`)

**Files:**
- Create: `crates/cari-shell/{Cargo.toml,src/lib.rs,src/actions.rs,src/menu.rs,src/drag.rs,src/icons.rs,src/elevate.rs}`.
- Modify: `crates/cari-ui/src/view.rs` to wire them up.

**Interfaces:**
- Produces (all `io::Result` unless noted):

```rust
pub fn open(path: &str) -> io::Result<()>;                         // ShellExecuteW "open"
pub fn open_folder_select(path: &str) -> io::Result<()>;           // SHParseDisplayName + SHOpenFolderAndSelectItems
pub fn copy_files(paths: &[String]) -> io::Result<()>;             // CF_HDROP + "Preferred DropEffect"=COPY
pub fn drop_files_bytes(paths: &[String]) -> Vec<u8>;              // DROPFILES + UTF-16 list, double-NUL (pure, tested)
pub fn recycle(paths: &[String]) -> io::Result<()>;                // SHFileOperationW FO_DELETE|FOF_ALLOWUNDO|FOF_NOCONFIRMMKDIR
pub fn show_context_menu(hwnd: isize, paths: &[String], screen_x: i32, screen_y: i32) -> io::Result<()>;
    // IShellFolder::GetUIObjectOf(IContextMenu) for items in one folder; TrackPopupMenuEx; InvokeCommand.
    // Items from several folders: menu of the first folder's items only (documented).
pub fn drag_out(paths: &[String]) -> io::Result<DropResult>;       // GetUIObjectOf(IDataObject) + our IDropSource; DoDragDrop
pub fn icon_rgba(ext: &str, is_dir: bool) -> Option<(u32, u32, Vec<u8>)>; // SHGetFileInfoW SHGFI_USEFILEATTRIBUTES|SHGFI_SMALLICON → 16x16 RGBA
pub fn is_admin_member() -> bool;                                  // CheckTokenMembership(Administrators) on the linked/elevated token
pub fn launch_indexer_elevated() -> io::Result<LaunchOutcome>;     // ShellExecuteExW runas "--indexer", SW_HIDE
pub enum LaunchOutcome { Started, Refused /* ERROR_CANCELLED */ }
```

  - COM is initialised STA on the UI thread (winit already uses OLE). `DoDragDrop` and `TrackPopupMenuEx` are called from the UI thread inside `update`: they are modal and block egui until they finish, which is expected.
  - The UI caches icons per extension as egui textures.
- [ ] **Step 1: Failing tests** (unelevated):
  - `drop_files_bytes_layout`: header `pFiles=20`, `fWide=1`; the list is UTF-16 with a double NUL; the Unicode path survives.
  - `recycle_moves_temp_file_away`: the file no longer exists at its path afterwards.
  - `copy_files_puts_hdrop_on_clipboard`: read back with `GetClipboardData(CF_HDROP)` + `DragQueryFileW`. Serialise clipboard tests with a mutex.
  - `context_menu_builds_items`: a test-only `context_menu_item_count(paths) -> usize` (QueryContextMenu without showing) returns > 0 for a temp file.
  - `icon_for_txt_is_16x16`.
  - `drag_out` and `open*` are covered by the manual checklist (Boss).
- [ ] **Step 2: Implement.**
- [ ] **Step 3: Wire the UI.**
  - Enter, Ctrl+Enter, Ctrl+C, Ctrl+Shift+C and Delete go to the actions.
  - Right-click → `show_context_menu` at the cursor.
  - A drag starting on selected rows that moves > 6 px → `drag_out`.
- [ ] **Step 4: Run** `cargo test --workspace`. Expected: PASS.
- [ ] **Step 5:** Commit `shell: Explorer actions, context menu, drag-out, icons, elevation`.

### Task 12: Tray, global hotkey, single instance (`cari-shell::tray`)

**Files:**
- Create: `crates/cari-shell/src/tray.rs`.
- Modify: `crates/cari-ui/src/lib.rs`.

**Interfaces:**
- Produces:

```rust
pub fn parse_hotkey(s: &str) -> Result<(u32 /*MOD_* */, u32 /*VK*/), String>; // "Ctrl+Alt+Space", "Win+Shift+F" ...
pub struct Tray; // own thread; hidden top-level window of class "CariTrayWnd" (findable by FindWindowW)
pub enum TrayEvent { Toggle, Show, Exit }
impl Tray {
    pub fn start(hotkey: (u32, u32), lang: Lang, events: Sender<TrayEvent>, wake: Box<dyn Fn() + Send>) -> io::Result<Tray>;
    pub fn set_hotkey(&self, hk: (u32, u32)) -> io::Result<()>;   // fails if taken → UI shows the error in settings
}
pub fn signal_existing_instance() -> bool; // FindWindowW("CariTrayWnd") + PostMessage(WM_APP+1); true if one existed
```

- **Tray icon menu:** "Tunjuk / Show", "Keluar / Exit". Left click → Show.
- **Hotkey:** `RegisterHotKey` → `Toggle`.
- **The UI thread:**
  - Show: `ShowWindow(SW_SHOW)` + `SetForegroundWindow` on the eframe HWND (from `frame` raw-window-handle), called directly from the tray thread so a hidden window still reacts, then `wake()` (`ctx.request_repaint`).
  - Hide: `ShowWindow(SW_HIDE)`.
  - Closing the window hides it. The indexer keeps running (spec §7.11-3).
  - Exit: send `Shutdown` to the indexer only when this UI started it in-process (Local). A separate elevated indexer is also told to shut down, because spec §7.11-3 says "berhenti melalui menu dulang Keluar".
- **`run_ui` first calls `signal_existing_instance()`.** If it returns true, exit 0.
- [ ] **Step 1: Failing tests.**
  - `parse_hotkey_cases`: `"Ctrl+Alt+Space"` → `(MOD_CONTROL|MOD_ALT|MOD_NOREPEAT, VK_SPACE)`; `"win+shift+f"` → `(MOD_WIN|MOD_SHIFT|MOD_NOREPEAT, 'F')`; `""` / `"Ctrl+"` / `"Ctrl+Foo"` → `Err`.
  - `tray_starts_and_signal_finds_it`: start a Tray in the test, and `signal_existing_instance()` returns true and delivers `Show`.
  - `hotkey_conflict_reported`: registering the same hotkey twice gives the second `Err`.
- [ ] **Step 2: Implement.**
- [ ] **Step 3: Run** `cargo test --workspace`. Expected: PASS.
- [ ] **Step 4:** Commit `shell: tray, global hotkey, single instance`.

### Task 13: Plan 1 carries — pipelined MFT reads, NTUSER.DAT fail-closed, typed load warnings

**Files:**
- Modify: `crates/cari-ntfs/src/volume.rs` (`scan_mft_with_stats`), `crates/cari-win/src/lib.rs` (`default_hidden_prefixes`), `crates/cari-engine/src/load.rs`, `crates/cari-core/src/i18n.rs`.

**Interfaces:**
- Produces:
  - `scan_mft_with_stats` reads the next block on a reader thread while the current one is parsed. It uses two `AlignedBuf`s and a bounded channel of capacity 1. Same output, same order (assemble order is binding, Plan 1 Task 8 carry).
  - `HiddenPaths::incomplete == true` → also hide every top-level directory on the system drive that holds an `NTUSER.DAT` file and is not the current user's profile. This is the Plan 1 Task 14 carry, for the indexer serving non-admin clients.
  - `LoadedVolume.warnings: Vec<LoadWarning>`:

    ```rust
    pub enum LoadWarning { JournalUnavailable { detail: String }, SaveFailed { detail: String },
                           PrivacyIncomplete, SidUnknown }
    ```

  - `LoadWarning::message(lang) -> String` replaces the English strings. The OS error detail stays as given.
- [ ] **Step 1: Failing tests.**
  - `pipelined_scan_equals_sequential`: a synthetic `$MFT` image through the existing scan test support. The record list is identical with the pipeline on and off (keep a `#[cfg(test)]` sequential path).
  - `ntuser_dirs_hidden_when_incomplete`: a temp tree `X\Data\NTUSER.DAT` with `incomplete` forced, via a test seam `default_hidden_prefixes_with(root, sid, profile_list: Result<..>)`.
  - `load_warning_messages_bm_en`.
  - Live (ignored, Boss): `scan_time_and_count` must now report the scan time. The target is ≥ 1.5× faster than 39 s on Boss's C:. Record only; the budget rule stays.
- [ ] **Step 2: Implement.**
- [ ] **Step 3: Run** `cargo test --workspace`. Expected: PASS.
- [ ] **Step 4:** Commit `carries: pipelined MFT reads, NTUSER.DAT fail-closed, typed load warnings`.

### Task 14: Elevated e2e for indexer + pipe, README, admin checklist

**Files:**
- Create: `scripts/e2e-indexer.ps1`.
- Modify: `scripts/semak-admin.ps1` (add the new live tests and the e2e) and `README.md`.

**Script behaviour (elevated, PowerShell 5.1, ASCII, same helpers style as `e2e-vhd.ps1`):**
- Create and format the VHD as in `e2e-vhd.ps1`: reuse its functions by dot-sourcing a new `scripts/lib-e2e.ps1` extracted from it (no behaviour change to `e2e-vhd.ps1`).
- Start `cari.exe --indexer` elevated with `CARI_DATA_DIR` set to a temp dir and `CARI_PIPE` set to a unique name.
- Checks:
  1. `status` via the indexer says running and fast, with the VHD present.
  2. Create a file on the VHD; `cari cari` finds it within 1 s. Measure creation to found.
  3. Rename and delete are seen within 1 s each.
  4. **The non-elevated client works:** run the CLI with `runas /trustlevel:0x20000` (basic user token), and it gets results through the pipe.
  5. **Privacy per client:** a fixture `Z:\$Recycle.Bin\S-1-5-21-1-2-3-1001\rahsia.txt` is hidden in the client's results and shown with `--semua`.
  6. `cari henti` (Step 1) makes the indexer exit within 3 s, and the index file is saved.
  7. With the indexer killed, `cari cari` still answers (local fallback).
- **Cleanup in `finally`:** kill the indexer, detach and delete the VHD.
- README: UI usage (hotkey, keys, tray, slow-mode label), how to stop the indexer (`cari henti`), and the build prerequisite.
- **Manual checklist** in README for Boss: UAC prompt on first launch; the window appears within 200 ms on the hotkey; drag a result into an Explorer folder; right-click shows the Explorer menu; Delete sends to the Recycle Bin; CJK and emoji names render (no tofu); dark/light follows Windows.

- [ ] **Step 1:** Add `cari henti`/`stop` to the CLI with a test against a test indexer: it exits within 3 s.
- [ ] **Step 2:** Write the scripts and README. The PowerShell parser must report 0 errors, and a non-elevated run must exit 2 with the admin message.
- [ ] **Step 3:** Run `cargo test --workspace`. Expected: PASS.
- [ ] **Step 4:** Commit `e2e: indexer and pipe script, README for the app`.

---

## Plans that follow (not in scope here)

- **Plan 3, distribution:**
  - minisign-verified silent update (§7.8);
  - start with Windows via Task Scheduler + the `C:\Program Files\Cari` copy (§7.11-1);
  - "Buang dari permulaan Windows";
  - GitHub Actions release; MIT licence.
