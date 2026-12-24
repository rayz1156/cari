//! Where the `$MFT` lives on the volume, and how to read it in sector-aligned
//! blocks. Pure; every byte offset is computed with checked arithmetic, since
//! runlists come from disk and a run may claim up to `u64::MAX` clusters.

use crate::runlist::Run;

#[derive(thiserror::Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutError {
    #[error("unsupported sector, cluster or file record size")]
    Geometry,
    #[error("$MFT runlist offsets overflow")]
    Overflow,
    #[error("$MFT has a sparse run")]
    Sparse,
    #[error("$MFT data extents overlap")]
    Overlap,
    #[error("$MFT data runs do not cover its size")]
    Incomplete,
    #[error("$MFT record 0 has no usable data runs")]
    MissingRuns,
}

/// Sizes that decide how records sit in sectors. All are powers of two.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    sector: u64,
    cluster: u64,
    record: u64,
}

impl Geometry {
    /// Sectors of 512 B to 64 KiB, clusters of one sector to 2 GiB, records
    /// of 512 B to 64 KiB.
    pub fn new(sector: u64, cluster: u64, record: u64) -> Result<Self, LayoutError> {
        let pow2_in = |v: u64, lo: u64, hi: u64| v.is_power_of_two() && (lo..=hi).contains(&v);
        if pow2_in(sector, 512, 1 << 16)
            && pow2_in(cluster, sector, 1 << 31)
            && pow2_in(record, 512, 1 << 16)
        {
            Ok(Self {
                sector,
                cluster,
                record,
            })
        } else {
            Err(LayoutError::Geometry)
        }
    }

    pub fn sector(&self) -> u64 {
        self.sector
    }

    pub fn cluster(&self) -> u64 {
        self.cluster
    }

    pub fn record(&self) -> u64 {
        self.record
    }
}

/// `len` bytes of the `$MFT`, starting at its byte `vbyte`, stored at volume
/// byte `pbyte`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    pub vbyte: u64,
    pub pbyte: u64,
    pub len: u64,
}

/// The `$MFT`'s unnamed `$DATA` extents found so far, by lowest VCN.
#[derive(Debug, Default, Clone)]
pub struct MftMap {
    extents: Vec<(u64, Vec<Run>)>,
}

impl MftMap {
    /// Adds the runs of one extent. The same extent may be added twice;
    /// a different one at the same VCN is an error.
    pub fn add(&mut self, lowest_vcn: u64, runs: Vec<Run>) -> Result<(), LayoutError> {
        match self.extents.binary_search_by_key(&lowest_vcn, |e| e.0) {
            Ok(i) if self.extents[i].1 == runs => Ok(()),
            Ok(_) => Err(LayoutError::Overlap),
            Err(i) => {
                self.extents.insert(i, (lowest_vcn, runs));
                Ok(())
            }
        }
    }

    /// The contiguous part of the `$MFT` mapped from VCN 0, up to the first
    /// gap. Physically adjacent runs are merged.
    pub fn segments(&self, bytes_per_cluster: u64) -> Result<Vec<Segment>, LayoutError> {
        use LayoutError::Overflow;

        let mut out: Vec<Segment> = Vec::new();
        let mut vcn = 0u64;
        let mut vbyte = 0u64;
        for (lowest_vcn, runs) in &self.extents {
            if *lowest_vcn > vcn {
                break;
            }
            if *lowest_vcn < vcn {
                return Err(LayoutError::Overlap);
            }
            for run in runs {
                let lcn =
                    u64::try_from(run.lcn.ok_or(LayoutError::Sparse)?).map_err(|_| Overflow)?;
                let pbyte = lcn.checked_mul(bytes_per_cluster).ok_or(Overflow)?;
                let len = run.len.checked_mul(bytes_per_cluster).ok_or(Overflow)?;
                pbyte.checked_add(len).ok_or(Overflow)?;
                vcn = vcn.checked_add(run.len).ok_or(Overflow)?;
                let next_vbyte = vbyte.checked_add(len).ok_or(Overflow)?;
                match out.last_mut() {
                    // Cannot overflow: checked above for this run.
                    Some(last) if last.pbyte + last.len == pbyte => last.len += len,
                    _ => out.push(Segment { vbyte, pbyte, len }),
                }
                vbyte = next_vbyte;
            }
        }
        Ok(out)
    }
}

/// Bytes of the `$MFT` that `segments` map.
pub fn mapped_bytes(segments: &[Segment]) -> u64 {
    segments.last().map_or(0, |s| s.vbyte + s.len)
}

/// One read of `len` bytes at volume byte `pbyte`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Piece {
    pub pbyte: u64,
    pub len: u64,
}

/// Records `first_record..first_record + records`, read by placing `pieces`
/// one after another in a buffer; the first record starts `skip` bytes in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub first_record: u64,
    pub records: u64,
    pub skip: u64,
    pub pieces: Vec<Piece>,
}

impl Block {
    /// Bytes the pieces fill.
    pub fn buf_len(&self) -> u64 {
        self.pieces.iter().map(|p| p.len).sum()
    }
}

/// Splits records `first..end` into blocks of at most `max_block` bytes
/// (rounded to whole records and sectors; at least one), each a list of
/// sector-aligned reads. Records past the mapping are an error.
///
/// When records are smaller than sectors a block may read up to one sector
/// more on each side; those bytes are not records of the block.
pub fn plan_blocks(
    segments: &[Segment],
    geo: &Geometry,
    first: u64,
    end: u64,
    max_block: u64,
) -> Result<Vec<Block>, LayoutError> {
    use LayoutError::{Incomplete, Overflow};

    if first >= end {
        return Ok(Vec::new());
    }
    let rl = geo.record;
    let end_byte = end.checked_mul(rl).ok_or(Overflow)?;
    if end_byte > mapped_bytes(segments) {
        return Err(Incomplete);
    }
    let unit = rl.max(geo.sector);
    let per_block = (max_block / unit).max(1) * unit / rl;

    let mut out = Vec::new();
    let mut r = first;
    while r < end {
        let n = per_block.min(end - r);
        // Cannot overflow: both are at most end_byte.
        let v0 = r * rl;
        let v1 = (r + n) * rl;
        let vstart = v0 - v0 % geo.sector;
        // At most the mapped size, which is whole clusters.
        let vend = v1.next_multiple_of(geo.sector);
        let pieces = pieces_of(segments, vstart, vend);
        if pieces.iter().map(|p| p.len).sum::<u64>() != vend - vstart {
            return Err(Incomplete);
        }
        out.push(Block {
            first_record: r,
            records: n,
            skip: v0 - vstart,
            pieces,
        });
        r += n;
    }
    Ok(out)
}

/// The volume reads that give `$MFT` bytes `vstart..vend`, in order.
fn pieces_of(segments: &[Segment], vstart: u64, vend: u64) -> Vec<Piece> {
    segments
        .iter()
        .filter_map(|s| {
            let lo = vstart.max(s.vbyte);
            let hi = vend.min(s.vbyte + s.len);
            (lo < hi).then(|| Piece {
                pbyte: s.pbyte + (lo - s.vbyte),
                len: hi - lo,
            })
        })
        .collect()
}
