//! Release-mode benchmark of privacy-mask recompute on the Plan 1 2M-entry
//! synthetic index:
//! `cargo test -p cari-engine --release --test mask_perf -- --ignored --nocapture`
#![cfg(windows)]

use std::sync::atomic::AtomicBool;
use std::time::Instant;

use cari_core::{FsKind, RawEntry, VolumeIndex, VolumeInfo};
use cari_engine::load::{LoadedVolume, Mode};
use cari_engine::privacy::PrivacyMasks;
use cari_engine::service::{ConnId, Service, Volume};
use cari_ipc::proto::{Lang, Response, SearchReq, SortKey};

const ENTRIES: u64 = 2_000_000;
const FOLDERS: u64 = 50_000;
const ROOT: u64 = 5;
const FIRST_FOLDER: u64 = 1_000;

/// xorshift64*, as in `cari-core/tests/perf.rs`.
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

fn raw(frn: u64, parent_frn: u64, name: String, is_dir: bool) -> RawEntry {
    RawEntry {
        frn,
        parent_frn,
        name,
        is_dir,
        size: 0,
        mtime: 0,
        ctime: 0,
        attrs: 0,
    }
}

fn index(root: &str) -> VolumeIndex {
    index_of(root, ENTRIES)
}

/// `entries` entries in `FOLDERS` folders below the root.
fn index_of(root: &str, entries: u64) -> VolumeIndex {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut v = Vec::with_capacity(entries as usize + 1);
    v.push(raw(ROOT, ROOT, ".".into(), true));
    for i in 0..FOLDERS {
        v.push(raw(FIRST_FOLDER + i, ROOT, rng.name(), true));
    }
    for i in 0..(entries - FOLDERS) {
        let parent = FIRST_FOLDER + rng.next() % FOLDERS;
        v.push(raw(FIRST_FOLDER + FOLDERS + i, parent, rng.name(), false));
    }
    let info = VolumeInfo {
        serial: 0x2000,
        root: root.into(),
        fs: FsKind::Ntfs,
        root_frn: ROOT,
    };
    VolumeIndex::build(info, v)
}

#[test]
#[ignore = "release benchmark"]
fn mask_recompute_on_2m_entries() {
    let dir = std::env::temp_dir().join(format!("cari-mask-perf-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let root = format!("{}\\", dir.display());
    let sid = "S-1-5-21-9-9-9-500";

    let masks = PrivacyMasks::new();
    let mut v = Volume::new(index(&root), Mode::Fast, 1);
    // Swapped in and out to give the index a new id without copying it.
    let mut spare = VolumeIndex::build(v.index().info().clone(), Vec::new());
    let mut worst = 0u128;
    for generation in 1..=5 {
        // A new index object each time, so the mask is recomputed in full
        // (the worst case) rather than extended.
        v.generation = generation;
        let ix = v.replace_index(spare);
        spare = v.replace_index(ix);
        let t = Instant::now();
        let bits = masks.get(sid, 0, &v);
        let ms = t.elapsed().as_millis();
        worst = worst.max(ms);
        println!(
            "mask recompute {generation}: {ms} ms ({} slots)",
            bits.len()
        );
    }
    let t = Instant::now();
    masks.get(sid, 0, &v);
    println!("mask reuse: {} us", t.elapsed().as_micros());

    let svc = Service::new(
        vec![LoadedVolume {
            index: v.replace_index(spare),
            mode: Mode::Fast,
            stale: false,
            save_error: None,
            warnings: Vec::new(),
            index_file: None,
            borrowed: false,
        }],
        dir.clone(),
    );
    let req = SearchReq {
        seq: 1,
        query: "abc".into(),
        page: 200,
        sort: SortKey::Name,
        descending: false,
        show_all: false,
        show_system: false,
        lang: Lang::En,
    };
    for label in [
        "first search (mask computed)",
        "second search (mask reused)",
    ] {
        let t = Instant::now();
        let r = svc.search(sid, ConnId(1), &req, &AtomicBool::new(false));
        let Response::Results { total, .. } = r else {
            panic!("{r:?}")
        };
        println!("{label}: {} ms, {total} hits", t.elapsed().as_millis());
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(worst < 2_000, "mask recompute took {worst} ms");
}

/// Plan 2 Task 13 carry: on a busy C: every live write gives the volume a
/// new generation. A search after one used to recompute the whole mask
/// (O(n)); now it extends the mask to the new slots. Entries come from
/// `CARI_PERF_ENTRIES` (default 2,000,000; Boss's C: has about 7,800,000):
/// `cargo test -p cari-engine --release --test mask_perf -- --ignored --nocapture`
#[test]
#[ignore = "release benchmark"]
fn mask_after_live_writes() {
    let entries: u64 = std::env::var("CARI_PERF_ENTRIES")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(ENTRIES);
    let dir = std::env::temp_dir().join(format!("cari-mask-live-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let root = format!("{}\\", dir.display());
    let sid = "S-1-5-21-9-9-9-500";

    let t = Instant::now();
    let ix = index_of(&root, entries);
    println!("{} entries built in {:?}", ix.live_len(), t.elapsed());
    let svc = Service::new(
        vec![LoadedVolume {
            index: ix,
            mode: Mode::Fast,
            stale: false,
            save_error: None,
            warnings: Vec::new(),
            index_file: None,
            borrowed: false,
        }],
        dir.clone(),
    );
    let req = |seq: u64| SearchReq {
        seq,
        query: "abc".into(),
        page: 200,
        sort: SortKey::Name,
        descending: false,
        show_all: false,
        show_system: false,
        lang: Lang::En,
    };
    let search = |seq: u64| {
        let t = Instant::now();
        let r = svc.search(sid, ConnId(1), &req(seq), &AtomicBool::new(false));
        assert!(matches!(r, Response::Results { .. }), "{r:?}");
        t.elapsed()
    };
    let first = search(1);
    let full = svc.masks().computations();
    println!("first search (full mask): {first:?}");
    let reuse = search(2);
    println!("same generation (mask reused): {reuse:?}");

    // One live batch: 4,096 new files under existing folders.
    let mut next_frn = 50_000_000u64;
    let mut worst = std::time::Duration::ZERO;
    let mut total = std::time::Duration::ZERO;
    const ROUNDS: u64 = 10;
    for round in 0..ROUNDS {
        svc.modify(0, |v| {
            for i in 0..4_096u64 {
                let parent = FIRST_FOLDER + (round * 4_096 + i) % FOLDERS;
                v.index_mut()
                    .insert(raw(next_frn, parent, format!("baru-{next_frn}.tmp"), false));
                next_frn += 1;
            }
        })
        .unwrap();
        let took = search(3 + round);
        worst = worst.max(took);
        total += took;
    }
    let extended = svc.masks().extensions();
    println!(
        "search after a 4,096-file live batch (mask extended): mean {:?}, worst {worst:?} \
         over {ROUNDS} rounds; {extended} extensions, {} full",
        total / ROUNDS as u32,
        svc.masks().computations() - extended,
    );

    // For comparison: what a full recompute costs at this size now.
    let set = svc.volumes();
    let v = set[0].read().unwrap();
    let masks = PrivacyMasks::new();
    let t = Instant::now();
    masks.get(sid, 0, &v);
    let recompute = t.elapsed();
    println!("full mask recompute alone: {recompute:?}");
    drop(v);
    drop(set);

    let t = Instant::now();
    let p = cari_win::default_hidden_prefixes("C:\\", sid);
    println!(
        "reading the machine's hidden folders for C: (registry, listings): {:?} ({} rules)",
        t.elapsed(),
        p.hide.len() + p.allow.len()
    );
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(full, 1);
    assert_eq!(
        extended as u64, ROUNDS,
        "every batch should extend the mask"
    );
}
