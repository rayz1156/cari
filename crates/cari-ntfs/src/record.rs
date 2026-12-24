use crate::runlist::{Run, decode_runlist};

/// NTFS protects every 512 bytes of a record with the update sequence,
/// whatever the disk's sector size.
pub(crate) const FIXUP_STRIDE: usize = 512;

/// The record number of the volume's root directory.
pub(crate) const ROOT_REC_NO: u64 = 5;

/// The record number part of a file reference; the top 16 bits are its
/// sequence number.
pub(crate) const REC_NO_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

/// `$FILE_NAME` namespace of a DOS 8.3 alias that is not a path of its own.
pub(crate) const NS_DOS: u8 = 2;

#[derive(thiserror::Error, Debug)]
pub enum RecordError {
    #[error("update sequence mismatch")]
    FixupMismatch,
    #[error("record is truncated")]
    Truncated,
    #[error("bad attribute at offset {offset}")]
    BadAttribute { offset: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StdInfo {
    pub ctime: i64,
    pub mtime: i64,
    pub attrs: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileName {
    pub parent_frn: u64,
    pub namespace: u8,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MftRecord {
    pub rec_no: u64,
    pub seq: u16,
    pub base: Option<u64>,
    pub is_dir: bool,
    pub std: Option<StdInfo>,
    pub names: Vec<FileName>,
    pub data_size: Option<u64>,
    /// Runs of the first non-resident unnamed `$DATA` extent in this record.
    /// `None` when there is none or its runlist does not decode.
    pub data_runs: Option<Vec<Run>>,
    /// First VCN that `data_runs` maps; `Some` exactly when `data_runs` is.
    pub data_lowest_vcn: Option<u64>,
    pub has_attr_list: bool,
}

impl MftRecord {
    /// File reference number: record number plus sequence number.
    pub fn frn(&self) -> u64 {
        self.rec_no | u64::from(self.seq) << 48
    }
}

const STANDARD_INFORMATION: u32 = 0x10;
const ATTRIBUTE_LIST: u32 = 0x20;
const FILE_NAME: u32 = 0x30;
const DATA: u32 = 0x80;
const END: u32 = 0xFFFF_FFFF;

const FLAG_IN_USE: u16 = 0x0001;
const FLAG_DIRECTORY: u16 = 0x0002;

/// Size of the smallest attribute header (resident).
const MIN_ATTR_LEN: usize = 0x18;
const NON_RESIDENT_HEADER_LEN: usize = 0x40;

fn bytes<const N: usize>(b: &[u8], off: usize) -> Option<[u8; N]> {
    b.get(off..off.checked_add(N)?)?.try_into().ok()
}

fn u8_at(b: &[u8], off: usize) -> Option<u8> {
    b.get(off).copied()
}

fn u16_at(b: &[u8], off: usize) -> Option<u16> {
    bytes(b, off).map(u16::from_le_bytes)
}

fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    bytes(b, off).map(u32::from_le_bytes)
}

fn u64_at(b: &[u8], off: usize) -> Option<u64> {
    bytes(b, off).map(u64::from_le_bytes)
}

fn i64_at(b: &[u8], off: usize) -> Option<i64> {
    bytes(b, off).map(i64::from_le_bytes)
}

/// Checks the update sequence number at the end of every sector and puts the
/// original bytes back. The record is left untouched on error.
pub fn apply_fixup(rec: &mut [u8], bytes_per_sector: usize) -> Result<(), RecordError> {
    use RecordError::{FixupMismatch, Truncated};

    if bytes_per_sector < 2 || rec.is_empty() || !rec.len().is_multiple_of(bytes_per_sector) {
        return Err(Truncated);
    }
    let sectors = rec.len() / bytes_per_sector;
    let usa_off = usize::from(u16_at(rec, 0x04).ok_or(Truncated)?);
    let count = usize::from(u16_at(rec, 0x06).ok_or(Truncated)?);
    // One sequence number, then one saved word per sector.
    if count != sectors + 1 {
        return Err(FixupMismatch);
    }
    // The array must lie inside the first sector, before its protected word.
    if usa_off + count * 2 > bytes_per_sector - 2 {
        return Err(Truncated);
    }

    let usn: [u8; 2] = bytes(rec, usa_off).ok_or(Truncated)?;
    let intact = rec
        .chunks_exact(bytes_per_sector)
        .all(|sector| sector.ends_with(&usn));
    if !intact {
        return Err(FixupMismatch);
    }
    for i in 0..sectors {
        let saved = usa_off + 2 * (i + 1);
        rec.copy_within(saved..saved + 2, (i + 1) * bytes_per_sector - 2);
    }
    Ok(())
}

/// Parses a record that has already been through [`apply_fixup`].
///
/// Returns `Ok(None)` for a record without the `FILE` signature or not in use.
pub fn parse_record(rec: &[u8], rec_no: u64) -> Result<Option<MftRecord>, RecordError> {
    use RecordError::Truncated;

    if !rec.starts_with(b"FILE") {
        return Ok(None);
    }
    let flags = u16_at(rec, 0x16).ok_or(Truncated)?;
    if flags & FLAG_IN_USE == 0 {
        return Ok(None);
    }
    let base = u64_at(rec, 0x20).ok_or(Truncated)?;
    let mut out = MftRecord {
        rec_no,
        seq: u16_at(rec, 0x10).ok_or(Truncated)?,
        base: (base != 0).then_some(base),
        is_dir: flags & FLAG_DIRECTORY != 0,
        std: None,
        names: Vec::new(),
        data_size: None,
        data_runs: None,
        data_lowest_vcn: None,
        has_attr_list: false,
    };

    let mut offset = usize::from(u16_at(rec, 0x14).ok_or(Truncated)?);
    loop {
        let ty = u32_at(rec, offset).ok_or(Truncated)?;
        if ty == END {
            return Ok(Some(out));
        }
        let attr = attribute_at(rec, offset).ok_or(RecordError::BadAttribute { offset })?;
        read_attribute(ty, attr, &mut out).ok_or(RecordError::BadAttribute { offset })?;
        // Cannot overflow or stall: MIN_ATTR_LEN <= attr.len() <= rec.len() - offset.
        offset += attr.len();
    }
}

/// The whole attribute starting at `offset`, if its length is sane.
fn attribute_at(rec: &[u8], offset: usize) -> Option<&[u8]> {
    let len = usize::try_from(u32_at(rec, offset.checked_add(4)?)?).ok()?;
    if len < MIN_ATTR_LEN {
        return None;
    }
    rec.get(offset..offset.checked_add(len)?)
}

fn resident_value(attr: &[u8]) -> Option<&[u8]> {
    if u8_at(attr, 0x08)? != 0 {
        return None;
    }
    let len = usize::try_from(u32_at(attr, 0x10)?).ok()?;
    let off = usize::from(u16_at(attr, 0x14)?);
    attr.get(off..off.checked_add(len)?)
}

/// Adds one attribute to `out`. `None` means the attribute is malformed.
fn read_attribute(ty: u32, attr: &[u8], out: &mut MftRecord) -> Option<()> {
    match ty {
        STANDARD_INFORMATION => {
            let v = resident_value(attr)?;
            let info = StdInfo {
                ctime: i64_at(v, 0x00)?,
                mtime: i64_at(v, 0x08)?,
                attrs: u32_at(v, 0x20)?,
            };
            out.std.get_or_insert(info);
        }
        ATTRIBUTE_LIST => out.has_attr_list = true,
        FILE_NAME => out.names.push(file_name(resident_value(attr)?)?),
        // A name length of zero is the unnamed stream, i.e. the file contents.
        DATA if u8_at(attr, 0x09)? == 0 => {
            let size = if u8_at(attr, 0x08)? == 0 {
                Some(resident_value(attr)?.len() as u64)
            } else {
                if attr.len() < NON_RESIDENT_HEADER_LEN {
                    return None;
                }
                let lowest_vcn = u64_at(attr, 0x10)?;
                if out.data_runs.is_none() {
                    // A bad runlist only loses the mapping, never the file.
                    out.data_runs = data_runs(attr);
                    out.data_lowest_vcn = out.data_runs.as_ref().map(|_| lowest_vcn);
                }
                // Only the extent starting at VCN 0 records the file size.
                if lowest_vcn == 0 {
                    Some(u64_at(attr, 0x30)?)
                } else {
                    None
                }
            };
            out.data_size = out.data_size.or(size);
        }
        _ => {}
    }
    Some(())
}

/// Decodes the mapping pairs of a non-resident attribute.
fn data_runs(attr: &[u8]) -> Option<Vec<Run>> {
    let off = usize::from(u16_at(attr, 0x20)?);
    if off < NON_RESIDENT_HEADER_LEN {
        return None;
    }
    decode_runlist(attr.get(off..)?).ok()
}

fn file_name(value: &[u8]) -> Option<FileName> {
    let len = usize::from(u8_at(value, 0x40)?);
    let raw = value.get(0x42..0x42 + len * 2)?;
    let (pairs, _) = raw.as_chunks::<2>();
    let units: Vec<u16> = pairs.iter().copied().map(u16::from_le_bytes).collect();
    Some(FileName {
        parent_frn: u64_at(value, 0x00)?,
        namespace: u8_at(value, 0x41)?,
        name: String::from_utf16_lossy(&units),
    })
}
