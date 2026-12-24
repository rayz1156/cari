//! The USN change journal of an NTFS volume: where it stands, and the
//! records written since a saved position.
//!
//! Every control code goes through the safe wrappers in `volume`; nothing
//! here is `unsafe`.

use std::io;

use cari_core::model::UsnState;
use windows_sys::Win32::Foundation::{
    ERROR_JOURNAL_DELETE_IN_PROGRESS, ERROR_JOURNAL_ENTRY_DELETED, ERROR_JOURNAL_NOT_ACTIVE,
};
use windows_sys::Win32::System::Ioctl::{
    CREATE_USN_JOURNAL_DATA, FSCTL_CREATE_USN_JOURNAL, FSCTL_QUERY_USN_JOURNAL,
    FSCTL_READ_USN_JOURNAL, READ_USN_JOURNAL_DATA_V1, USN_JOURNAL_DATA_V0,
};

use crate::usn::{UsnParseError, UsnRecord, parse_usn_buffer};
use crate::volume::{AlignedBuf, NtfsVolume, ioctl_in_buf, ioctl_out};

/// Size of a journal created by [`query`] when the volume has none.
const CREATE_MAX_SIZE: u64 = 32 << 20;
const CREATE_ALLOCATION_DELTA: u64 = 8 << 20;
/// Output buffer of one `FSCTL_READ_USN_JOURNAL` call.
const READ_BUF_LEN: usize = 1 << 20;
/// Bytes of records one [`read`] collects before returning, so a volume that
/// changes faster than it is read cannot grow the result without bound. The
/// caller reads again from the returned position.
const READ_LIMIT: usize = 64 << 20;
/// Every reason bit.
const ALL_REASONS: u32 = 0xFFFF_FFFF;
/// The output starts with the next USN; only bytes after it are records.
const NEXT_USN_LEN: usize = 8;

#[derive(thiserror::Error, Debug)]
pub enum UsnError {
    #[error("the volume has no active USN journal")]
    NotActive,
    #[error("the USN journal was deleted or replaced")]
    Reset,
    #[error("the USN journal no longer holds the saved position")]
    Truncated,
    #[error("reading the USN journal failed: {0}")]
    Io(#[from] io::Error),
    #[error(transparent)]
    Parse(#[from] UsnParseError),
}

/// Maps the journal-specific Win32 errors; any other is `Io`.
fn journal_error(e: io::Error) -> UsnError {
    match e.raw_os_error().map(|c| c as u32) {
        Some(ERROR_JOURNAL_NOT_ACTIVE) => UsnError::NotActive,
        Some(ERROR_JOURNAL_DELETE_IN_PROGRESS) => UsnError::Reset,
        Some(ERROR_JOURNAL_ENTRY_DELETED) => UsnError::Truncated,
        _ => UsnError::Io(e),
    }
}

fn query_data(vol: &NtfsVolume) -> Result<USN_JOURNAL_DATA_V0, UsnError> {
    // SAFETY: plain data; all zero is valid.
    let mut data: USN_JOURNAL_DATA_V0 = unsafe { std::mem::zeroed() };
    ioctl_out(vol.handle(), FSCTL_QUERY_USN_JOURNAL, &mut data).map_err(journal_error)?;
    Ok(data)
}

/// The journal's id and next USN. A volume without a journal gets one
/// (32 MiB, growing by 8 MiB), which needs an elevated process; the query is
/// then repeated, and `NotActive` means creating it did not help.
pub fn query(vol: &NtfsVolume) -> Result<UsnState, UsnError> {
    let data = match query_data(vol) {
        Err(UsnError::NotActive) => {
            let create = CREATE_USN_JOURNAL_DATA {
                MaximumSize: CREATE_MAX_SIZE,
                AllocationDelta: CREATE_ALLOCATION_DELTA,
            };
            ioctl_in_buf(vol.handle(), FSCTL_CREATE_USN_JOURNAL, &create, &mut [])
                .map_err(journal_error)?;
            query_data(vol)?
        }
        other => other?,
    };
    Ok(UsnState {
        journal_id: data.UsnJournalID,
        next_usn: data.NextUsn,
    })
}

/// Records written since `from`, and the position to read from next.
///
/// Without `wait`, reads until the journal has nothing more (or about
/// 64 MiB of records are collected; read again from the returned state).
/// With `wait`, blocks until at least one record exists and returns the
/// first batch.
///
/// `Reset` when the journal's id is no longer `from.journal_id` (or it is
/// being deleted), `Truncated` when the records after `from` were already
/// discarded, `NotActive` when there is no journal. None of these creates a
/// journal.
pub fn read(
    vol: &NtfsVolume,
    from: UsnState,
    wait: bool,
) -> Result<(UsnState, Vec<UsnRecord>), UsnError> {
    if query_data(vol)?.UsnJournalID != from.journal_id {
        return Err(UsnError::Reset);
    }
    // 8-byte aligned (page aligned in fact), as USN records expect.
    let mut buf = AlignedBuf::new(READ_BUF_LEN)?;
    let mut next = from.next_usn;
    let mut records = Vec::new();
    let mut collected = 0;
    loop {
        let input = READ_USN_JOURNAL_DATA_V1 {
            StartUsn: next,
            ReasonMask: ALL_REASONS,
            ReturnOnlyOnClose: 0,
            Timeout: 0,
            BytesToWaitFor: u64::from(wait),
            UsnJournalID: from.journal_id,
            MinMajorVersion: 2,
            MaxMajorVersion: 3,
        };
        let out = buf.as_mut_slice();
        let n = ioctl_in_buf(vol.handle(), FSCTL_READ_USN_JOURNAL, &input, out)
            .map_err(journal_error)?;
        let batch = out.get(..n).ok_or(UsnParseError::Corrupt)?;
        let (batch_next, mut batch_records) = parse_usn_buffer(batch)?;
        let advanced = batch_next > next;
        next = batch_next;
        records.append(&mut batch_records);
        collected += n.saturating_sub(NEXT_USN_LEN);
        // A position that does not move would repeat the same batch forever.
        if wait || n <= NEXT_USN_LEN || !advanced || collected >= READ_LIMIT {
            break;
        }
    }
    Ok((
        UsnState {
            journal_id: from.journal_id,
            next_usn: next,
        },
        records,
    ))
}
