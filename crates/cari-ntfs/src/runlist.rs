use crate::record::RecordError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    /// Start cluster; `None` for a sparse run.
    pub lcn: Option<i64>,
    /// Length in clusters.
    pub len: u64,
}

/// Decodes a mapping-pairs array. It must end with a zero byte.
///
/// `BadAttribute::offset` is the position of the bad run within `data`.
pub fn decode_runlist(data: &[u8]) -> Result<Vec<Run>, RecordError> {
    let mut runs = Vec::new();
    let mut pos = 0;
    let mut lcn = 0i64;
    loop {
        let header = *data.get(pos).ok_or(RecordError::Truncated)?;
        if header == 0 {
            return Ok(runs);
        }
        let bad = RecordError::BadAttribute { offset: pos };
        let len_size = usize::from(header & 0x0F);
        let off_size = usize::from(header >> 4);
        if len_size == 0 || len_size > 8 || off_size > 8 {
            return Err(bad);
        }
        let len_end = pos + 1 + len_size;
        let end = len_end + off_size;
        let len_bytes = data.get(pos + 1..len_end).ok_or(RecordError::Truncated)?;
        let off_bytes = data.get(len_end..end).ok_or(RecordError::Truncated)?;

        let mut buf = [0u8; 8];
        buf[..len_size].copy_from_slice(len_bytes);
        let len = u64::from_le_bytes(buf);
        if len == 0 {
            return Err(bad);
        }

        let run_lcn = if off_size == 0 {
            None
        } else {
            // The offset is signed and relative to the previous non-sparse run.
            let negative = off_bytes.last().is_some_and(|b| b & 0x80 != 0);
            let mut buf = if negative { [0xFF; 8] } else { [0; 8] };
            buf[..off_size].copy_from_slice(off_bytes);
            lcn = match lcn.checked_add(i64::from_le_bytes(buf)) {
                Some(next) if next >= 0 => next,
                _ => return Err(bad),
            };
            Some(lcn)
        };
        runs.push(Run { lcn: run_lcn, len });
        pos = end;
    }
}
