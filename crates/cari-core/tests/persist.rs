//! Persistence through the public API.

use std::path::PathBuf;

use cari_core::persist::{PersistError, load, save, save_owned};
use cari_core::query::parse;
use cari_core::search::{SearchOptions, search};
use cari_core::{FsKind, RawEntry, UsnState, VolumeIndex, VolumeInfo};

/// A unique temp directory, removed on drop.
struct Temp(PathBuf);

impl Temp {
    fn new(tag: &str) -> Temp {
        let p = std::env::temp_dir().join(format!("cari-persist-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Temp(p)
    }

    fn file(&self) -> PathBuf {
        self.0.join("index-0000abcd.bin")
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn raw(frn: u64, parent: u64, name: &str, is_dir: bool) -> RawEntry {
    RawEntry {
        frn,
        parent_frn: parent,
        name: name.into(),
        is_dir,
        size: frn * 10,
        mtime: 2,
        ctime: 3,
        attrs: 0,
    }
}

/// Hard link (70), unlinked orphan chain (90 missing), and a few files.
fn sample() -> VolumeIndex {
    let info = VolumeInfo {
        serial: 0xABCD,
        root: "C:\\".into(),
        fs: FsKind::Ntfs,
        root_frn: 5,
    };
    let mut v = vec![
        raw(5, 5, ".", true),
        raw(30, 5, "Users", true),
        raw(31, 30, "Siti", true),
        raw(40, 31, "Laporan ÉCOLE 日本 😀.docx", false),
        raw(70, 30, "x.pdf", false),
        raw(70, 31, "y.pdf", false),
        raw(91, 90, "anak", true),
        raw(92, 91, "cucu.pdf", false),
    ];
    v.extend((0..30).map(|i| raw(200 + i, 31, &format!("fail{i}.js"), false)));
    let mut ix = VolumeIndex::build(info, v);
    ix.usn = Some(UsnState {
        journal_id: 0x1234_5678_9ABC,
        next_usn: 987_654,
    });
    ix
}

/// Sorted `(path, size, searchable)` of every live entry.
fn contents(ix: &VolumeIndex) -> Vec<(String, u64, bool)> {
    let mut v: Vec<_> = ix
        .iter_live()
        .map(|i| (ix.full_path(i), ix.entry(i).size, ix.is_searchable(i)))
        .collect();
    v.sort();
    v
}

fn results(ix: &VolumeIndex, query: &str) -> (usize, Vec<String>) {
    let q = parse(query, chrono::Local::now()).unwrap();
    let r = search(&[ix], &q, &SearchOptions::default());
    (
        r.total,
        r.hits.iter().map(|h| ix.full_path(h.idx)).collect(),
    )
}

/// Arena-prefiltered (text, wildcard, ext, OR) and unfiltered queries.
const QUERIES: [&str; 7] = [
    "laporan",
    "école",
    "*.pdf",
    "ext:js",
    "cucu|x.pdf",
    r"users\",
    "size:>100",
];

fn assert_same(a: &VolumeIndex, b: &VolumeIndex) {
    assert_eq!(a.info(), b.info());
    assert_eq!(a.usn, b.usn);
    assert_eq!(a.live_len(), b.live_len());
    assert_eq!(contents(a), contents(b));
    for q in QUERIES {
        assert_eq!(results(a, q), results(b, q), "{q}");
    }
    for frn in [5, 30, 31, 40, 70, 91, 92, 200, 229, 999] {
        let paths = |ix: &VolumeIndex| {
            let mut p: Vec<_> = ix.find(frn).iter().map(|&s| ix.full_path(s)).collect();
            p.sort();
            p
        };
        assert_eq!(paths(a), paths(b), "find({frn})");
    }
}

fn round_trip(ix: &VolumeIndex, tag: &str) -> VolumeIndex {
    let dir = Temp::new(tag);
    save(ix, &dir.file()).unwrap();
    load(&dir.file()).unwrap()
}

#[test]
fn round_trip_preserves_everything() {
    let ix = sample();
    let back = round_trip(&ix, "basic");
    assert_same(&ix, &back);
    assert_eq!(back.find(70).len(), 2);
    assert_eq!(back.slots(), ix.slots());
}

/// Orphans of a missing parent, and of a removed directory, are adopted by an
/// insert made after loading.
#[test]
fn orphans_are_adopted_after_load() {
    let mut ix = sample();
    ix.remove_frn(31);
    let mut back = round_trip(&ix, "orphans");
    assert_same(&ix, &back);
    for ix in [&mut ix, &mut back] {
        ix.insert(raw(31, 30, "Siti", true));
        ix.insert(raw(90, 5, "Ibu", true));
    }
    assert_same(&ix, &back);
    assert!(back.is_searchable(back.find(92)[0]));
    assert_eq!(back.full_path(back.find(92)[0]), r"C:\Ibu\anak\cucu.pdf");
    assert!(back.is_searchable(back.find(200)[0]));
    assert_eq!(results(&back, "*.pdf").0, 3);
}

/// Removals, renames and late inserts after a load keep working.
#[test]
fn loaded_index_stays_mutable() {
    let mut back = round_trip(&sample(), "mutable");
    let live = back.live_len();
    assert!(back.remove_link(92, 91, "CUCU.pdf"));
    assert!(back.remove_link(70, 30, "x.pdf"));
    back.insert(raw(300, 31, "baru.pdf", false));
    assert_eq!(back.live_len(), live - 1);
    assert_eq!(
        results(&back, "*.pdf").1,
        [r"C:\Users\Siti\baru.pdf", r"C:\Users\Siti\y.pdf"]
    );
}

#[test]
fn few_tombstones_are_kept() {
    let mut ix = sample();
    ix.remove_frn(200);
    let back = round_trip(&ix, "few");
    assert_same(&ix, &back);
    assert_eq!(back.slots(), ix.slots());
}

#[test]
fn many_tombstones_are_compacted_on_save_only() {
    let mut ix = sample();
    for frn in 200..210 {
        ix.remove_frn(frn);
    }
    let slots = ix.slots();
    let back = round_trip(&ix, "many");
    assert_eq!(ix.slots(), slots, "save must not modify its argument");
    assert_eq!(back.slots() as usize, back.live_len());
    assert_same(&ix, &back);
}

/// `save_owned` compacts the index it is given, in place, and writes the same
/// file `save` would.
#[test]
fn save_owned_compacts_its_own_copy() {
    let mut ix = sample();
    for frn in 200..210 {
        ix.remove_frn(frn);
    }
    let dir = Temp::new("owned");
    save_owned(ix.clone(), &dir.file()).unwrap();
    let back = load(&dir.file()).unwrap();
    assert_eq!(back.slots() as usize, back.live_len());
    assert_same(&ix, &back);
    let borrowed = std::fs::read(dir.file()).unwrap();
    save(&ix, &dir.file()).unwrap();
    assert_eq!(std::fs::read(dir.file()).unwrap(), borrowed);
}

#[test]
fn save_owned_keeps_few_tombstones() {
    let mut ix = sample();
    ix.remove_frn(200);
    let dir = Temp::new("owned-few");
    save_owned(ix.clone(), &dir.file()).unwrap();
    let back = load(&dir.file()).unwrap();
    assert_eq!(back.slots(), ix.slots());
    assert_same(&ix, &back);
}

#[test]
fn save_replaces_and_leaves_no_tmp() {
    let dir = Temp::new("tmp");
    std::fs::write(dir.file(), b"old").unwrap();
    save(&sample(), &dir.file()).unwrap();
    save(&sample(), &dir.file()).unwrap();
    let names: Vec<_> = std::fs::read_dir(&dir.0)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["index-0000abcd.bin"]);
    assert!(load(&dir.file()).is_ok());
}

#[test]
fn header_errors() {
    let dir = Temp::new("header");
    let load_bytes = |bytes: &[u8]| {
        std::fs::write(dir.file(), bytes).unwrap();
        load(&dir.file())
    };
    assert!(matches!(
        load(&dir.0.join("absent.bin")),
        Err(PersistError::Io(_))
    ));
    assert!(matches!(
        load_bytes(b"NOTANIDX\x01\0\0\0xxxx"),
        Err(PersistError::BadMagic)
    ));
    assert!(matches!(load_bytes(b"hi"), Err(PersistError::BadMagic)));
    assert!(matches!(load_bytes(b""), Err(PersistError::Corrupt(_))));
    assert!(matches!(
        load_bytes(b"CARIIDX\0\x63\0\0\0"),
        Err(PersistError::Version { found: 99 })
    ));
}

#[test]
fn every_truncation_is_corrupt() {
    let dir = Temp::new("trunc");
    save(&sample(), &dir.file()).unwrap();
    let good = std::fs::read(dir.file()).unwrap();
    for len in 0..good.len() {
        std::fs::write(dir.file(), &good[..len]).unwrap();
        assert!(
            matches!(load(&dir.file()), Err(PersistError::Corrupt(_))),
            "length {len} of {}",
            good.len()
        );
    }
}

#[test]
fn data_after_the_frame_is_corrupt() {
    let dir = Temp::new("tail");
    save(&sample(), &dir.file()).unwrap();
    let good = std::fs::read(dir.file()).unwrap();
    for tail in [&b"x"[..], &good[12..]] {
        std::fs::write(dir.file(), [&good[..], tail].concat()).unwrap();
        assert!(matches!(load(&dir.file()), Err(PersistError::Corrupt(_))));
    }
}

#[test]
fn flipped_bytes_and_garbage_never_panic() {
    let dir = Temp::new("flip");
    save(&sample(), &dir.file()).unwrap();
    let good = std::fs::read(dir.file()).unwrap();
    for at in 0..good.len() {
        let mut bad = good.clone();
        bad[at] ^= 0xFF;
        std::fs::write(dir.file(), &bad).unwrap();
        // The checksums make any single damaged byte an error.
        assert!(load(&dir.file()).is_err(), "byte {at}");
    }
    let mut seed = 0x1234_5678_u64;
    let mut next = move || {
        seed ^= seed >> 12;
        seed ^= seed << 25;
        seed ^= seed >> 27;
        seed.wrapping_mul(0x2545_F491_4F6C_DD1D)
    };
    for _ in 0..500 {
        let mut bad = good[..12].to_vec();
        // Half the runs keep the compression frame header too.
        if next() % 2 == 0 {
            bad.extend_from_slice(&good[12..27.min(good.len())]);
        }
        bad.extend((0..next() % 300).map(|_| next() as u8));
        std::fs::write(dir.file(), &bad).unwrap();
        assert!(load(&dir.file()).is_err());
    }
}

/// Whatever state random mutations reach, it must load back identically and
/// then keep behaving identically.
#[test]
fn random_churn_round_trips() {
    let mut seed = 0xC0FF_EE00_u64;
    let mut next = move |n: u64| {
        seed ^= seed >> 12;
        seed ^= seed << 25;
        seed ^= seed >> 27;
        (seed.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) % n
    };
    let dir = Temp::new("churn");
    // Few FRNs, so parents go missing, form cycles and come back often.
    let mut mutate = |ix: &mut [&mut VolumeIndex], steps: usize| {
        for _ in 0..steps {
            let (op, frn, parent) = (next(20), 5 + next(12), 5 + next(12));
            let name = format!("n{}.pdf", next(4));
            let is_dir = frn < 12;
            for ix in ix.iter_mut() {
                match op {
                    0..=10 => _ = ix.insert(raw(frn, parent, &name, is_dir)),
                    11..=14 => _ = ix.remove_link(frn, parent, &name),
                    15..=17 => _ = ix.remove_frn(frn),
                    18 => _ = ix.remove_frn(5),
                    _ => ix.compact(),
                }
            }
        }
    };
    for round in 0..200 {
        let mut ix = sample();
        mutate(&mut [&mut ix], round % 80);
        save(&ix, &dir.file()).unwrap();
        let mut back = load(&dir.file()).unwrap_or_else(|e| panic!("round {round}: {e}"));
        // `save` may have compacted; do the same to compare slot for slot.
        if back.slots() != ix.slots() {
            ix.compact();
        }
        assert_same(&ix, &back);
        mutate(&mut [&mut ix, &mut back], 30);
        assert_same(&ix, &back);
    }
}

#[test]
fn concurrent_saves_of_one_file_do_not_collide() {
    let t = Temp::new("concurrent");
    let path = t.file();
    let ix = sample();
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                for _ in 0..10 {
                    save(&ix, &path).expect("save");
                }
            });
        }
    });
    assert_same(&ix, &load(&path).expect("load"));
}
