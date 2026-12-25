//! Fallback scanner: a parallel directory walk for volumes whose `$MFT`
//! cannot be read.
//!
//! Every unsafe call sits in a small safe function or method; the find handle
//! is closed by RAII.

#![cfg(windows)]

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::ptr::null;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use cari_core::model::RawEntry;
use rayon::Scope;
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, FILETIME, HANDLE, INVALID_HANDLE_VALUE,
};
pub mod watch;

use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FIND_FIRST_EX_LARGE_FETCH, FindClose,
    FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, GetLongPathNameW,
    WIN32_FIND_DATAW,
};

/// Frn of the root entry, which is also its own parent.
const ROOT_FRN: u64 = 1;
const SEP: u16 = b'\\' as u16;
/// Reparse tag bit of `IsReparseTagNameSurrogate`; set for junctions and
/// mount points (0xA0000003) and symlinks (0xA000000C).
const NAME_SURROGATE: u32 = 0x2000_0000;

/// Walk the tree under `root` and return one entry per file and directory.
///
/// The root itself is frn 1, parent 1, name `"."`; other frns start at 2 and
/// their order is unspecified. Junctions, mount points, symlinks (all name
/// surrogates) and directories that cannot be listed appear without
/// children; other reparse directories, such as cloud placeholders, are
/// walked. Paths in `excluded`, and everything under them, are left out
/// (whole components, ignoring case).
pub fn walk(root: &Path, excluded: &[PathBuf]) -> Vec<RawEntry> {
    walk_cancellable(root, excluded, &AtomicBool::new(false))
}

/// How often, in entries, a walk reports progress, and a listing under way
/// looks whether it was cancelled.
pub const WALK_CANCEL_EVERY: usize = 1024;

/// [`walk`], giving up early once `cancel` is set: no folder is listed
/// after that and a listing under way stops within [`WALK_CANCEL_EVERY`]
/// entries, so the result is then incomplete and must be thrown away.
pub fn walk_cancellable(root: &Path, excluded: &[PathBuf], cancel: &AtomicBool) -> Vec<RawEntry> {
    walk_with_progress(root, excluded, cancel, &|_| {})
}

/// [`walk_cancellable`], calling `progress` each time another
/// [`WALK_CANCEL_EVERY`] entries have been found, with the number found so
/// far in the whole walk (the root not counted). It is called from the
/// walking threads, so calls may overlap and arrive out of order.
pub fn walk_with_progress(
    root: &Path,
    excluded: &[PathBuf],
    cancel: &AtomicBool,
    progress: &(dyn Fn(usize) + Sync),
) -> Vec<RawEntry> {
    let mut root_entry = RawEntry {
        frn: ROOT_FRN,
        parent_frn: ROOT_FRN,
        name: ".".to_owned(),
        is_dir: true,
        size: 0,
        mtime: 0,
        ctime: 0,
        attrs: FILE_ATTRIBUTE_DIRECTORY,
    };
    let Ok(path) = verbatim(root) else {
        return vec![root_entry];
    };
    // The trailing backslash matters: `\\?\C:` is the volume, not its root.
    if let Ok(m) = std::fs::metadata(format!(r"{}\", String::from_utf16_lossy(&path))) {
        root_entry.mtime = m.last_write_time() as i64;
        root_entry.ctime = m.creation_time() as i64;
        root_entry.attrs = m.file_attributes();
    }

    let walker = Walker {
        excluded: excluded
            .iter()
            .filter_map(|p| verbatim(p).ok())
            .map(|p| fold(&p))
            .collect(),
        next_frn: AtomicU64::new(ROOT_FRN + 1),
        found: Mutex::new(vec![root_entry]),
        cancel,
        progress,
    };
    let key = fold(&path);
    let root_excluded = walker.excluded.iter().any(|e| {
        key.strip_prefix(e.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('\\'))
    });
    if !root_excluded {
        let dir = Dir {
            frn: ROOT_FRN,
            path,
            key,
        };
        rayon::scope(|s| walker.list(s, dir));
    }
    walker
        .found
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner)
}

/// The entries directly inside `dir`, not recursive: names, attributes,
/// sizes and times as [`walk`] gives them, with `frn` and `parent_frn` left
/// 0 for the caller to fill.
pub fn list_dir(dir: &Path) -> io::Result<Vec<RawEntry>> {
    let path = verbatim(dir)?;
    let (mut find, mut data) = match Find::first(&path) {
        Ok(found) => found,
        // An empty drive root has no `.` entries, so nothing matches.
        Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => {
            return Ok(Vec::new());
        }
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    loop {
        let wide = file_name(&data);
        if !is_dot(wide) {
            out.push(raw_entry(&data, String::from_utf16_lossy(wide), 0, 0));
        }
        match find.next(&mut data) {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) => return Ok(out),
            Err(e) => return Err(e),
        }
    }
}

/// `path` with every short (8.3) component expanded to its long name, as
/// `GetLongPathNameW` gives it; `None` when the path does not exist.
pub fn long_path(path: &Path) -> Option<PathBuf> {
    let wide = verbatim(path).ok()?;
    let mut input = wide.clone();
    input.push(0);
    let mut buf = vec![0u16; wide.len() + 64];
    loop {
        // SAFETY: `input` is NUL-terminated; `buf` is writable for its length.
        let n = unsafe { GetLongPathNameW(input.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) }
            as usize;
        if n == 0 {
            return None;
        }
        if n < buf.len() {
            buf.truncate(n);
            break;
        }
        buf.resize(n + 1, 0);
    }
    let long = String::from_utf16_lossy(&buf);
    let plain = match long.strip_prefix(r"\\?\UNC\") {
        Some(share) => format!(r"\\{share}"),
        None => long.strip_prefix(r"\\?\").unwrap_or(&long).to_string(),
    };
    Some(PathBuf::from(plain))
}

/// The name in `data`, without its terminating NUL.
fn file_name(data: &WIN32_FIND_DATAW) -> &[u16] {
    let len = data.cFileName.iter().position(|&c| c == 0);
    &data.cFileName[..len.unwrap_or(data.cFileName.len())]
}

/// `.` or `..`.
fn is_dot(wide: &[u16]) -> bool {
    const DOT: u16 = b'.' as u16;
    wide == [DOT] || wide == [DOT, DOT]
}

/// The entry `data` describes, named `name`.
fn raw_entry(data: &WIN32_FIND_DATAW, name: String, frn: u64, parent_frn: u64) -> RawEntry {
    let attrs = data.dwFileAttributes;
    let is_dir = attrs & FILE_ATTRIBUTE_DIRECTORY != 0;
    RawEntry {
        frn,
        parent_frn,
        name,
        is_dir,
        size: if is_dir {
            0
        } else {
            u64::from(data.nFileSizeHigh) << 32 | u64::from(data.nFileSizeLow)
        },
        mtime: ticks(data.ftLastWriteTime),
        ctime: ticks(data.ftCreationTime),
        attrs,
    }
}

/// A directory waiting to be listed.
struct Dir {
    frn: u64,
    /// Verbatim path without a trailing backslash. Kept as UTF-16 so names
    /// with unpaired surrogates can still be opened.
    path: Vec<u16>,
    /// `fold(path)`; left empty below the root when nothing is excluded.
    key: String,
}

struct Walker<'c> {
    cancel: &'c AtomicBool,
    progress: &'c (dyn Fn(usize) + Sync),
    excluded: HashSet<String>,
    next_frn: AtomicU64,
    found: Mutex<Vec<RawEntry>>,
}

impl Walker<'_> {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Record the children of `dir` and spawn a task for each subdirectory.
    fn list<'s>(&'s self, scope: &Scope<'s>, dir: Dir) {
        if self.cancelled() {
            return;
        }
        // An error (access denied, vanished, ...) leaves the directory listed
        // by its parent, with no children.
        let Ok((mut find, mut data)) = Find::first(&dir.path) else {
            return;
        };
        let mut batch = Vec::new();
        loop {
            self.visit(scope, &dir, &data, &mut batch);
            if batch.len().is_multiple_of(WALK_CANCEL_EVERY) && self.cancelled() {
                break;
            }
            // The end of the listing, or an error that cuts it short.
            if find.next(&mut data).is_err() {
                break;
            }
        }
        self.found
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .append(&mut batch);
    }

    fn visit<'s>(
        &'s self,
        scope: &Scope<'s>,
        dir: &Dir,
        data: &WIN32_FIND_DATAW,
        batch: &mut Vec<RawEntry>,
    ) {
        let wide = file_name(data);
        if is_dot(wide) {
            return;
        }
        let name = String::from_utf16_lossy(wide);
        let key = if self.excluded.is_empty() {
            String::new()
        } else {
            let key = format!(r"{}\{}", dir.key, name.to_lowercase());
            if self.excluded.contains(&key) {
                return;
            }
            key
        };

        let attrs = data.dwFileAttributes;
        let frn = self.next_frn.fetch_add(1, Ordering::Relaxed);
        batch.push(raw_entry(data, name, frn, dir.frn));
        let found = (frn - ROOT_FRN) as usize;
        if found.is_multiple_of(WALK_CANCEL_EVERY) {
            (self.progress)(found);
        }

        // For a reparse point, dwReserved0 is its tag.
        if should_descend(attrs, data.dwReserved0) && !self.cancelled() {
            let mut path = Vec::with_capacity(dir.path.len() + 1 + wide.len());
            path.extend_from_slice(&dir.path);
            path.push(SEP);
            path.extend_from_slice(wide);
            let sub = Dir { frn, path, key };
            scope.spawn(move |s| self.list(s, sub));
        }
    }
}

/// Whether to list the children of an entry. `tag` is its reparse tag, which
/// only means something when `attrs` has `FILE_ATTRIBUTE_REPARSE_POINT`.
///
/// Name surrogates (junctions, mount points, symlinks) stand for another
/// path, so following one could loop or leave the volume. Other reparse
/// directories, such as OneDrive cloud placeholders, hold their own children.
fn should_descend(attrs: u32, tag: u32) -> bool {
    attrs & FILE_ATTRIBUTE_DIRECTORY != 0
        && (attrs & FILE_ATTRIBUTE_REPARSE_POINT == 0 || tag & NAME_SURROGATE == 0)
}

fn ticks(t: FILETIME) -> i64 {
    (u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime)) as i64
}

/// Comparison form of a verbatim path.
fn fold(path: &[u16]) -> String {
    String::from_utf16_lossy(path).to_lowercase()
}

/// `path` made absolute, in `\\?\` form (no `MAX_PATH` limit), without a
/// trailing backslash.
fn verbatim(path: &Path) -> io::Result<Vec<u16>> {
    let absolute = std::path::absolute(path)?;
    let wide: Vec<u16> = absolute.as_os_str().encode_wide().collect();
    let utf16 = |s: &str| OsStr::new(s).encode_wide().collect::<Vec<u16>>();
    let mut out = if wide.starts_with(&utf16(r"\\?\")) {
        wide
    } else if let Some(share) = wide.strip_prefix(utf16(r"\\").as_slice()) {
        [utf16(r"\\?\UNC\").as_slice(), share].concat()
    } else {
        [utf16(r"\\?\").as_slice(), &wide].concat()
    };
    while out.last() == Some(&SEP) {
        out.pop();
    }
    Ok(out)
}

/// A `FindFirstFileExW` search, closed on drop.
struct Find(HANDLE);

impl Find {
    /// Start listing `dir` (verbatim, no trailing backslash).
    fn first(dir: &[u16]) -> io::Result<(Find, WIN32_FIND_DATAW)> {
        let pattern = [dir, &[SEP, u16::from(b'*'), 0]].concat();
        // SAFETY: WIN32_FIND_DATAW is plain data, valid when zeroed.
        let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
        // SAFETY: `pattern` is NUL-terminated, `data` is the structure that
        // FindExInfoBasic fills, and the search filter must be null.
        let h = unsafe {
            FindFirstFileExW(
                pattern.as_ptr(),
                FindExInfoBasic,
                (&raw mut data).cast(),
                FindExSearchNameMatch,
                null(),
                FIND_FIRST_EX_LARGE_FETCH,
            )
        };
        if h == INVALID_HANDLE_VALUE {
            Err(io::Error::last_os_error())
        } else {
            Ok((Find(h), data))
        }
    }

    /// Fetch the next entry into `data`; an error also marks the end.
    fn next(&mut self, data: &mut WIN32_FIND_DATAW) -> io::Result<()> {
        // SAFETY: the handle is open and `data` is writable.
        if unsafe { FindNextFileW(self.0, data) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

impl Drop for Find {
    fn drop(&mut self) {
        // SAFETY: the handle came from a successful FindFirstFileExW.
        unsafe { FindClose(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(p: &str) -> String {
        String::from_utf16_lossy(&verbatim(Path::new(p)).expect("absolute"))
    }

    #[test]
    fn verbatim_forms() {
        // With the `\*` pattern suffix a drive root becomes `\\?\C:\*`.
        assert_eq!(v(r"C:\"), r"\\?\C:");
        assert_eq!(v(r"\\?\C:\"), r"\\?\C:");
        assert_eq!(v("C:/Users/x/"), r"\\?\C:\Users\x");
        assert_eq!(v(r"\\server\share\d"), r"\\?\UNC\server\share\d");
    }

    #[test]
    fn only_name_surrogates_are_not_descended() {
        const DIR: u32 = FILE_ATTRIBUTE_DIRECTORY;
        const LINK: u32 = DIR | FILE_ATTRIBUTE_REPARSE_POINT;
        assert!(!should_descend(LINK, 0xA000_0003)); // junction / mount point
        assert!(!should_descend(LINK, 0xA000_000C)); // symlink
        assert!(!should_descend(LINK, 0x2000_0042)); // any other name surrogate
        assert!(should_descend(LINK, 0x9000_001A)); // cloud placeholder
        assert!(should_descend(LINK, 0x9000_601A)); // cloud, provider variant
        assert!(should_descend(DIR, 0)); // no reparse point
        // Without the attribute, dwReserved0 means nothing.
        assert!(should_descend(DIR, 0xA000_0003));
        assert!(!should_descend(0, 0)); // a file
    }

    #[test]
    fn drive_root_can_be_listed() {
        let drive = std::env::var("SystemDrive").expect("SystemDrive");
        let path = verbatim(Path::new(&format!(r"{drive}\"))).expect("absolute");
        assert!(Find::first(&path).is_ok());
    }
}
