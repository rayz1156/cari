//! Open, show in Explorer, copy files to the clipboard, Recycle Bin.

use std::io;
use std::path::Path;
use std::time::Duration;

use cari_core::i18n::{Lang, Msg, t};

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::CF_HDROP;
use windows::Win32::UI::Shell::{
    FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOCONFIRMMKDIR, FOF_WANTNUKEWARNING,
    SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, SHFILEOPSTRUCTW, SHFileOperationW,
    SHOpenFolderAndSelectItems, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{PCWSTR, w};

use crate::{Ole, Pidl, active_window, wide};

/// Size of `DROPFILES`: pFiles, pt.x, pt.y, fNC, fWide.
const DROPFILES_SIZE: u32 = 20;
/// `DROPEFFECT_COPY`, for "Preferred DropEffect".
const DROPEFFECT_COPY: u32 = 1;
/// How long to wait for another program to let go of the clipboard.
const CLIPBOARD_TRIES: u32 = 10;
const CLIPBOARD_WAIT: Duration = Duration::from_millis(20);

/// Opens `path` as Explorer does on Enter or a double-click: the default
/// verb of its type ("open" for most), with Explorer's own dialogs when no
/// program is set for it.
pub fn open(path: &str) -> io::Result<()> {
    let _ole = Ole::init()?;
    let file = wide(path);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC,
        hwnd: owner(),
        lpFile: PCWSTR(file.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: `info` and the string it points to live across the call.
    unsafe { ShellExecuteExW(&mut info) }?;
    Ok(())
}

/// Opens the folder holding `path` in Explorer with `path` selected.
pub fn open_folder_select(path: &str) -> io::Result<()> {
    let _ole = Ole::init()?;
    let pidl = Pidl::parse(path)?;
    // SAFETY: an absolute PIDL alone selects it in its parent folder.
    unsafe { SHOpenFolderAndSelectItems(pidl.as_ptr(), None, 0) }?;
    Ok(())
}

/// Puts the files on the clipboard as Explorer's Copy does: `CF_HDROP`
/// plus "Preferred DropEffect" = copy. Nothing to do for no paths.
pub fn copy_files(paths: &[String]) -> io::Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let drop = Global::with(&drop_files_bytes(paths))?;
    let effect = Global::with(&DROPEFFECT_COPY.to_le_bytes())?;
    // SAFETY: a constant, NUL-terminated name.
    let effect_format = unsafe { RegisterClipboardFormatW(w!("Preferred DropEffect")) };
    if effect_format == 0 {
        return Err(io::Error::last_os_error());
    }
    let _open = OpenedClipboard::open()?;
    // SAFETY: the clipboard is open (by us) until `_open` drops.
    unsafe { EmptyClipboard() }?;
    drop.give_to_clipboard(u32::from(CF_HDROP.0))?;
    effect.give_to_clipboard(effect_format)?;
    Ok(())
}

/// A `CF_HDROP` block: a `DROPFILES` header, then each path in UTF-16
/// followed by a NUL, then one more NUL.
pub fn drop_files_bytes(paths: &[String]) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&DROPFILES_SIZE.to_le_bytes()); // pFiles
    b.extend_from_slice(&0i32.to_le_bytes()); // pt.x
    b.extend_from_slice(&0i32.to_le_bytes()); // pt.y
    b.extend_from_slice(&0i32.to_le_bytes()); // fNC
    b.extend_from_slice(&1i32.to_le_bytes()); // fWide
    for unit in double_nul_list(paths) {
        b.extend_from_slice(&unit.to_le_bytes());
    }
    b
}

/// Puts the files in the Recycle Bin (`SHFileOperationW` with
/// `FOF_ALLOWUNDO`). Never deletes for good without asking: a file that
/// cannot go to the Recycle Bin (too big, or a drive without one) gets
/// Windows' "delete permanently?" question, and Windows' own delete
/// confirmation applies as the user set it. Nothing to do for no paths.
///
/// Every path is checked first ([`recyclable`]); one that fails stops the
/// whole call before anything is touched.
pub fn recycle(paths: &[String]) -> io::Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    for p in paths {
        recyclable(p)?;
    }
    let _ole = Ole::init()?;
    let from = double_nul_list(paths);
    let mut op = SHFILEOPSTRUCTW {
        hwnd: owner(),
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        fFlags: recycle_flags(),
        ..Default::default()
    };
    // SAFETY: `op` and the double-NUL list it points to live across the
    // call.
    let code = unsafe { SHFileOperationW(&mut op) };
    if op.fAnyOperationsAborted.as_bool() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
    }
    match code {
        0 => Ok(()),
        // Plain Win32 errors (file not found, access denied, …).
        1..0x71 => Err(io::Error::from_raw_os_error(code)),
        // The shell's own DE_* codes.
        _ => Err(io::Error::other(ShellOpError(code))),
    }
}

/// The longest path `SHFileOperationW` takes, in UTF-16 units (MAX_PATH
/// less its NUL).
const MAX_RECYCLE_PATH: usize = 259;

/// Whether `path` may be handed to the shell for recycling: absolute,
/// shorter than MAX_PATH, not a drive or share root, with no `.` or `..`
/// part, no NUL (it would end the list early) and no `*` or `?` (the
/// shell would take them as wildcards and recycle other files).
fn recyclable(path: &str) -> io::Result<()> {
    let refuse = |why: RecycleRefusal| {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            RecycleRefused {
                path: path.to_string(),
                why,
            },
        ))
    };
    if path.contains('\0') {
        return refuse(RecycleRefusal::Nul);
    }
    if path.contains(['*', '?']) {
        return refuse(RecycleRefusal::Wildcard);
    }
    if !Path::new(path).is_absolute() {
        return refuse(RecycleRefusal::NotFull);
    }
    if path
        .split(['\\', '/'])
        .any(|part| part == "." || part == "..")
    {
        return refuse(RecycleRefusal::DotPart);
    }
    if Path::new(path).file_name().is_none() {
        return refuse(RecycleRefusal::Root);
    }
    if path.encode_utf16().count() > MAX_RECYCLE_PATH {
        return refuse(RecycleRefusal::TooLong);
    }
    Ok(())
}

/// Why a path is not handed to the shell for recycling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecycleRefusal {
    Nul,
    Wildcard,
    NotFull,
    DotPart,
    Root,
    TooLong,
}

/// A path refused for recycling; inside the `io::Error` that
/// [`recycle`] returns, for [`error_text`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecycleRefused {
    pub path: String,
    pub why: RecycleRefusal,
}

impl RecycleRefused {
    pub fn text(&self, lang: Lang) -> String {
        let why = t(
            lang,
            match self.why {
                RecycleRefusal::Nul => Msg::RecycleWhyNul,
                RecycleRefusal::Wildcard => Msg::RecycleWhyWildcard,
                RecycleRefusal::NotFull => Msg::RecycleWhyNotFull,
                RecycleRefusal::DotPart => Msg::RecycleWhyDotPart,
                RecycleRefusal::Root => Msg::RecycleWhyRoot,
                RecycleRefusal::TooLong => Msg::RecycleWhyTooLong,
            },
        );
        t(lang, Msg::RecycleRefused)
            .replace("{path}", &format!("{:?}", self.path))
            .replace("{why}", why)
    }
}

impl std::fmt::Display for RecycleRefused {
    /// In English, for the log.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text(Lang::En))
    }
}

impl std::error::Error for RecycleRefused {}

/// One of the shell's own `DE_*` codes from `SHFileOperationW`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShellOpError(pub i32);

impl ShellOpError {
    pub fn text(&self, lang: Lang) -> String {
        t(lang, Msg::ShellOpError).replace("{code}", &format!("{:#x}", self.0))
    }
}

impl std::fmt::Display for ShellOpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text(Lang::En))
    }
}

impl std::error::Error for ShellOpError {}

/// The text of an error from these actions in `lang`: Cari's own reasons
/// translated, anything else (Windows' messages) as it is.
pub fn error_text(lang: Lang, e: &io::Error) -> String {
    let inner = e.get_ref();
    if let Some(r) = inner.and_then(|i| i.downcast_ref::<RecycleRefused>()) {
        return r.text(lang);
    }
    if let Some(r) = inner.and_then(|i| i.downcast_ref::<ShellOpError>()) {
        return r.text(lang);
    }
    e.to_string()
}

/// Recycle Bin, ask before deleting for good, no folder questions. Under
/// test the "move to Recycle Bin?" question (which the user may have
/// turned on) is skipped so the test cannot hang on it; WANTNUKEWARNING
/// still asks before anything would be deleted for good.
fn recycle_flags() -> u16 {
    let mut flags = FOF_ALLOWUNDO.0 | FOF_NOCONFIRMMKDIR.0 | FOF_WANTNUKEWARNING.0;
    if cfg!(test) {
        flags |= FOF_NOCONFIRMATION.0;
    }
    flags as u16
}

/// Each string in UTF-16 with a NUL after it, then one more NUL.
fn double_nul_list(paths: &[String]) -> Vec<u16> {
    let mut list: Vec<u16> = paths
        .iter()
        .flat_map(|p| p.encode_utf16().chain(std::iter::once(0)))
        .collect();
    list.push(0);
    if paths.is_empty() {
        list.push(0);
    }
    list
}

/// The window that owns dialogs: this thread's active one, if any.
fn owner() -> HWND {
    HWND(active_window() as *mut _)
}

/// Movable global memory, freed unless handed to the clipboard.
struct Global(Option<HGLOBAL>);

impl Global {
    fn with(bytes: &[u8]) -> io::Result<Global> {
        // SAFETY: a fresh allocation of `bytes.len()` bytes, locked only
        // while it is filled.
        unsafe {
            let h = GlobalAlloc(GMEM_MOVEABLE, bytes.len())?;
            let g = Global(Some(h));
            let p = GlobalLock(h) as *mut u8;
            if p.is_null() {
                return Err(io::Error::last_os_error());
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
            // Fails with NO_ERROR once unlocked: not an error.
            let _ = GlobalUnlock(h);
            Ok(g)
        }
    }

    /// The clipboard (open) owns the memory once this succeeds.
    fn give_to_clipboard(mut self, format: u32) -> io::Result<()> {
        let Some(h) = self.0 else {
            return Ok(());
        };
        // SAFETY: the caller opened the clipboard; on success the system
        // owns `h`, so it is not freed here.
        unsafe { SetClipboardData(format, Some(HANDLE(h.0))) }?;
        self.0 = None;
        Ok(())
    }
}

impl Drop for Global {
    fn drop(&mut self) {
        if let Some(h) = self.0 {
            // SAFETY: still ours.
            let _ = unsafe { GlobalFree(Some(h)) };
        }
    }
}

/// The clipboard, open until dropped.
struct OpenedClipboard;

impl OpenedClipboard {
    fn open() -> io::Result<OpenedClipboard> {
        let owner = owner();
        let owner = (!owner.is_invalid()).then_some(owner);
        let mut tries = 0;
        loop {
            // SAFETY: closed again in Drop.
            match unsafe { OpenClipboard(owner) } {
                Ok(()) => return Ok(OpenedClipboard),
                Err(e) if tries + 1 >= CLIPBOARD_TRIES => return Err(e.into()),
                Err(_) => {
                    tries += 1;
                    std::thread::sleep(CLIPBOARD_WAIT);
                }
            }
        }
    }
}

impl Drop for OpenedClipboard {
    fn drop(&mut self) {
        // SAFETY: opened in `open`.
        let _ = unsafe { CloseClipboard() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drop_files_bytes_layout() {
        let paths = vec![
            r"C:\a.txt".to_string(),
            r"D:\Kerja\laporan ✓ 日本.docx".to_string(),
        ];
        let b = drop_files_bytes(&paths);
        let u32_at = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        assert_eq!(u32_at(0), 20, "pFiles");
        assert_eq!(u32_at(4), 0, "pt.x");
        assert_eq!(u32_at(8), 0, "pt.y");
        assert_eq!(u32_at(12), 0, "fNC");
        assert_eq!(u32_at(16), 1, "fWide");
        let wide: Vec<u16> = b[20..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        assert_eq!((b.len() - 20) % 2, 0);
        assert!(wide.ends_with(&[0, 0]), "double NUL at the end");
        let list: Vec<String> = wide[..wide.len() - 2]
            .split(|&c| c == 0)
            .map(String::from_utf16_lossy)
            .collect();
        assert_eq!(list, paths, "the Unicode paths survive");
        // No paths: still a header and a double NUL.
        assert_eq!(drop_files_bytes(&[]).len(), 24);
    }

    #[test]
    fn copy_files_puts_hdrop_on_clipboard() {
        use windows::Win32::Foundation::{HANDLE, HGLOBAL};
        use windows::Win32::System::DataExchange::{
            CloseClipboard, GetClipboardData, OpenClipboard, RegisterClipboardFormatW,
        };
        use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
        use windows::Win32::System::Ole::CF_HDROP;
        use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
        use windows::core::w;

        let _serial = crate::tests::CLIPBOARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let paths = vec![
            r"C:\Users\x\laporan akhir.docx".to_string(),
            r"D:\日本\ü.txt".to_string(),
        ];
        copy_files(&paths).unwrap();

        let mut tries = 0;
        // SAFETY: plain clipboard calls; the clipboard is closed below.
        while unsafe { OpenClipboard(None) }.is_err() {
            tries += 1;
            assert!(tries < 50, "the clipboard stayed busy");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let read = (|| {
            // SAFETY: the clipboard is open; CF_HDROP data is an HDROP.
            let h: HANDLE = unsafe { GetClipboardData(u32::from(CF_HDROP.0)) }.ok()?;
            let hdrop = HDROP(h.0);
            // SAFETY: `hdrop` is the clipboard's, valid while it is open.
            let n = unsafe { DragQueryFileW(hdrop, u32::MAX, None) };
            let mut got = Vec::new();
            for i in 0..n {
                let len = unsafe { DragQueryFileW(hdrop, i, None) } as usize;
                let mut buf = vec![0u16; len + 1];
                let copied = unsafe { DragQueryFileW(hdrop, i, Some(&mut buf)) } as usize;
                got.push(String::from_utf16_lossy(&buf[..copied]));
            }
            // SAFETY: as above; the format's data is a DWORD in a HGLOBAL.
            let fmt = unsafe { RegisterClipboardFormatW(w!("Preferred DropEffect")) };
            let h = unsafe { GetClipboardData(fmt) }.ok()?;
            let g = HGLOBAL(h.0);
            let p = unsafe { GlobalLock(g) } as *const u32;
            let effect = if p.is_null() {
                None
            } else {
                Some(unsafe { p.read_unaligned() })
            };
            let _ = unsafe { GlobalUnlock(g) };
            Some((got, effect))
        })();
        // SAFETY: opened above.
        unsafe { CloseClipboard() }.unwrap();
        let (got, effect) = read.expect("CF_HDROP and Preferred DropEffect on the clipboard");
        assert_eq!(got, paths);
        assert_eq!(effect, Some(1), "DROPEFFECT_COPY");
    }

    #[test]
    fn shell_codes_are_named_in_each_language() {
        let e = io::Error::other(ShellOpError(0x78));
        assert_eq!(
            error_text(Lang::En, &e),
            "Windows Explorer refused (code 0x78)"
        );
        assert_eq!(
            error_text(Lang::Ms, &e),
            "Windows Explorer menolak (kod 0x78)"
        );
        let plain = io::Error::from(io::ErrorKind::NotFound);
        assert_eq!(error_text(Lang::Ms, &plain), plain.to_string());
    }

    #[test]
    fn recycle_moves_temp_file_away() {
        // Seen on GitHub's windows-latest runner: the file leaves its folder
        // but no copy is kept in the runner account's Recycle Bin.
        if std::env::var_os("GITHUB_ACTIONS").is_some_and(|v| v == "true") {
            eprintln!(
                "recycle_moves_temp_file_away: skipped on CI: the runner's Recycle Bin keeps no copy"
            );
            return;
        }
        let started = std::time::SystemTime::now();
        let stamp = started
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!("cari-recycle-{}-{stamp}.txt", std::process::id());
        let path = std::env::temp_dir().join(&name);
        std::fs::write(&path, b"cari recycle test").unwrap();
        recycle(&[path.to_string_lossy().into_owned()]).unwrap();
        assert!(!path.exists(), "the file left its folder");

        let binned = crate::tests::recycled_copies_of(&path, started);
        assert_eq!(binned.len(), 1, "the file is in the Recycle Bin");
        assert_eq!(
            std::fs::read(&binned[0]).unwrap(),
            b"cari recycle test",
            "with its contents"
        );
        // Empty it out of the bin again: its $R data file and $I info file.
        for data in binned {
            let info = data.with_file_name(
                data.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .replacen("$R", "$I", 1),
            );
            std::fs::remove_file(&data).unwrap();
            std::fs::remove_file(&info).unwrap();
        }
        assert!(recycle(&[]).is_ok(), "nothing to do");
        // One bad path stops the whole call before anything is touched
        // (both paths are inside the temp folder).
        let keep = std::env::temp_dir().join(format!("cari-keep-{stamp}.txt"));
        std::fs::write(&keep, b"x").unwrap();
        let bad = std::env::temp_dir()
            .join("cari-no-such")
            .join("..")
            .join("x.txt");
        let mixed = [
            keep.to_string_lossy().into_owned(),
            bad.to_string_lossy().into_owned(),
        ];
        let e = recycle(&mixed).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
        assert!(keep.exists(), "nothing was recycled");
        std::fs::remove_file(&keep).unwrap();
    }

    /// The checks alone: the shell never sees these paths.
    #[test]
    fn recycle_refuses_unsafe_paths() {
        let near = format!(r"C:\{}.txt", "b".repeat(252)); // 259 units
        assert!(recyclable(&near).is_ok());
        assert!(recyclable(r"C:\Users\x\laporan.txt").is_ok());
        assert!(recyclable(r"\\server\share\a.txt").is_ok());
        let long = format!(r"C:\{}.txt", "a".repeat(253)); // 260 units
        for bad in [
            "laporan.txt",
            r"C:\Users\*.txt",
            r"C:\Users\a?.txt",
            "C:\\Users\\a\0b.txt",
            r"C:\",
            "C:",
            r"\\server\share\",
            r"C:\Users\..\Windows",
            r"C:\Users\.\x.txt",
            r"C:\Users\..",
            &long,
        ] {
            let e = recyclable(bad).unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput, "{bad:?}");
            assert!(e.to_string().starts_with("Cari will not recycle"), "{e}");
            assert!(
                error_text(Lang::Ms, &e).starts_with("Cari tidak akan memindahkan"),
                "{}",
                error_text(Lang::Ms, &e)
            );
        }
    }
}
