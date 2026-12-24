mod support;

use cari_core::model::RawEntry;
use cari_ntfs::{UsnEnumError, UsnEnumeration, UsnParseError, usn_entries};
use support::{Usn, UsnBufBuilder};

const ROOT: u64 = 5 | 5 << 48;
const DIR: u32 = 0x10;

fn usn(frn: u64, parent: u64, attrs: u32, name: &str) -> Usn {
    Usn {
        frn,
        parent,
        usn: 0,
        timestamp: 0,
        reason: 0,
        attrs,
        name: name.to_string(),
    }
}

/// An enumeration batch: the next start reference, then the records.
fn batch(next: u64, recs: &[Usn]) -> Vec<u8> {
    recs.iter()
        .fold(UsnBufBuilder::new(next as i64), |b, r| b.v2(r))
        .build()
}

fn root(attrs: u32) -> RawEntry {
    RawEntry {
        frn: ROOT,
        parent_frn: ROOT,
        name: ".".into(),
        is_dir: true,
        size: 0,
        mtime: 0,
        ctime: 0,
        attrs,
    }
}

#[test]
fn entries_take_is_dir_from_attributes_and_have_no_sizes_or_times() {
    let a = 30 | 1 << 48;
    let b = 31 | 1 << 48;
    let got = usn_entries(
        ROOT,
        [
            batch(31, &[usn(a, ROOT, DIR | 0x2, "Docs")]).as_slice(),
            batch(32, &[usn(b, a, 0x20, "nota.txt")]).as_slice(),
        ],
    )
    .unwrap();
    assert_eq!(got.len(), 3);
    assert_eq!(got[0], root(0x16));
    assert_eq!(
        got[1],
        RawEntry {
            frn: a,
            parent_frn: ROOT,
            name: "Docs".into(),
            is_dir: true,
            size: 0,
            mtime: 0,
            ctime: 0,
            attrs: DIR | 0x2,
        }
    );
    assert!(!got[2].is_dir);
    assert_eq!((got[2].parent_frn, got[2].attrs), (a, 0x20));
}

#[test]
fn a_listed_root_is_not_duplicated_and_lends_its_attributes() {
    // Self-parented, as NTFS may report it, without the directory bit.
    let got = usn_entries(ROOT, [batch(6, &[usn(ROOT, ROOT, 0x6, ".")]).as_slice()]).unwrap();
    assert_eq!(got, [root(0x6 | DIR)]);
    // Listed under some other parent: still the one root entry.
    let got = usn_entries(ROOT, [batch(6, &[usn(ROOT, 99, 0x16, "x")]).as_slice()]).unwrap();
    assert_eq!(got, [root(0x16)]);
}

#[test]
fn a_missing_root_is_supplied() {
    let got = usn_entries(ROOT, std::iter::empty()).unwrap();
    assert_eq!(got, [root(0x16)]);
}

#[test]
fn the_start_follows_each_batch() {
    let mut e = UsnEnumeration::new(ROOT);
    assert_eq!(e.start(), 0);
    e.add_buffer(&batch(40, &[])).unwrap();
    assert_eq!(e.start(), 40);
    e.add_buffer(&batch(900, &[usn(41, ROOT, 0, "a")])).unwrap();
    assert_eq!(e.start(), 900);
    assert_eq!(e.finish().len(), 2);
}

#[test]
fn a_batch_that_does_not_advance_is_an_error() {
    let mut e = UsnEnumeration::new(ROOT);
    assert!(matches!(
        e.add_buffer(&batch(0, &[])),
        Err(UsnEnumError::NoProgress)
    ));
    let mut e = UsnEnumeration::new(ROOT);
    e.add_buffer(&batch(50, &[])).unwrap();
    assert!(matches!(
        e.add_buffer(&batch(50, &[])),
        Err(UsnEnumError::NoProgress)
    ));
    assert!(matches!(
        e.add_buffer(&batch(10, &[])),
        Err(UsnEnumError::NoProgress)
    ));
}

#[test]
fn a_corrupt_batch_is_an_error() {
    let mut buf = batch(40, &[usn(41, ROOT, 0, "a")]);
    buf.truncate(buf.len() - 3);
    assert!(matches!(
        usn_entries(ROOT, [buf.as_slice()]),
        Err(UsnEnumError::Parse(UsnParseError::Corrupt))
    ));
    assert!(matches!(
        usn_entries(ROOT, [[1u8, 2].as_slice()]),
        Err(UsnEnumError::Parse(UsnParseError::Corrupt))
    ));
}
