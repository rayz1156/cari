//! Windows-specific helpers: elevation, user profiles, UI language.

use cari_core::i18n::Lang;

/// Primary language id of Malay, in any country.
const LANG_MALAY: u16 = 0x3E;

/// Whether this process runs with an elevated (administrator) token.
///
/// Any failure to read the token counts as not elevated.
#[cfg(windows)]
pub fn is_elevated() -> bool {
    sys::token_elevation().unwrap_or(false)
}

#[cfg(not(windows))]
pub fn is_elevated() -> bool {
    false
}

/// The SID of the user this process runs as, e.g. `S-1-5-21-…-1001`.
#[cfg(windows)]
pub fn current_user_sid() -> std::io::Result<String> {
    sys::token_user_sid()
}

#[cfg(not(windows))]
pub fn current_user_sid() -> std::io::Result<String> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// `(SID, profile folder)` of every profile Windows knows of. The folder is
/// empty if it cannot be read; the list is empty if the registry cannot be.
#[cfg(windows)]
fn profile_list() -> Vec<(String, String)> {
    sys::profile_list()
}

#[cfg(not(windows))]
fn profile_list() -> Vec<(String, String)> {
    Vec::new()
}

/// The profile folders of every user but `current_sid`, on any drive:
/// lowercased, without a trailing backslash, sorted.
pub fn other_profile_dirs(current_sid: &str) -> Vec<String> {
    other_dirs(current_sid, &profile_list())
}

/// The folders to hide from the user `current_sid` on the volume mounted at
/// `root` (e.g. `C:\`), for `cari_core::privacy::hidden_subtrees`: other
/// users' profiles and recycle bins, `System Volume Information` and the
/// offline files cache.
pub fn default_hidden_prefixes(root: &str, current_sid: &str) -> Vec<String> {
    hidden_prefixes_from(root, current_sid, &profile_list())
}

/// Whether the ProfileList key `key` belongs to `sid`. Windows renames the
/// key of a profile it failed to load to `<sid>.bak`.
fn is_same_user(key: &str, sid: &str) -> bool {
    key_sid(key).eq_ignore_ascii_case(sid)
}

/// The SID of a ProfileList key, lowercased.
fn key_sid(key: &str) -> String {
    let lower = key.to_ascii_lowercase();
    match lower.strip_suffix(".bak") {
        Some(sid) => sid.to_string(),
        None => lower,
    }
}

fn folded(path: &str) -> String {
    path.to_lowercase().trim_end_matches('\\').to_string()
}

fn other_dirs(current_sid: &str, profiles: &[(String, String)]) -> Vec<String> {
    let of = |mine: bool| {
        profiles
            .iter()
            .filter(move |(key, _)| is_same_user(key, current_sid) == mine)
            .map(|(_, path)| folded(path))
            .filter(|path| !path.is_empty())
    };
    // Never hide the user's own folder, even if another key names it too.
    let own: Vec<String> = of(true).collect();
    let mut dirs: Vec<String> = of(false).filter(|d| !own.contains(d)).collect();
    dirs.sort_unstable();
    dirs.dedup();
    dirs
}

/// `default_hidden_prefixes` for a given `(SID, profile folder)` list.
fn hidden_prefixes_from(
    root: &str,
    current_sid: &str,
    profiles: &[(String, String)],
) -> Vec<String> {
    let root = folded(root);
    let under_root = format!("{root}\\");
    let mut out = other_dirs(current_sid, profiles);
    out.retain(|dir| dir.starts_with(&under_root));
    out.extend(
        profiles
            .iter()
            .filter(|(key, _)| !is_same_user(key, current_sid))
            .map(|(key, _)| format!("{root}\\$recycle.bin\\{}", key_sid(key))),
    );
    out.push(format!("{root}\\system volume information"));
    out.push(format!("{root}\\windows\\csc"));
    out.sort_unstable();
    out.dedup();
    out
}

/// The display language: `CARI_LANG` (`ms` or `en`) if set, else Malay when
/// the Windows UI language is Malay, else English.
pub fn ui_lang() -> Lang {
    #[cfg(windows)]
    let langid = sys::ui_langid();
    #[cfg(not(windows))]
    let langid = 0;
    let env = std::env::var_os("CARI_LANG");
    lang_from(env.as_deref().and_then(|v| v.to_str()), langid)
}

fn lang_from(env: Option<&str>, langid: u16) -> Lang {
    match env {
        Some(v) if v.eq_ignore_ascii_case("ms") => Lang::Ms,
        Some(v) if v.eq_ignore_ascii_case("en") => Lang::En,
        // The low 10 bits of a LANGID are the primary language.
        _ if langid & 0x3FF == LANG_MALAY => Lang::Ms,
        _ => Lang::En,
    }
}

/// Safe wrappers around the Win32 calls.
#[cfg(windows)]
mod sys {
    use std::io;

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_MORE_DATA, ERROR_SUCCESS, HANDLE, LocalFree,
    };
    use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{
        GetTokenInformation, PSID, TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenUser,
    };
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW, RegGetValueW,
        RegOpenKeyExW,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    const PROFILE_LIST: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList";

    /// Closes the token handle on every path.
    struct Token(HANDLE);

    impl Token {
        /// The token of this process, open for queries.
        fn current() -> io::Result<Token> {
            let mut raw: HANDLE = std::ptr::null_mut();
            // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no
            // closing; `raw` is a valid out pointer.
            if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Token(raw))
        }
    }

    impl Drop for Token {
        fn drop(&mut self) {
            // SAFETY: the handle came from a successful OpenProcessToken and is
            // closed exactly once.
            unsafe { CloseHandle(self.0) };
        }
    }

    pub(crate) fn token_elevation() -> io::Result<bool> {
        let token = Token::current()?;
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut returned = 0u32;
        // SAFETY: the buffer is a TOKEN_ELEVATION and its exact size is passed.
        let ok = unsafe {
            GetTokenInformation(
                token.0,
                TokenElevation,
                (&raw mut elevation).cast(),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut returned,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(elevation.TokenIsElevated != 0)
    }

    pub(crate) fn token_user_sid() -> io::Result<String> {
        let token = Token::current()?;
        let mut size = 0u32;
        // SAFETY: a null buffer of length 0 only asks for the size.
        unsafe { GetTokenInformation(token.0, TokenUser, std::ptr::null_mut(), 0, &mut size) };
        if (size as usize) < size_of::<TOKEN_USER>() {
            return Err(io::Error::last_os_error());
        }
        // u64 elements keep the buffer aligned for TOKEN_USER.
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        // SAFETY: the buffer holds at least `size` writable bytes.
        let ok = unsafe {
            GetTokenInformation(token.0, TokenUser, buf.as_mut_ptr().cast(), size, &mut size)
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the call succeeded, so the buffer starts with a TOKEN_USER
        // whose SID points into the same buffer, which outlives this use.
        let sid = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        sid_to_string(sid)
    }

    /// Frees a `LocalAlloc` block on every path.
    struct LocalMem(*mut u16);

    impl Drop for LocalMem {
        fn drop(&mut self) {
            // SAFETY: the block was allocated by the system with LocalAlloc and
            // is freed exactly once.
            unsafe { LocalFree(self.0.cast()) };
        }
    }

    fn sid_to_string(sid: PSID) -> io::Result<String> {
        let mut raw: *mut u16 = std::ptr::null_mut();
        // SAFETY: `sid` is a valid SID and `raw` a valid out pointer.
        if unsafe { ConvertSidToStringSidW(sid, &mut raw) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let text = LocalMem(raw);
        let mut len = 0;
        // SAFETY: the returned string is NUL-terminated.
        while unsafe { *text.0.add(len) } != 0 {
            len += 1;
        }
        // SAFETY: the first `len` units were just read.
        Ok(String::from_utf16_lossy(unsafe {
            std::slice::from_raw_parts(text.0, len)
        }))
    }

    /// Closes the registry key on every path.
    struct Key(HKEY);

    impl Drop for Key {
        fn drop(&mut self) {
            // SAFETY: the key came from a successful RegOpenKeyExW and is closed
            // exactly once.
            unsafe { RegCloseKey(self.0) };
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    /// `(SID, profile folder)` for every subkey of ProfileList; the folder is
    /// empty if it cannot be read.
    pub(crate) fn profile_list() -> Vec<(String, String)> {
        let path = wide(PROFILE_LIST);
        let mut raw: HKEY = std::ptr::null_mut();
        // SAFETY: `path` is NUL-terminated and `raw` a valid out pointer.
        let status =
            unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, KEY_READ, &mut raw) };
        if status != ERROR_SUCCESS {
            return Vec::new();
        }
        let key = Key(raw);

        let mut out = Vec::new();
        for index in 0.. {
            // Key names are at most 255 characters.
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            // SAFETY: `len` is the capacity of `name`; the unused out parameters
            // may be null.
            let status = unsafe {
                RegEnumKeyExW(
                    key.0,
                    index,
                    name.as_mut_ptr(),
                    &mut len,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            match status {
                ERROR_SUCCESS => {}
                ERROR_MORE_DATA => continue,
                // ERROR_NO_MORE_ITEMS, or a failure that would repeat.
                _ => break,
            }
            let sid = String::from_utf16_lossy(&name[..len as usize]);
            let folder = string_value(&key, &sid, "ProfileImagePath").unwrap_or_default();
            out.push((sid, folder));
        }
        out
    }

    /// A string value of a subkey. `REG_EXPAND_SZ` values come back with their
    /// environment variables expanded.
    fn string_value(key: &Key, subkey: &str, value: &str) -> Option<String> {
        let (subkey, value) = (wide(subkey), wide(value));
        let mut buf = vec![0u16; 260];
        // The value may grow between calls, so retry a few times only.
        for _ in 0..4 {
            let mut bytes = (buf.len() * 2) as u32;
            // SAFETY: both names are NUL-terminated and `bytes` is the size of
            // `buf`.
            let status = unsafe {
                RegGetValueW(
                    key.0,
                    subkey.as_ptr(),
                    value.as_ptr(),
                    // Without RRF_NOEXPAND an expandable string is expanded and
                    // passes this restriction.
                    RRF_RT_REG_SZ,
                    std::ptr::null_mut(),
                    buf.as_mut_ptr().cast(),
                    &mut bytes,
                )
            };
            match status {
                ERROR_SUCCESS => {
                    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                    return Some(String::from_utf16_lossy(&buf[..end]));
                }
                ERROR_MORE_DATA => {
                    let wanted = (bytes as usize).div_ceil(2);
                    buf.resize(wanted.max(buf.len() * 2), 0);
                }
                _ => return None,
            }
        }
        None
    }

    /// The LANGID of the Windows user interface.
    pub(crate) fn ui_langid() -> u16 {
        // SAFETY: takes no arguments and cannot fail.
        unsafe { GetUserDefaultUILanguage() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: &str = "S-1-5-21-1-2-3-1001";
    const OTHER: &str = "S-1-5-21-1-2-3-1002";

    fn profiles(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter().map(|(s, p)| (s.to_string(), p.to_string())).collect()
    }

    #[test]
    fn prefixes_hide_other_users_and_system_folders() {
        let list = profiles(&[
            (ME, r"c:\users\ali"),
            (OTHER, "C:\\Users\\Élise\\"),
            ("S-1-5-21-1-2-3-1003", r"d:\users\abu"),
            ("S-1-5-21-1-2-3-1004", ""),
        ]);
        assert_eq!(
            hidden_prefixes_from("C:\\", ME, &list),
            [
                r"c:\$recycle.bin\s-1-5-21-1-2-3-1002",
                r"c:\$recycle.bin\s-1-5-21-1-2-3-1003",
                r"c:\$recycle.bin\s-1-5-21-1-2-3-1004",
                r"c:\system volume information",
                r"c:\users\élise",
                r"c:\windows\csc",
            ]
        );
    }

    #[test]
    fn current_user_is_never_hidden() {
        // A damaged profile leaves a second "<sid>.bak" key, and two keys
        // may name the same folder.
        let bak = format!("{ME}.bak");
        let list = profiles(&[
            (ME, r"c:\users\temp"),
            (&bak, r"c:\users\ali"),
            (OTHER, r"c:\users\temp"),
        ]);
        let out = hidden_prefixes_from("C:\\", &ME.to_lowercase(), &list);
        assert_eq!(
            out,
            [
                r"c:\$recycle.bin\s-1-5-21-1-2-3-1002",
                r"c:\system volume information",
                r"c:\windows\csc",
            ]
        );
    }

    #[test]
    fn language_choice() {
        const MALAY: u16 = 0x043E;
        const ENGLISH: u16 = 0x0409;
        assert_eq!(lang_from(Some("ms"), ENGLISH), Lang::Ms);
        assert_eq!(lang_from(Some("MS"), ENGLISH), Lang::Ms);
        assert_eq!(lang_from(Some("En"), MALAY), Lang::En);
        assert_eq!(lang_from(None, MALAY), Lang::Ms);
        assert_eq!(lang_from(None, 0x083E), Lang::Ms);
        assert_eq!(lang_from(None, ENGLISH), Lang::En);
        assert_eq!(lang_from(Some("fr"), MALAY), Lang::Ms);
        assert_eq!(lang_from(Some(""), ENGLISH), Lang::En);
    }

    #[cfg(windows)]
    #[test]
    fn current_sid_is_a_user_sid() {
        let sid = current_user_sid().expect("token user");
        assert!(sid.starts_with("S-1-5-"), "{sid}");
    }

    #[cfg(windows)]
    #[test]
    fn profile_list_is_read_expanded_and_lowercased() {
        // No such SID, so every profile counts as another user's. The
        // LocalSystem path is stored as REG_EXPAND_SZ "%systemroot%\\...".
        let dirs = other_profile_dirs("S-0-0");
        assert!(
            dirs.iter().any(|d| d.ends_with(r"\config\systemprofile")),
            "{dirs:?}"
        );
        assert!(dirs.iter().all(|d| !d.contains('%') && !d.ends_with('\\') && *d == d.to_lowercase()));
        assert!(dirs.is_sorted() && dirs.windows(2).all(|w| w[0] != w[1]));
        let mine = current_user_sid().expect("token user");
        assert!(other_profile_dirs(&mine).len() < dirs.len());
    }
}
