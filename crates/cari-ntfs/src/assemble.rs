//! Joins parsed MFT records into one [`RawEntry`] per path.

use cari_core::model::RawEntry;

use crate::record::{FileName, MftRecord};

const ROOT_REC_NO: u64 = 5;

const NS_POSIX: u8 = 0;
const NS_WIN32: u8 = 1;
const NS_WIN32_AND_DOS: u8 = 3;

/// The record number part of a file reference; the top 16 bits are its
/// sequence number.
const REC_NO_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

/// Turns records into index entries, one per hard link, in the order of the
/// base records.
///
/// Extension records are folded into their base record; those whose base is
/// absent, or has since been reused (sequence mismatch), are dropped. The
/// volume root is emitted once, named `"."`, as its own parent.
pub fn assemble(mut records: Vec<MftRecord>) -> Vec<RawEntry> {
    let mut extensions: Vec<MftRecord> = records.extract_if(.., |r| r.base.is_some()).collect();
    // By base record, then by own number, so input order does not matter.
    extensions.sort_by_key(|e| (base_rec_no(e), e.rec_no));

    // Sized by links, not records, so hard links never force a reallocation.
    // The extra one is for a root without a name.
    let links = records
        .iter()
        .chain(&extensions)
        .flat_map(|r| &r.names)
        .filter(|n| is_link(n))
        .count();
    let mut out = Vec::with_capacity(links + 1);
    for mut record in records {
        merge_extensions(&mut record, &mut extensions);
        push_entries(record, &mut out);
    }
    out
}

fn base_rec_no(extension: &MftRecord) -> Option<u64> {
    extension.base.map(|b| b & REC_NO_MASK)
}

/// Moves into `base` what its extension records hold. `extensions` must be
/// sorted by base record number.
fn merge_extensions(base: &mut MftRecord, extensions: &mut [MftRecord]) {
    let key = Some(base.rec_no);
    let start = extensions.partition_point(|e| base_rec_no(e) < key);
    for ext in extensions[start..]
        .iter_mut()
        .take_while(|e| base_rec_no(e) == key)
    {
        if ext.base.is_some_and(|b| b >> 48 != u64::from(base.seq)) {
            continue;
        }
        base.names.append(&mut ext.names);
        base.data_size = base.data_size.or(ext.data_size);
        if base.std.is_none() {
            base.std = ext.std.take();
        }
    }
}

fn push_entries(record: MftRecord, out: &mut Vec<RawEntry>) {
    let frn = record.frn();
    let is_root = record.rec_no == ROOT_REC_NO;
    // A root not flagged as a directory would orphan the whole volume.
    let is_dir = record.is_dir || is_root;
    let size = if is_dir {
        0
    } else {
        record.data_size.unwrap_or(0)
    };
    let (mtime, ctime, attrs) = record
        .std
        .map_or((0, 0, 0), |s| (s.mtime, s.ctime, s.attrs));
    let entry = |parent_frn, name| RawEntry {
        frn,
        parent_frn,
        name,
        is_dir,
        size,
        mtime,
        ctime,
        attrs,
    };

    if is_root {
        out.push(entry(frn, ".".to_string()));
        return;
    }
    out.extend(
        unique_links(record.names)
            .into_iter()
            .map(|n| entry(n.parent_frn, n.name)),
    );
}

/// Whether a name is a path of its own, not just the DOS alias of one.
fn is_link(name: &FileName) -> bool {
    matches!(name.namespace, NS_POSIX | NS_WIN32 | NS_WIN32_AND_DOS)
}

/// Drops DOS-only aliases, then keeps one name per (parent, lowercase name),
/// preferring a Win32 name over a POSIX one, else the earliest. The survivors
/// keep their order.
fn unique_links(mut names: Vec<FileName>) -> Vec<FileName> {
    names.retain(is_link);
    if names.len() < 2 {
        return names;
    }
    // Sorted, not compared pairwise: a file can have 1024 links.
    let mut keys: Vec<(u64, String, bool, usize)> = names
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let posix = n.namespace == NS_POSIX;
            (n.parent_frn, n.name.to_lowercase(), posix, i)
        })
        .collect();
    keys.sort_unstable();
    keys.dedup_by(|later, first| (later.0, &later.1) == (first.0, &first.1));

    let mut keep = vec![false; names.len()];
    for (.., i) in keys {
        keep[i] = true;
    }
    let mut keep = keep.into_iter();
    names.retain(|_| keep.next() == Some(true));
    names
}
