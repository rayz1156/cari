use cari_core::VolumeIndex;
use cari_core::model::{FsKind, RawEntry, VolumeInfo};
use cari_ntfs::{FileName, MftRecord, StdInfo, assemble};

const POSIX: u8 = 0;
const WIN32: u8 = 1;
const DOS: u8 = 2;
const WIN32_DOS: u8 = 3;

const ROOT: u64 = 5 | 5 << 48;

fn rec(rec_no: u64, seq: u16) -> MftRecord {
    MftRecord {
        rec_no,
        seq,
        base: None,
        is_dir: false,
        std: None,
        names: Vec::new(),
        data_size: None,
        data_runs: None,
        data_lowest_vcn: None,
        has_attr_list: false,
    }
}

fn ext(rec_no: u64, base: &MftRecord) -> MftRecord {
    MftRecord {
        base: Some(base.frn()),
        ..rec(rec_no, 1)
    }
}

fn name(parent_frn: u64, namespace: u8, name: &str) -> FileName {
    FileName {
        parent_frn,
        namespace,
        name: name.to_string(),
    }
}

fn named(mut r: MftRecord, names: &[FileName]) -> MftRecord {
    r.names = names.to_vec();
    r
}

fn links(raws: &[RawEntry]) -> Vec<(u64, &str)> {
    raws.iter()
        .map(|r| (r.parent_frn, r.name.as_str()))
        .collect()
}

#[test]
fn file_fields_come_from_the_record() {
    let mut r = named(rec(40, 3), &[name(ROOT, WIN32, "a.txt")]);
    r.std = Some(StdInfo {
        ctime: 11,
        mtime: 22,
        attrs: 0x2,
    });
    r.data_size = Some(1234);
    assert_eq!(
        assemble(vec![r]),
        vec![RawEntry {
            frn: 40 | 3 << 48,
            parent_frn: ROOT,
            name: "a.txt".to_string(),
            is_dir: false,
            size: 1234,
            mtime: 22,
            ctime: 11,
            attrs: 0x2,
        }]
    );
}

#[test]
fn missing_std_and_data_become_zero() {
    let out = assemble(vec![named(rec(40, 1), &[name(ROOT, WIN32_DOS, "a")])]);
    assert_eq!(
        (out[0].size, out[0].mtime, out[0].ctime, out[0].attrs),
        (0, 0, 0, 0)
    );
}

#[test]
fn directories_have_size_zero() {
    let mut r = named(rec(40, 1), &[name(ROOT, WIN32_DOS, "d")]);
    r.is_dir = true;
    r.data_size = Some(99);
    let out = assemble(vec![r]);
    assert!(out[0].is_dir);
    assert_eq!(out[0].size, 0);
}

#[test]
fn dos_alias_is_skipped() {
    let r = named(
        rec(40, 1),
        &[
            name(ROOT, DOS, "LONGFI~1.TXT"),
            name(ROOT, WIN32, "long file name.txt"),
        ],
    );
    assert_eq!(links(&assemble(vec![r])), [(ROOT, "long file name.txt")]);
}

#[test]
fn hard_links_give_one_entry_each_in_record_order() {
    let other = 41 | 1 << 48;
    let r = named(
        rec(40, 1),
        &[
            name(ROOT, POSIX, "one"),
            name(other, WIN32, "two"),
            name(ROOT, WIN32, "three"),
        ],
    );
    let out = assemble(vec![r]);
    assert_eq!(
        links(&out),
        [(ROOT, "one"), (other, "two"), (ROOT, "three")]
    );
    assert!(out.iter().all(|e| e.frn == 40 | 1 << 48));
}

#[test]
fn win32_beats_posix_for_the_same_link_in_either_order() {
    for win in [WIN32, WIN32_DOS] {
        let posix = name(ROOT, POSIX, "readme");
        let win32 = name(ROOT, win, "ReadMe");
        for names in [[posix.clone(), win32.clone()], [win32, posix]] {
            let out = assemble(vec![named(rec(40, 1), &names)]);
            assert_eq!(links(&out), [(ROOT, "ReadMe")]);
        }
    }
}

#[test]
fn same_link_is_emitted_once_ignoring_non_ascii_case() {
    let r = named(
        rec(40, 1),
        &[
            name(ROOT, WIN32, "\u{c9}t\u{e9}"),
            name(ROOT, WIN32, "\u{e9}t\u{e9}"),
        ],
    );
    assert_eq!(links(&assemble(vec![r])), [(ROOT, "\u{c9}t\u{e9}")]);
}

#[test]
fn record_without_names_emits_nothing() {
    let mut r = rec(40, 1);
    r.data_size = Some(5);
    let dos_only = named(rec(41, 1), &[name(ROOT, DOS, "A~1")]);
    assert_eq!(assemble(vec![r, dos_only]), vec![]);
}

#[test]
fn extension_supplies_name_data_and_std_in_either_order() {
    let mut base = rec(40, 7);
    base.has_attr_list = true;
    let mut e = named(ext(90, &base), &[name(ROOT, WIN32, "big.bin")]);
    e.data_size = Some(4096);
    e.std = Some(StdInfo {
        ctime: 1,
        mtime: 2,
        attrs: 4,
    });
    for input in [vec![base.clone(), e.clone()], vec![e, base]] {
        let out = assemble(input);
        assert_eq!(links(&out), [(ROOT, "big.bin")]);
        assert_eq!(out[0].frn, 40 | 7 << 48);
        assert_eq!(
            (out[0].size, out[0].ctime, out[0].mtime, out[0].attrs),
            (4096, 1, 2, 4)
        );
    }
}

#[test]
fn base_data_and_std_win_over_extension_and_names_are_merged() {
    let mut base = named(rec(40, 1), &[name(ROOT, WIN32, "a")]);
    base.data_size = Some(10);
    base.std = Some(StdInfo {
        ctime: 1,
        mtime: 1,
        attrs: 0,
    });
    let mut e = named(
        ext(90, &base),
        &[name(ROOT, POSIX, "A"), name(ROOT, WIN32, "b")],
    );
    e.data_size = Some(20);
    e.std = Some(StdInfo {
        ctime: 2,
        mtime: 2,
        attrs: 2,
    });
    let out = assemble(vec![e, base]);
    assert_eq!(links(&out), [(ROOT, "a"), (ROOT, "b")]);
    assert!(out.iter().all(|r| (r.size, r.mtime, r.attrs) == (10, 1, 0)));
}

#[test]
fn result_does_not_depend_on_extension_order() {
    let base = rec(40, 1);
    let mut first = named(ext(90, &base), &[name(ROOT, WIN32, "Name")]);
    first.data_size = Some(1);
    let mut second = named(
        ext(91, &base),
        &[name(ROOT, WIN32, "NAME"), name(ROOT, WIN32, "z")],
    );
    second.data_size = Some(2);
    let a = assemble(vec![base.clone(), first.clone(), second.clone()]);
    let b = assemble(vec![second, base, first]);
    assert_eq!(a, b);
    assert_eq!(links(&a), [(ROOT, "Name"), (ROOT, "z")]);
    assert_eq!(a[0].size, 1);
}

#[test]
fn stale_extension_is_dropped() {
    let mut base = named(rec(40, 2), &[name(ROOT, WIN32, "new")]);
    base.data_size = None;
    // Left over from the previous use of record 40.
    let mut stale = named(ext(90, &rec(40, 1)), &[name(ROOT, WIN32, "old")]);
    stale.data_size = Some(777);
    let out = assemble(vec![stale, base]);
    assert_eq!(links(&out), [(ROOT, "new")]);
    assert_eq!(out[0].size, 0);
}

#[test]
fn orphan_extension_is_dropped() {
    let e = named(ext(90, &rec(40, 1)), &[name(ROOT, WIN32, "lost")]);
    assert_eq!(assemble(vec![e]), vec![]);
}

#[test]
fn output_follows_base_record_order() {
    let a = named(rec(60, 1), &[name(ROOT, WIN32, "a")]);
    let b = named(rec(50, 1), &[name(ROOT, WIN32, "b")]);
    assert_eq!(links(&assemble(vec![a, b])), [(ROOT, "a"), (ROOT, "b")]);
}

#[test]
fn root_is_emitted_once_as_dot() {
    let dot = name(ROOT, WIN32_DOS, ".");
    let cases = [
        vec![dot.clone()],
        vec![],
        vec![name(ROOT, WIN32, "odd"), name(ROOT, DOS, "ODD~1"), dot],
    ];
    for names in cases {
        let mut root = named(rec(5, 5), &names);
        root.is_dir = true;
        let out = assemble(vec![root]);
        assert_eq!(links(&out), [(ROOT, ".")]);
        assert_eq!(out[0].frn, ROOT);
        assert!(out[0].is_dir);
        assert_eq!(out[0].size, 0);
    }
}

#[test]
fn volume_index_accepts_the_assembled_root() {
    let mut root = named(rec(5, 5), &[name(ROOT, WIN32_DOS, ".")]);
    root.is_dir = true;
    let mut dir = named(rec(40, 1), &[name(ROOT, WIN32_DOS, "docs")]);
    dir.is_dir = true;
    let file = named(rec(41, 1), &[name(dir.frn(), WIN32_DOS, "a.txt")]);

    let info = VolumeInfo {
        serial: 1,
        root: "C:\\".to_string(),
        fs: FsKind::Ntfs,
        root_frn: ROOT,
    };
    let ix = VolumeIndex::build(info, assemble(vec![file, dir, root]));
    let slot = |frn: u64| ix.find(frn)[0];
    assert_eq!(ix.full_path(slot(41 | 1 << 48)), "C:\\docs\\a.txt");
    assert!(ix.is_searchable(slot(41 | 1 << 48)));
    assert!(!ix.is_searchable(slot(ROOT)));
    assert_eq!(ix.full_path(slot(ROOT)), "C:\\");
}

#[test]
fn same_name_under_different_parents_is_two_links() {
    let other = 41 | 1 << 48;
    for (first, second) in [("same.txt", "same.txt"), ("Fail.txt", "fail.txt")] {
        let r = named(
            rec(40, 1),
            &[name(ROOT, WIN32, first), name(other, WIN32, second)],
        );
        assert_eq!(links(&assemble(vec![r])), [(ROOT, first), (other, second)]);
    }
}

#[test]
fn each_base_gets_only_its_own_extensions() {
    let (a, b, c) = (rec(40, 1), rec(50, 2), rec(60, 1));
    // Its base (record 30) is absent, so it sorts before every valid group.
    let orphan = named(ext(90, &rec(30, 1)), &[name(ROOT, WIN32, "orphan")]);
    let ea = named(ext(91, &a), &[name(ROOT, WIN32, "a")]);
    // Same base record number as `b`, but from its previous use.
    let stale = named(ext(92, &rec(50, 1)), &[name(ROOT, WIN32, "stale")]);
    let eb = named(ext(93, &b), &[name(ROOT, WIN32, "b")]);
    let ec = named(ext(94, &c), &[name(ROOT, WIN32, "c")]);

    let out = assemble(vec![ec, a, eb, b, stale, c, ea, orphan]);
    let got: Vec<(u64, &str)> = out.iter().map(|e| (e.frn, e.name.as_str())).collect();
    assert_eq!(
        got,
        [
            (40 | 1 << 48, "a"),
            (50 | 2 << 48, "b"),
            (60 | 1 << 48, "c")
        ]
    );
}

#[test]
fn root_is_a_directory_whatever_its_flag_says() {
    let mut root = named(rec(5, 5), &[name(ROOT, WIN32_DOS, ".")]);
    root.data_size = Some(99);
    let out = assemble(vec![root]);
    assert!(out[0].is_dir);
    assert_eq!(out[0].size, 0);
}
