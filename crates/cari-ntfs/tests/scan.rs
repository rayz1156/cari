mod support;

use cari_ntfs::scan::{ScanStats, parse_block, take_mft_extents};
use cari_ntfs::{Run, decode_runlist};
use support::RecordBuilder;

const ROOT: u64 = 5 | 5 << 48;
const RL: usize = 1024;
const RUNS: [u8; 4] = [0x11, 0x04, 0x40, 0x00];

fn file(rec_no: u64, name: &str) -> Vec<u8> {
    RecordBuilder::new(rec_no, 1)
        .name(ROOT, 1, name)
        .build(RL, 512)
}

#[test]
fn every_kind_of_record_is_counted_and_only_good_ones_kept() {
    let mut bad_fixup = file(15, "x");
    bad_fixup[511] ^= 0xFF;
    let mut baad = file(13, "x");
    baad[..4].copy_from_slice(b"BAAD");
    let mut garbage = vec![0x5Au8; RL];
    garbage[..4].copy_from_slice(b"JUNK");
    // An attribute whose length runs past the record.
    let mut bad_attr = file(16, "x");
    bad_attr[0x38 + 4..0x38 + 8].copy_from_slice(&0xFFFFu32.to_le_bytes());
    // The update sequence array is sized for 1024-byte sectors.
    let wrong_usa = RecordBuilder::new(17, 1).name(ROOT, 1, "x").build(RL, 1024);

    let mut buf = [
        file(10, "a.txt"),
        RecordBuilder::new(11, 1).deleted().build(RL, 512),
        vec![0u8; RL],
        baad,
        garbage,
        bad_fixup,
        bad_attr,
        wrong_usa,
        file(18, "b.txt"),
    ]
    .concat();

    let mut stats = ScanStats::default();
    let recs = parse_block(&mut buf, 10, RL, &mut stats);
    let got: Vec<_> = recs
        .iter()
        .map(|r| (r.rec_no, r.names[0].name.as_str()))
        .collect();
    assert_eq!(got, [(10, "a.txt"), (18, "b.txt")]);
    assert_eq!(
        stats,
        ScanStats {
            records: 9,
            in_use: 2,
            free: 1,
            zeroed: 1,
            baad: 1,
            bad_signature: 1,
            fixup_failed: 2,
            bad_attribute: 1,
        }
    );
    assert_eq!(stats.skipped(), 6);
}

#[test]
fn stats_accumulate_across_blocks() {
    let mut stats = ScanStats::default();
    let mut a = file(0, "a");
    let mut b = vec![0u8; RL];
    parse_block(&mut a, 0, RL, &mut stats);
    parse_block(&mut b, 1, RL, &mut stats);
    assert_eq!((stats.records, stats.in_use, stats.zeroed), (2, 1, 1));
}

#[test]
fn records_come_back_in_ascending_order() {
    let n = 5000u64;
    let mut buf: Vec<u8> = (0..n)
        .flat_map(|i| file(100 + i, &format!("f{i}")))
        .collect();
    let mut stats = ScanStats::default();
    let recs = parse_block(&mut buf, 100, RL, &mut stats);
    assert_eq!(recs.len(), n as usize);
    assert!(
        recs.iter()
            .enumerate()
            .all(|(i, r)| r.rec_no == 100 + i as u64 && r.names[0].name == format!("f{i}"))
    );
}

#[test]
fn a_trailing_partial_record_is_ignored() {
    let mut buf = file(0, "a");
    buf.extend([0u8; 100]);
    let mut stats = ScanStats::default();
    assert_eq!(parse_block(&mut buf, 0, RL, &mut stats).len(), 1);
    assert_eq!(stats.records, 1);
}

#[test]
fn only_mft_extension_records_keep_their_runs() {
    let mft_seq = 1u16;
    let mft_frn = u64::from(mft_seq) << 48;
    let mut buf = [
        // $MFT itself: its own runs were read before the scan.
        RecordBuilder::new(0, mft_seq)
            .data_nonresident(4096, &RUNS)
            .build(RL, 512),
        // An ordinary file.
        RecordBuilder::new(1, 1)
            .name(ROOT, 1, "a.bin")
            .data_nonresident(4096, &RUNS)
            .build(RL, 512),
        // An extension of $MFT holding a later extent.
        RecordBuilder::new(2, 1)
            .base(mft_frn)
            .data_extent(64, 0, &RUNS)
            .build(RL, 512),
        // An extension of an older $MFT incarnation: wrong sequence.
        RecordBuilder::new(3, 1)
            .base(2 << 48)
            .data_extent(128, 0, &RUNS)
            .build(RL, 512),
        // An extension of some other file.
        RecordBuilder::new(4, 1)
            .base(1 | 1 << 48)
            .data_extent(8, 0, &RUNS)
            .build(RL, 512),
    ]
    .concat();
    let mut stats = ScanStats::default();
    let mut recs = parse_block(&mut buf, 0, RL, &mut stats);
    let with_runs: Vec<u64> = recs
        .iter()
        .filter(|r| r.data_runs.is_some())
        .map(|r| r.rec_no)
        .collect();
    assert_eq!(with_runs, [2, 3]);
    // Sizes survive the stripping.
    assert_eq!(recs[1].data_size, Some(4096));

    let extents = take_mft_extents(&mut recs, mft_seq);
    let runs: Vec<Run> = decode_runlist(&RUNS).unwrap();
    assert_eq!(extents, [(64, runs)]);
    assert!(recs.iter().all(|r| r.data_runs.is_none()));
}

#[test]
fn dos_only_names_are_dropped() {
    let mut buf = RecordBuilder::new(9, 1)
        .name(ROOT, 1, "Laporan Tahunan.docx")
        .name(ROOT, 2, "LAPORA~1.DOC")
        .name(ROOT, 3, "BOTH.TXT")
        .name(ROOT, 0, "posix")
        .build(RL, 512);
    let mut stats = ScanStats::default();
    let recs = parse_block(&mut buf, 9, RL, &mut stats);
    let names: Vec<(u8, &str)> = recs[0]
        .names
        .iter()
        .map(|n| (n.namespace, n.name.as_str()))
        .collect();
    assert_eq!(
        names,
        [(1, "Laporan Tahunan.docx"), (3, "BOTH.TXT"), (0, "posix")]
    );
}
