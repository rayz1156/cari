//! The USN change journal of an NTFS volume: where it stands, and the
//! records written since a saved position.
//!
//! Every control code goes through the safe wrappers in `volume`; the only
//! `unsafe` here zero-initialises plain windows-sys structs.

use std::io;

use cari_core::model::UsnState;
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_JOURNAL_DELETE_IN_PROGRESS, ERROR_JOURNAL_ENTRY_DELETED,
    ERROR_JOURNAL_NOT_ACTIVE, GENERIC_READ, GENERIC_WRITE,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
use windows_sys::Win32::System::Ioctl::{
    CREATE_USN_JOURNAL_DATA, FSCTL_CREATE_USN_JOURNAL, FSCTL_QUERY_USN_JOURNAL,
    FSCTL_READ_USN_JOURNAL, READ_USN_JOURNAL_DATA_V1, USN_JOURNAL_DATA_V0,
};

use crate::usn::{UsnParseError, UsnRecord, parse_usn_buffer};
use crate::volume::{AlignedBuf, NtfsVolume, ioctl_in_buf, ioctl_out, open_path};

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

/// Where the journal stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JournalState {
    pub journal_id: u64,
    /// Oldest USN still held. A saved position below it has lost records.
    pub first_usn: i64,
    pub next_usn: i64,
    /// `MaximumSize` in bytes, when the volume reports one.
    pub max_size: Option<u64>,
}

impl JournalState {
    /// The current end, as a position to save with an index.
    pub fn position(&self) -> UsnState {
        UsnState {
            journal_id: self.journal_id,
            next_usn: self.next_usn,
        }
    }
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

/// Where the journal stands. A volume without a journal gets one (32 MiB,
/// growing by 8 MiB), which needs an elevated process; the query is then
/// repeated, and `NotActive` means creating it did not help.
pub fn query(vol: &NtfsVolume) -> Result<UsnState, UsnError> {
    query_state(vol).map(|s| s.position())
}

/// [`query`] with the journal's oldest USN and size as well.
pub fn query_state(vol: &NtfsVolume) -> Result<JournalState, UsnError> {
    let data = match query_data(vol) {
        Err(UsnError::NotActive) => {
            create(vol)?;
            query_data(vol)?
        }
        other => other?,
    };
    Ok(JournalState {
        journal_id: data.UsnJournalID,
        first_usn: data.FirstUsn,
        next_usn: data.NextUsn,
        max_size: (data.MaximumSize > 0).then_some(data.MaximumSize),
    })
}

/// `FSCTL_CREATE_USN_JOURNAL`. If the read-only volume handle is refused,
/// the volume is opened once more with write access just for this call.
fn create(vol: &NtfsVolume) -> Result<(), UsnError> {
    let data = CREATE_USN_JOURNAL_DATA {
        MaximumSize: CREATE_MAX_SIZE,
        AllocationDelta: CREATE_ALLOCATION_DELTA,
    };
    match ioctl_in_buf(vol.handle(), FSCTL_CREATE_USN_JOURNAL, &data, &mut []) {
        Ok(_) => Ok(()),
        Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
            let writable = open_path(
                vol.device(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                0,
            )?;
            ioctl_in_buf(&writable, FSCTL_CREATE_USN_JOURNAL, &data, &mut [])
                .map(|_| ())
                .map_err(journal_error)
        }
        Err(e) => Err(journal_error(e)),
    }
}

/// Records written since `from`, and the position to read from next.
///
/// Without `wait`, reads until the journal has nothing more (or about
/// 64 MiB of records are collected; read again from the returned state).
/// With `wait`, blocks until at least one record exists and returns the
/// first batch.
///
/// `Reset` when the journal's id is no longer `from.journal_id` (or it is
/// being deleted), `Truncated` when `from` is below the journal's oldest
/// record (reading would silently skip the lost ones), `NotActive` when there
/// is no journal. None of these creates a journal.
pub fn read(
    vol: &NtfsVolume,
    from: UsnState,
    wait: bool,
) -> Result<(UsnState, Vec<UsnRecord>), UsnError> {
    let data = query_data(vol)?;
    if data.UsnJournalID != from.journal_id {
        return Err(UsnError::Reset);
    }
    if from.next_usn < data.FirstUsn {
        return Err(UsnError::Truncated);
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
