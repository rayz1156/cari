//! Watching a folder tree for changes with `ReadDirectoryChangesW`, for
//! volumes kept current without the USN journal (slow mode).
//!
//! The watch is overlapped, so a wait can time out (the caller debounces and
//! checks for a stop request between waits). Between two waits the system
//! keeps collecting changes in its own buffer, which is as large as ours
//! (64 KiB); when it overflows the next wait reports [`Watch::Overflow`] and
//! the caller must assume anything may have changed.
//!
//! Every unsafe call sits in a small safe function or method; the handles
//! are closed by RAII, after any pending read is cancelled and finished.

use std::io;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_IO_INCOMPLETE, ERROR_NOTIFY_ENUM_DIR, HANDLE, INVALID_HANDLE_VALUE,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
    FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_DIR_NAME,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadDirectoryChangesW,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};

use crate::verbatim;

/// Size of the change buffer, in `u32`s (64 KiB; DWORD aligned as the call
/// requires).
const BUF_WORDS: usize = 16 * 1024;
const FILTER: u32 = FILE_NOTIFY_CHANGE_FILE_NAME
    | FILE_NOTIFY_CHANGE_DIR_NAME
    | FILE_NOTIFY_CHANGE_ATTRIBUTES
    | FILE_NOTIFY_CHANGE_SIZE
    | FILE_NOTIFY_CHANGE_LAST_WRITE
    | FILE_NOTIFY_CHANGE_CREATION;

/// What one wait saw.
#[derive(Debug, PartialEq, Eq)]
pub enum Watch {
    /// Paths that changed (created, removed, renamed from or to, or
    /// modified), relative to the watched root, in the order reported.
    Changed(Vec<String>),
    /// Changes were lost: the buffer overflowed.
    Overflow,
    /// Nothing changed within the timeout.
    Timeout,
}

/// An owned handle, closed on drop.
struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the handle is valid (checked on creation) and closed once.
        unsafe { CloseHandle(self.0) };
    }
}

// SAFETY: kernel handles may be used from any thread; the watcher is used
// by one thread at a time (`&mut self`).
unsafe impl Send for Owned {}

/// A recursive watch on one folder tree.
pub struct DirWatcher {
    // Field order: the pending read is finished in `Drop` before these go.
    dir: Owned,
    event: Owned,
    /// Boxed: the system writes to it until the read completes.
    ov: Box<OVERLAPPED>,
    buf: Box<[u32]>,
    /// A read is outstanding.
    pending: bool,
}

// SAFETY: the raw pointers inside `OVERLAPPED` only point at the event this
// watcher owns; nothing is shared with another thread.
unsafe impl Send for DirWatcher {}

impl DirWatcher {
    /// Starts watching `root` and everything below it. Changes made after
    /// this returns are reported by [`DirWatcher::next`].
    pub fn open(root: &Path) -> io::Result<DirWatcher> {
        let mut path = verbatim(root)?;
        // `\\?\C:` alone is the volume; the root directory needs its `\`.
        path.push(u16::from(b'\\'));
        path.push(0);
        // SAFETY: `path` is NUL-terminated and outlives the call; no
        // security attributes or template.
        let dir = unsafe {
            CreateFileW(
                path.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                null_mut(),
            )
        };
        if dir == INVALID_HANDLE_VALUE || dir.is_null() {
            return Err(io::Error::last_os_error());
        }
        let dir = Owned(dir);
        // SAFETY: manual reset, initially clear, unnamed, default security.
        let event = unsafe { CreateEventW(null(), 1, 0, null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        let event = Owned(event);
        // SAFETY: plain data; all zero is valid.
        let mut ov: Box<OVERLAPPED> = Box::new(unsafe { std::mem::zeroed() });
        ov.hEvent = event.0;
        let mut w = DirWatcher {
            dir,
            event,
            ov,
            buf: vec![0u32; BUF_WORDS].into_boxed_slice(),
            pending: false,
        };
        w.arm()?;
        Ok(w)
    }

    /// Starts the next overlapped read.
    fn arm(&mut self) -> io::Result<()> {
        // SAFETY: the event is ours and valid.
        unsafe { ResetEvent(self.event.0) };
        // SAFETY: the handle was opened for overlapped listing; the buffer
        // and the OVERLAPPED are boxed and live until the read completes
        // (`Drop` cancels and waits for it); no completion routine.
        let ok = unsafe {
            ReadDirectoryChangesW(
                self.dir.0,
                self.buf.as_mut_ptr().cast(),
                (self.buf.len() * 4) as u32,
                1,
                FILTER,
                null_mut(),
                &mut *self.ov,
                None,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        self.pending = true;
        Ok(())
    }

    /// Waits up to `timeout` for changes. After an error the watcher is
    /// broken (the folder is gone, for one) and should be dropped.
    /// The watched folder's handle, to register for device notifications
    /// (it keeps the volume from being ejected while open). Valid while the
    /// watcher lives.
    pub fn raw_handle(&self) -> isize {
        self.dir.0 as isize
    }

    pub fn next(&mut self, timeout: Duration) -> io::Result<Watch> {
        if !self.pending {
            self.arm()?;
        }
        let ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
        // SAFETY: the event is ours and valid.
        match unsafe { WaitForSingleObject(self.event.0, ms) } {
            WAIT_OBJECT_0 => {}
            WAIT_TIMEOUT => return Ok(Watch::Timeout),
            _ => return Err(io::Error::last_os_error()),
        }
        let mut n = 0u32;
        // SAFETY: `ov` belongs to the read on this handle; do not wait.
        let ok = unsafe { GetOverlappedResult(self.dir.0, &*self.ov, &mut n, 0) };
        if ok == 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(ERROR_IO_INCOMPLETE as i32) {
                return Ok(Watch::Timeout);
            }
            self.pending = false;
            if e.raw_os_error() == Some(ERROR_NOTIFY_ENUM_DIR as i32) {
                self.arm()?;
                return Ok(Watch::Overflow);
            }
            return Err(e);
        }
        self.pending = false;
        // Copy the changes out before the next read reuses the buffer.
        let changes = if n == 0 {
            None
        } else {
            let bytes = self.bytes(n as usize);
            Some(parse(&bytes))
        };
        self.arm()?;
        Ok(changes.map_or(Watch::Overflow, Watch::Changed))
    }

    /// The first `n` bytes of the buffer.
    fn bytes(&self, n: usize) -> Vec<u8> {
        self.buf
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .take(n.min(self.buf.len() * 4))
            .collect()
    }
}

impl Drop for DirWatcher {
    fn drop(&mut self) {
        if self.pending {
            let mut n = 0u32;
            // SAFETY: cancel this watcher's read, then wait for it to finish
            // so the system no longer writes to `buf` or `ov`.
            unsafe {
                CancelIoEx(self.dir.0, &*self.ov);
                GetOverlappedResult(self.dir.0, &*self.ov, &mut n, 1);
            }
        }
    }
}

/// The paths in a `FILE_NOTIFY_INFORMATION` chain. A malformed record ends
/// the chain.
fn parse(buf: &[u8]) -> Vec<String> {
    let u32_at = |off: usize| -> Option<u32> {
        buf.get(off..)
            .and_then(|b| b.first_chunk::<4>())
            .map(|b| u32::from_le_bytes(*b))
    };
    let mut out = Vec::new();
    let mut off = 0usize;
    while let (Some(next), Some(len)) = (u32_at(off), u32_at(off + 8)) {
        let start = off + 12;
        let Some(name) = buf.get(start..start + len as usize) else {
            break;
        };
        let units: Vec<u16> = name
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        out.push(String::from_utf16_lossy(&units));
        if next == 0 {
            break;
        }
        off += next as usize;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(next: u32, action: u32, name: &str) -> Vec<u8> {
        let units: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mut r = Vec::new();
        r.extend(next.to_le_bytes());
        r.extend(action.to_le_bytes());
        r.extend((units.len() as u32).to_le_bytes());
        r.extend(units);
        r
    }

    #[test]
    fn parses_a_chain_of_records() {
        let mut first = record(0, 1, r"sub\a.txt");
        let pad = (4 - first.len() % 4) % 4;
        first.extend(std::iter::repeat_n(0, pad));
        let next = first.len() as u32;
        first[..4].copy_from_slice(&next.to_le_bytes());
        first.extend(record(0, 2, "b"));
        assert_eq!(parse(&first), [r"sub\a.txt", "b"]);
    }

    #[test]
    fn a_truncated_record_ends_the_chain() {
        let mut r = record(0, 1, "abc");
        r.truncate(r.len() - 2);
        assert!(parse(&r).is_empty());
        assert!(parse(&[]).is_empty());
    }
}
