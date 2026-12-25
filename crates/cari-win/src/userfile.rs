//! Files in folders the user can write, as a process that may be elevated
//! touches them, and what a volume's file system can keep.

use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::path::Path;

use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE, MAX_PATH};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_APPEND_DATA, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
    GetVolumeInformationW, GetVolumePathNameW, OPEN_ALWAYS, WriteFile,
};

/// `FILE_PERSISTENT_ACLS` (winnt.h): the file system keeps ACLs.
const FILE_PERSISTENT_ACLS: u32 = 0x0000_0008;

fn wide(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// Appends `line` and a line break to the file at `path`, created if
/// missing. The file may sit in a folder the user can write, so it is
/// opened without following a link, and refused when it is a reparse
/// point or has another name (a hard link the user made to a file only
/// an administrator could write).
pub fn append_line_no_follow(path: &Path, line: &str) -> io::Result<()> {
    let name = wide(path);
    // SAFETY: `name` is NUL-terminated; no security attributes or template.
    let raw = unsafe {
        CreateFileW(
            name.as_ptr(),
            FILE_APPEND_DATA | GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_ALWAYS,
            FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a handle just opened, owned from here on.
    let file = unsafe { OwnedHandle::from_raw_handle(raw as _) };
    let h = raw;
    // SAFETY: an all-zero BY_HANDLE_FILE_INFORMATION is valid.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `h` is open; `info` is writable.
    if unsafe { GetFileInformationByHandle(h, &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is a reparse point", path.display()),
        ));
    }
    if info.nNumberOfLinks != 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} has more than one name", path.display()),
        ));
    }
    let mut text = line.replace(['\r', '\n'], " ");
    text.push_str("\r\n");
    let mut written = 0;
    // SAFETY: `h` is open; the buffer holds `text.len()` bytes.
    let ok = unsafe {
        WriteFile(
            h,
            text.as_ptr(),
            text.len() as u32,
            &mut written,
            std::ptr::null_mut(),
        )
    };
    drop(file);
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Whether the file system of the volume holding `path` keeps access
/// control lists (NTFS, ReFS: yes; FAT and exFAT: no).
pub fn has_persistent_acls(path: &Path) -> io::Result<bool> {
    let name = wide(path);
    let mut root = [0u16; MAX_PATH as usize + 1];
    // SAFETY: `name` is NUL-terminated; `root` holds the length given.
    if unsafe { GetVolumePathNameW(name.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut flags = 0u32;
    // SAFETY: `root` is NUL-terminated; only the flags are asked for.
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut flags,
            std::ptr::null_mut(),
            0,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(flags & FILE_PERSISTENT_ACLS != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("cari-userfile-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn lines_are_appended() {
        let dir = temp("append");
        let f = dir.join("a.log");
        append_line_no_follow(&f, "one").unwrap();
        append_line_no_follow(&f, "two\nthree").unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "one\r\ntwo three\r\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hard_link_is_refused() {
        let dir = temp("hardlink");
        let target = dir.join("target.txt");
        std::fs::write(&target, b"keep").unwrap();
        let link = dir.join("a.log");
        std::fs::hard_link(&target, &link).unwrap();
        let e = append_line_no_follow(&link, "x").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_temp_folder_keeps_acls() {
        // The test machine's temp folder is on NTFS.
        assert!(has_persistent_acls(&std::env::temp_dir()).unwrap());
    }
}
