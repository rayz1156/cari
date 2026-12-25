//! Tests against the real C: volume. The `#[ignore]` ones need an elevated
//! terminal:
//!
//! `cargo test -p cari-ntfs --release --test live -- --ignored --nocapture`
#![cfg(windows)]

use std::collections::HashSet;
use std::time::Instant;

use cari_core::model::RawEntry;
use cari_ntfs::volume::{NtfsVolume, list_volumes};

const REC_NO_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

fn open_c() -> NtfsVolume {
    NtfsVolume::open("C:\\").expect("open C: (run elevated)")
}

fn child<'a>(entries: &'a [RawEntry], parent: u64, name: &str) -> Option<&'a RawEntry> {
    entries
        .iter()
        .find(|e| e.parent_frn == parent && e.name.eq_ignore_ascii_case(name))
}

#[test]
fn list_volumes_has_c() {
    let vols = list_volumes().unwrap();
    for v in &vols {
        println!(
            "{} {:?} {:08X} {} removable={}",
            v.guid_path, v.mount_points, v.serial, v.fs_name, v.removable
        );
    }
    assert!(vols.iter().any(|v| {
        v.mount_points
            .iter()
            .any(|m| m.eq_ignore_ascii_case("C:\\"))
    }));
}

#[test]
fn open_needs_elevation_and_fails_cleanly() {
    let res = NtfsVolume::open("C:\\");
    if cari_win::is_elevated() {
        assert!(res.is_ok(), "{:?}", res.err());
    } else {
        let err = res
            .err()
            .expect("opening a raw volume must fail unelevated");
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err}");
    }
}

#[test]
fn open_rejects_a_root_that_is_not_a_volume() {
    for root in ["", "C", "relative\\path", "\\\\server\\share\\"] {
        let err = NtfsVolume::open(root).err().expect(root);
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::InvalidInput,
            "{root:?}: {err}"
        );
    }
}

#[test]
#[ignore = "needs an elevated terminal"]
fn scan_c_root_is_record_5() {
    let vol = open_c();
    let info = vol.info();
    assert_eq!(info.root, "C:\\");
    assert_eq!(info.root_frn & REC_NO_MASK, 5, "{:#x}", info.root_frn);
    // Record 5 read from the $MFT and the file system's id for C:\ agree.
    assert_eq!(info.root_frn, vol.root_file_id().unwrap());
    let entries = vol.scan_mft(&|_, _| {}).unwrap();
    let roots: Vec<_> = entries.iter().filter(|e| e.frn == info.root_frn).collect();
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0].parent_frn, info.root_frn);
    assert!(roots[0].is_dir);
}

#[test]
#[ignore = "needs an elevated terminal"]
fn scan_c_matches_enum() {
    let vol = open_c();
    let root = vol.info().root_frn;
    let scanned = vol.scan_mft(&|_, _| {}).unwrap();
    let enumerated = vol.enum_usn_data().unwrap();

    let a: HashSet<u64> = scanned.iter().map(|e| e.frn).collect();
    let b: HashSet<u64> = enumerated.iter().map(|e| e.frn).collect();
    let diff = a.len().abs_diff(b.len()) as f64 / a.len().max(b.len()) as f64;
    println!(
        "scan: {} entries, {} frns; enum: {} entries, {} frns; diff {:.3}%",
        scanned.len(),
        a.len(),
        enumerated.len(),
        b.len(),
        diff * 100.0
    );
    assert!(diff < 0.01);

    for entries in [&scanned, &enumerated] {
        let windows = child(entries, root, "Windows").expect("C:\\Windows under the root");
        assert!(windows.is_dir);
        assert_eq!(entries.iter().filter(|e| e.frn == root).count(), 1);
    }
}

#[test]
#[ignore = "needs an elevated terminal"]
fn stat_known_file() {
    let vol = open_c();
    let root = vol.info().root_frn;
    let entries = vol.scan_mft(&|_, _| {}).unwrap();
    let windows = child(&entries, root, "Windows").unwrap();
    let notepad = child(&entries, windows.frn, "notepad.exe").unwrap();
    let meta = vol.stat_by_frn(notepad.frn).expect("stat notepad.exe");
    println!("{meta:?}");
    assert!(meta.size > 0);
    assert!(!meta.is_dir);
    assert!(meta.mtime > 0);
    // The MFT scan and the file system agree on the size.
    assert_eq!(meta.size, notepad.size);

    let dir = vol.stat_by_frn(windows.frn).unwrap();
    assert!(dir.is_dir);
    // A reference that names no file.
    assert_eq!(vol.stat_by_frn(0xFFFF_0000_FFFF_FFF0), None);
}

#[test]
#[ignore = "needs an elevated terminal"]
fn scan_time_and_count() {
    let vol = open_c();
    let start = Instant::now();
    let last = std::cell::Cell::new((0, 0));
    let (entries, stats) = vol
        .scan_mft_with_stats(&|done, total| {
            assert!(done <= total);
            assert!(done >= last.get().0, "progress went backwards");
            last.set((done, total));
        })
        .unwrap();
    let elapsed = start.elapsed();
    println!("scan of C: took {elapsed:?}: {} entries", entries.len());
    println!("{stats:#?}");
    println!("skipped: {}", stats.skipped());
    // Plan 2 Task 13: pipelined reads should be >= 1.5x faster than the
    // sequential scan's 39 s on Boss's C: (7.8M entries). Recorded only;
    // the budget below is the rule.
    println!(
        "speed-up over the 39 s sequential baseline: {:.2}x (target >= 1.5x)",
        39.0 / elapsed.as_secs_f64()
    );
    assert_eq!(last.get().0, last.get().1, "progress must end at the total");
    assert_eq!(stats.records, last.get().1);
    // Spec §8: < 10 s for a C: of 1–2 million files. Scale the budget
    // for bigger volumes (10 s per 2 million entries). Run this test alone
    // (`--test-threads=1`): other tests here scan C: too and share the disk.
    let budget = 10.0 * (entries.len() as f64 / 2_000_000.0).max(1.0);
    assert!(
        elapsed.as_secs_f64() < budget,
        "scan took {elapsed:?} for {} entries (budget {budget:.0} s)",
        entries.len()
    );

    let start = Instant::now();
    let enumerated = vol.enum_usn_data().unwrap();
    println!(
        "enum_usn_data took {:?}: {} entries",
        start.elapsed(),
        enumerated.len()
    );
}

#[test]
#[ignore = "needs an elevated terminal"]
fn journal_sees_a_new_file() {
    use cari_ntfs::journal;

    let vol = open_c();
    let start = journal::query(&vol).expect("query journal");
    println!("journal {:016X} next {}", start.journal_id, start.next_usn);
    let name = format!("cari-journal-{}.tmp", std::process::id());
    let path = std::env::temp_dir().join(&name);
    std::fs::write(&path, b"x").unwrap();
    std::fs::remove_file(&path).unwrap();

    let (next, records) = journal::read(&vol, start.clone(), false).expect("read journal");
    println!("{} records, next {}", records.len(), next.next_usn);
    assert_eq!(next.journal_id, start.journal_id);
    assert!(next.next_usn > start.next_usn);
    assert!(
        records.iter().any(|r| r.name == name),
        "new file not in the journal"
    );
    // Nothing more after the position just returned.
    let (_, again) = journal::read(&vol, next, false).expect("read journal again");
    assert!(again.iter().all(|r| r.name != name));
}
