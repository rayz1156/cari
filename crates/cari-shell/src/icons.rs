//! File icons from the shell, per extension.

use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits,
    GetObjectW, HBITMAP, HGDIOBJ, ReleaseDC,
};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::UI::Shell::{
    SHFILEINFOW, SHGFI_ICON, SHGFI_SMALLICON, SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW,
};
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};
use windows::core::PCWSTR;

use crate::{Ole, wide};

/// The longest extension asked about; longer ones get the plain file icon.
const MAX_EXT: usize = 32;

/// The shell's small icon for files with extension `ext` (without the
/// dot; empty for none), or for a folder, as (width, height, RGBA with
/// straight alpha). The size is the system's small icon size: 16×16 at
/// 100 % scaling, more on a high-DPI screen in a DPI-aware process.
/// `None` when the shell has no icon for it.
pub fn icon_rgba(ext: &str, is_dir: bool) -> Option<(u32, u32, Vec<u8>)> {
    let _ole = Ole::init().ok()?;
    let ext = if ext.len() > MAX_EXT || ext.contains(['\\', '/', '\0']) {
        ""
    } else {
        ext
    };
    // A made-up name: with SHGFI_USEFILEATTRIBUTES the shell never looks
    // at the disk, only at the name and the attributes.
    let (name, attrs) = if is_dir {
        ("folder".to_string(), FILE_ATTRIBUTE_DIRECTORY)
    } else if ext.is_empty() {
        ("file".to_string(), FILE_ATTRIBUTE_NORMAL)
    } else {
        (format!("file.{ext}"), FILE_ATTRIBUTE_NORMAL)
    };
    let name = wide(&name);
    let mut info = SHFILEINFOW::default();
    let _icons = crate::shell_icons();
    // SAFETY: `name` is NUL-terminated and `info` is a valid SHFILEINFOW of
    // the size given; the icon it returns is destroyed below.
    let ok = unsafe {
        SHGetFileInfoW(
            PCWSTR(name.as_ptr()),
            attrs,
            Some(&mut info),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
        )
    };
    if ok == 0 || info.hIcon.is_invalid() {
        return None;
    }
    let pixels = icon_pixels(info.hIcon);
    // SAFETY: the shell made this icon for us.
    let _ = unsafe { DestroyIcon(info.hIcon) };
    pixels
}

/// The pixels of `icon` as RGBA.
fn icon_pixels(icon: HICON) -> Option<(u32, u32, Vec<u8>)> {
    let mut ii = ICONINFO::default();
    // SAFETY: `ii` is filled with two bitmaps that are ours to delete.
    unsafe { GetIconInfo(icon, &mut ii) }.ok()?;
    let bitmaps = Bitmaps([ii.hbmColor, ii.hbmMask]);
    if ii.hbmColor.is_invalid() {
        // A monochrome icon: rare for file types; the caller falls back.
        return None;
    }
    let (w, h) = bitmap_size(ii.hbmColor)?;
    let mut rgba = dib_bits(ii.hbmColor, w, h)?;
    if rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 0) {
        // No alpha channel: the mask says what is transparent (1 = clear).
        let mask = dib_bits(ii.hbmMask, w, h)?;
        for (p, m) in rgba
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(mask.as_chunks::<4>().0)
        {
            p[3] = if m[0] == 0 { 255 } else { 0 };
        }
    }
    // BGRA → RGBA.
    for p in rgba.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    drop(bitmaps);
    Some((w, h, rgba))
}

fn bitmap_size(bmp: HBITMAP) -> Option<(u32, u32)> {
    let mut b = BITMAP::default();
    // SAFETY: `b` is a BITMAP of the size given.
    let n = unsafe {
        GetObjectW(
            HGDIOBJ(bmp.0),
            size_of::<BITMAP>() as i32,
            Some(&mut b as *mut BITMAP as *mut _),
        )
    };
    let w = u32::try_from(b.bmWidth).ok()?;
    let h = u32::try_from(b.bmHeight).ok()?;
    (n != 0 && w > 0 && h > 0 && w <= 256 && h <= 256).then_some((w, h))
}

/// The bitmap's pixels as 32-bit BGRA, top row first.
fn dib_bits(bmp: HBITMAP, w: u32, h: u32) -> Option<Vec<u8>> {
    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            // Negative: top-down rows.
            biHeight: -(h as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut out = vec![0u8; (w * h * 4) as usize];
    // SAFETY: `out` holds h rows of w 32-bit pixels, as `bmi` describes;
    // the screen DC is released below.
    unsafe {
        let dc = GetDC(None);
        let lines = GetDIBits(
            dc,
            bmp,
            0,
            h,
            Some(out.as_mut_ptr() as *mut _),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        ReleaseDC(None, dc);
        (lines == h as i32).then_some(out)
    }
}

/// GDI bitmaps deleted on drop.
struct Bitmaps([HBITMAP; 2]);

impl Drop for Bitmaps {
    fn drop(&mut self) {
        for b in self.0 {
            if !b.is_invalid() {
                // SAFETY: ours, from GetIconInfo.
                let _ = unsafe { DeleteObject(HGDIOBJ(b.0)) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_for_txt_is_16x16() {
        let (w, h, rgba) = icon_rgba("txt", false).expect("an icon for .txt");
        assert_eq!((w, h), (16, 16));
        assert_eq!(rgba.len(), 16 * 16 * 4);
        assert!(
            rgba.as_chunks::<4>().0.iter().any(|p| p[3] != 0),
            "not all transparent"
        );
        let (w, h, _) = icon_rgba("", true).expect("a folder icon");
        assert_eq!((w, h), (16, 16));
        assert!(icon_rgba("", false).is_some(), "a file with no extension");
    }
}
