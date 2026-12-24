mod support;

use cari_core::VolumeIndex;
use cari_core::model::{FsKind, Meta, RawEntry, VolumeInfo, flags};
use cari_ntfs::{PendingRenames, UsnParseError, UsnRecord, apply_usn, parse_usn_buffer};
use support::{Usn, UsnBufBuilder};

const CREATE: u32 = 0x100;
const DELETE: u32 = 0x200;
const EXTEND: u32 = 0x2;
const BASIC: u32 = 0x8000;
const OLD: u32 = 0x1000;
const NEW: u32 = 0x2000;
const HARDLINK: u32 = 0x10000;
const CLOSE: u32 = 0x8000_0000;
const DIR: u32 = 0x10;

const ROOT: u64 = 5 | 5 << 48;
const A: u64 = 30 | 1 << 48;
const B: u64 = 31 | 1 << 48;
const F: u64 = 70 | 1 << 48;
const F2: u64 = 70 | 2 << 48;

fn sample(name: &str) -> Usn {
    Usn {
        frn: F,
        parent: A,
        usn: 100,
        timestamp: 555,
        reason: CREATE,
        attrs: 0x20,
        name: name.to_string(),
    }
}

// ---- parsing ----

#[test]
fn parses_v2_records_and_next_usn() {
    let second = Usn {
        frn: 9,
        parent: 8,
        usn: 200,
        timestamp: 777,
        reason: DELETE | CLOSE,
        attrs: 0x10,
        name: "Laporan 日本 😀".to_string(),
    };
    let buf = UsnBufBuilder::new(4096)
        .v2(&sample("a.txt"))
        .v2(&second)
        .build();
    let (next, recs) = parse_usn_buffer(&buf).unwrap();
    assert_eq!(next, 4096);
    assert_eq!(
        recs,
        vec![
            UsnRecord {
                frn: F,
                parent_frn: A,
                usn: 100,
                reason: CREATE,
                attrs: 0x20,
                name: "a.txt".to_string(),
                timestamp: 555,
            },
            UsnRecord {
                frn: 9,
                parent_frn: 8,
                usn: 200,
                reason: DELETE | CLOSE,
                attrs: 0x10,
                name: "Laporan 日本 😀".to_string(),
                timestamp: 777,
            },
        ]
    );
}

#[test]
fn parses_v3_and_skips_ids_wider_than_64_bits() {
    let r = sample("v3.bin");
    let buf = UsnBufBuilder::new(1)
        .v3(&r, 1, 0)
        .v3(&r, 0, 1)
        .v3(&r, 0, 0)
        .build();
    let (_, recs) = parse_usn_buffer(&buf).unwrap();
    assert_eq!(recs.len(), 1);
    assert_eq!((recs[0].frn, recs[0].parent_frn), (F, A));
    assert_eq!((recs[0].usn, recs[0].timestamp), (100, 555));
    assert_eq!((recs[0].reason, recs[0].attrs), (CREATE, 0x20));
    assert_eq!(recs[0].name, "v3.bin");
}

#[test]
fn skips_unknown_major_version() {
    let buf = UsnBufBuilder::new(1).other(4, 80).v2(&sample("a")).build();
    let (_, recs) = parse_usn_buffer(&buf).unwrap();
    assert_eq!(recs.len(), 1);
}

#[test]
fn header_only_buffer_is_empty() {
    let buf = UsnBufBuilder::new(-3).build();
    assert_eq!(parse_usn_buffer(&buf).unwrap(), (-3, Vec::new()));
}

fn corrupt(buf: &[u8]) {
    assert_eq!(parse_usn_buffer(buf), Err(UsnParseError::Corrupt));
}

#[test]
fn rejects_corrupt_buffers() {
    let good = UsnBufBuilder::new(1).v2(&sample("a.txt")).build();
    corrupt(&[]);
    corrupt(&good[..7]); // next-USN header cut
    corrupt(&good[..10]); // RecordLength cut
    corrupt(&good[..good.len() - 1]); // record past the buffer end
    let patch = |at: usize, bytes: &[u8]| {
        let mut b = good.clone();
        b[8 + at..8 + at + bytes.len()].copy_from_slice(bytes);
        b
    };
    corrupt(&patch(0, &0u32.to_le_bytes()));
    corrupt(&patch(0, &u32::MAX.to_le_bytes()));
    corrupt(&patch(0, &4u32.to_le_bytes())); // too short for a version
    corrupt(&patch(0, &16u32.to_le_bytes())); // too short for a V2 header
    corrupt(&patch(56, &u16::MAX.to_le_bytes())); // name length
    corrupt(&patch(56, &3u16.to_le_bytes())); // odd name length
    corrupt(&patch(58, &u16::MAX.to_le_bytes())); // name offset
    corrupt(&patch(58, &8u16.to_le_bytes())); // name inside the header
}

#[test]
fn fuzzed_buffers_never_panic() {
    let base = UsnBufBuilder::new(7)
        .v2(&sample("satu.txt"))
        .v3(&sample("dua 😀.txt"), 0, 0)
        .other(4, 64)
        .v2(&sample("tiga"))
        .build();
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut rand = move |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    for _ in 0..50_000 {
        let mut b = base.clone();
        for _ in 0..1 + rand(8) {
            let at = rand(b.len());
            b[at] ^= 1 << rand(8);
        }
        if rand(3) == 0 {
            b.truncate(rand(b.len() + 1));
        }
        let _ = parse_usn_buffer(&b);
    }
}

// ---- applying ----

fn raw(frn: u64, parent: u64, name: &str, is_dir: bool) -> RawEntry {
    RawEntry {
        frn,
        parent_frn: parent,
        name: name.to_string(),
        is_dir,
        size: 0,
        mtime: 0,
        ctime: 0,
        attrs: 0,
    }
}

/// `C:\A`, `C:\B`, plus `extra`.
fn index(extra: Vec<RawEntry>) -> VolumeIndex {
    let mut raws = vec![
        raw(ROOT, ROOT, ".", true),
        raw(A, ROOT, "A", true),
        raw(B, ROOT, "B", true),
    ];
    raws.extend(extra);
    let info = VolumeInfo {
        serial: 1,
        root: "C:\\".to_string(),
        fs: FsKind::Ntfs,
        root_frn: ROOT,
    };
    VolumeIndex::build(info, raws)
}

fn file(frn: u64, parent: u64, name: &str) -> RawEntry {
    RawEntry {
        size: 11,
        mtime: 22,
        ctime: 33,
        ..raw(frn, parent, name, false)
    }
}

fn rec(frn: u64, parent: u64, name: &str, reason: u32) -> UsnRecord {
    UsnRecord {
        frn,
        parent_frn: parent,
        usn: 1,
        reason,
        attrs: 0x20,
        name: name.to_string(),
        timestamp: 999,
    }
}

fn dir_rec(frn: u64, parent: u64, name: &str, reason: u32) -> UsnRecord {
    UsnRecord {
        attrs: DIR,
        ..rec(frn, parent, name, reason)
    }
}

fn meta(size: u64) -> Meta {
    Meta {
        size,
        mtime: 1000,
        ctime: 900,
        attrs: 0x20,
        is_dir: false,
    }
}

fn apply(ix: &mut VolumeIndex, recs: &[UsnRecord], size: Option<u64>) -> PendingRenames {
    let mut pending = PendingRenames::default();
    apply_usn(ix, recs, &mut |_| size.map(meta), &mut pending);
    pending
}

/// Sorted full paths of every live entry except the root, `A` and `B`.
fn paths(ix: &VolumeIndex) -> Vec<String> {
    let mut v: Vec<String> = ix
        .iter_live()
        .filter(|&i| ![ROOT, A, B].contains(&ix.entry(i).frn))
        .map(|i| ix.full_path(i))
        .collect();
    v.sort();
    v
}

fn only(ix: &VolumeIndex, frn: u64) -> u32 {
    let s = ix.find(frn);
    assert_eq!(s.len(), 1, "links of {frn}");
    s[0]
}

#[test]
fn full_create_sequence_yields_one_entry_with_stat_size() {
    let mut ix = index(vec![]);
    let recs = [
        rec(F, A, "baru.txt", CREATE),
        rec(F, A, "baru.txt", CREATE | EXTEND),
        rec(F, A, "baru.txt", CREATE | EXTEND | CLOSE),
    ];
    apply(&mut ix, &recs, Some(123));
    assert_eq!(paths(&ix), [r"C:\A\baru.txt"]);
    let e = ix.entry(only(&ix, F));
    assert_eq!((e.size, e.mtime, e.ctime), (123, 1000, 900));
}

#[test]
fn create_without_stat_uses_the_record() {
    let mut ix = index(vec![]);
    let hidden = UsnRecord {
        attrs: 0x2,
        ..rec(F, A, "x", CREATE | EXTEND | CLOSE)
    };
    apply(&mut ix, &[hidden], None);
    let e = ix.entry(only(&ix, F));
    assert_eq!((e.size, e.mtime), (0, 999));
    assert_ne!(e.flags & flags::HIDDEN, 0);
    assert_eq!(e.flags & flags::DIR, 0);
}

fn rename_records() -> [UsnRecord; 3] {
    [
        rec(F, A, "lama.txt", OLD),
        rec(F, B, "baru.txt", NEW),
        rec(F, B, "baru.txt", NEW | CLOSE),
    ]
}

#[test]
fn full_rename_sequence_moves_and_keeps_meta() {
    let mut ix = index(vec![file(F, A, "lama.txt")]);
    let pending = apply(&mut ix, &rename_records(), None);
    assert_eq!(paths(&ix), [r"C:\B\baru.txt"]);
    let e = ix.entry(only(&ix, F));
    assert_eq!((e.size, e.mtime, e.ctime), (11, 22, 33));
    assert!(pending.is_empty());
    // Replaying the same journal range changes nothing.
    let slots = ix.slots();
    apply(&mut ix, &rename_records()[1..], None);
    assert_eq!(ix.slots(), slots);
    assert_eq!(paths(&ix), [r"C:\B\baru.txt"]);
}

#[test]
fn case_only_rename_updates_the_name() {
    let mut ix = index(vec![file(F, A, "nota.txt")]);
    apply(
        &mut ix,
        &[rec(F, A, "nota.txt", OLD), rec(F, A, "Nota.TXT", NEW)],
        None,
    );
    assert_eq!(paths(&ix), [r"C:\A\Nota.TXT"]);
}

#[test]
fn rename_of_one_hard_link_leaves_the_other() {
    let mut ix = index(vec![file(F, A, "x.txt"), file(F, B, "y.txt")]);
    let recs = [
        rec(F, A, "x.txt", OLD),
        rec(F, A, "z.txt", NEW),
        rec(F, A, "z.txt", NEW | CLOSE),
    ];
    apply(&mut ix, &recs, None);
    assert_eq!(paths(&ix), [r"C:\A\z.txt", r"C:\B\y.txt"]);
}

#[test]
fn new_name_without_old_replaces_the_single_link() {
    let mut ix = index(vec![file(F, A, "lama.txt")]);
    apply(&mut ix, &rename_records()[1..], None);
    assert_eq!(paths(&ix), [r"C:\B\baru.txt"]);
    assert_eq!(ix.entry(only(&ix, F)).size, 11);

    let mut ix = index(vec![file(F, A, "nota.txt")]);
    apply(&mut ix, &[rec(F, A, "NOTA.txt", NEW)], None);
    assert_eq!(paths(&ix), [r"C:\A\NOTA.txt"]);
}

#[test]
fn new_name_without_old_keeps_multiple_hard_links() {
    let mut ix = index(vec![file(F, A, "x.txt"), file(F, B, "y.txt")]);
    apply(&mut ix, &[rec(F, A, "z.txt", NEW)], None);
    assert_eq!(paths(&ix), [r"C:\A\x.txt", r"C:\A\z.txt", r"C:\B\y.txt"]);
}

#[test]
fn create_then_rename_before_close() {
    let mut ix = index(vec![]);
    let recs = [
        rec(F, A, "tmp123", CREATE),
        rec(F, A, "tmp123", CREATE | EXTEND),
        rec(F, A, "tmp123", CREATE | EXTEND | OLD),
        rec(F, A, "siap.doc", CREATE | EXTEND | NEW),
        rec(F, A, "siap.doc", CREATE | EXTEND | NEW | CLOSE),
    ];
    apply(&mut ix, &recs, Some(5));
    assert_eq!(paths(&ix), [r"C:\A\siap.doc"]);
}

#[test]
fn temp_file_leaves_no_entry() {
    let mut ix = index(vec![]);
    let live = ix.live_len();
    let recs = [
        rec(F, A, "~tmp", CREATE),
        rec(F, A, "~tmp", CREATE | EXTEND),
        rec(F, A, "~tmp", CREATE | EXTEND | DELETE | CLOSE),
    ];
    let mut pending = PendingRenames::default();
    apply_usn(&mut ix, &recs, &mut |_| None, &mut pending);
    assert!(ix.find(F).is_empty());
    assert_eq!(ix.live_len(), live);
}

#[test]
fn delete_takes_precedence_and_clears_pending() {
    let mut ix = index(vec![file(F, A, "x.txt")]);
    let recs = [
        rec(F, A, "x.txt", OLD),
        rec(F, A, "x.txt", CREATE | NEW | DELETE | CLOSE),
    ];
    let pending = apply(&mut ix, &recs, Some(1));
    assert!(ix.find(F).is_empty());
    assert!(pending.is_empty());
}

#[test]
fn delete_under_an_unseen_name_removes_the_single_link() {
    let mut ix = index(vec![file(F, A, "lama.txt")]);
    apply(&mut ix, &[rec(F, B, "baru.txt", DELETE | CLOSE)], None);
    assert!(ix.find(F).is_empty());
}

#[test]
fn delete_of_one_named_link_leaves_the_other() {
    let mut ix = index(vec![file(F, A, "x.txt"), file(F, B, "y.txt")]);
    apply(&mut ix, &[rec(F, A, "x.txt", DELETE | CLOSE)], None);
    assert_eq!(paths(&ix), [r"C:\B\y.txt"]);
}

#[test]
fn hard_link_change_adds_a_link_once() {
    let mut ix = index(vec![file(F, A, "x.txt")]);
    let recs = [
        rec(F, B, "y.txt", HARDLINK),
        rec(F, B, "y.txt", HARDLINK | CLOSE),
    ];
    apply(&mut ix, &recs, None);
    assert_eq!(paths(&ix), [r"C:\A\x.txt", r"C:\B\y.txt"]);
    assert!(ix.find(F).iter().all(|&s| ix.entry(s).size == 11));
}

#[test]
fn directory_rename_moves_the_children() {
    let sub = 40 | 1 << 48;
    let mut ix = index(vec![raw(sub, A, "lama", true), file(F, sub, "anak.txt")]);
    let recs = [
        dir_rec(sub, A, "lama", OLD),
        dir_rec(sub, B, "baru", NEW),
        dir_rec(sub, B, "baru", NEW | CLOSE),
    ];
    apply(&mut ix, &recs, None);
    assert_eq!(paths(&ix), [r"C:\B\baru", r"C:\B\baru\anak.txt"]);
    assert!(ix.is_searchable(only(&ix, F)));

    // Same without the old-name record.
    apply(&mut ix, &[dir_rec(sub, A, "akhir", NEW)], None);
    assert_eq!(paths(&ix), [r"C:\A\akhir", r"C:\A\akhir\anak.txt"]);
    assert!(ix.is_searchable(only(&ix, F)));
}

#[test]
fn delete_then_recreate_same_name_with_new_frn() {
    let mut ix = index(vec![file(F, A, "x.txt")]);
    let recs = [
        rec(F, A, "x.txt", DELETE | CLOSE),
        rec(F2, A, "x.txt", CREATE),
        rec(F2, A, "x.txt", CREATE | EXTEND | CLOSE),
    ];
    apply(&mut ix, &recs, Some(77));
    assert!(ix.find(F).is_empty());
    assert_eq!(paths(&ix), [r"C:\A\x.txt"]);
    assert_eq!(ix.entry(only(&ix, F2)).size, 77);
}

#[test]
fn close_after_data_change_refreshes_meta() {
    for reason in [EXTEND, 0x1, 0x4, BASIC] {
        let mut ix = index(vec![file(F, A, "x.txt")]);
        apply(&mut ix, &[rec(F, A, "x.txt", reason)], Some(500));
        assert_eq!(ix.entry(only(&ix, F)).size, 11, "no CLOSE yet");
        apply(&mut ix, &[rec(F, A, "x.txt", reason | CLOSE)], Some(500));
        assert_eq!(ix.entry(only(&ix, F)).size, 500);
    }
}

#[test]
fn stat_failure_keeps_the_entry() {
    let mut ix = index(vec![file(F, A, "x.txt")]);
    apply(&mut ix, &[rec(F, A, "x.txt", EXTEND | CLOSE)], None);
    assert_eq!(ix.entry(only(&ix, F)).size, 11);
}

#[test]
fn data_change_of_unknown_file_is_ignored() {
    let mut ix = index(vec![]);
    let live = ix.live_len();
    let mut calls = 0;
    let mut pending = PendingRenames::default();
    let mut stat = |_| {
        calls += 1;
        Some(meta(1))
    };
    apply_usn(
        &mut ix,
        &[rec(F, A, "x", EXTEND | CLOSE)],
        &mut stat,
        &mut pending,
    );
    assert_eq!(calls, 0);
    assert_eq!(ix.live_len(), live);
}

#[test]
fn root_records_never_remove_or_duplicate_the_root() {
    let mut ix = index(vec![file(F, A, "x.txt")]);
    let slots = ix.slots();
    for reason in [OLD, NEW, CREATE, DELETE | CLOSE] {
        apply(&mut ix, &[dir_rec(ROOT, ROOT, ".", reason)], None);
    }
    assert_eq!(ix.slots(), slots);
    assert_eq!(ix.find(ROOT).len(), 1);
    assert_eq!(paths(&ix), [r"C:\A\x.txt"]);
}

#[test]
fn journal_state_is_left_to_the_caller() {
    let mut ix = index(vec![]);
    apply(&mut ix, &[rec(F, A, "x", CREATE)], None);
    assert_eq!(ix.usn, None);
}

#[test]
fn new_name_with_hard_link_change_keeps_the_single_link() {
    let mut ix = index(vec![file(F, A, "x.txt")]);
    apply(&mut ix, &[rec(F, B, "y.txt", NEW | HARDLINK | CLOSE)], None);
    assert_eq!(paths(&ix), [r"C:\A\x.txt", r"C:\B\y.txt"]);
}

#[test]
fn close_drops_the_pending_old_name() {
    let mut ix = index(vec![file(F, A, "x.txt")]);
    for reason in [OLD | CLOSE, EXTEND | CLOSE] {
        let recs = [rec(F, A, "x.txt", OLD), rec(F, A, "x.txt", reason)];
        assert!(apply(&mut ix, &recs, None).is_empty());
    }
    // A CLOSE of another file leaves it alone.
    let recs = [rec(F, A, "x.txt", OLD), rec(F2, A, "lain", CLOSE)];
    assert_eq!(apply(&mut ix, &recs, None).len(), 1);
}

#[test]
fn pending_renames_are_capped() {
    let mut ix = index(vec![]);
    let olds: Vec<UsnRecord> = (0..65_537u64).map(|i| rec(1000 + i, A, "x", OLD)).collect();
    assert_eq!(apply(&mut ix, &olds[..65_536], None).len(), 65_536);
    assert!(apply(&mut ix, &olds, None).is_empty());
}

#[test]
fn pending_old_name_carries_over_to_the_next_call() {
    let mut ix = index(vec![file(F, A, "x.txt"), file(F, B, "y.txt")]);
    let mut pending = PendingRenames::default();
    apply_usn(
        &mut ix,
        &[rec(F, A, "x.txt", OLD)],
        &mut |_| None,
        &mut pending,
    );
    assert_eq!(pending.len(), 1);
    apply_usn(
        &mut ix,
        &[rec(F, A, "z.txt", NEW)],
        &mut |_| None,
        &mut pending,
    );
    assert_eq!(paths(&ix), [r"C:\A\z.txt", r"C:\B\y.txt"]);
    assert!(pending.is_empty());
}
