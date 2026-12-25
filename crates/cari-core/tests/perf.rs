//! Release-mode benchmark: `cargo test -p cari-core --release --test perf -- --ignored --nocapture`

use std::time::{Duration, Instant};

use cari_core::persist::{load, save};
use cari_core::query::parse;
use cari_core::search::{SearchOptions, search};
use cari_core::{FsKind, RawEntry, VolumeIndex, VolumeInfo};
use chrono::Local;

const ENTRIES: u64 = 2_000_000;
const FOLDERS: u64 = 50_000;
const ROOT: u64 = 5;
const FIRST_FOLDER: u64 = 1_000;
/// Every 40th file is `index.js` (48,750 of them) and every 40th a `.pdf`.
const SPECIAL_EVERY: u64 = 40;
/// Budget for the required queries.
const BUDGET: Duration = Duration::from_millis(50);

/// xorshift64*: deterministic, no dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn name(&mut self) -> String {
        let len = 8 + (self.next() % 23) as usize;
        (0..len)
            .map(|_| match self.next() % 28 {
                n @ 0..=25 => (b'a' + n as u8) as char,
                26 => '.',
                _ => '-',
            })
            .collect()
    }
}

fn raws() -> Vec<RawEntry> {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut v = Vec::with_capacity(ENTRIES as usize + 1);
    let mk = |frn, parent_frn, name, is_dir| RawEntry {
        frn,
        parent_frn,
        name,
        is_dir,
        size: 0,
        mtime: 0,
        ctime: 0,
        attrs: 0,
    };
    v.push(mk(ROOT, ROOT, ".".to_string(), true));
    for i in 0..FOLDERS {
        v.push(mk(FIRST_FOLDER + i, ROOT, rng.name(), true));
    }
    for i in 0..(ENTRIES - FOLDERS) {
        let parent = FIRST_FOLDER + rng.next() % FOLDERS;
        let name = match i % SPECIAL_EVERY {
            0 => "index.js".to_string(),
            1 => rng.name() + ".pdf",
            _ => rng.name(),
        };
        let mut e = mk(FIRST_FOLDER + FOLDERS + i, parent, name, false);
        e.size = rng.next() % (1 << 24);
        e.mtime = (rng.next() % (1 << 40)) as i64;
        v.push(e);
    }
    v
}

/// Private bytes of this process, if measurable.
#[cfg(windows)]
fn process_bytes() -> Option<usize> {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: `c` is a valid out-structure whose `cb` holds its size, and
    // `GetCurrentProcess` returns a pseudo handle that needs no closing.
    unsafe {
        let mut c: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) == 0 {
            return None;
        }
        Some(c.PagefileUsage)
    }
}

#[cfg(not(windows))]
fn process_bytes() -> Option<usize> {
    None
}

/// Median of 5 timed runs after one warm-up, and the match count.
fn measure(ix: &VolumeIndex, query: &str, limit: usize) -> (Duration, usize) {
    let q = parse(query, Local::now()).expect("query parses");
    let opts = SearchOptions {
        limit,
        ..SearchOptions::default()
    };
    let _warm = search(&[ix], &q, &opts);
    let mut total = 0;
    let mut times: Vec<Duration> = (0..5)
        .map(|_| {
            let t = Instant::now();
            let r = search(&[ix], &q, &opts);
            let d = t.elapsed();
            total = r.total;
            d
        })
        .collect();
    times.sort();
    (times[2], total)
}

/// Time save and load (median of 5, warm file cache) and report the file size.
fn persistence(ix: &VolumeIndex) {
    let path = std::env::temp_dir().join(format!("cari-perf-{}.bin", std::process::id()));
    let median = |mut f: Box<dyn FnMut() + '_>| {
        let mut times: Vec<Duration> = (0..5)
            .map(|_| {
                let t = Instant::now();
                f();
                t.elapsed()
            })
            .collect();
        times.sort();
        times[2]
    };
    let saved = median(Box::new(|| save(ix, &path).expect("save")));
    let size = std::fs::metadata(&path).expect("saved file").len();
    let mut live = 0;
    let loaded = median(Box::new(|| live = load(&path).expect("load").live_len()));
    let _ = std::fs::remove_file(&path);
    assert_eq!(live, ix.live_len());
    println!(
        "save {saved:.3?}, load {loaded:.3?}, file {:.1} MB",
        size as f64 / f64::from(1 << 20)
    );
    assert!(loaded < Duration::from_secs(1), "load {loaded:?}");
}

#[test]
#[ignore]
fn two_million_under_50ms() {
    let info = VolumeInfo {
        serial: 1,
        root: "C:\\".to_string(),
        fs: FsKind::Ntfs,
        root_frn: ROOT,
    };
    let raws = raws();
    let t = Instant::now();
    let ix = VolumeIndex::build(info, raws);
    let build = t.elapsed();
    let mem = process_bytes();
    assert_eq!(ix.live_len() as u64, ENTRIES + 1);

    println!("build {build:?}");
    println!(
        "process private bytes after build: {:?} MB",
        mem.map(|m| m / (1 << 20))
    );

    let all = usize::MAX;
    // (query, limit, must meet the budget)
    let cases = [
        ("lap", 1000, true),
        ("*lap*", 1000, true),
        ("*.pdf", 1000, true),
        ("index.js", 1000, true),
        ("ext:js", 1000, true),
        ("*.pdf|*.js", 1000, true),
        ("*.pdf|*.zzz", 1000, true),
        ("a *.pdf|*.js", 1000, true),
        ("lap|qzx", 1000, true),
        ("lap", all, false),
        ("index.js", all, false),
        ("ext:js", all, false),
        (r"abc\", 1000, false),
        ("a", 1000, false),
    ];
    let mut over = Vec::new();
    for (query, limit, required) in cases {
        let (median, total) = measure(&ix, query, limit);
        let limit = if limit == all {
            "max".to_string()
        } else {
            limit.to_string()
        };
        let kind = if required { "required" } else { "best effort" };
        println!("{query:<13} limit {limit:<5} {median:>12.3?} {total:>8} hits  ({kind})");
        if required && median >= BUDGET {
            over.push(format!("{query}: {median:?}"));
        }
    }
    persistence(&ix);
    assert!(over.is_empty(), "over {BUDGET:?}: {over:?}");
    if let Some(m) = mem {
        assert!(m < 240 * (1 << 20), "memory {} MB", m / (1 << 20));
    }
}
