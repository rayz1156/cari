//! Small Win32 calls for the window: a message box and a per-user
//! registry value.

use std::io;

use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Shows `text` in an error message box titled `title`, with no owner
/// window, and waits until it is closed.
pub fn error_box(title: &str, text: &str) -> io::Result<()> {
    let text = wide(text);
    let title = wide(title);
    // SAFETY: both strings are NUL-terminated and outlive the call; a null
    // owner is allowed.
    let r = unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        )
    };
    if r == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// The DWORD `value` under `HKEY_CURRENT_USER\key`.
pub fn user_dword(key: &str, value: &str) -> io::Result<u32> {
    let key = wide(key);
    let value = wide(value);
    let mut data: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: both strings are NUL-terminated; `data` is a u32 whose size
    // is passed in `size`; the type pointer may be null.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&raw mut data).cast(),
            &mut size,
        )
    };
    if status == ERROR_SUCCESS {
        Ok(data)
    } else {
        Err(io::Error::from_raw_os_error(status as i32))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_value_is_an_error_and_a_present_one_reads() {
        let e = user_dword(r"Software\Cari-no-such-key-for-tests", "Nothing").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
        // Present on every Windows: the console's default setting.
        assert!(
            user_dword(r"Console", "QuickEdit").is_ok()
                || user_dword(r"Console", "FontSize").is_ok()
        );
    }
}
