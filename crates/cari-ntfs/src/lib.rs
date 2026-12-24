//! Parsing of NTFS on-disk structures (pure; input is untrusted, nothing
//! panics) and, on Windows, access to live volumes.

pub mod assemble;
#[cfg(windows)]
pub mod journal;
pub mod mft_map;
pub mod record;
pub mod runlist;
pub mod scan;
pub mod usn;
#[cfg(windows)]
pub mod volume;

pub use assemble::assemble;
pub use record::{FileName, MftRecord, RecordError, StdInfo, apply_fixup, parse_record};
pub use runlist::{Run, decode_runlist};
pub use usn::{
    PendingRenames, UsnEnumError, UsnEnumeration, UsnParseError, UsnRecord, apply_usn,
    parse_usn_buffer, usn_entries,
};
