# Cari Pelan 1: Enjin + CLI — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A working `cari.exe` command-line search tool. It indexes every volume (fast MFT/USN mode when elevated, folder-walk fallback otherwise), saves the index to disk, and answers queries in the spec's search language.

**Architecture:** A Rust workspace.
- `cari-core`: platform-free index, query language, search and persistence.
- `cari-ntfs`: MFT record parsing and USN parsing (pure), plus Win32 volume access.
- `cari-fallback`: directory walker.
- `cari-win`: elevation, user profiles, language detection.
- `cari-cli`: the binary.

In Plan 1 the CLI runs the indexing in its own process: load the saved index, catch up via USN or rescan, search, print. Plan 2 moves indexing into a long-lived elevated process behind a named pipe and reuses every crate here unchanged.

**Tech Stack:** Rust edition 2024 (cargo 1.100), `windows` crate, `rayon`, `regex`, `memchr`, `smallvec`, `fixedbitset`, `chrono`, `serde` + `postcard`, `zstd`, `clap` (derive), `serde_json`, `thiserror`.

**Spec:** `docs/superpowers/specs/2026-12-24-cari-windows-design.md`. Read §7.2–7.5, §7.7, §7.10 and §7.11 before starting.

## Global Constraints

- Target `x86_64-pc-windows-msvc`, static CRT (`-C target-feature=+crt-static`). Windows 10 1809+ and 11.
- No runtime dependencies (no .NET, WebView2 or VC++ redistributable). Release `cari.exe` ≤ 10 MB.
- Query < 50 ms on 2 million entries (release build). Memory ≤ 120 MB per million entries. Restart from a saved index plus USN catch-up < 1 s (fast mode only).
- No network access anywhere in Plan 1. No telemetry.
- User-facing text in BM and English. BM is chosen when the Windows UI language is Malay (primary language 0x3E), or when `CARI_LANG=ms`. `CARI_LANG=en` forces English.
- CLI exit codes: 0 = hits, 1 = no hits, 2 = error.
- Data folder:
  - `%LOCALAPPDATA%\Cari\` by default.
  - The exe's own folder if a file `cari.portable` exists beside `cari.exe`.
  - Index files are named `index-<volume serial as 8 hex digits>.bin`.
- Hard links: one entry per path (each Win32/POSIX `$FILE_NAME`), not one per FRN.
- Privacy default: hide paths under other users' profile folders, `System Volume Information`, other SIDs' `$Recycle.Bin` folders and `C:\Windows\CSC`. The `--semua` / `--all` flag shows them.
- Every `unsafe` Win32 call wrapped in a safe function returning `io::Result` or a crate error. No `unwrap()` on I/O or parse paths outside tests.

## Review Focus

1. **Unicode and long names.** Malay/CJK/emoji names, names differing only by non-ASCII case (`É` vs `é`), and paths over 260 characters must be found by lowercase search and printed exactly. → Task 1 and Task 4 tests.
2. **Broken parent chains.** An entry whose parent is missing (deleted mid-scan) or a parent cycle in a corrupt MFT must not hang or panic. Orphans are kept out of results until the parent appears. → Task 1 tests.
3. **Journal reset or truncation while offline.** The CLI must silently do a full rescan, never fail. → Task 13 test.
4. **Malformed queries.** An unclosed quote, a bad regex, `size:>abc` or `dm:2026-13` must produce a clear bilingual error with exit code 2, not a panic. → Task 3 tests.
5. **Junction and symlink loops** in fallback mode (`C:\Users\X\Application Data` → `AppData\Roaming`, and so on) must not be followed. → Task 11 test.

---

## File Structure

```
Cargo.toml                         workspace, release profile
.cargo/config.toml                 static CRT rustflags
crates/cari-core/src/
  lib.rs            re-exports
  model.rs          RawEntry, Entry, VolumeInfo, FsKind, UsnState, Meta, flags
  index.rs          VolumeIndex: build, mutations, paths, compaction
  query/mod.rs      Query, Node, Term, Cmp, parse()
  query/lexer.rs    tokens
  query/values.rs   size and date value parsing
  search.rs         search(), SearchOptions, SortKey, Hit
  fuzzy.rs          suggest()
  privacy.rs        hidden_subtrees()
  persist.rs        save(), load()
  i18n.rs           Lang, Msg, t()
crates/cari-ntfs/src/
  lib.rs
  record.rs         apply_fixup, parse_record, MftRecord, attributes
  runlist.rs        decode_runlist
  assemble.rs       assemble() → Vec<RawEntry>
  usn.rs            UsnRecord, parse_usn_buffer, apply_usn, PendingRenames
  volume.rs         [cfg(windows)] list_volumes, NtfsVolume (scan_mft, stat_by_frn, enum_usn_data)
  journal.rs        [cfg(windows)] UsnJournal query/read
crates/cari-ntfs/tests/support/mod.rs   synthetic MFT record / USN buffer builders
crates/cari-fallback/src/lib.rs        walk()
crates/cari-win/src/lib.rs             is_elevated, current_user_sid, other_profile_dirs, ui_lang
crates/cari-cli/src/
  main.rs           clap commands, exit codes
  paths.rs          data_dir()
  load.rs           load_all(): per-volume load / catch-up / rescan / save
  output.rs         plain and NDJSON printers, status table
scripts/e2e-vhd.ps1                     admin end-to-end test on a temporary NTFS VHD
```

---

### Task 1: Workspace, core model and `VolumeIndex::build`

**Files:**
- Create: `Cargo.toml`, `.cargo/config.toml`, `.gitignore`, `crates/cari-core/Cargo.toml`, `crates/cari-core/src/{lib.rs,model.rs,index.rs}`
- Test: `crates/cari-core/src/index.rs` (`#[cfg(test)] mod tests`)

**Interfaces:**
- Produces (`cari_core::model`):
  - `pub const NO_PARENT: u32 = u32::MAX;`
  - `pub mod flags { pub const DIR: u16 = 1; pub const HIDDEN: u16 = 2; pub const SYSTEM: u16 = 4; pub const DELETED: u16 = 8; pub const ORPHAN: u16 = 16; }`
  - `#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)] pub struct RawEntry { pub frn: u64, pub parent_frn: u64, pub name: String, pub is_dir: bool, pub size: u64, pub mtime: i64, pub ctime: i64, pub attrs: u32 }`. Times are FILETIME (100 ns since 1601 UTC). `attrs` are Win32 `FILE_ATTRIBUTE_*`.
  - `#[derive(Clone, Copy, Debug, Serialize, Deserialize)] pub struct Entry { pub frn: u64, pub parent: u32, pub name_off: u32, pub name_len: u32, pub lower_off: u32, pub lower_len: u32, pub size: u64, pub mtime: i64, pub ctime: i64, pub flags: u16 }`
  - `pub enum FsKind { Ntfs, Other(String) }`
  - `pub struct VolumeInfo { pub serial: u32, pub root: String, pub fs: FsKind, pub root_frn: u64 }`. `root` looks like `"C:\\"`.
  - `pub struct UsnState { pub journal_id: u64, pub next_usn: i64 }`
  - `pub struct Meta { pub size: u64, pub mtime: i64, pub ctime: i64, pub attrs: u32, pub is_dir: bool }`
  - All with `Clone, Debug, PartialEq, Serialize, Deserialize` where they hold no floats.
- Produces (`cari_core::index::VolumeIndex`):
  - `pub fn build(info: VolumeInfo, raws: Vec<RawEntry>) -> VolumeIndex`
  - `pub fn info(&self) -> &VolumeInfo`
  - `pub usn: Option<UsnState>`
  - `pub fn live_len(&self) -> usize`
  - `pub fn slots(&self) -> u32` (entry count including tombstones)
  - `pub fn entry(&self, idx: u32) -> &Entry`
  - `pub fn name(&self, idx: u32) -> &str`
  - `pub fn lower_name(&self, idx: u32) -> &str`
  - `pub fn find(&self, frn: u64) -> &[u32]`
  - `pub fn full_path(&self, idx: u32) -> String`
  - `pub fn is_searchable(&self, idx: u32) -> bool` (false when DELETED or ORPHAN, and for the root itself)

- [ ] **Step 1: Set up the repo.** In `C:\Users\Hariz\Projects\cari`:
  - Run `git init`.
  - Workspace `Cargo.toml`:
    - `members = ["crates/*"]`
    - `resolver = "3"`
    - `[profile.release]`: `opt-level = 3`, `lto = "fat"`, `codegen-units = 1`, `strip = true`, `panic = "abort"`
  - `.cargo/config.toml`: `[target.x86_64-pc-windows-msvc] rustflags = ["-C", "target-feature=+crt-static"]`
  - `.gitignore`: `/target`
  - Commit the spec and this plan: `git add -A && git commit -m "docs: Cari design and plan 1"`.

- [ ] **Step 2: Write failing tests** in `index.rs`. Helper `raw(frn, parent, name, is_dir)` builds a `RawEntry` with zero size and times. The volume uses `root_frn = 5`, `root = "C:\\"`.

```rust
#[test] fn builds_paths() {
    let ix = VolumeIndex::build(vol(), vec![raw(5,5,".",true), raw(30,5,"Users",true), raw(31,30,"Siti",true), raw(40,31,"Laporan LNPT.docx",false)]);
    let i = ix.find(40)[0];
    assert_eq!(ix.full_path(i), r"C:\Users\Siti\Laporan LNPT.docx");
    assert_eq!(ix.full_path(ix.find(5)[0]), r"C:\");
    assert_eq!(ix.live_len(), 4);
}
#[test] fn unicode_lowercase() {
    let ix = VolumeIndex::build(vol(), vec![raw(5,5,".",true), raw(9,5,"ÉCOLE 日本 😀.TXT",false)]);
    assert_eq!(ix.lower_name(ix.find(9)[0]), "école 日本 😀.txt");
    assert_eq!(ix.name(ix.find(9)[0]), "ÉCOLE 日本 😀.TXT");
}
#[test] fn orphan_not_searchable() {
    let ix = VolumeIndex::build(vol(), vec![raw(5,5,".",true), raw(50,999,"lost.txt",false)]);
    let i = ix.find(50)[0];
    assert!(!ix.is_searchable(i));
}
#[test] fn parent_cycle_terminates() {
    let ix = VolumeIndex::build(vol(), vec![raw(5,5,".",true), raw(60,61,"a",true), raw(61,60,"b",true)]);
    let p = ix.full_path(ix.find(60)[0]);   // must return, not hang
    assert!(p.ends_with("a"));
    assert!(!ix.is_searchable(ix.find(60)[0]));
}
#[test] fn hard_links_are_separate_entries() {
    let ix = VolumeIndex::build(vol(), vec![raw(5,5,".",true), raw(30,5,"A",true), raw(31,5,"B",true), raw(70,30,"x.txt",false), raw(70,31,"y.txt",false)]);
    assert_eq!(ix.find(70).len(), 2);
}
#[test] fn long_path_over_260() {
    let mut v = vec![raw(5,5,".",true)];
    for d in 0..40u64 { v.push(raw(100+d, if d==0 {5} else {99+d}, "folder_dua_puluh", true)); }
    let ix = VolumeIndex::build(vol(), v);
    assert!(ix.full_path(ix.find(139)[0]).len() > 260);
}
```

- [ ] **Step 3: Run** `cargo test -p cari-core`. Expected: compile failure (types missing).

- [ ] **Step 4: Implement** `model.rs` and `VolumeIndex::build`:
  - Names go into a `String` arena. Lowercase names (`str::to_lowercase`) go into a second arena.
  - `by_frn: HashMap<u64, SmallVec<[u32; 2]>>`.
  - The entry whose `frn == info.root_frn` gets name `""` and `parent = NO_PARENT`.
  - Resolve parents in a second pass. A missing parent sets `ORPHAN`.
  - Mark cycles ORPHAN as well. Detect them with a per-entry state vector (unvisited / in-progress / ok) while resolving reachability from the root.
  - Map `FILE_ATTRIBUTE_HIDDEN` (0x2) and `FILE_ATTRIBUTE_SYSTEM` (0x4) to flags.
  - `full_path` walks up at most 4096 levels and joins with `\`.

- [ ] **Step 5: Run** `cargo test -p cari-core`. Expected: all 6 pass.

- [ ] **Step 6: Commit.** `git commit -am "core: model and VolumeIndex::build"` (add new files first).

---

### Task 2: `VolumeIndex` mutations

**Files:** Modify `crates/cari-core/src/index.rs`.

**Interfaces:**
- Consumes: Task 1 types.
- Produces on `VolumeIndex`:
  - `pub fn insert(&mut self, raw: RawEntry) -> u32`. Resolves the parent. If the inserted entry is a directory, any ORPHAN entries whose `parent_frn` equals its frn are re-parented. Keep a `pending_children: HashMap<u64, Vec<u32>>` built during `build` for this.
  - `pub fn remove_link(&mut self, frn: u64, parent_frn: u64, name: &str) -> bool`. Name comparison is case-insensitive.
  - `pub fn remove_frn(&mut self, frn: u64) -> usize`
  - `pub fn update_meta(&mut self, frn: u64, meta: &Meta)`. Applies to all links of the frn.
  - `pub fn compact(&mut self)`. Drops DELETED slots and rebuilds the arenas and maps. Live indices may change.
  - `pub fn iter_live(&self) -> impl Iterator<Item = u32> + '_`

- [ ] **Step 1: Failing tests:**

```rust
#[test] fn insert_then_find_path() { let mut ix = base(); let i = ix.insert(raw(80,30,"baru.pdf",false)); assert_eq!(ix.full_path(i), r"C:\Users\baru.pdf"); }
#[test] fn orphan_adopted_when_parent_arrives() {
    let mut ix = VolumeIndex::build(vol(), vec![raw(5,5,".",true), raw(91,90,"anak.txt",false)]);
    ix.insert(raw(90,5,"Ibu",true));
    let i = ix.find(91)[0];
    assert!(ix.is_searchable(i)); assert_eq!(ix.full_path(i), r"C:\Ibu\anak.txt");
}
#[test] fn remove_one_hard_link_keeps_other() {
    let mut ix = with_hardlink(); // frn 70 at A\x.txt and B\y.txt
    assert!(ix.remove_link(70, 30, "X.TXT"));
    assert_eq!(ix.iter_live().filter(|&i| ix.entry(i).frn==70).count(), 1);
}
#[test] fn update_meta_all_links() { let mut ix = with_hardlink(); ix.update_meta(70,&Meta{size:42,mtime:7,ctime:6,attrs:0,is_dir:false}); assert!(ix.find(70).iter().all(|&i| ix.entry(i).size==42)); }
#[test] fn compact_preserves_paths() { let mut ix = base(); ix.remove_frn(40); ix.compact(); assert_eq!(ix.slots() as usize, ix.live_len()); assert_eq!(ix.full_path(ix.find(31)[0]), r"C:\Users\Siti"); }
```

- [ ] **Step 2: Run** `cargo test -p cari-core index`. Expected: FAIL.
- [ ] **Step 3: Implement.** Removal marks the slot DELETED and removes it from `by_frn` (tombstones, no shifting). Arenas grow on insert. `compact` copies live entries in order and remaps `parent`.
- [ ] **Step 4: Run tests.** Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -am "core: index mutations"`

---

### Task 3: Query language parsing

**Files:** Create `crates/cari-core/src/query/{mod.rs,lexer.rs,values.rs}`, `crates/cari-core/src/i18n.rs`.

**Interfaces:**
- Produces (`cari_core::query`):
  - `pub fn parse(input: &str, now: chrono::DateTime<chrono::Local>) -> Result<Query, ParseError>`
  - `pub struct Query { pub root: Option<Node> }`. `None` is an empty query, which matches nothing.
  - `pub enum Node { And(Vec<Node>), Or(Vec<Node>), Not(Box<Node>), Term(Term) }`
  - `pub enum Term`:
    - `Text { needle: String, in_path: bool }`
    - `Wild { re: regex::Regex, in_path: bool }`
    - `Regex { re: regex::Regex, in_path: bool }`
    - `Ext(Vec<String>)`
    - `Size(Cmp<u64>)`
    - `Modified(TimeRange)`
    - `Created(TimeRange)`
    - `Kind(EntryKind)`
  - `pub enum Cmp<T> { Lt(T), Le(T), Gt(T), Ge(T), Eq(T), Between(T, T) }`
  - `pub struct TimeRange { pub start: i64, pub end: i64 }`. FILETIME, half-open `[start, end)`.
  - `pub enum EntryKind { File, Folder }`
  - `pub struct ParseError { pub pos: usize, pub kind: ParseErrorKind }`
  - `pub enum ParseErrorKind { UnclosedQuote, BadRegex(String), BadSize(String), BadDate(String), UnknownField(String), Dangling }`
  - `impl ParseError { pub fn message(&self, lang: Lang) -> String }`
- Produces (`cari_core::i18n`): `pub enum Lang { Ms, En }`, `pub enum Msg { … }`, `pub fn t(lang: Lang, m: Msg) -> &'static str`. Add `Msg` variants as later tasks need them.

**Grammar (decided):**
- Whitespace = AND.
- `|` = OR and binds **tighter** than AND (Everything semantics): `a b|c` = `a AND (b OR c)`.
- `!x` = NOT.
- `"..."` = one Text term containing spaces.
- A term containing `*` or `?` becomes `Wild`, anchored to the whole name, case-insensitive.
- `/.../` = Regex, case-insensitive.
- A term containing `\` sets `in_path = true`.
- Field prefixes and their aliases:

| Field | Aliases |
|---|---|
| `ext:` | `jenis:` (list separated by `;`, stored lowercase without dot) |
| `size:` | `saiz:` |
| `modified:` | `dm:`, `ubah:` |
| `created:` | `dc:`, `cipta:` |
| `path:` | `laluan:` (sets `in_path` on the following term) |
| `folder:` | — |
| `file:` | `fail:` |

**Values (decided):**
- Size:
  - Number plus optional unit `b|kb|mb|gb|tb`, 1024-based, case-insensitive.
  - Optional operator `> < >= <= =`, or a range `1mb..10mb`.
  - A bare `size:5mb` means `Eq`.
- Date:
  - `today|hari-ini`, `yesterday|semalam`, `thisweek|this-week|minggu-ini` (week starts Monday), `thismonth|this-month|bulan-ini`, `thisyear|this-year|tahun-ini`.
  - `YYYY`, `YYYY-MM`, `YYYY-MM-DD`.
  - With operators `>` / `<` / `>=` / `<=`, or a range `a..b`.
  - All in local time, converted to FILETIME UTC.

- [ ] **Step 1: Failing tests** in `query/mod.rs`. Fixed `now` = 2026-12-24 10:00 local. Helper `p(s)` unwraps.

```rust
#[test] fn empty_is_none() { assert!(p("   ").root.is_none()); }
#[test] fn and_or_precedence() { assert!(matches!(p("a b|c").root, Some(Node::And(ref v)) if v.len()==2 && matches!(v[1], Node::Or(_)))); }
#[test] fn not_and_phrase() { assert!(matches!(p("!\"laporan akhir\"").root, Some(Node::Not(_)))); }
#[test] fn wildcard_anchored() { let Some(Node::Term(Term::Wild{re,..})) = p("*.pdf").root else { panic!() }; assert!(re.is_match("a.pdf")); assert!(!re.is_match("a.pdf.bak")); }
#[test] fn ext_list_aliases() { assert!(matches!(p("jenis:PDF;.docx").root, Some(Node::Term(Term::Ext(ref v))) if v==&["pdf","docx"])); }
#[test] fn size_units_and_range() {
    assert!(matches!(p("size:>100mb").root, Some(Node::Term(Term::Size(Cmp::Gt(104857600))))));
    assert!(matches!(p("saiz:1kb..2kb").root, Some(Node::Term(Term::Size(Cmp::Between(1024,2048))))));
}
#[test] fn date_keywords() {
    let Some(Node::Term(Term::Modified(r))) = p("ubah:hari-ini").root else { panic!() };
    assert_eq!(r.end - r.start, 864_000_000_000); // 24h in FILETIME ticks
    let Some(Node::Term(Term::Modified(w))) = p("dm:minggu-ini").root else { panic!() };
    assert_eq!(w.start, filetime_local(2026,12,21,0,0)); // Monday
}
#[test] fn path_flag() { assert!(matches!(p(r"downloads\ laporan").root, Some(Node::And(ref v)) if matches!(v[0], Node::Term(Term::Text{in_path:true,..})))); }
#[test] fn errors() {
    assert!(matches!(parse("\"abc", now()).unwrap_err().kind, ParseErrorKind::UnclosedQuote));
    assert!(matches!(parse("/[a/", now()).unwrap_err().kind, ParseErrorKind::BadRegex(_)));
    assert!(matches!(parse("size:>abc", now()).unwrap_err().kind, ParseErrorKind::BadSize(_)));
    assert!(matches!(parse("dm:2026-13", now()).unwrap_err().kind, ParseErrorKind::BadDate(_)));
    assert!(!parse("size:>abc", now()).unwrap_err().message(Lang::Ms).is_empty());
}
```
`filetime_local(y, m, d, h, min)` is a test helper (local → UTC → FILETIME). Put the production conversion `pub fn local_to_filetime(dt: NaiveDateTime) -> i64` in `query/values.rs` and reuse it.

- [ ] **Step 2: Run** `cargo test -p cari-core query`. Expected: FAIL.
- [ ] **Step 3: Implement** the lexer, then a recursive-descent parser (and-list of or-groups of unary terms), then `values.rs`. Needles are stored lowercased.
- [ ] **Step 4: Run tests.** Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -am "core: query language parser"`

---

### Task 4: Search

**Files:** Create `crates/cari-core/src/search.rs`. Test inline. Add the benchmark test `crates/cari-core/tests/perf.rs`.

**Interfaces:**
- Consumes: `VolumeIndex` (Tasks 1–2), `Query` (Task 3).
- Produces:
  - `pub enum SortKey { Name, Path, Size, Modified }`
  - `pub struct SearchOptions<'a> { pub limit: usize, pub sort: SortKey, pub descending: bool, pub show_system: bool, pub hidden: Vec<Option<&'a fixedbitset::FixedBitSet>>, pub cancel: Option<&'a std::sync::atomic::AtomicBool> }`
    - `hidden[i]` belongs to `indexes[i]`.
    - `show_system == false` excludes entries with the SYSTEM flag, and root-level names starting with `$`.
  - `pub struct Hit { pub vol: u16, pub idx: u32 }`
  - `pub struct SearchResult { pub hits: Vec<Hit>, pub total: usize, pub cancelled: bool }`
  - `pub fn search(indexes: &[&VolumeIndex], q: &Query, opts: &SearchOptions) -> SearchResult`
  - `pub fn matches(ix: &VolumeIndex, idx: u32, node: &Node) -> bool` (public for Plan 2 incremental filtering)

**Behaviour (decided):**
- `total` counts all matches. `hits` holds the top `limit` after sorting.
- Text needles test `lower_name`, or the lowercased `full_path` when `in_path`. Compute the path only for entries that already pass the name-only terms.
- Default sort: Name ascending, case-insensitive. Ties broken by Path.
- Parallelise over chunks of entry slots with rayon, checking `cancel` every 64k entries.

- [ ] **Step 1: Failing tests** (fixture of about 10 entries built with `VolumeIndex::build`):

```rust
#[test] fn substring_case_insensitive() { assert_eq!(names(run("lnpt")), ["Laporan LNPT.docx"]); }
#[test] fn unicode_query() { assert_eq!(names(run("école")), ["ÉCOLE 日本 😀.TXT"]); }
#[test] fn ext_and_size() { assert_eq!(names(run("ext:pdf size:>1mb")), ["besar.pdf"]); }
#[test] fn path_term() { assert_eq!(names(run(r"siti\ ext:docx")), ["Laporan LNPT.docx"]); }
#[test] fn folder_kind() { assert!(run("folder:").hits.iter().all(|h| is_dir(h))); }
#[test] fn limit_and_total() { let r = run_opts("a", 2); assert_eq!(r.hits.len(), 2); assert!(r.total > 2); }
#[test] fn empty_query_no_hits() { assert_eq!(run("").total, 0); }
#[test] fn orphans_and_deleted_excluded() { /* fixture has an orphan named "yatim.txt" */ assert_eq!(run("yatim").total, 0); }
#[test] fn hidden_bitset_respected() { let mut b = FixedBitSet::with_capacity(ix.slots() as usize); b.insert(idx_of("Laporan LNPT.docx")); assert_eq!(run_hidden("lnpt", &b).total, 0); }
#[test] fn system_hidden_by_default() { assert_eq!(run("$mft").total, 0); assert_eq!(run_system("$mft").total, 1); }
#[test] fn sort_size_desc() { let r = run_sorted("ext:pdf", SortKey::Size, true); assert!(sizes(&r).windows(2).all(|w| w[0] >= w[1])); }
```

- [ ] **Step 2: Run** `cargo test -p cari-core search`. Expected: FAIL.
- [ ] **Step 3: Implement** `search` and `matches`. Use `memchr::memmem::Finder` for Text needles, built once per query.
- [ ] **Step 4: Run tests.** Expected: PASS.
- [ ] **Step 5: Perf test.** In `tests/perf.rs`, `#[ignore] fn two_million_under_50ms()`:
  - Build 2,000,000 entries with pseudo-random 8–30 char names in 50,000 folders.
  - Time `search` for `"lap"` (median of 5 runs).
  - Assert < 50 ms.
  - Also assert process memory after build < 240 MB, using `GetProcessMemoryInfo` via `windows` in a cfg(windows) helper.
  - Run `cargo test -p cari-core --release --test perf -- --ignored`. Expected: PASS. If it fails, optimise (e.g. ASCII fast path, avoid per-entry allocation) before moving on.
- [ ] **Step 6: Commit.** `git commit -am "core: parallel search"`

---

### Task 5: Fuzzy suggestions

**Files:** Create `crates/cari-core/src/fuzzy.rs`.

**Interfaces:** `pub fn suggest(indexes: &[&VolumeIndex], term: &str, max: usize) -> Vec<String>`. Returns up to `max` distinct names (original case) whose lowercase stem (name without extension) is within Damerau–Levenshtein distance ≤ 2 of `term`. Ordered by distance, then name. Only searchable entries count. Skip work when `term.chars().count() < 3`.

- [ ] **Step 1: Failing tests** (fixture includes `laporan.pdf`):
  - `suggest(&[&ix], "lapran", 5) == ["laporan.pdf"]`
  - `suggest(&[&ix], "ab", 5)` is empty.
  - Results are ≤ `max`.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement** with an early exit when the length difference > 2. Parallelise with rayon.
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -am "core: fuzzy suggestions"`

---

### Task 6: Persistence

**Files:** Create `crates/cari-core/src/persist.rs`.

**Interfaces:**
- `pub fn save(ix: &VolumeIndex, path: &Path) -> std::io::Result<()>`. Compacts a clone if tombstones > 10%. Writes `path.with_extension("tmp")`, then renames over `path` (`std::fs::rename` replaces on Windows).
- `pub fn load(path: &Path) -> Result<VolumeIndex, PersistError>`
- `#[derive(thiserror::Error, Debug)] pub enum PersistError { Io(std::io::Error), BadMagic, Version { found: u32 }, Corrupt(String) }`
- File format: `b"CARIIDX\0"`, then `u32` LE version = `1`, then zstd (level 3) of postcard of `{ info, usn, names, lower, entries }`. `by_frn` and `pending_children` are rebuilt on load.

- [ ] **Step 1: Failing tests:**
  - Round-trip: paths, `usn` and `live_len` are equal after save/load, in a temp dir (use `std::env::temp_dir()` + a unique name).
  - Wrong magic → `BadMagic`.
  - Version 99 → `Version { found: 99 }`.
  - Truncated file → `Corrupt`.
  - No `.tmp` file left after save.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -am "core: index persistence"`

---

### Task 7: MFT record parsing (pure)

**Files:** Create `crates/cari-ntfs/Cargo.toml`, `src/{lib.rs,record.rs,runlist.rs}`, `tests/support/mod.rs`, `tests/record.rs`.

**Interfaces:**
- `pub fn apply_fixup(rec: &mut [u8], bytes_per_sector: usize) -> Result<(), RecordError>`
- `pub fn parse_record(rec: &[u8], rec_no: u64) -> Result<Option<MftRecord>, RecordError>`. Returns `Ok(None)` when the signature isn't `FILE` or the in-use flag is clear.
- `pub struct MftRecord { pub rec_no: u64, pub seq: u16, pub base: Option<u64>, pub is_dir: bool, pub std: Option<StdInfo>, pub names: Vec<FileName>, pub data_size: Option<u64>, pub has_attr_list: bool }`
  - `frn()` = `rec_no | (seq as u64) << 48`.
  - `base` = the base record's full reference when non-zero.
- `pub struct StdInfo { pub ctime: i64, pub mtime: i64, pub attrs: u32 }`
- `pub struct FileName { pub parent_frn: u64, pub namespace: u8, pub name: String }`
- `pub fn decode_runlist(data: &[u8]) -> Result<Vec<Run>, RecordError>`
- `pub struct Run { pub lcn: Option<i64>, pub len: u64 }` (`lcn = None` for sparse runs)
- `#[derive(thiserror::Error, Debug)] pub enum RecordError { FixupMismatch, Truncated, BadAttribute { offset: usize } }`

Attribute types to handle: `0x10` STANDARD_INFORMATION, `0x20` ATTRIBUTE_LIST (set the flag only), `0x30` FILE_NAME, `0x80` DATA, unnamed stream only (resident: value length; non-resident: real size at attribute offset 0x30). Stop at type `0xFFFFFFFF`. Ignore other types. Every offset and length must be bounds-checked: a bad offset returns `BadAttribute`, never panics.

- [ ] **Step 1: Write the test builder** in `tests/support/mod.rs`: `RecordBuilder::new(rec_no, seq).dir(bool).std(ctime, mtime, attrs).name(parent_frn, ns, "nama").data_resident(len).data_nonresident(real_size, runlist_bytes).base(frn).attr_list().build(1024, 512) -> Vec<u8>`. It writes a valid 1024-byte record with the update sequence array applied, so tests exercise `apply_fixup`.
- [ ] **Step 2: Failing tests** in `tests/record.rs`:
  - A file with Win32 name `"Laporan.docx"`, parent `5 | 5<<48`, non-resident data real size 123456 → all fields parsed and `frn()` correct.
  - A directory flag.
  - Two names (Win32 + DOS 8.3) → both returned with their namespaces.
  - Unicode name `"Résumé 日本.txt"`.
  - Corrupted fixup bytes → `FixupMismatch`.
  - An attribute length pointing past the end → `BadAttribute`.
  - Signature `BAAD` → `Ok(None)`.
  - `decode_runlist([0x21,0x10,0x00,0x01, 0x11,0x05,0xFF, 0x01,0x08, 0x00])` → `[Run{lcn:Some(256),len:16}, Run{lcn:Some(255),len:5}, Run{lcn:None,len:8}]`. The second run is relative (−1); the third is sparse.
- [ ] **Step 3: Run** `cargo test -p cari-ntfs`. Expected: FAIL.
- [ ] **Step 4: Implement.**
- [ ] **Step 5: Run.** Expected: PASS.
- [ ] **Step 6: Commit.** `git commit -am "ntfs: MFT record and runlist parsing"`

---

### Task 8: Assemble records into entries

**Files:** Create `crates/cari-ntfs/src/assemble.rs`, `tests/assemble.rs`.

**Interfaces:** `pub fn assemble(records: Vec<MftRecord>) -> Vec<cari_core::model::RawEntry>`

**Rules (decided):**
- Merge extension records (those with `base = Some(b)`) into their base: names, `data_size` and `std`, when the base lacks them.
- Drop extension records that have no base.
- For each base record, emit one `RawEntry` per name whose namespace is not `2` (DOS-only). Deduplicate by `(parent_frn, lowercase name)`.
- Directories get `size = 0`. `is_dir` comes from the record flag. Times and attrs come from `std` (0 if absent).
- Record 5 (root) is emitted with its name `"."`; `VolumeIndex::build` handles it.

- [ ] **Step 1: Failing tests:**
  - Win32 + DOS names → 1 entry with the Win32 name.
  - POSIX + Win32 names in different parents (hard link) → 2 entries.
  - A base with `has_attr_list` plus an extension record carrying the FILE_NAME and DATA → 1 entry with the extension's name and size.
  - An orphan extension record → no entry.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -am "ntfs: assemble MFT records"`

---

### Task 9: Windows volume access and MFT scan

> **Order:** do Task 10 before this task. `enum_usn_data` uses `parse_usn_buffer` from Task 10.

**Files:** Create `crates/cari-ntfs/src/volume.rs` (`#[cfg(windows)]`), `tests/live.rs`. Create `crates/cari-win/Cargo.toml`, `crates/cari-win/src/lib.rs`.

**Interfaces:**
- `cari_win::is_elevated() -> bool` (`TokenElevation`)
- `cari_ntfs::volume::list_volumes() -> std::io::Result<Vec<VolumeDesc>>`
  - Uses `FindFirstVolumeW`/`FindNextVolumeW`, `GetVolumePathNamesForVolumeNameW`, `GetVolumeInformationW` and `GetDriveTypeW`.
  - Skips volumes with no mount point and CD-ROMs.
- `pub struct VolumeDesc { pub guid_path: String, pub mount_points: Vec<String>, pub serial: u32, pub fs_name: String, pub removable: bool }`
- `pub struct NtfsVolume`:
  - `pub fn open(root: &str) -> std::io::Result<NtfsVolume>`. `CreateFileW(r"\\.\C:")`, `GENERIC_READ`, share read|write, `FILE_FLAG_NO_BUFFERING` not required.
  - `pub fn info(&self) -> cari_core::model::VolumeInfo`. `root_frn` = frn of record 5 (read its sequence from the MFT).
  - `pub fn scan_mft(&self, progress: &dyn Fn(u64, u64)) -> Result<Vec<RawEntry>, ScanError>`
  - `pub fn enum_usn_data(&self) -> std::io::Result<Vec<RawEntry>>`
  - `pub fn stat_by_frn(&self, frn: u64) -> Option<Meta>`
- `#[derive(thiserror::Error, Debug)] pub enum ScanError { Io(std::io::Error), Record(RecordError) }`

**Approach (decided):**
- `scan_mft`:
  - `FSCTL_GET_NTFS_VOLUME_DATA` gives `BytesPerFileRecordSegment`, `MftStartLcn` and `BytesPerCluster`.
  - Read record 0 at `MftStartLcn`, parse its unnamed `$DATA` runlist (extend `parse_record` to also return `data_runs: Option<Vec<Run>>`; add a test to Task 7's file).
  - Read each run in 8 MiB blocks with `ReadFile` at explicit offsets.
  - Split blocks into records; rayon `apply_fixup` + `parse_record`. `assemble` at the end.
  - Call `progress(records_done, total_records)` per block.
- `enum_usn_data`: `FSCTL_ENUM_USN_DATA` loop, parsed with Task 10's `parse_usn_buffer`, sizes and times 0.
- `stat_by_frn`: `OpenFileById` (`FILE_ID_DESCRIPTOR` type `FileIdType`, `FILE_READ_ATTRIBUTES`, `FILE_FLAG_BACKUP_SEMANTICS`), then `GetFileInformationByHandleEx(FileBasicInfo + FileStandardInfo)`. `None` on any error (file gone).

- [ ] **Step 1: Live tests** in `tests/live.rs`, all `#[ignore]` (need admin):
  - `scan_c_matches_enum`: `scan_mft("C:\\")` and `enum_usn_data` return name sets whose frn counts differ by < 1%. At least one entry `Windows` has parent = root frn.
  - `stat_known_file`: `stat_by_frn` of the frn for `C:\Windows\notepad.exe` (from scan results) has `size > 0`.
  - Non-ignored test `list_volumes_has_c`: some `mount_points` contains `C:\`.
- [ ] **Step 2: Run** `cargo test -p cari-ntfs --test live`. Expected: compile FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test -p cari-ntfs --test live` (PASS), then from an **elevated** terminal `cargo test -p cari-ntfs --release --test live -- --ignored --nocapture`. Expected: PASS. Print the scan time and the entry count; the scan must be < 10 s on C:.
- [ ] **Step 5: Commit.** `git commit -am "ntfs: volume access and MFT scan"`

---

### Task 10: USN parsing and applying changes (pure)

**Files:** Create `crates/cari-ntfs/src/usn.rs`, `tests/usn.rs` (extend `tests/support` with `UsnBufBuilder`).

**Interfaces:**
- `pub struct UsnRecord { pub frn: u64, pub parent_frn: u64, pub usn: i64, pub reason: u32, pub attrs: u32, pub name: String, pub timestamp: i64 }`
- `pub fn parse_usn_buffer(buf: &[u8]) -> Result<(i64, Vec<UsnRecord>), UsnParseError>`
  - The first 8 bytes are the next USN.
  - Records are V2 (`MajorVersion` 2) or V3 (`MajorVersion` 3, 128-bit ids: use the low 64 bits when the high 64 are zero, otherwise skip the record).
  - Unknown versions are skipped by `RecordLength`. A zero or overflowing `RecordLength` → `UsnParseError::Corrupt`.
- `#[derive(Default)] pub struct PendingRenames(HashMap<u64, (u64, String)>)`
- `pub fn apply_usn(ix: &mut VolumeIndex, recs: &[UsnRecord], stat: &mut dyn FnMut(u64) -> Option<Meta>, pending: &mut PendingRenames)`

**Rules (decided), with reason bits from `winioctl.h`:**
- `FILE_DELETE` (0x200) → `remove_link(frn, parent, name)`.
- `RENAME_OLD_NAME` (0x1000) → `pending.insert(frn, (parent, name))`.
- `RENAME_NEW_NAME` (0x2000) → remove the pending old link if present (else nothing). Insert the new link, taking meta from an existing link of the frn, else from `stat`, else size 0 and mtime = `timestamp`.
- `FILE_CREATE` (0x100) or `HARD_LINK_CHANGE` (0x10000) without delete → insert if `(parent, name)` isn't already a link of the frn.
- `CLOSE` (0x80000000) combined with any of `DATA_OVERWRITE|DATA_EXTEND|DATA_TRUNCATION` (0x1|0x2|0x4) or `BASIC_INFO_CHANGE` (0x8000) → `stat(frn)` and `update_meta` when `Some`.
- `is_dir` = `attrs & 0x10 != 0`.

- [ ] **Step 1: Failing tests:**
  - A buffer with 2 V2 records → parsed next USN and fields.
  - A V3 record → parsed.
  - `RecordLength = 0` → `Corrupt`.
  - Create → entry exists with the stat size.
  - Rename old+new across folders → old path gone, new path present, meta kept.
  - Rename of one hard link → other link untouched.
  - Delete → removed.
  - Close+extend → size updated from stat.
  - Stat returns `None` → no panic and entry kept.
- [ ] **Step 2: Run.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -am "ntfs: USN parsing and apply"`

---

### Task 11: Fallback walker

**Files:** Create `crates/cari-fallback/Cargo.toml`, `src/lib.rs`, `tests/walk.rs`.

**Interfaces:** `pub fn walk(root: &std::path::Path, excluded: &[std::path::PathBuf]) -> Vec<RawEntry>`.
- Root entry: `frn 1`, `parent_frn 1`, name `"."`.
- Other frns are assigned from an `AtomicU64` starting at 2.
- Uses `FindFirstFileExW(FindExInfoBasic, FIND_FIRST_EX_LARGE_FETCH)`, with long-path `\\?\` prefixes.
- Recursion is parallel via `rayon::scope`.
- **Does not descend** into entries with `FILE_ATTRIBUTE_REPARSE_POINT` (0x400). They are still listed as entries.
- Access-denied directories are listed but not entered.
- Excluded paths are skipped entirely (case-insensitive prefix match).
- Size, times and attrs come from `WIN32_FIND_DATAW`.

- [ ] **Step 1: Failing tests** (temp dir):
  - 3 nested folders + 5 files → 9 entries (including the root) with correct parent links. Check via `VolumeIndex::build` + `full_path`.
  - A file with a 300-char path → present.
  - A directory junction pointing at its own parent (create with `mklink /J` via `std::process::Command`; skip the test if the command fails) → the walk terminates, and the junction is an entry with no children.
  - An excluded subfolder → absent.
- [ ] **Step 2: Run** `cargo test -p cari-fallback`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -am "fallback: directory walker"`

---

### Task 12: Privacy filter and Windows helpers

**Files:** Create `crates/cari-core/src/privacy.rs`. Modify `crates/cari-win/src/lib.rs`.

**Interfaces:**
- `cari_core::privacy::hidden_subtrees(ix: &VolumeIndex, prefixes: &[String]) -> fixedbitset::FixedBitSet`
  - `prefixes` are lowercase full paths without a trailing backslash.
  - The result marks every slot whose full path equals a prefix or starts with `prefix + "\"`.
  - O(n): find the prefix directory slots first, then propagate down using a per-slot memo of "ancestor hidden" (iterate slots and walk parents with memoisation).
- `cari_win::current_user_sid() -> std::io::Result<String>` (token user → `ConvertSidToStringSidW`)
- `cari_win::other_profile_dirs(current_sid: &str) -> Vec<String>`
  - Every `ProfileImagePath` under `HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\*` whose key name ≠ `current_sid`, with environment variables expanded and lowercased.
- `cari_win::default_hidden_prefixes(root: &str, current_sid: &str) -> Vec<String>`
  - `other_profile_dirs` filtered to those under `root`.
  - Plus `<root>system volume information`.
  - Plus `<root>$recycle.bin\<sid>` for every ProfileList sid ≠ current.
  - Plus `<root>windows\csc`.
- `cari_win::ui_lang() -> cari_core::i18n::Lang`
  - The `CARI_LANG` env var (`ms` / `en`) wins.
  - Else `GetUserDefaultUILanguage() & 0x3FF == 0x3E` → `Ms`.
  - Else `En`.

- [ ] **Step 1: Failing tests:**
  - `hidden_subtrees` with prefix `c:\users\ali` marks `C:\Users\Ali` and `C:\Users\Ali\Doc\a.txt`, but not `C:\Users\Alia\b.txt` and not `C:\Users\Siti`.
  - `ui_lang` with `CARI_LANG=ms` → `Ms` (set the env var inside the test).
  - `current_user_sid()` starts with `"S-1-5-"`.
- [ ] **Step 2: Run** `cargo test -p cari-core privacy` and `cargo test -p cari-win`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -am "privacy filter and windows helpers"`

---

### Task 13: Journal reader and volume loading

**Files:** Create `crates/cari-ntfs/src/journal.rs` (`#[cfg(windows)]`). Create `crates/cari-cli/Cargo.toml` (`[[bin]] name = "cari"`), `crates/cari-cli/src/{paths.rs,load.rs}`.

**Interfaces:**
- `cari_ntfs::journal::query(vol: &NtfsVolume) -> Result<UsnState, UsnError>`
  - `FSCTL_QUERY_USN_JOURNAL`. On `ERROR_JOURNAL_NOT_ACTIVE`, call `FSCTL_CREATE_USN_JOURNAL` (MaximumSize 32 MiB, AllocationDelta 8 MiB) and query again.
- `cari_ntfs::journal::read(vol: &NtfsVolume, from: UsnState, wait: bool) -> Result<(UsnState, Vec<UsnRecord>), UsnError>`
  - `FSCTL_READ_USN_JOURNAL`, `ReasonMask = 0xFFFFFFFF`, `BytesToWaitFor = 1` when `wait`.
  - On `ERROR_JOURNAL_ENTRY_DELETED` → `Truncated`. A journal id mismatch → `Reset`.
- `#[derive(thiserror::Error, Debug)] pub enum UsnError { NotActive, Reset, Truncated, Io(std::io::Error), Parse(UsnParseError) }`
- `cari_cli::paths::data_dir() -> std::io::Result<PathBuf>` (creates it). `index_path(serial: u32) -> PathBuf`.
- `cari_cli::load::Mode { Fast, Slow }`
- `pub struct LoadedVolume { pub index: VolumeIndex, pub mode: Mode, pub stale: bool }`
- `pub fn load_volume(desc: &VolumeDesc, elevated: bool, force_rescan: bool) -> Result<LoadedVolume, LoadError>`
- `pub fn load_all(force_rescan: bool) -> (Vec<LoadedVolume>, Vec<(String, LoadError)>)`. Volumes in parallel; errors are collected, not fatal.

**`load_volume` decision table:**

| Condition | Action | Result |
|---|---|---|
| NTFS + elevated + saved index exists + journal id matches + saved `next_usn` ≥ journal `FirstUsn` | Load, `read` until no records (non-blocking), `apply_usn`, save if any changes | `Fast`, `stale = false` |
| NTFS + elevated, any other case (no file, `Reset`, `Truncated`, `PersistError`, `force_rescan`) | `scan_mft` (on `ScanError`, `enum_usn_data` + stat for each entry in parallel), set `usn = query()`, save | `Fast`, `stale = false` |
| Not elevated, or not NTFS, with a saved index | Load | `Slow`, `stale = true` |
| Not elevated, or not NTFS, without a saved index, or `force_rescan` | `walk(root)`, save | `Slow`, `stale = false` |

- [ ] **Step 1: Failing tests** in `load.rs`, using a fake trait seam:
  - Define `trait VolumeSource { fn scan(&self) -> Result<Vec<RawEntry>, String>; fn journal(&self) -> Result<UsnState, UsnError>; fn read(&self, from: UsnState) -> Result<(UsnState, Vec<UsnRecord>), UsnError>; fn stat(&self, frn: u64) -> Option<Meta>; }` in `load.rs`, implemented for `NtfsVolume` and by a test fake.
  - Test `catch_up_applies_changes`: saved index plus a fake journal with the same id returning one create record → the new file is searchable, and `scan` is never called (the fake panics if it is).
  - Test `journal_reset_triggers_rescan`: saved id 1, fake journal id 2 → `scan` called, `stale == false`.
  - Test `truncated_triggers_rescan`: `read` returns `Truncated` → rescan.
  - Test `corrupt_index_file_triggers_rescan`: garbage bytes in the index file → rescan, no error.
- [ ] **Step 2: Run** `cargo test -p cari-cli`. Expected: FAIL.
- [ ] **Step 3: Implement** `journal.rs`, `paths.rs` and `load.rs`. Unit tests use a temp data dir via env var `CARI_DATA_DIR` (honoured by `data_dir()` before the other rules; document it as test-only).
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -am "cli: journal reader and volume loading"`

---

### Task 14: CLI commands and output

**Files:** Create `crates/cari-cli/src/{main.rs,output.rs}`. Test: `crates/cari-cli/tests/cli.rs`.

**Interfaces:** command line, with Malay names first and English aliases:

```
cari cari <QUERY> [--limit N (default 100)] [--json] [--sort name|path|size|modified] [--desc] [--semua|--all] [--sistem|--system]
     alias: search
cari status                      alias: (same)
cari indeks-semula               alias: reindex
```

**Behaviour (decided):**
- `cari cari`:
  1. `load_all(false)`.
  2. Parse with `Local::now()`. On error: print `ParseError::message(lang)` to stderr, exit 2.
  3. Build hidden bitsets from `default_hidden_prefixes`, unless `--semua`.
  4. Run `search`.
- Plain output: one full path per line on stdout. A summary line on stderr:
  - BM: `"{n} daripada {total} hasil ({ms} ms)"`
  - EN: `"{n} of {total} results ({ms} ms)"`
  - Followed by `" · mod perlahan, hasil mungkin lapuk"` / `" · slow mode, results may be stale"` when any volume is stale.
  - When total = 0 and `suggest` returns names: `"Mungkin maksud anda:"` / `"Did you mean:"` plus up to 5 names.
- `--json`: NDJSON on stdout, one object per hit: `{"path","name","size","modified","created","is_dir","stale"}`. Times are RFC 3339 UTC; `stale` is that volume's flag. No summary on stderr.
- `status`: one line per volume: `root  fs  entries  mode(laju|perlahan / fast|slow)  stale  index-file-age`. Then load errors, if any.
- `indeks-semula`: `load_all(true)`, then a `status`-style summary.
- Exit codes per Global Constraints. Volume load errors alone don't make exit 2 when at least one volume loaded.
- All strings come from `cari_core::i18n` (add `Msg` variants).

- [ ] **Step 1: Failing tests** in `tests/cli.rs`. Build a temp folder tree; run the built binary (`env!("CARGO_BIN_EXE_cari")`) with `CARI_DATA_DIR` set to a temp dir and `CARI_ROOTS=<temp folder>`. `CARI_ROOTS` is a test-only env var that, when set, replaces `list_volumes()` with the given roots in slow mode; implement it in `load_all`.
  - `cari cari laporan --json` → exit 0, each line parses as JSON, the `name` set equals the fixture files containing "laporan".
  - `cari cari zzzz` → exit 1.
  - `cari cari "\"abc"` → exit 2, stderr non-empty.
  - `CARI_LANG=ms cari cari laporam` → stderr contains `"Mungkin maksud anda"`.
  - `cari status` → exit 0, mentions the temp root.
- [ ] **Step 2: Run** `cargo test -p cari-cli --test cli`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: PASS.
- [ ] **Step 5: Manual check, elevated terminal:**
  - Run `cargo build --release`.
  - Run `target\release\cari.exe indeks-semula`, then `target\release\cari.exe cari "ext:docx lnpt"`.
  - Create a file `C:\Users\Hariz\Desktop\ujian-cari.txt` and run `cari cari ujian-cari`. Expected: found, with no rescan (the run takes < 1 s).
  - Check the size: `(Get-Item target\release\cari.exe).Length -lt 10MB` is `True`.
- [ ] **Step 6: Commit.** `git commit -am "cli: commands and output"`

---

### Task 15: End-to-end test on a temporary NTFS volume

**Files:** Create `scripts/e2e-vhd.ps1`, `README.md` (short BM/EN usage and build instructions).

**Script behaviour (decided):**
1. Require admin; exit 2 with a message otherwise.
2. Create a 512 MB dynamic VHDX at `$env:TEMP\cari-e2e.vhdx` using a diskpart script (`create vdisk … type=expandable`, `attach vdisk`, `create partition primary`, `format fs=ntfs quick label=CARIE2E`, `assign letter=<first free letter>`).
3. Populate:
   - 5,000 files in 200 folders
   - `Résumé 日本 😀.txt`
   - a 300-char path
   - a hard link (`fsutil hardlink create`)
   - a 50 MB file (`fsutil file createnew`)
   - a junction loop
4. With `CARI_DATA_DIR` set to a temp dir:
   - `cari indeks-semula`
   - Assert `cari cari "ext:txt" --json --limit 100000` line count = the expected number of `.txt` paths, including both hard-link paths.
   - Assert `cari cari "size:>40mb" --json` returns the big file.
   - Assert `cari cari "日本"` finds the Unicode file.
5. Rename a file, delete a file, create a file. Run `cari cari` again and assert the changes appear without a rescan: `status` file age unchanged, or the time < 1 s.
6. Write over the VHDX's journal state: run `fsutil usn deletejournal /d <letter>:`, then `cari cari x`. Assert exit 0 and that a rescan happened (index file modified).
7. Detach and delete the VHDX in a `finally` block. Print PASS/FAIL per check, exit 0 only if all pass.

- [ ] **Step 1:** Write `scripts/e2e-vhd.ps1` and `README.md`.
- [ ] **Step 2: Run** from an elevated PowerShell: `cargo build --release; .\scripts\e2e-vhd.ps1 -Exe target\release\cari.exe`. Expected: all checks PASS, exit 0.
- [ ] **Step 3:** Fix any failure in the owning crate (add a regression unit test there first), then rerun.
- [ ] **Step 4: Commit.** `git commit -am "e2e: VHD test script and README"`

---

## Plans that follow (not in scope here)

- **Plan 2, UI + indexer process:**
  - `cari.exe --indexer` elevated process.
  - Named pipe `\\.\pipe\cari-<SID>` with ACL and per-client privacy filtering (§7.10 of the spec).
  - Live USN thread (`journal::read(wait=true)`) and `ReadDirectoryChangesW` for slow mode.
  - egui window, hotkey, tray, context menu and drag-out (§7.6).
  - Settings file (§7.9).
- **Plan 3, distribution:**
  - minisign-verified silent update (§7.8).
  - Start with Windows via Task Scheduler + `C:\Program Files\Cari` copy (§7.11-1).
  - GitHub Actions release, MIT licence.
