mod support;

use cari_ntfs::{
    FileName, MftRecord, RecordError, Run, StdInfo, apply_fixup, decode_runlist, parse_record,
};
use support::RecordBuilder;

const ROOT: u64 = 5 | 5 << 48;
const RUNS: [u8; 11] = [
    0x21, 0x10, 0x00, 0x01, 0x11, 0x05, 0xFF, 0x01, 0x08, 0x00, 0x00,
];

fn parse(b: RecordBuilder, rec_no: u64) -> MftRecord {
    let mut r = b.build(1024, 512);
    apply_fixup(&mut r, 512).unwrap();
    parse_record(&r, rec_no).unwrap().unwrap()
}

/// A fixed-up record whose first attribute starts at 0x38.
fn fixed(b: RecordBuilder) -> Vec<u8> {
    let mut r = b.build(1024, 512);
    apply_fixup(&mut r, 512).unwrap();
    r
}

fn assert_bad_attribute(r: &[u8]) {
    assert!(matches!(
        parse_record(r, 1),
        Err(RecordError::BadAttribute { offset: 0x38 })
    ));
}

#[test]
fn parses_a_file() {
    let rec = parse(
        RecordBuilder::new(42, 3)
            .std(1111, 2222, 0x20)
            .name(ROOT, 1, "Laporan.docx")
            .data_nonresident(123456, &RUNS),
        42,
    );
    assert_eq!(
        rec,
        MftRecord {
            rec_no: 42,
            seq: 3,
            base: None,
            is_dir: false,
            std: Some(StdInfo {
                ctime: 1111,
                mtime: 2222,
                attrs: 0x20
            }),
            names: vec![FileName {
                parent_frn: ROOT,
                namespace: 1,
                name: "Laporan.docx".into()
            }],
            data_size: Some(123456),
            data_runs: Some(decode_runlist(&RUNS).unwrap()),
            data_lowest_vcn: Some(0),
            has_attr_list: false,
        }
    );
    assert_eq!(rec.frn(), 42 | 3 << 48);
}

#[test]
fn directory_flag() {
    let rec = parse(RecordBuilder::new(7, 1).dir(true).name(ROOT, 1, "Docs"), 7);
    assert!(rec.is_dir);
    assert_eq!(rec.data_size, None);
    assert_eq!(rec.std, None);
}

#[test]
fn win32_and_dos_names() {
    let rec = parse(
        RecordBuilder::new(8, 1)
            .name(ROOT, 1, "Laporan Tahunan.docx")
            .name(ROOT, 2, "LAPORA~1.DOC"),
        8,
    );
    let names: Vec<_> = rec
        .names
        .iter()
        .map(|n| (n.namespace, n.name.as_str()))
        .collect();
    assert_eq!(names, [(1, "Laporan Tahunan.docx"), (2, "LAPORA~1.DOC")]);
}

#[test]
fn unicode_name() {
    let rec = parse(RecordBuilder::new(9, 1).name(ROOT, 1, "Résumé 日本.txt"), 9);
    assert_eq!(rec.names[0].name, "Résumé 日本.txt");
}

#[test]
fn invalid_utf16_is_replaced() {
    let rec = parse(
        RecordBuilder::new(9, 1).name_utf16(ROOT, 1, &[0x61, 0xD800, 0x62]),
        9,
    );
    assert_eq!(rec.names[0].name, "a\u{FFFD}b");
}

#[test]
fn extension_record_and_attribute_list() {
    let base = 40 | 2 << 48;
    let rec = parse(RecordBuilder::new(41, 1).base(base).attr_list(), 41);
    assert_eq!(rec.base, Some(base));
    assert!(rec.has_attr_list);
}

#[test]
fn resident_data_size() {
    let rec = parse(RecordBuilder::new(10, 1).data_resident(17), 10);
    assert_eq!(rec.data_size, Some(17));
}

#[test]
fn named_streams_are_ignored() {
    let rec = parse(
        RecordBuilder::new(10, 1)
            .data_stream("Zone.Identifier", 26)
            .data_resident(3),
        10,
    );
    assert_eq!(rec.data_size, Some(3));
    let rec = parse(RecordBuilder::new(10, 1).data_stream("x", 26), 10);
    assert_eq!(rec.data_size, None);
}

#[test]
fn only_the_first_extent_gives_the_size() {
    let rec = parse(RecordBuilder::new(10, 1).data_extent(16, 999, &RUNS), 10);
    assert_eq!(rec.data_size, None);
}

#[test]
fn non_resident_data_gives_its_runs_and_lowest_vcn() {
    let rec = parse(RecordBuilder::new(0, 1).data_extent(16, 0, &RUNS), 0);
    assert_eq!(rec.data_runs, Some(decode_runlist(&RUNS).unwrap()));
    assert_eq!(rec.data_lowest_vcn, Some(16));
}

#[test]
fn resident_or_named_data_gives_no_runs() {
    let rec = parse(RecordBuilder::new(10, 1).data_resident(17), 10);
    assert_eq!((rec.data_runs, rec.data_lowest_vcn), (None, None));
    let rec = parse(RecordBuilder::new(10, 1).data_stream("x", 26), 10);
    assert_eq!((rec.data_runs, rec.data_lowest_vcn), (None, None));
}

#[test]
fn a_bad_runlist_keeps_the_record_without_runs() {
    // Length size 9 is invalid; the name and size must survive.
    let rec = parse(
        RecordBuilder::new(42, 1)
            .name(ROOT, 1, "a.bin")
            .data_nonresident(77, &[0x09, 0x00]),
        42,
    );
    assert_eq!(rec.names.len(), 1);
    assert_eq!(rec.data_size, Some(77));
    assert_eq!((rec.data_runs, rec.data_lowest_vcn), (None, None));
}

#[test]
fn a_fixup_restores_sector_tails() {
    // Resident data long enough to cross the first sector boundary.
    let mut r = RecordBuilder::new(1, 1).data_resident(600).build(1024, 512);
    assert_eq!(r[510..512], [0x07, 0x00]);
    apply_fixup(&mut r, 512).unwrap();
    assert_eq!(r[510..512], [0xAB, 0xAB]);
}

#[test]
fn corrupted_fixup() {
    let mut r = RecordBuilder::new(1, 1).build(1024, 512);
    r[1022] ^= 0xFF;
    let before = r.clone();
    assert!(matches!(
        apply_fixup(&mut r, 512),
        Err(RecordError::FixupMismatch)
    ));
    assert_eq!(r, before, "a failed fixup must not modify the record");
}

#[test]
fn fixup_rejects_bad_geometry() {
    let good = RecordBuilder::new(1, 1).build(1024, 512);
    for bps in [0, 1, 2, 300, 2048, usize::MAX] {
        assert!(apply_fixup(&mut good.clone(), bps).is_err(), "bps {bps}");
    }
    for (off, value) in [
        (0x04, 0xFFFFu16),
        (0x04, 509),
        (0x06, 0),
        (0x06, 2),
        (0x06, 0xFFFF),
    ] {
        let mut r = good.clone();
        r[off..off + 2].copy_from_slice(&value.to_le_bytes());
        assert!(apply_fixup(&mut r, 512).is_err(), "{off:#x}={value}");
    }
    assert!(apply_fixup(&mut [], 512).is_err());
}

#[test]
fn attribute_length_past_the_end() {
    let mut r = fixed(RecordBuilder::new(1, 1).data_resident(1));
    r[0x3C..0x40].copy_from_slice(&5000u32.to_le_bytes());
    assert_bad_attribute(&r);
    r[0x3C..0x40].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_bad_attribute(&r);
}

#[test]
fn attribute_length_too_small() {
    let mut r = fixed(RecordBuilder::new(1, 1).data_resident(1));
    for len in [0u32, 8, 0x17] {
        r[0x3C..0x40].copy_from_slice(&len.to_le_bytes());
        assert_bad_attribute(&r);
    }
}

#[test]
fn resident_value_out_of_bounds() {
    let good = fixed(RecordBuilder::new(1, 1).data_resident(1));
    let mut r = good.clone();
    r[0x48..0x4C].copy_from_slice(&u32::MAX.to_le_bytes()); // value length
    assert_bad_attribute(&r);
    let mut r = good;
    r[0x4C..0x4E].copy_from_slice(&u16::MAX.to_le_bytes()); // value offset
    assert_bad_attribute(&r);
}

#[test]
fn short_non_resident_header() {
    let mut r = fixed(RecordBuilder::new(1, 1).data_nonresident(1, &RUNS));
    r[0x3C..0x40].copy_from_slice(&0x38u32.to_le_bytes());
    assert_bad_attribute(&r);
}

#[test]
fn name_length_past_the_value() {
    let mut r = fixed(RecordBuilder::new(1, 1).name(ROOT, 1, "a"));
    r[0x38 + 0x18 + 0x40] = 255;
    assert_bad_attribute(&r);
}

#[test]
fn missing_end_marker() {
    let mut r = fixed(RecordBuilder::new(1, 1));
    r[0x14..0x16].copy_from_slice(&1022u16.to_le_bytes());
    assert!(matches!(parse_record(&r, 1), Err(RecordError::Truncated)));
}

#[test]
fn bad_signature_or_not_in_use_is_skipped() {
    let mut r = fixed(RecordBuilder::new(1, 1));
    r[0..4].copy_from_slice(b"BAAD");
    assert!(parse_record(&r, 1).unwrap().is_none());
    let r = fixed(RecordBuilder::new(1, 1).deleted());
    assert!(parse_record(&r, 1).unwrap().is_none());
    assert!(parse_record(&[0u8; 1024], 1).unwrap().is_none());
    assert!(parse_record(&[], 1).unwrap().is_none());
    assert!(matches!(
        parse_record(b"FILE", 1),
        Err(RecordError::Truncated)
    ));
}

#[test]
fn decodes_relative_and_sparse_runs() {
    assert_eq!(
        decode_runlist(&[0x21, 0x10, 0x00, 0x01, 0x11, 0x05, 0xFF, 0x01, 0x08, 0x00]).unwrap(),
        [
            Run {
                lcn: Some(256),
                len: 16
            },
            Run {
                lcn: Some(255),
                len: 5
            },
            Run { lcn: None, len: 8 },
        ]
    );
}

#[test]
fn rejects_bad_runlists() {
    let max = i64::MAX.to_le_bytes();
    let mut overflow = vec![0x81, 0x01];
    overflow.extend(max);
    overflow.extend([0x11, 0x01, 0x01, 0x00]);
    let cases: [&[u8]; 9] = [
        &[],
        &[0x11, 0x01, 0x01],                         // no terminator
        &[0x10, 0x01, 0x00],                         // length size 0
        &[0x09, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0],       // length size 9
        &[0x91, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0], // offset size 9
        &[0x21, 0x01, 0x00],                         // cut off inside a run
        &[0x11, 0x00, 0x01, 0x00],                   // empty run
        &[0x11, 0x01, 0xFF, 0x00],                   // negative LCN
        &overflow,
    ];
    for case in cases {
        assert!(decode_runlist(case).is_err(), "{case:02x?}");
    }
}

/// xorshift64*, so the fuzz input is the same on every run.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn mutate(&mut self, bytes: &mut [u8]) {
        for _ in 0..=self.below(8) {
            if bytes.is_empty() {
                return;
            }
            // Half of the hits go to the headers, where offsets and lengths live.
            let span = if self.below(2) == 0 {
                bytes.len().min(0x100)
            } else {
                bytes.len()
            };
            let i = self.below(span);
            match self.below(3) {
                0 => bytes[i] = self.next() as u8,
                1 => bytes[i] ^= 1 << self.below(8),
                _ => {
                    let end = bytes.len().min(i + 4);
                    bytes[i..end].fill(if self.below(2) == 0 { 0xFF } else { 0 });
                }
            }
        }
    }
}

#[test]
fn fuzz_never_panics() {
    let seeds = [
        RecordBuilder::new(42, 3)
            .std(1, 2, 3)
            .attr_list()
            .name(ROOT, 1, "Laporan.docx")
            .name(ROOT, 2, "LAPORA~1.DOC")
            .data_nonresident(123456, &RUNS),
        RecordBuilder::new(43, 1)
            .dir(true)
            .base(ROOT)
            .data_stream("s", 8)
            .data_resident(600),
    ]
    .map(|b| b.build(1024, 512));

    let mut rng = Rng(0xCA71_2026_1224_0007);
    for i in 0..40_000 {
        let mut r = seeds[rng.below(seeds.len())].clone();
        // Mutate before or after the fixup, so both see damaged input.
        if i % 2 == 0 {
            rng.mutate(&mut r);
            let _ = apply_fixup(&mut r, 512);
        } else {
            apply_fixup(&mut r, 512).unwrap();
            rng.mutate(&mut r);
        }
        if rng.below(4) == 0 {
            r.truncate(rng.below(r.len() + 1));
        }
        let _ = parse_record(&r, rng.next());
        let bps = [0, 1, 2, 256, 512, 1024, 4096, r.len()][rng.below(8)];
        let _ = apply_fixup(&mut r, bps);
    }

    for _ in 0..40_000 {
        let data: Vec<u8> = (0..rng.below(64)).map(|_| rng.next() as u8).collect();
        let _ = decode_runlist(&data);
        let mut runs = RUNS.to_vec();
        rng.mutate(&mut runs);
        let _ = decode_runlist(&runs);
    }
}
