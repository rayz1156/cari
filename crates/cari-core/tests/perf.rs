//! Release-mode benchmark: `cargo test -p cari-core --release --test perf -- --ignored --nocapture`

use std::time::{Duration, Instant};

use cari_core::query::parse;
use cari_core::search::{SearchOptions, search};
use cari_core::{FsKind, RawEntry, VolumeIndex, VolumeInfo};
use chrono::Local;

const ENTRIES: u64 = 2_000_000;
const FOLDERS: u64 = 50_000;
const ROOT: u64 = 5;
const FIRST_FOLDER: u64 = 1_000;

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
        let mut e = mk(FIRST_FOLDER + FOLDERS + i, parent, rng.name(), false);
        e.size = rng.next() % (1 << 24);
        e.mtime = (rng.next() % (1 << 40)) as i64;
        v.push(e);
    }
    v
}

/// Private bytes of this process, if measurable.
#[cfg(windows)]
fn process_bytes() -> Option<usize> {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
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

#[test]
#[ignore]
fn two_million_under_50ms() {
    let info = VolumeInfo { serial: 1, root: "C:\\".to_string(), fs: FsKind::Ntfs, root_frn: ROOT };
    let raws = raws();
    let t = Instant::now();
    let ix = VolumeIndex::build(info, raws);
    let build = t.elapsed();
    let mem = process_bytes();
    assert_eq!(ix.live_len() as u64, ENTRIES + 1);

    let q = parse("lap", Local::now()).expect("query parses");
    let opts = SearchOptions { limit: 1000, ..SearchOptions::default() };
    let _warm = search(&[&ix], &q, &opts);
    let mut times: Vec<Duration> = (0..5)
        .map(|_| {
            let t = Instant::now();
            let r = search(&[&ix], &q, &opts);
            let d = t.elapsed();
            assert!(r.total > 0);
            d
        })
        .collect();
    times.sort();
    let median = times[2];
    let r = search(&[&ix], &q, &opts);
    println!("build {build:?}, median query {median:?} ({} hits)", r.total);
    println!("process private bytes after build: {:?} MB", mem.map(|m| m / (1 << 20)));
    assert!(median < Duration::from_millis(50), "query took {median:?}");
    if let Some(m) = mem {
        assert!(m < 240 * (1 << 20), "memory {} MB", m / (1 << 20));
    }
}
