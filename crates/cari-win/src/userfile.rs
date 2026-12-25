//! Files in folders the user can write, as a process that may be elevated
//! touches them, and what a volume's file system can keep.

use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::path::Path;

use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE, MAX_PATH};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_APPEND_DATA, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_DISK, FileAttributeTagInfo,
    GetFileInformationByHandle, GetFileInformationByHandleEx, GetFileType, GetVolumeInformationW,
    GetVolumePathNameW, OPEN_ALWAYS, OPEN_EXISTING, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
    WriteFile,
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

/// The bytes of the file at `path`, in a folder the user can write, read
/// by a process that may be elevated; more than `max` bytes is an error.
///
/// The file is opened without following a final link
/// (`FILE_FLAG_OPEN_REPARSE_POINT`) and with
/// `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION`, so a named pipe
/// reached through an object-manager link cannot impersonate the caller.
/// Then it must be an ordinary disk file: `GetFileType` is
/// `FILE_TYPE_DISK`, and its attributes
/// (`GetFileInformationByHandleEx(FileAttributeTagInfo)`) are neither a
/// reparse point nor a directory. Anything else is refused with
/// [`io::ErrorKind::PermissionDenied`].
pub fn read_user_file_safely(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let name = wide(path);
    // SAFETY: `name` is NUL-terminated; no security attributes or template.
    let raw = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            std::ptr::null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a handle just opened, owned from here on.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw as _) };
    let refuse = |why: &str| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} {why}", path.display()),
        )
    };
    // SAFETY: `raw` is open while `handle` lives.
    if unsafe { GetFileType(raw) } != FILE_TYPE_DISK {
        return Err(refuse("is not a disk file"));
    }
    // SAFETY: an all-zero FILE_ATTRIBUTE_TAG_INFO is valid.
    let mut tag: FILE_ATTRIBUTE_TAG_INFO = unsafe { std::mem::zeroed() };
    // SAFETY: `raw` is open; `tag` is writable and of the size given.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            raw,
            FileAttributeTagInfo,
            (&raw mut tag).cast(),
            std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(refuse("is a reparse point"));
    }
    if tag.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        return Err(refuse("is a folder"));
    }
    let mut bytes = Vec::new();
    std::fs::File::from(handle)
        .take(max.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(io::Error::other(format!("too large (over {max} bytes)")));
    }
    Ok(bytes)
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
    fn a_plain_file_is_read_safely_up_to_the_cap() {
        let dir = temp("safe-read");
        let f = dir.join("settings.toml");
        std::fs::write(&f, b"auto_update = false\n").unwrap();
        assert_eq!(
            read_user_file_safely(&f, 1 << 20).unwrap(),
            b"auto_update = false\n"
        );
        assert_eq!(read_user_file_safely(&f, 20).unwrap().len(), 20);
        assert!(read_user_file_safely(&f, 19).is_err(), "over the cap");
        let missing = read_user_file_safely(&dir.join("none"), 10).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_named_pipe_is_refused() {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
        use windows_sys::Win32::System::Pipes::{CreateNamedPipeW, PIPE_TYPE_BYTE, PIPE_WAIT};
        let name = format!(r"\\.\pipe\cari-userfile-test-{}", std::process::id());
        let w = wide(Path::new(&name));
        // SAFETY: `w` is NUL-terminated; default security.
        let server = unsafe {
            CreateNamedPipeW(
                w.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_WAIT,
                1,
                512,
                512,
                0,
                std::ptr::null(),
            )
        };
        assert_ne!(server, INVALID_HANDLE_VALUE);
        let e = read_user_file_safely(Path::new(&name), 1 << 20).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
        // SAFETY: the server handle opened above.
        unsafe { CloseHandle(server) };
    }

    #[test]
    fn a_folder_is_refused() {
        let dir = temp("safe-folder");
        let sub = dir.join("settings.toml");
        std::fs::create_dir(&sub).unwrap();
        assert!(read_user_file_safely(&sub, 1 << 20).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A directory junction (no privilege needed to make one) at the file's
    /// name is not followed.
    #[test]
    fn a_junction_is_refused() {
        let dir = temp("safe-junction");
        let target = dir.join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("x"), b"x").unwrap();
        let link = dir.join("settings.toml");
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        assert!(read_user_file_safely(&link, 1 << 20).is_err());
        let _ = std::fs::remove_dir(&link);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file symbolic link is not followed: refused as a reparse point.
    #[test]
    #[ignore = "needs an elevated terminal (or Developer Mode) to make a symbolic link"]
    fn a_file_symlink_is_refused() {
        let dir = temp("safe-symlink");
        let target = dir.join("target.toml");
        std::fs::write(&target, b"auto_update = false").unwrap();
        let link = dir.join("settings.toml");
        std::os::windows::fs::symlink_file(&target, &link).unwrap();
        let e = read_user_file_safely(&link, 1 << 20).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_temp_folder_keeps_acls() {
        // The test machine's temp folder is on NTFS.
        assert!(has_persistent_acls(&std::env::temp_dir()).unwrap());
    }
}
