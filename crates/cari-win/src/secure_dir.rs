//! A folder only SYSTEM and Administrators can change, for the files the
//! elevated indexer writes (index files, its log, temporary files).
//!
//! The data folder belongs to the user, so an elevated process writing
//! there by path could be steered by a junction, a symbolic link or a hard
//! link the user planted. The indexer instead keeps its files in
//! `<data folder>\indexer`, created with the descriptor of
//! [`protected_dir_sddl`]: full control for SYSTEM and Administrators, read
//! and execute for the user, no inheritance from the parent.
//!
//! [`open_protected_dir`] refuses a reparse point, checks the path the
//! handle really reaches, checks owner and DACL, and holds the handle for
//! as long as the [`ProtectedDir`] lives, without `FILE_SHARE_DELETE`:
//! nobody can rename or delete the folder meanwhile, and Windows does not
//! rename a parent folder while a handle inside it is open, so plain paths
//! inside the folder keep naming the same files.

use std::io;
use std::path::{Path, PathBuf};

/// `CreateFileW` flag that opens a reparse point itself, not its target.
pub const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
/// Read and execute: `FILE_GENERIC_READ | FILE_GENERIC_EXECUTE`.
pub const USER_READ_MASK: u32 = 0x0012_00a9;

/// Owner Administrators; protected DACL with full control for SYSTEM and
/// Administrators and read and execute for `user_sid`, inherited by files
/// and folders inside.
pub fn protected_dir_sddl(user_sid: &str) -> String {
    format!("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;{user_sid})")
}

/// Whether `sddl` (the owner and DACL of a folder, as Windows writes them)
/// is owned by Administrators or SYSTEM, is protected from inheritance,
/// and grants only SYSTEM and Administrators more than read and execute.
/// `user_sid` may read; any other trustee makes it false.
pub fn sddl_is_protected(sddl: &str, user_sid: &str) -> bool {
    let Some(rest) = sddl.strip_prefix("O:") else {
        return false;
    };
    let Some((owner, dacl)) = rest.split_once("D:") else {
        return false;
    };
    if !is_admin_or_system(owner) {
        return false;
    }
    let (flags, mut aces) = dacl.split_at(dacl.find('(').unwrap_or(dacl.len()));
    if !flags.contains('P') {
        return false;
    }
    while !aces.is_empty() {
        let Some(body) = aces.strip_prefix('(') else {
            return false; // another section (SACL, ...) or garbage
        };
        let Some(end) = body.find(')') else {
            return false;
        };
        if !ace_is_allowed(&body[..end], user_sid) {
            return false;
        }
        aces = &body[end + 1..];
    }
    true
}

fn is_admin_or_system(sid: &str) -> bool {
    ["BA", "SY", "S-1-5-32-544", "S-1-5-18"]
        .iter()
        .any(|s| s.eq_ignore_ascii_case(sid))
}

/// One ACE body, `type;flags;rights;object;inherit object;sid`.
fn ace_is_allowed(ace: &str, user_sid: &str) -> bool {
    let fields: Vec<&str> = ace.split(';').collect();
    let [kind, _flags, rights, _, _, sid, ..] = fields[..] else {
        return false;
    };
    match kind {
        "D" => true, // a deny entry takes rights away
        "A" if is_admin_or_system(sid) => true,
        "A" if sid.eq_ignore_ascii_case(user_sid) => {
            rights_mask(rights).is_some_and(|m| m & !USER_READ_MASK == 0)
        }
        _ => false,
    }
}

/// The access mask of an SDDL rights field: a hex number or a run of the
/// read and execute aliases. Anything else is `None`.
fn rights_mask(rights: &str) -> Option<u32> {
    if let Some(hex) = rights
        .strip_prefix("0x")
        .or_else(|| rights.strip_prefix("0X"))
    {
        return u32::from_str_radix(hex, 16).ok();
    }
    if rights.is_empty() || !rights.len().is_multiple_of(2) {
        return None;
    }
    let mut mask = 0;
    for pair in rights.as_bytes().chunks(2) {
        mask |= match pair {
            b"FR" | b"GR" => 0x0012_0089,
            b"FX" | b"GX" => 0x0012_00a0,
            b"RC" => 0x0002_0000,
            _ => return None,
        };
    }
    Some(mask)
}

/// Whether `final_path` (from `GetFinalPathNameByHandleW`) names `intended`.
/// The `\\?\` and `\\?\UNC\` prefixes, a trailing separator and case are
/// ignored.
pub fn same_final_path(final_path: &str, intended: &str) -> bool {
    fn plain(p: &str) -> String {
        let p = if let Some(unc) = p.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{unc}")
        } else {
            p.strip_prefix(r"\\?\").unwrap_or(p).to_string()
        };
        p.trim_end_matches('\\').to_lowercase()
    }
    plain(final_path) == plain(intended)
}

/// Identity of an open file: which volume, which file, how many names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileIdentity {
    pub volume: u32,
    pub index: u64,
    pub links: u32,
}

/// The protected folder, held open.
#[cfg(windows)]
pub struct ProtectedDir {
    path: PathBuf,
    _parent: std::os::windows::io::OwnedHandle,
    _handle: std::os::windows::io::OwnedHandle,
}

#[cfg(windows)]
impl ProtectedDir {
    /// The folder's path, as checked.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Deletes the folder and everything in it. What is inside goes by path
    /// while the folder is held, so the paths keep naming its own files;
    /// links and junctions are removed themselves, never followed. The
    /// folder then goes through a handle of its own, opened with `DELETE`
    /// on the folder itself (not a reparse point) and checked again, marked
    /// with `FileDispositionInfoEx` (POSIX semantics: the name goes at
    /// once). The parent stays held throughout.
    pub fn remove_all(self) -> io::Result<()> {
        let ProtectedDir {
            path,
            _parent: parent,
            _handle: handle,
        } = self;
        clear(&path)?;
        // Opening it with DELETE needs the hold let go: it does not share
        // DELETE.
        drop(handle);
        let doomed = checked(&path, sys::open_for_delete(&path)?)?;
        sys::delete_now(&doomed)?;
        drop(doomed);
        drop(parent);
        Ok(())
    }
}

/// Creates (if needed) and opens the protected folder at `path` for the
/// user `user_sid`.
///
/// A reparse point at `path`, or a handle that reaches another path, is an
/// error. A folder with another owner or DACL is emptied, deleted and made
/// again; if that fails too, it is an error. Needs an elevated token: only
/// then may the owner be Administrators.
#[cfg(windows)]
pub fn open_protected_dir(path: &Path, user_sid: &str) -> io::Result<ProtectedDir> {
    let path = std::path::absolute(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other(format!("{} has no parent", path.display())))?;
    // Held while the folder is made: it cannot be swapped for a junction.
    let parent_handle = hold_creating(parent)?;
    match sys::create_dir(&path, &protected_dir_sddl(user_sid)) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let handle = open_checked(&path)?;
    if sddl_is_protected(&sys::owner_and_dacl(&handle)?, user_sid) {
        return Ok(ProtectedDir {
            path,
            _parent: parent_handle,
            _handle: handle,
        });
    }
    // Made by someone else. Emptied while held, then deleted through a
    // handle of its own (checked again), which needs the hold let go.
    clear(&path)?;
    drop(handle);
    let doomed = checked(&path, sys::open_for_delete(&path)?)?;
    sys::delete_on_close(&doomed)?;
    drop(doomed);
    // An entry that appears in between makes this fail: no retry.
    sys::create_dir(&path, &protected_dir_sddl(user_sid))?;
    let handle = open_checked(&path)?;
    if !sddl_is_protected(&sys::owner_and_dacl(&handle)?, user_sid) {
        return Err(io::Error::other(format!(
            "{} does not have the expected owner and permissions",
            path.display()
        )));
    }
    Ok(ProtectedDir {
        path,
        _parent: parent_handle,
        _handle: handle,
    })
}

/// Holds the folder `dir`, making the missing part of its path first.
/// The nearest folder that exists must be no reparse point and reach its
/// own path; each missing folder is then made inside a held, checked
/// parent and checked in turn, so no folder is ever made through a
/// junction or link.
#[cfg(windows)]
fn hold_creating(dir: &Path) -> io::Result<std::os::windows::io::OwnedHandle> {
    let mut missing = Vec::new();
    let mut base = dir.to_path_buf();
    loop {
        match std::fs::symlink_metadata(&base) {
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let name = base
                    .file_name()
                    .ok_or_else(|| io::Error::other(format!("{}: no folder", dir.display())))?
                    .to_os_string();
                missing.push(name);
                if !base.pop() {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        }
    }
    let mut held = open_checked(&base)?;
    for name in missing.into_iter().rev() {
        base.push(name);
        match std::fs::create_dir(&base) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        // The parent is let go only once the child is held.
        held = open_checked(&base)?;
    }
    Ok(held)
}

/// Opens `path` without following a reparse point and checks it is a
/// plain folder at that very path.
#[cfg(windows)]
fn open_checked(path: &Path) -> io::Result<std::os::windows::io::OwnedHandle> {
    checked(path, sys::open_dir(path)?)
}

/// Checks that `handle`, opened on `path` without following a reparse
/// point, is a plain folder at that very path.
#[cfg(windows)]
fn checked(
    path: &Path,
    handle: std::os::windows::io::OwnedHandle,
) -> io::Result<std::os::windows::io::OwnedHandle> {
    let attrs = sys::attributes(&handle)?;
    if attrs & sys::FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other(format!(
            "{} is a reparse point (junction or link); refusing it",
            path.display()
        )));
    }
    if attrs & sys::FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Err(io::Error::other(format!(
            "{} is not a folder",
            path.display()
        )));
    }
    let intended = crate::sys::long_path(&path.to_string_lossy())
        .unwrap_or_else(|| path.to_string_lossy().into_owned());
    let reached = sys::final_path(&handle)?;
    if !same_final_path(&reached, &intended) {
        return Err(io::Error::other(format!(
            "{} leads to {reached}; refusing it",
            path.display()
        )));
    }
    Ok(handle)
}

/// The owner and DACL (SDDL) of the folder `path`, which must be a plain
/// folder (no reparse point) that reaches its own path.
#[cfg(windows)]
pub(crate) fn checked_owner_and_dacl(path: &Path) -> io::Result<String> {
    sys::owner_and_dacl(&open_checked(path)?)
}

/// Removes everything inside `dir`. Links and junctions are removed
/// themselves, never followed.
#[cfg(windows)]
fn clear(dir: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            std::fs::remove_dir(&p).or_else(|_| std::fs::remove_file(&p))?;
        } else if kind.is_dir() {
            std::fs::remove_dir_all(&p)?;
        } else {
            std::fs::remove_file(&p)?;
        }
    }
    Ok(())
}

/// Volume, file index and link count of an open file.
#[cfg(windows)]
pub fn file_identity(file: &std::fs::File) -> io::Result<FileIdentity> {
    use std::os::windows::io::AsHandle;
    sys::identity(file.as_handle())
}

/// Like [`file_identity`], for the entry at `path` itself (a link is not
/// followed).
#[cfg(windows)]
pub fn path_identity(path: &Path) -> io::Result<FileIdentity> {
    use std::os::windows::io::AsHandle;
    let handle = sys::open_for_identity(path)?;
    sys::identity(handle.as_handle())
}

/// The console events [`on_console_event`] passes on.
pub const CTRL_C: u32 = 0;
pub const CTRL_BREAK: u32 = 1;
pub const CTRL_CLOSE: u32 = 2;
pub const CTRL_LOGOFF: u32 = 5;
pub const CTRL_SHUTDOWN: u32 = 6;

/// Calls `handler` (on a system thread) for Ctrl+C, Ctrl+Break, console
/// close, logoff and shutdown. Windows ends the process once the handler
/// returns from the last three, so the handler should finish its work
/// first. Only the first handler set is used.
#[cfg(windows)]
pub fn on_console_event(handler: fn(u32)) -> io::Result<()> {
    sys::set_ctrl_handler(handler)
}

#[cfg(windows)]
mod sys {
    use std::io;
    use std::os::windows::io::{AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
    use std::path::Path;
    use std::sync::OnceLock;

    use windows_sys::Win32::Foundation::{BOOL, HANDLE, INVALID_HANDLE_VALUE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW,
        ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
        SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        SECURITY_ATTRIBUTES,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, CreateFileW, DELETE,
        FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO,
        FILE_DISPOSITION_INFO_EX, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FileDispositionInfo, FileDispositionInfoEx, GetFileInformationByHandle,
        GetFinalPathNameByHandleW, OPEN_EXISTING, READ_CONTROL, SYNCHRONIZE,
        SetFileInformationByHandle,
    };
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

    use super::FileIdentity;

    pub(super) const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    pub(super) const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;

    fn wide(p: &Path) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        p.as_os_str().encode_wide().chain([0]).collect()
    }

    /// A `LocalAlloc` block, freed on every path.
    struct Local(*mut core::ffi::c_void);

    impl Drop for Local {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: allocated by the system with LocalAlloc, freed once.
                unsafe { LocalFree(self.0) };
            }
        }
    }

    pub(super) fn create_dir(path: &Path, sddl: &str) -> io::Result<()> {
        let text: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `text` is NUL-terminated; `sd` is a valid out pointer and
        // the size out parameter may be null.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let sd = Local(sd);
        let attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: 0,
        };
        let path = wide(path);
        // SAFETY: `path` is NUL-terminated; `attrs` points to a live
        // descriptor for the whole call.
        if unsafe { CreateDirectoryW(path.as_ptr(), &attrs) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn create_file(path: &Path, access: u32, share: u32) -> io::Result<OwnedHandle> {
        let path = wide(path);
        // SAFETY: `path` is NUL-terminated; the other pointers may be null.
        let h = unsafe {
            CreateFileW(
                path.as_ptr(),
                access,
                share,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a valid handle owned by nobody else.
        Ok(unsafe { OwnedHandle::from_raw_handle(h) })
    }

    /// Opens a folder (or a reparse point itself) to hold it: others may
    /// read and write inside, and hold it too, but nobody can open it to
    /// rename or delete it (that needs DELETE, which is not shared).
    pub(super) fn open_dir(path: &Path) -> io::Result<OwnedHandle> {
        create_file(
            path,
            // FILE_LIST_DIRECTORY is what makes Windows record the share
            // mode: an open asking only for attributes, READ_CONTROL and
            // SYNCHRONIZE skips the sharing check, and would not stop a
            // rename.
            FILE_LIST_DIRECTORY | READ_CONTROL | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
        )
    }

    /// Opens a folder (or a reparse point itself) to delete it. Fails while
    /// anyone holds it with [`open_dir`].
    pub(super) fn open_for_delete(path: &Path) -> io::Result<OwnedHandle> {
        create_file(
            path,
            DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
        )
    }

    pub(super) fn open_for_identity(path: &Path) -> io::Result<OwnedHandle> {
        create_file(
            path,
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        )
    }

    fn info(handle: BorrowedHandle<'_>) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
        // SAFETY: the struct is plain data; all zeros is valid.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the handle is open and `info` is a valid out pointer.
        if unsafe { GetFileInformationByHandle(handle.as_raw_handle() as HANDLE, &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info)
    }

    pub(super) fn attributes(handle: &OwnedHandle) -> io::Result<u32> {
        use std::os::windows::io::AsHandle;
        Ok(info(handle.as_handle())?.dwFileAttributes)
    }

    pub(super) fn identity(handle: BorrowedHandle<'_>) -> io::Result<FileIdentity> {
        let i = info(handle)?;
        Ok(FileIdentity {
            volume: i.dwVolumeSerialNumber,
            index: (u64::from(i.nFileIndexHigh) << 32) | u64::from(i.nFileIndexLow),
            links: i.nNumberOfLinks,
        })
    }

    pub(super) fn final_path(handle: &OwnedHandle) -> io::Result<String> {
        let mut buf = vec![0u16; 512];
        for _ in 0..2 {
            // SAFETY: the handle is open and `buf.len()` is the capacity of
            // `buf`. 0 asks for the normalized name with a drive letter.
            let len = unsafe {
                GetFinalPathNameByHandleW(
                    handle.as_raw_handle() as HANDLE,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    0,
                )
            } as usize;
            if len == 0 {
                return Err(io::Error::last_os_error());
            }
            if len < buf.len() {
                return Ok(String::from_utf16_lossy(&buf[..len]));
            }
            buf.resize(len + 1, 0); // too small: `len` is the size needed
        }
        Err(io::Error::other("final path keeps growing"))
    }

    /// The owner and DACL of the open object, as SDDL.
    pub(super) fn owner_and_dacl(handle: &OwnedHandle) -> io::Result<String> {
        let what = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: the handle is open with READ_CONTROL; the SID and ACL out
        // pointers may be null; `sd` is a valid out pointer.
        let status = unsafe {
            GetSecurityInfo(
                handle.as_raw_handle() as HANDLE,
                SE_FILE_OBJECT,
                what,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let sd = Local(sd);
        let mut text: *mut u16 = std::ptr::null_mut();
        // SAFETY: `sd` is a valid descriptor; `text` is a valid out pointer
        // and the length out parameter may be null.
        let ok = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd.0,
                SDDL_REVISION_1,
                what,
                &mut text,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let text = Local(text.cast());
        let p = text.0.cast::<u16>();
        let mut len = 0;
        // SAFETY: the returned string is NUL-terminated.
        while unsafe { *p.add(len) } != 0 {
            len += 1;
        }
        // SAFETY: the first `len` units were just read.
        Ok(String::from_utf16_lossy(unsafe {
            std::slice::from_raw_parts(p, len)
        }))
    }

    /// Marks the object open in `handle` for deletion when it closes.
    pub(super) fn delete_on_close(handle: &OwnedHandle) -> io::Result<()> {
        let info = FILE_DISPOSITION_INFO { DeleteFile: 1 };
        // SAFETY: the handle is open with DELETE; `info` is the struct the
        // class expects, with its size.
        let ok = unsafe {
            SetFileInformationByHandle(
                handle.as_raw_handle() as HANDLE,
                FileDispositionInfo,
                (&info as *const FILE_DISPOSITION_INFO).cast(),
                size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Deletes the object open in `handle` (with DELETE): its name goes at
    /// once (POSIX semantics), or, where Windows does not support that,
    /// when the last handle closes.
    pub(super) fn delete_now(handle: &OwnedHandle) -> io::Result<()> {
        let info = FILE_DISPOSITION_INFO_EX {
            Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
        };
        // SAFETY: the handle is open with DELETE; `info` is the struct the
        // class expects, with its size.
        let ok = unsafe {
            SetFileInformationByHandle(
                handle.as_raw_handle() as HANDLE,
                FileDispositionInfoEx,
                (&info as *const FILE_DISPOSITION_INFO_EX).cast(),
                size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
            )
        };
        if ok == 0 {
            return delete_on_close(handle);
        }
        Ok(())
    }

    static HANDLER: OnceLock<fn(u32)> = OnceLock::new();

    unsafe extern "system" fn on_ctrl(kind: u32) -> BOOL {
        match HANDLER.get() {
            Some(handler) => {
                handler(kind);
                1
            }
            None => 0,
        }
    }

    pub(super) fn set_ctrl_handler(handler: fn(u32)) -> io::Result<()> {
        if HANDLER.set(handler).is_err() {
            return Ok(()); // already registered
        }
        // SAFETY: `on_ctrl` is a valid handler for the life of the process.
        if unsafe { SetConsoleCtrlHandler(Some(on_ctrl), 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: &str = "S-1-5-21-1-2-3-1001";

    #[test]
    fn protected_dir_sddl_grants_the_user_read_only() {
        let sddl = protected_dir_sddl(ME);
        assert_eq!(
            sddl,
            "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;S-1-5-21-1-2-3-1001)"
        );
        assert!(sddl_is_protected(&sddl, ME));
    }

    #[test]
    fn sddl_check_accepts_what_windows_writes_back() {
        // As read back from a folder made with protected_dir_sddl.
        let back =
            "O:BAD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;S-1-5-21-1-2-3-1001)";
        assert!(sddl_is_protected(back, ME));
        assert!(sddl_is_protected(
            "O:SYD:P(A;OICI;FA;;;SY)(A;OICI;FRFX;;;S-1-5-21-1-2-3-1001)",
            ME
        ));
    }

    #[test]
    fn sddl_check_refuses_weaker_folders() {
        let cases = [
            // The user as owner.
            "O:S-1-5-21-1-2-3-1001D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)",
            // Inherits from the parent.
            "O:BAD:AI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)",
            // The user may write.
            "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;0x1301bf;;;S-1-5-21-1-2-3-1001)",
            "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;S-1-5-21-1-2-3-1001)",
            // Another trustee.
            "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;0x1200a9;;;AU)",
            "O:BAD:P(A;OICIIO;FA;;;CO)",
            // Unknown rights alias, broken text.
            "O:BAD:P(A;OICI;GW;;;S-1-5-21-1-2-3-1001)",
            "O:BAD:P(A;OICI;FA;;;SY",
            "D:P(A;OICI;FA;;;SY)",
            "",
        ];
        for sddl in cases {
            assert!(!sddl_is_protected(sddl, ME), "{sddl}");
        }
    }

    #[test]
    fn final_path_compare_ignores_prefix_and_case() {
        assert!(same_final_path(
            r"\\?\C:\Users\A\Cari\indexer",
            r"c:\users\a\cari\indexer\"
        ));
        assert!(same_final_path(r"\\?\UNC\srv\share\x", r"\\srv\share\x"));
        assert!(!same_final_path(
            r"\\?\C:\Windows\indexer",
            r"C:\Users\A\Cari\indexer"
        ));
    }

    #[cfg(windows)]
    struct Temp(PathBuf);

    #[cfg(windows)]
    impl Temp {
        fn new(tag: &str) -> Temp {
            let p = std::env::temp_dir().join(format!("cari-secdir-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Temp(p)
        }
    }

    #[cfg(windows)]
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_junction_is_refused() {
        let dir = Temp::new("junction");
        let target = dir.0.join("target");
        std::fs::create_dir(&target).unwrap();
        let link = dir.0.join("indexer");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .output()
            .unwrap();
        assert!(status.status.success(), "{status:?}");
        let sid = crate::current_user_sid().unwrap();
        let err = open_protected_dir(&link, &sid)
            .err()
            .expect("junction refused");
        assert!(err.to_string().contains("reparse point"), "{err}");
        // Nothing was deleted through the link.
        assert!(target.exists() && link.exists());
    }

    #[cfg(windows)]
    #[test]
    fn two_holders_both_open_and_the_folder_cannot_be_renamed() {
        let dir = Temp::new("holders");
        let held = dir.0.join("indexer");
        std::fs::create_dir(&held).unwrap();
        let first = open_checked(&held).unwrap();
        // A second indexer or an elevated command line holds it too.
        let second = open_checked(&held).unwrap();
        assert!(std::fs::rename(&held, dir.0.join("moved")).is_err());
        drop(second);
        assert!(std::fs::rename(&held, dir.0.join("moved")).is_err());
        // Nor can it be opened for deletion while held.
        assert!(sys::open_for_delete(&held).is_err());
        drop(first);
        std::fs::rename(&held, dir.0.join("moved")).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn missing_folders_are_made_but_never_through_a_junction() {
        let dir = Temp::new("chain");
        let deep = dir.0.join("a").join("b").join("c");
        drop(hold_creating(&deep).unwrap());
        assert!(deep.is_dir());

        let target = dir.0.join("target");
        std::fs::create_dir(&target).unwrap();
        let link = dir.0.join("link");
        let out = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let err = hold_creating(&link.join("x").join("y")).expect_err("refused");
        assert!(err.to_string().contains("reparse point"), "{err}");
        assert!(!target.join("x").exists());
        let sid = crate::current_user_sid().unwrap();
        assert!(open_protected_dir(&link.join("indexer"), &sid).is_err());
        assert!(!target.join("indexer").exists());
    }

    #[cfg(windows)]
    #[test]
    fn identity_counts_hard_links() {
        let dir = Temp::new("links");
        let a = dir.0.join("a.txt");
        std::fs::write(&a, b"x").unwrap();
        let one = file_identity(&std::fs::File::open(&a).unwrap()).unwrap();
        assert_eq!(one.links, 1);
        std::fs::hard_link(&a, dir.0.join("b.txt")).unwrap();
        let two = path_identity(&a).unwrap();
        assert_eq!(two.links, 2);
        assert_eq!((one.volume, one.index), (two.volume, two.index));
    }

    /// A held folder as [`open_protected_dir`] holds it, without its
    /// descriptor (which needs an elevated token).
    #[cfg(windows)]
    fn held(path: &Path) -> ProtectedDir {
        let parent = hold_creating(path.parent().unwrap()).unwrap();
        std::fs::create_dir_all(path).unwrap();
        ProtectedDir {
            path: path.to_path_buf(),
            _parent: parent,
            _handle: open_checked(path).unwrap(),
        }
    }

    #[cfg(windows)]
    #[test]
    fn remove_all_deletes_the_folder_but_never_through_a_junction() {
        let dir = Temp::new("remove");
        let outside = dir.0.join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("keep.txt"), b"x").unwrap();
        let path = dir.0.join("indexer");
        let p = held(&path);
        std::fs::write(path.join("index-0000ABCD.bin"), b"x").unwrap();
        std::fs::create_dir(path.join("sub")).unwrap();
        std::fs::write(path.join("sub").join("f"), b"x").unwrap();
        let out = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(path.join("link"))
            .arg(&outside)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        p.remove_all().unwrap();
        assert!(!path.exists());
        // What the junction pointed at is untouched.
        assert!(outside.join("keep.txt").exists());
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "needs an elevated terminal"]
    fn remove_all_deletes_a_protected_dir() {
        let dir = Temp::new("remove-elevated");
        let sid = crate::current_user_sid().unwrap();
        let path = dir.0.join("indexer");
        let p = open_protected_dir(&path, &sid).unwrap();
        std::fs::write(path.join("index-0000ABCD.bin"), b"x").unwrap();
        std::fs::write(path.join("cari-indexer.log"), b"x").unwrap();
        p.remove_all().unwrap();
        assert!(!path.exists());
        assert!(dir.0.exists());
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "needs an elevated terminal"]
    fn protected_dir_is_made_and_remade_with_the_expected_dacl() {
        let dir = Temp::new("elevated");
        let sid = crate::current_user_sid().unwrap();
        let path = dir.0.join("indexer");
        {
            let held = open_protected_dir(&path, &sid).unwrap();
            assert_eq!(held.path(), path);
            // Held without FILE_SHARE_DELETE: it cannot be renamed.
            assert!(std::fs::rename(&path, dir.0.join("moved")).is_err());
            std::fs::write(path.join("x.idx"), b"x").unwrap();
        }
        // Reopening keeps the folder and its files.
        drop(open_protected_dir(&path, &sid).unwrap());
        assert!(path.join("x.idx").exists());

        // A folder with an ordinary DACL is replaced.
        let plain = dir.0.join("plain");
        std::fs::create_dir(&plain).unwrap();
        std::fs::write(plain.join("planted"), b"x").unwrap();
        drop(open_protected_dir(&plain, &sid).unwrap());
        assert!(!plain.join("planted").exists());
    }
}
