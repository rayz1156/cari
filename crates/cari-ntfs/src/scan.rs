//! Turning raw `$MFT` blocks into records. Pure: damaged records are counted
//! and skipped, never fatal.

use rayon::prelude::*;

use crate::record::{MftRecord, RecordError, apply_fixup, parse_record};
use crate::runlist::Run;

/// The fixup stride: NTFS protects every 512 bytes, whatever the disk's
/// sector size.
const FIXUP_STRIDE: usize = 512;

const FLAG_IN_USE: u16 = 0x0001;

/// The record number part of a file reference.
const REC_NO_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

/// What a scan saw, record by record. Every record lands in exactly one of
/// the counters after `records`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ScanStats {
    /// Records looked at.
    pub records: u64,
    /// In use and parsed.
    pub in_use: u64,
    /// `FILE` records not in use (deleted files): normal, not damage.
    pub free: u64,
    /// All zero: never written.
    pub zeroed: u64,
    /// Marked `BAAD` by chkdsk.
    pub baad: u64,
    /// Neither `FILE`, `BAAD` nor zero.
    pub bad_signature: u64,
    /// Update sequence missing or torn.
    pub fixup_failed: u64,
    /// An attribute that does not parse.
    pub bad_attribute: u64,
}

impl ScanStats {
    /// Records skipped because they are damaged or were never used.
    pub fn skipped(&self) -> u64 {
        self.zeroed + self.baad + self.bad_signature + self.fixup_failed + self.bad_attribute
    }
}

enum Outcome {
    Record(Box<MftRecord>),
    Free,
    Zeroed,
    Baad,
    BadSignature,
    FixupFailed,
    BadAttribute,
}

/// Parses the whole records in `buf` (fixups are applied in place), the
/// first being number `first_record`. Records come back in ascending order;
/// a trailing partial record is ignored.
///
/// Only extension records of `$MFT` (base record 0) keep `data_runs`; see
/// [`take_mft_extents`].
pub fn parse_block(
    buf: &mut [u8],
    first_record: u64,
    record_len: usize,
    stats: &mut ScanStats,
) -> Vec<MftRecord> {
    // Order-preserving: indexed parallel map, then collect.
    let outcomes: Vec<Outcome> = buf
        .par_chunks_exact_mut(record_len)
        .enumerate()
        .map(|(i, rec)| classify(rec, first_record + i as u64))
        .collect();

    let mut out = Vec::with_capacity(outcomes.len());
    for outcome in outcomes {
        stats.records += 1;
        match outcome {
            Outcome::Record(r) => {
                stats.in_use += 1;
                out.push(*r);
            }
            Outcome::Free => stats.free += 1,
            Outcome::Zeroed => stats.zeroed += 1,
            Outcome::Baad => stats.baad += 1,
            Outcome::BadSignature => stats.bad_signature += 1,
            Outcome::FixupFailed => stats.fixup_failed += 1,
            Outcome::BadAttribute => stats.bad_attribute += 1,
        }
    }
    out
}

fn classify(rec: &mut [u8], rec_no: u64) -> Outcome {
    match rec.get(..4) {
        Some(b"FILE") => {}
        Some(b"BAAD") => return Outcome::Baad,
        _ if rec.iter().all(|&b| b == 0) => return Outcome::Zeroed,
        _ => return Outcome::BadSignature,
    }
    // The flags sit in the first sector, before any protected word, so a free
    // record is known before its (possibly stale) fixup is checked.
    let flags = rec
        .get(0x16..0x18)
        .map(|b| u16::from_le_bytes([b[0], b[1]]));
    if flags.is_some_and(|f| f & FLAG_IN_USE == 0) {
        return Outcome::Free;
    }
    // apply_fixup also demands exactly record_len / 512 + 1 sequence words.
    if apply_fixup(rec, FIXUP_STRIDE).is_err() {
        return Outcome::FixupFailed;
    }
    match parse_record(rec, rec_no) {
        Ok(Some(mut r)) => {
            if !is_mft_extension(&r) {
                // Only $MFT's own extents are needed; drop the rest early.
                r.data_runs = None;
                r.data_lowest_vcn = None;
            }
            Outcome::Record(Box::new(r))
        }
        Ok(None) => Outcome::Free,
        Err(RecordError::FixupMismatch) => Outcome::FixupFailed,
        Err(RecordError::Truncated | RecordError::BadAttribute { .. }) => Outcome::BadAttribute,
    }
}

fn is_mft_extension(r: &MftRecord) -> bool {
    r.base.is_some_and(|b| b & REC_NO_MASK == 0)
}

/// Takes the `$DATA` extents out of extension records of the `$MFT` whose
/// base sequence is `mft_seq`, as `(lowest VCN, runs)`. Leaves no record
/// holding runs.
pub fn take_mft_extents(records: &mut [MftRecord], mft_seq: u16) -> Vec<(u64, Vec<Run>)> {
    let mft_frn = u64::from(mft_seq) << 48;
    let mut out = Vec::new();
    for r in records.iter_mut() {
        let runs = r.data_runs.take();
        let vcn = r.data_lowest_vcn.take();
        if r.base == Some(mft_frn)
            && let (Some(runs), Some(vcn)) = (runs, vcn)
        {
            out.push((vcn, runs));
        }
    }
    out
}
