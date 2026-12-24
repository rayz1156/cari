use cari_ntfs::Run;
use cari_ntfs::mft_map::{Block, Geometry, LayoutError, MftMap, Piece, Segment, plan_blocks};

const MIB: u64 = 1 << 20;

fn run(lcn: i64, len: u64) -> Run {
    Run {
        lcn: Some(lcn),
        len,
    }
}

fn geo(sector: u64, cluster: u64, record: u64) -> Geometry {
    Geometry::new(sector, cluster, record).unwrap()
}

fn seg(vbyte: u64, pbyte: u64, len: u64) -> Segment {
    Segment { vbyte, pbyte, len }
}

// ---- Geometry ----

#[test]
fn geometry_accepts_common_layouts() {
    for (s, c, r) in [
        (512, 4096, 1024),
        (4096, 4096, 4096),
        (512, 512, 1024),
        (4096, 65536, 1024),
    ] {
        assert!(Geometry::new(s, c, r).is_ok(), "{s} {c} {r}");
    }
}

#[test]
fn geometry_rejects_odd_layouts() {
    for (s, c, r) in [
        (0, 4096, 1024),
        (256, 4096, 1024),
        (512, 0, 1024),
        (4096, 512, 1024),
        (512, 4096, 0),
        (512, 4096, 1000),
        (512, 4096, 768),
        (512, 3072, 1024),
        (520, 4160, 1040),
    ] {
        assert_eq!(
            Geometry::new(s, c, r),
            Err(LayoutError::Geometry),
            "{s} {c} {r}"
        );
    }
}

// ---- Extents to segments ----

#[test]
fn one_extent_maps_its_runs_in_order() {
    let mut map = MftMap::default();
    map.add(0, vec![run(100, 2), run(50, 3)]).unwrap();
    assert_eq!(
        map.segments(4096).unwrap(),
        [
            seg(0, 100 * 4096, 2 * 4096),
            seg(2 * 4096, 50 * 4096, 3 * 4096)
        ]
    );
}

#[test]
fn physically_adjacent_runs_merge() {
    let mut map = MftMap::default();
    map.add(0, vec![run(100, 2), run(102, 3)]).unwrap();
    assert_eq!(map.segments(4096).unwrap(), [seg(0, 100 * 4096, 5 * 4096)]);
}

#[test]
fn extents_are_ordered_by_lowest_vcn() {
    // Added out of order, as extension records may be found.
    let mut map = MftMap::default();
    map.add(5, vec![run(900, 4)]).unwrap();
    map.add(0, vec![run(100, 2), run(300, 3)]).unwrap();
    assert_eq!(
        map.segments(512).unwrap(),
        [
            seg(0, 100 * 512, 2 * 512),
            seg(2 * 512, 300 * 512, 3 * 512),
            seg(5 * 512, 900 * 512, 4 * 512),
        ]
    );
}

#[test]
fn mapping_stops_at_a_gap() {
    // VCNs 2..5 are unknown, so only the first extent is usable yet.
    let mut map = MftMap::default();
    map.add(0, vec![run(100, 2)]).unwrap();
    map.add(5, vec![run(900, 4)]).unwrap();
    assert_eq!(map.segments(4096).unwrap(), [seg(0, 100 * 4096, 2 * 4096)]);
    map.add(2, vec![run(400, 3)]).unwrap();
    assert_eq!(map.segments(4096).unwrap().len(), 3);
}

#[test]
fn no_extent_at_vcn_zero_maps_nothing() {
    let mut map = MftMap::default();
    map.add(3, vec![run(100, 2)]).unwrap();
    assert_eq!(map.segments(4096).unwrap(), []);
}

#[test]
fn the_same_extent_twice_is_ignored() {
    let mut map = MftMap::default();
    map.add(0, vec![run(100, 2)]).unwrap();
    map.add(0, vec![run(100, 2)]).unwrap();
    assert_eq!(map.segments(4096).unwrap(), [seg(0, 100 * 4096, 2 * 4096)]);
}

#[test]
fn conflicting_extents_are_rejected() {
    let mut map = MftMap::default();
    map.add(0, vec![run(100, 2)]).unwrap();
    assert_eq!(map.add(0, vec![run(200, 2)]), Err(LayoutError::Overlap));

    // An extent starting inside an earlier one.
    let mut map = MftMap::default();
    map.add(0, vec![run(100, 4)]).unwrap();
    map.add(2, vec![run(500, 4)]).unwrap();
    assert_eq!(map.segments(4096), Err(LayoutError::Overlap));
}

#[test]
fn sparse_runs_are_rejected() {
    let mut map = MftMap::default();
    map.add(0, vec![run(100, 2), Run { lcn: None, len: 4 }])
        .unwrap();
    assert_eq!(map.segments(4096), Err(LayoutError::Sparse));
}

#[test]
fn huge_runs_overflow_cleanly() {
    for runs in [
        vec![run(1, u64::MAX)],
        vec![run(i64::MAX, 1)],
        vec![run(1, u64::MAX / 4096), run(1, u64::MAX / 4096)],
    ] {
        let mut map = MftMap::default();
        map.add(0, runs.clone()).unwrap();
        assert_eq!(map.segments(4096), Err(LayoutError::Overflow), "{runs:?}");
    }
}

#[test]
fn mapped_bytes_sums_segments() {
    let segs = [seg(0, 0, 8192), seg(8192, 1 << 30, 4096)];
    assert_eq!(cari_ntfs::mft_map::mapped_bytes(&segs), 12288);
    assert_eq!(cari_ntfs::mft_map::mapped_bytes(&[]), 0);
}

// ---- Block planning ----

#[test]
fn one_record_from_one_segment() {
    let g = geo(512, 4096, 1024);
    let segs = [seg(0, 1_000_000 * 4096, 64 * 4096)];
    let blocks = plan_blocks(&segs, &g, 5, 6, 8 * MIB).unwrap();
    assert_eq!(
        blocks,
        [Block {
            first_record: 5,
            records: 1,
            skip: 0,
            pieces: vec![Piece {
                pbyte: 1_000_000 * 4096 + 5 * 1024,
                len: 1024
            }],
        }]
    );
}

#[test]
fn blocks_are_capped_and_cover_every_record_once() {
    let g = geo(512, 4096, 1024);
    let segs = [seg(0, 4096, 40 * MIB)];
    let total = 40 * MIB / 1024;
    let blocks = plan_blocks(&segs, &g, 0, total, 8 * MIB).unwrap();
    assert_eq!(blocks.len(), 5);
    let mut next = 0;
    for b in &blocks {
        assert_eq!(b.first_record, next);
        assert!(b.records * 1024 <= 8 * MIB);
        assert_eq!(
            b.pieces.iter().map(|p| p.len).sum::<u64>(),
            b.records * 1024
        );
        next += b.records;
    }
    assert_eq!(next, total);
}

#[test]
fn a_block_spans_segments_in_virtual_order() {
    let g = geo(512, 4096, 1024);
    // Records 0..8 in the first segment, 8..12 in the second.
    let segs = [seg(0, 10 * 4096, 2 * 4096), seg(2 * 4096, 3 * 4096, 4096)];
    let blocks = plan_blocks(&segs, &g, 6, 12, 8 * MIB).unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(
        blocks[0].pieces,
        [
            Piece {
                pbyte: 10 * 4096 + 6 * 1024,
                len: 2 * 1024
            },
            Piece {
                pbyte: 3 * 4096,
                len: 4096
            },
        ]
    );
}

#[test]
fn a_record_split_across_clusters_in_two_runs() {
    // 512-byte clusters, 1024-byte records: record 1 straddles two runs.
    let g = geo(512, 512, 1024);
    let segs = [seg(0, 100 * 512, 3 * 512), seg(3 * 512, 7 * 512, 512)];
    let blocks = plan_blocks(&segs, &g, 1, 2, 8 * MIB).unwrap();
    assert_eq!(
        blocks[0].pieces,
        [
            Piece {
                pbyte: 102 * 512,
                len: 512
            },
            Piece {
                pbyte: 7 * 512,
                len: 512
            },
        ]
    );
}

#[test]
fn records_smaller_than_a_sector_read_whole_sectors() {
    // 4 KiB sectors, 1 KiB records: record 5 sits in the second sector.
    let g = geo(4096, 4096, 1024);
    let segs = [seg(0, 8 * 4096, 4 * 4096)];
    let blocks = plan_blocks(&segs, &g, 5, 7, 8 * MIB).unwrap();
    assert_eq!(
        blocks,
        [Block {
            first_record: 5,
            records: 2,
            skip: 1024,
            pieces: vec![Piece {
                pbyte: 9 * 4096,
                len: 4096
            }],
        }]
    );
}

#[test]
fn every_piece_is_sector_aligned() {
    let g = geo(4096, 4096, 1024);
    let segs = [
        seg(0, 8 * 4096, 3 * 4096),
        seg(3 * 4096, 100 * 4096, 5 * 4096),
    ];
    for (first, end) in [(0, 32), (1, 31), (3, 13), (11, 13), (12, 13)] {
        for b in plan_blocks(&segs, &g, first, end, 8192).unwrap() {
            for p in &b.pieces {
                assert_eq!(p.pbyte % 4096, 0, "{first}..{end} {b:?}");
                assert_eq!(p.len % 4096, 0, "{first}..{end} {b:?}");
            }
            let buf: u64 = b.pieces.iter().map(|p| p.len).sum();
            assert!(b.skip + b.records * 1024 <= buf, "{b:?}");
        }
    }
}

#[test]
fn records_past_the_mapping_are_an_error() {
    let g = geo(512, 4096, 1024);
    let segs = [seg(0, 4096, 4096)];
    assert_eq!(
        plan_blocks(&segs, &g, 0, 5, 8 * MIB),
        Err(LayoutError::Incomplete)
    );
}

#[test]
fn an_empty_range_plans_nothing() {
    let g = geo(512, 4096, 1024);
    let segs = [seg(0, 4096, 4096)];
    assert_eq!(plan_blocks(&segs, &g, 3, 3, 8 * MIB).unwrap(), []);
}

#[test]
fn record_numbers_that_overflow_are_an_error() {
    let g = geo(512, 4096, 1024);
    let segs = [seg(0, 4096, 4096)];
    assert_eq!(
        plan_blocks(&segs, &g, u64::MAX - 1, u64::MAX, 8 * MIB),
        Err(LayoutError::Overflow)
    );
}
