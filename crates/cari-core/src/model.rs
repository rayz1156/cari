//! Core data model shared by every Cari crate.

use serde::{Deserialize, Serialize};

/// Parent value for the volume root (no parent).
pub const NO_PARENT: u32 = u32::MAX;

pub mod flags {
    pub const DIR: u16 = 1;
    pub const HIDDEN: u16 = 2;
    pub const SYSTEM: u16 = 4;
    pub const DELETED: u16 = 8;
    pub const ORPHAN: u16 = 16;
}

/// One directory entry as reported by a scanner. Times are FILETIME
/// (100 ns since 1601 UTC); `attrs` are Win32 `FILE_ATTRIBUTE_*`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RawEntry {
    pub frn: u64,
    pub parent_frn: u64,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
    pub ctime: i64,
    pub attrs: u32,
}

/// Compact index entry. Names live in the index's string arenas.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Entry {
    pub frn: u64,
    pub parent: u32,
    pub name_off: u32,
    pub name_len: u32,
    pub lower_off: u32,
    pub lower_len: u32,
    pub size: u64,
    pub mtime: i64,
    pub ctime: i64,
    pub flags: u16,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum FsKind {
    Ntfs,
    Other(String),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VolumeInfo {
    pub serial: u32,
    /// Looks like `"C:\\"`.
    pub root: String,
    pub fs: FsKind,
    pub root_frn: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsnState {
    pub journal_id: u64,
    pub next_usn: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Meta {
    pub size: u64,
    pub mtime: i64,
    pub ctime: i64,
    pub attrs: u32,
    pub is_dir: bool,
}
