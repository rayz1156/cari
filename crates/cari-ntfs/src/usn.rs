//! USN journal output: parsing (untrusted input, nothing panics) and applying
//! the changes to a `VolumeIndex`.

use std::collections::HashMap;

use cari_core::VolumeIndex;
use cari_core::model::{Meta, RawEntry};

const DATA_OVERWRITE: u32 = 0x1;
const DATA_EXTEND: u32 = 0x2;
const DATA_TRUNCATION: u32 = 0x4;
const FILE_CREATE: u32 = 0x100;
/// `USN_REASON_FILE_DELETE`.
pub const FILE_DELETE: u32 = 0x200;
/// `USN_REASON_RENAME_OLD_NAME`.
pub const RENAME_OLD_NAME: u32 = 0x1000;
const RENAME_NEW_NAME: u32 = 0x2000;
const BASIC_INFO_CHANGE: u32 = 0x8000;
/// `USN_REASON_HARD_LINK_CHANGE`: a link was added or removed.
pub const HARD_LINK_CHANGE: u32 = 0x1_0000;
const CLOSE: u32 = 0x8000_0000;

/// Reasons after which the size or times must be read again.
const META_CHANGE: u32 = DATA_OVERWRITE | DATA_EXTEND | DATA_TRUNCATION | BASIC_INFO_CHANGE;

const ATTR_DIRECTORY: u32 = 0x10;

/// Far more than a healthy journal leaves open. Beyond it the old names are
/// dropped; renames then rely on the single-link fallback.
const MAX_PENDING: usize = 65_536;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsnRecord {
    pub frn: u64,
    pub parent_frn: u64,
    pub usn: i64,
    pub reason: u32,
    pub attrs: u32,
    pub name: String,
    pub timestamp: i64,
}

#[derive(Debug, thiserror::Error, Clone, Copy, PartialEq, Eq)]
pub enum UsnParseError {
    #[error("corrupt USN journal buffer")]
    Corrupt,
}

/// Field offsets that differ between `USN_RECORD_V2` and `USN_RECORD_V3`.
struct Layout {
    header: usize,
    usn: usize,
    timestamp: usize,
    reason: usize,
    attrs: usize,
    name_len: usize,
}

const V2: Layout = Layout {
    header: 60,
    usn: 24,
    timestamp: 32,
    reason: 40,
    attrs: 52,
    name_len: 56,
};
const V3: Layout = Layout {
    header: 76,
    usn: 40,
    timestamp: 48,
    reason: 56,
    attrs: 68,
    name_len: 72,
};

/// Parse a `FSCTL_READ_USN_JOURNAL` output buffer: the next USN followed by
/// records. Records of other major versions, and V3 records whose ids do not
/// fit 64 bits, are skipped.
///
/// A damaged record fails the whole buffer, including a name that lies outside
/// its record: skipping it would silently lose a change for good, while an
/// error lets the caller rescan.
pub fn parse_usn_buffer(buf: &[u8]) -> Result<(i64, Vec<UsnRecord>), UsnParseError> {
    let next = u64_at(buf, 0)? as i64;
    let mut rest = buf.get(8..).ok_or(UsnParseError::Corrupt)?;
    let mut out = Vec::new();
    while !rest.is_empty() {
        let len = u32_at(rest, 0)? as usize;
        // Eight bytes hold the length and version; this also rejects zero.
        if len < 8 {
            return Err(UsnParseError::Corrupt);
        }
        let record = rest.get(..len).ok_or(UsnParseError::Corrupt)?;
        match u16_at(record, 4)? {
            2 => out.push(parse_record(
                record,
                &V2,
                u64_at(record, 8)?,
                u64_at(record, 16)?,
            )?),
            3 => {
                if record.len() < V3.header {
                    return Err(UsnParseError::Corrupt);
                }
                if u64_at(record, 16)? == 0 && u64_at(record, 32)? == 0 {
                    out.push(parse_record(
                        record,
                        &V3,
                        u64_at(record, 8)?,
                        u64_at(record, 24)?,
                    )?);
                }
            }
            _ => {}
        }
        rest = &rest[len..];
    }
    Ok((next, out))
}

/// What a volume's root normally carries: hidden, system, directory.
const ROOT_ATTRS: u32 = 0x16;

#[derive(Debug, thiserror::Error, Clone, Copy, PartialEq, Eq)]
pub enum UsnEnumError {
    #[error(transparent)]
    Parse(#[from] UsnParseError),
    #[error("FSCTL_ENUM_USN_DATA did not advance")]
    NoProgress,
}

/// Collects `FSCTL_ENUM_USN_DATA` output batches into entries: names and
/// parents only, sizes and times 0, `is_dir` from the attributes.
///
/// The root is always the first entry, `{frn: root, parent: root, name: "."}`,
/// as the `$MFT` scan emits it. If the enumeration lists the root (under any
/// parent, possibly itself) only its attributes are taken.
///
/// The API gives one record per file reference, so a hard-linked file keeps
/// only one of its paths.
#[derive(Debug)]
pub struct UsnEnumeration {
    root_frn: u64,
    start: u64,
    entries: Vec<RawEntry>,
}

impl UsnEnumeration {
    pub fn new(root_frn: u64) -> Self {
        Self {
            root_frn,
            start: 0,
            entries: vec![RawEntry {
                frn: root_frn,
                parent_frn: root_frn,
                name: ".".to_string(),
                is_dir: true,
                size: 0,
                mtime: 0,
                ctime: 0,
                attrs: ROOT_ATTRS,
            }],
        }
    }

    /// `StartFileReferenceNumber` for the next call.
    pub fn start(&self) -> u64 {
        self.start
    }

    /// Adds one output buffer: the next start reference, then `USN_RECORD`s.
    /// A next start that does not move forward is an error, so a caller
    /// looping on [`UsnEnumeration::start`] always ends.
    pub fn add_buffer(&mut self, buf: &[u8]) -> Result<(), UsnEnumError> {
        let (next, records) = parse_usn_buffer(buf)?;
        let next = next as u64;
        if next <= self.start {
            return Err(UsnEnumError::NoProgress);
        }
        for r in records {
            if r.frn == self.root_frn {
                self.entries[0].attrs = r.attrs | ATTR_DIRECTORY;
                continue;
            }
            self.entries.push(RawEntry {
                frn: r.frn,
                parent_frn: r.parent_frn,
                name: r.name,
                is_dir: r.attrs & ATTR_DIRECTORY != 0,
                size: 0,
                mtime: 0,
                ctime: 0,
                attrs: r.attrs,
            });
        }
        self.start = next;
        Ok(())
    }

    pub fn finish(self) -> Vec<RawEntry> {
        self.entries
    }
}

/// [`UsnEnumeration`] over batches already read.
pub fn usn_entries<'a>(
    root_frn: u64,
    batches: impl IntoIterator<Item = &'a [u8]>,
) -> Result<Vec<RawEntry>, UsnEnumError> {
    let mut e = UsnEnumeration::new(root_frn);
    for b in batches {
        e.add_buffer(b)?;
    }
    Ok(e.finish())
}

fn parse_record(
    r: &[u8],
    layout: &Layout,
    frn: u64,
    parent_frn: u64,
) -> Result<UsnRecord, UsnParseError> {
    if r.len() < layout.header {
        return Err(UsnParseError::Corrupt);
    }
    let len = usize::from(u16_at(r, layout.name_len)?);
    let off = usize::from(u16_at(r, layout.name_len + 2)?);
    if off < layout.header || len % 2 != 0 {
        return Err(UsnParseError::Corrupt);
    }
    let units: Vec<u16> = r
        .get(off..off + len)
        .ok_or(UsnParseError::Corrupt)?
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .collect();
    Ok(UsnRecord {
        frn,
        parent_frn,
        usn: u64_at(r, layout.usn)? as i64,
        reason: u32_at(r, layout.reason)?,
        attrs: u32_at(r, layout.attrs)?,
        name: String::from_utf16_lossy(&units),
        timestamp: u64_at(r, layout.timestamp)? as i64,
    })
}

fn bytes_at<const N: usize>(b: &[u8], off: usize) -> Result<[u8; N], UsnParseError> {
    b.get(off..)
        .and_then(|s| s.first_chunk::<N>())
        .copied()
        .ok_or(UsnParseError::Corrupt)
}

fn u16_at(b: &[u8], off: usize) -> Result<u16, UsnParseError> {
    bytes_at(b, off).map(u16::from_le_bytes)
}

fn u32_at(b: &[u8], off: usize) -> Result<u32, UsnParseError> {
    bytes_at(b, off).map(u32::from_le_bytes)
}

fn u64_at(b: &[u8], off: usize) -> Result<u64, UsnParseError> {
    bytes_at(b, off).map(u64::from_le_bytes)
}

/// Old names seen (`RENAME_OLD_NAME`) whose new name has not arrived yet, as
/// `frn -> (parent_frn, name)`. Keep it between journal reads.
#[derive(Debug, Default)]
pub struct PendingRenames(HashMap<u64, (u64, String)>);

impl PendingRenames {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Apply journal records, in order, to `ix`. `stat` reads the current metadata
/// of a file and returns `None` if it cannot (for example, it is gone).
///
/// NTFS writes several records per change, with the reason bits accumulating
/// until `CLOSE`, so every step is safe to repeat. `ix.usn` is not touched:
/// the caller records the journal position.
pub fn apply_usn(
    ix: &mut VolumeIndex,
    recs: &[UsnRecord],
    stat: &mut dyn FnMut(u64) -> Option<Meta>,
    pending: &mut PendingRenames,
) {
    for rec in recs {
        apply_record(ix, rec, stat, pending);
        // Nothing more follows for this handle, so no new name is coming.
        if rec.reason & CLOSE != 0 {
            pending.0.remove(&rec.frn);
        }
    }
}

fn apply_record(
    ix: &mut VolumeIndex,
    rec: &UsnRecord,
    stat: &mut dyn FnMut(u64) -> Option<Meta>,
    pending: &mut PendingRenames,
) {
    // The volume root is never created, renamed or deleted.
    let is_root = rec.frn == ix.info().root_frn;
    if !is_root {
        if rec.reason & FILE_DELETE != 0 {
            pending.0.remove(&rec.frn);
            if !ix.remove_link(rec.frn, rec.parent_frn, &rec.name) {
                remove_stale_link(ix, rec);
            }
            return;
        }
        // The new name arrives in a later record; this one may also carry
        // accumulated bits such as FILE_CREATE, but with the old name.
        if rec.reason & RENAME_OLD_NAME != 0 {
            pending
                .0
                .insert(rec.frn, (rec.parent_frn, rec.name.clone()));
            if pending.len() > MAX_PENDING {
                pending.0.clear();
            }
            return;
        }
        if rec.reason & RENAME_NEW_NAME != 0 {
            rename(ix, rec, stat, pending);
        } else if rec.reason & (FILE_CREATE | HARD_LINK_CHANGE) != 0
            && ix.find_link(rec.frn, rec.parent_frn, &rec.name).is_none()
        {
            let meta = current_meta(ix, rec, stat);
            insert(ix, rec, meta);
        }
    }
    if rec.reason & CLOSE != 0
        && rec.reason & META_CHANGE != 0
        && !ix.find(rec.frn).is_empty()
        && let Some(meta) = stat(rec.frn)
    {
        ix.update_meta(rec.frn, &meta);
    }
}

/// Handle `RENAME_NEW_NAME`: drop the old link and add the new one.
fn rename(
    ix: &mut VolumeIndex,
    rec: &UsnRecord,
    stat: &mut dyn FnMut(u64) -> Option<Meta>,
    pending: &mut PendingRenames,
) {
    let old = pending.0.remove(&rec.frn);
    // Read before removing: the old link may be the only source.
    let meta = current_meta(ix, rec, stat);
    let removed = old.is_some_and(|(parent, name)| ix.remove_link(rec.frn, parent, &name));
    // The old name is unknown when reading started between the two records.
    // An exact match means this record was already applied.
    let applied = ix
        .find_link(rec.frn, rec.parent_frn, &rec.name)
        .is_some_and(|s| ix.name(s) == rec.name);
    // With HARD_LINK_CHANGE accumulated, this name may be a new second link,
    // so the existing one is not stale.
    if !removed && !applied && rec.reason & HARD_LINK_CHANGE == 0 {
        remove_stale_link(ix, rec);
    }
    insert(ix, rec, meta);
}

/// Remove the only link of `rec.frn`, whatever its name. With several hard
/// links there is no telling which one is stale, so all are kept.
fn remove_stale_link(ix: &mut VolumeIndex, rec: &UsnRecord) {
    if ix.find(rec.frn).len() == 1 {
        ix.remove_frn(rec.frn);
    }
}

/// Size and times from an existing link, else from `stat`, else unknown.
/// Attributes always come from the record.
fn current_meta(
    ix: &VolumeIndex,
    rec: &UsnRecord,
    stat: &mut dyn FnMut(u64) -> Option<Meta>,
) -> Meta {
    let (size, mtime, ctime) = match ix.find(rec.frn).first() {
        Some(&s) => {
            let e = ix.entry(s);
            (e.size, e.mtime, e.ctime)
        }
        None => stat(rec.frn).map_or((0, rec.timestamp, rec.timestamp), |m| {
            (m.size, m.mtime, m.ctime)
        }),
    };
    Meta {
        size,
        mtime,
        ctime,
        attrs: rec.attrs,
        is_dir: rec.attrs & ATTR_DIRECTORY != 0,
    }
}

fn insert(ix: &mut VolumeIndex, rec: &UsnRecord, meta: Meta) {
    ix.insert(RawEntry {
        frn: rec.frn,
        parent_frn: rec.parent_frn,
        name: rec.name.clone(),
        is_dir: meta.is_dir,
        size: meta.size,
        mtime: meta.mtime,
        ctime: meta.ctime,
        attrs: meta.attrs,
    });
}
