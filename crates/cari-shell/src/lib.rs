//! Cari's bridge to the Windows shell (spec §7.6): opening files, showing
//! them in Explorer, the file clipboard, the Recycle Bin, Explorer's own
//! context menu, dragging files out of the window, file icons, starting
//! the elevated indexer, and the tray icon, global hotkey and
//! single-instance window ([`Tray`]).
//!
//! Every call is wrapped in a safe function returning `io::Result`. The
//! calls that use COM initialise it (OLE, single-threaded apartment) on the
//! calling thread for their duration; the window's thread already has it.
#![cfg(windows)]

mod actions;
pub mod autostart;
mod drag;
mod elevate;
mod icons;
mod menu;
mod tray;

pub use actions::{
    RecycleRefusal, RecycleRefused, ShellOpError, copy_files, drop_files_bytes, error_text, open,
    open_folder_select, recycle,
};
pub use drag::{DropResult, drag_out};
pub use elevate::{
    ElevatedRun, LaunchOutcome, Launched, is_admin_member, launch_indexer_elevated,
    run_elevated_and_wait,
};
pub use icons::icon_rgba;
pub use menu::show_context_menu;
pub use tray::{
    HotkeyError, InstanceLock, TRAY_CLASS, Tray, TrayEvent, WM_CARI_SHOW, claim_instance,
    parse_hotkey, signal_existing_instance, signal_instance, window_visible,
};

#[doc(hidden)]
pub use menu::context_menu_item_count;

use std::io;

use windows::Win32::Foundation::{POINT, RPC_E_CHANGED_MODE};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{ILFindLastID, IShellFolder, SHBindToParent, SHParseDisplayName};
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
use windows::core::PCWSTR;

/// OLE (and so COM, single-threaded) initialised on this thread while it
/// lives. Calls nest: a thread that already has OLE, like the window's,
/// just counts up and down.
pub(crate) struct Ole(std::marker::PhantomData<*const ()>);

impl Ole {
    /// Fails on a thread already in the multithreaded apartment.
    pub(crate) fn init() -> io::Result<Ole> {
        // SAFETY: balanced by OleUninitialize in Drop, on this thread (the
        // raw-pointer marker keeps Ole from moving to another thread).
        unsafe { OleInitialize(None) }?;
        Ok(Ole(std::marker::PhantomData))
    }

    /// Like [`Ole::init`], but a thread already in the multithreaded
    /// apartment (`RPC_E_CHANGED_MODE`) is left as it is: `None`.
    pub(crate) fn init_lenient() -> io::Result<Option<Ole>> {
        match Ole::init() {
            Ok(ole) => Ok(Some(ole)),
            Err(e) if e.raw_os_error() == Some(RPC_E_CHANGED_MODE.0) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

impl Drop for Ole {
    fn drop(&mut self) {
        // SAFETY: init succeeded on this thread.
        unsafe { OleUninitialize() };
    }
}

/// Held while asking the shell for an icon. The shell sets up its icon
/// lists on first use, and two threads doing that at once (the tray's
/// icon and the window's file icons at start) can leave one of them
/// without an icon.
pub(crate) fn shell_icons() -> std::sync::MutexGuard<'static, ()> {
    static SHELL_ICONS: std::sync::Mutex<()> = std::sync::Mutex::new(());
    SHELL_ICONS.lock().unwrap_or_else(|e| e.into_inner())
}

/// `s` as a NUL-terminated UTF-16 string.
pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// An absolute item ID list the shell allocated, freed on drop.
pub(crate) struct Pidl(*mut ITEMIDLIST);

impl Pidl {
    /// The shell's ID list for `path`; fails when it does not exist.
    pub(crate) fn parse(path: &str) -> io::Result<Pidl> {
        let w = wide(path);
        let mut p = std::ptr::null_mut();
        // SAFETY: `w` is NUL-terminated; on success `p` is ours to free.
        unsafe { SHParseDisplayName(PCWSTR(w.as_ptr()), None, &mut p, 0, None) }?;
        if p.is_null() {
            return Err(io::Error::new(io::ErrorKind::NotFound, path.to_string()));
        }
        Ok(Pidl(p))
    }

    pub(crate) fn as_ptr(&self) -> *const ITEMIDLIST {
        self.0
    }
}

impl Drop for Pidl {
    fn drop(&mut self) {
        // SAFETY: allocated by the shell with the COM allocator.
        unsafe { CoTaskMemFree(Some(self.0 as *const _)) };
    }
}

/// Items that share one parent folder, ready for
/// `IShellFolder::GetUIObjectOf`.
pub(crate) struct FolderItems {
    pub(crate) folder: IShellFolder,
    /// Keeps `children` valid: they point into these.
    _absolute: Vec<Pidl>,
    /// The last ID of each item, relative to `folder`.
    pub(crate) children: Vec<*const ITEMIDLIST>,
}

impl FolderItems {
    /// The items of `paths` that are in the first path's folder (the shell
    /// shows one folder's items in one menu or drag). COM must be
    /// initialised. Fails when `paths` is empty or the first path does not
    /// exist; later paths that do not exist are left out.
    pub(crate) fn of(paths: &[String]) -> io::Result<FolderItems> {
        let first = paths
            .first()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no paths"))?;
        let parent = parent_key(first);
        let mut absolute = vec![Pidl::parse(first)?];
        for p in &paths[1..] {
            if parent_key(p) == parent
                && let Ok(pidl) = Pidl::parse(p)
            {
                absolute.push(pidl);
            }
        }
        // SAFETY: the PIDL is valid; the returned child pointer points into
        // it, and `absolute` keeps it alive as long as `children`.
        let folder: IShellFolder = unsafe { SHBindToParent(absolute[0].as_ptr(), None) }?;
        let children = absolute
            .iter()
            .map(|p| unsafe { ILFindLastID(p.as_ptr()) } as *const ITEMIDLIST)
            .collect();
        Ok(FolderItems {
            folder,
            _absolute: absolute,
            children,
        })
    }
}

/// The folder part of a path, for comparing ("C:\A\b.txt" → "c:\a").
fn parent_key(path: &str) -> String {
    let trimmed = path.trim_end_matches('\\');
    let folder = trimmed.rsplit_once('\\').map_or("", |(d, _)| d);
    folder.to_lowercase()
}

/// The window on this thread that has the keyboard (0 if none).
pub fn active_window() -> isize {
    // SAFETY: no arguments.
    unsafe { GetActiveWindow() }.0 as isize
}

/// The mouse pointer in screen coordinates.
pub fn cursor_pos() -> io::Result<(i32, i32)> {
    let mut p = POINT::default();
    // SAFETY: `p` is a valid POINT to fill.
    unsafe { GetCursorPos(&mut p) }?;
    Ok((p.x, p.y))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::time::{Duration, SystemTime};

    /// The clipboard tests take turns.
    pub static CLIPBOARD: Mutex<()> = Mutex::new(());

    /// The Recycle Bin's data files (`<drive>\$Recycle.Bin\<SID>\$R…`) of
    /// items recycled from `original` since `since`, found by reading the
    /// `$I…` info files next to them (they hold the original path). Read
    /// straight from disk: asking the shell to list a full bin takes
    /// minutes.
    pub fn recycled_copies_of(original: &Path, since: SystemTime) -> Vec<PathBuf> {
        let original = original.to_string_lossy();
        let want: Vec<u8> = original.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let bin = PathBuf::from(format!("{}$Recycle.Bin", &original[..3]));
        let since = since - Duration::from_secs(5);
        let mut found = Vec::new();
        // Folders of other users cannot be read: skipped.
        for user in std::fs::read_dir(&bin).into_iter().flatten().flatten() {
            for entry in std::fs::read_dir(user.path())
                .into_iter()
                .flatten()
                .flatten()
            {
                let name = entry.file_name().to_string_lossy().into_owned();
                let recent = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .is_ok_and(|t| t >= since);
                if !name.starts_with("$I") || !recent {
                    continue;
                }
                let holds = std::fs::read(entry.path())
                    .is_ok_and(|b| b.windows(want.len()).any(|w| w == want.as_slice()));
                if holds {
                    found.push(entry.path().with_file_name(name.replacen("$I", "$R", 1)));
                }
            }
        }
        found
    }
}
