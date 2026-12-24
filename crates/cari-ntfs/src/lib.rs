//! Pure parsing of NTFS on-disk structures. Input is untrusted: nothing here panics.

pub mod assemble;
pub mod record;
pub mod runlist;

pub use assemble::assemble;
pub use record::{FileName, MftRecord, RecordError, StdInfo, apply_fixup, parse_record};
pub use runlist::{Run, decode_runlist};
