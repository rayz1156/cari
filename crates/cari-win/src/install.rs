//! The installed copy of Cari, `<Program Files>\Cari\cari.exe` (spec
//! §7.11-1): where it is, whether an exe is it, and whether its folder is
//! one only administrators can change.

use std::io;
use std::path::{Path, PathBuf};

/// TrustedInstaller, the owner of Windows' own folders.
const TRUSTED_INSTALLER: &str = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";
/// BUILTIN\Administrators.
const ADMINISTRATORS: &str = "S-1-5-32-544";
/// LocalSystem.
const SYSTEM: &str = "S-1-5-18";
/// CREATOR OWNER: stands for whoever creates a child, so it grants nothing
/// on the folder itself when inherit-only.
const CREATOR_OWNER: &str = "S-1-3-0";

/// Rights that change a folder or what is in it: WRITE_DATA (add file),
/// APPEND_DATA (add folder), WRITE_EA, DELETE_CHILD, WRITE_ATTRIBUTES,
/// DELETE, WRITE_DAC, WRITE_OWNER, GENERIC_ALL, GENERIC_WRITE.
const WRITE_RIGHTS: u32 = 0x0000_0002
    | 0x0000_0004
    | 0x0000_0010
    | 0x0000_0040
    | 0x0000_0100
    | 0x0001_0000
    | 0x0004_0000
    | 0x0008_0000
    | 0x1000_0000
    | 0x4000_0000;

/// `<Program Files>\Cari\cari.exe`, with Program Files from
/// `SHGetKnownFolderPath(FOLDERID_ProgramFiles)`.
#[cfg(windows)]
pub fn installed_exe() -> io::Result<PathBuf> {
    Ok(sys::program_files()?.join("Cari").join("cari.exe"))
}

#[cfg(not(windows))]
pub fn installed_exe() -> io::Result<PathBuf> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Whether `exe` is the installed copy ([`installed_exe`]).
pub fn is_installed_copy(exe: &Path) -> bool {
    installed_exe().is_ok_and(|installed| is_same_file_path(exe, &installed))
}

/// Whether `a` and `b` name the same path: both made absolute, with 8.3
/// names expanded where the path exists, without a `\\?\` prefix or a
/// trailing separator, compared ignoring case.
pub fn is_same_file_path(a: &Path, b: &Path) -> bool {
    path_key(a) == path_key(b)
}

fn path_key(path: &Path) -> String {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let text = absolute.to_string_lossy().into_owned();
    #[cfg(windows)]
    let text = crate::sys::long_path(&text).unwrap_or(text);
    let plain = if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        text.strip_prefix(r"\\?\").unwrap_or(&text).to_string()
    };
    plain.trim_end_matches('\\').to_lowercase()
}

/// Whether the folder `dir` is one only administrators can change: no
/// reparse point, reached at its own path, owned by Administrators,
/// SYSTEM or TrustedInstaller, and [`dacl_allows_only_admins`]. A folder
/// that does not exist or cannot be read is an error.
#[cfg(windows)]
pub fn install_dir_is_protected(dir: &Path) -> io::Result<bool> {
    let sddl = crate::secure_dir::checked_owner_and_dacl(dir)?;
    let owner_ok = parse(&sddl)
        .and_then(|s| s.owner)
        .is_some_and(|o| [ADMINISTRATORS, SYSTEM, TRUSTED_INSTALLER].contains(&o.as_str()));
    Ok(owner_ok && dacl_allows_only_admins(&sddl))
}

#[cfg(not(windows))]
pub fn install_dir_is_protected(_dir: &Path) -> io::Result<bool> {
    Err(io::ErrorKind::Unsupported.into())
}

/// No allow ACE granting any of WRITE_DATA|APPEND_DATA|WRITE_EA|
/// WRITE_ATTRIBUTES|DELETE|DELETE_CHILD|WRITE_DAC|WRITE_OWNER|GENERIC_WRITE|
/// GENERIC_ALL (or FA/FW/GA/GW/WD/WO/SD/DC) to a SID other than
/// S-1-5-32-544, S-1-5-18, S-1-5-80-956008885-3418522649-1831038044-
/// 1853292631-2271478464, or S-1-3-0 when inherit-only. Unparsable → false.
///
/// `sddl` is a whole descriptor (`O:…G:…D:…`, any part may be missing)
/// or a bare DACL; a descriptor without a DACL is unparsable here.
pub fn dacl_allows_only_admins(sddl: &str) -> bool {
    let Some(sd) = parse(sddl) else {
        return false;
    };
    let Some(aces) = sd.dacl else {
        return false;
    };
    aces.iter().all(|ace| match ace.kind {
        AceKind::Deny => true, // takes rights away
        AceKind::Allow => {
            ace.mask & WRITE_RIGHTS == 0
                || [ADMINISTRATORS, SYSTEM, TRUSTED_INSTALLER].contains(&ace.sid.as_str())
                || (ace.sid == CREATOR_OWNER && ace.inherit_only)
        }
    })
}

#[derive(Debug, PartialEq)]
enum AceKind {
    Allow,
    Deny,
}

#[derive(Debug)]
struct Ace {
    kind: AceKind,
    inherit_only: bool,
    mask: u32,
    /// Full SID, aliases resolved, upper case.
    sid: String,
}

#[derive(Debug, Default)]
struct Descriptor {
    owner: Option<String>,
    dacl: Option<Vec<Ace>>,
}

/// Parses the owner and DACL of an SDDL string. `None` when any part
/// cannot be understood.
fn parse(sddl: &str) -> Option<Descriptor> {
    let mut sd = Descriptor::default();
    let mut rest = sddl.trim();
    while !rest.is_empty() {
        let (tag, body) = rest.split_at_checked(2)?;
        match tag {
            "O:" | "G:" => {
                let (sid, after) = take_sid(body)?;
                if tag == "O:" {
                    sd.owner = Some(sid);
                }
                rest = after;
            }
            "D:" => {
                let (aces, after) = take_acl(body)?;
                sd.dacl = Some(aces);
                rest = after;
            }
            // A SACL is the last section; its contents do not matter here.
            "S:" => break,
            _ => return None,
        }
    }
    Some(sd)
}

/// A SID (`S-1-…`) or a two-letter alias at the start of `text`, resolved.
fn take_sid(text: &str) -> Option<(String, &str)> {
    if text.starts_with("S-") || text.starts_with("s-") {
        let end = text[2..]
            .find(|c: char| !(c.is_ascii_digit() || c == '-'))
            .map_or(text.len(), |i| i + 2);
        let sid = text[..end].to_ascii_uppercase();
        return is_sid(&sid).then(|| (sid, &text[end..]));
    }
    let (alias, after) = text.split_at_checked(2)?;
    Some((alias_sid(alias)?.to_string(), after))
}

fn is_sid(sid: &str) -> bool {
    sid.strip_prefix("S-1-").is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .split('-')
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// The SIDs of the aliases a folder's descriptor commonly holds. An alias
/// not listed is unparsable (`None`).
fn alias_sid(alias: &str) -> Option<&'static str> {
    Some(match alias.to_ascii_uppercase().as_str() {
        "BA" => ADMINISTRATORS,
        "SY" => SYSTEM,
        "CO" => CREATOR_OWNER,
        "CG" => "S-1-3-1",
        "OW" => "S-1-3-4",
        "WD" => "S-1-1-0",
        "AU" => "S-1-5-11",
        "IU" => "S-1-5-4",
        "BU" => "S-1-5-32-545",
        "BG" => "S-1-5-32-546",
        "PU" => "S-1-5-32-547",
        "BO" => "S-1-5-32-551",
        "SO" => "S-1-5-32-549",
        "AC" => "S-1-15-2-1",
        "LS" => "S-1-5-19",
        "NS" => "S-1-5-20",
        "PS" => "S-1-5-10",
        "RC" => "S-1-5-12",
        "NU" => "S-1-5-2",
        "SU" => "S-1-5-6",
        "AN" => "S-1-5-7",
        "LA" | "LG" | "DA" | "DU" | "DG" | "DC" | "DD" | "CA" | "EA" | "SA" => {
            // Domain-relative: not a fixed SID, and never an admin here.
            "S-1-0-0"
        }
        _ => return None,
    })
}

/// The flags and ACEs of an ACL at the start of `text`, up to the next
/// section or the end.
fn take_acl(text: &str) -> Option<(Vec<Ace>, &str)> {
    let start = text.find(['(', 'S', 'O', 'G', 'D']).unwrap_or(text.len());
    // Flags are P, AI, AR, NO_ACCESS_CONTROL; a section tag ends them.
    let (flags, mut rest) = text.split_at(start);
    if !flags.chars().all(|c| matches!(c, 'P' | 'A' | 'I' | 'R')) {
        return None;
    }
    let mut aces = Vec::new();
    while let Some(body) = rest.strip_prefix('(') {
        let end = body.find(')')?;
        aces.push(parse_ace(&body[..end])?);
        rest = &body[end + 1..];
    }
    Some((aces, rest))
}

/// One ACE body, `type;flags;rights;object;inherit object;sid`.
fn parse_ace(ace: &str) -> Option<Ace> {
    let fields: Vec<&str> = ace.split(';').collect();
    let [kind, flags, rights, _, _, sid, ..] = fields[..] else {
        return None;
    };
    let kind = match kind.to_ascii_uppercase().as_str() {
        "A" | "OA" | "XA" | "ZA" => AceKind::Allow,
        "D" | "OD" | "XD" => AceKind::Deny,
        _ => return None,
    };
    let flags = flags.to_ascii_uppercase();
    if !flags.len().is_multiple_of(2) {
        return None;
    }
    let inherit_only = flags.as_bytes().chunks(2).any(|f| f == b"IO");
    let (sid, after) = take_sid(sid.trim())?;
    if !after.is_empty() {
        return None;
    }
    Some(Ace {
        kind,
        inherit_only,
        mask: rights_mask(rights)?,
        sid,
    })
}

/// The access mask of an SDDL rights field: a hex number or a run of
/// two-letter aliases. Anything else is `None`.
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
    for pair in rights.to_ascii_uppercase().as_bytes().chunks(2) {
        mask |= match pair {
            b"GA" => 0x1000_0000,
            b"GR" => 0x8000_0000,
            b"GW" => 0x4000_0000,
            b"GX" => 0x2000_0000,
            b"RC" => 0x0002_0000,
            b"SD" => 0x0001_0000,
            b"WD" => 0x0004_0000,
            b"WO" => 0x0008_0000,
            b"CC" => 0x0000_0001,
            b"DC" => 0x0000_0002,
            b"LC" => 0x0000_0004,
            b"SW" => 0x0000_0008,
            b"RP" => 0x0000_0010,
            b"WP" => 0x0000_0020,
            b"DT" => 0x0000_0040,
            b"LO" => 0x0000_0080,
            b"CR" => 0x0000_0100,
            b"FA" => 0x001f_01ff,
            b"FR" => 0x0012_0089,
            b"FW" => 0x0012_0116,
            b"FX" => 0x0012_00a0,
            _ => return None,
        };
    }
    Some(mask)
}

#[cfg(windows)]
mod sys {
    use std::io;
    use std::path::PathBuf;

    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath};

    /// `FOLDERID_ProgramFiles` (the 64-bit one for a 64-bit process).
    pub(super) fn program_files() -> io::Result<PathBuf> {
        let mut path: *mut u16 = std::ptr::null_mut();
        // SAFETY: the GUID is a static; a null token means this user; `path`
        // is a valid out pointer, freed below with CoTaskMemFree on every
        // path (the call sets it even when it fails).
        let hr = unsafe {
            SHGetKnownFolderPath(&FOLDERID_ProgramFiles, 0, std::ptr::null_mut(), &mut path)
        };
        let text = if hr >= 0 && !path.is_null() {
            let mut len = 0;
            // SAFETY: on success `path` is a NUL-terminated string.
            while unsafe { *path.add(len) } != 0 {
                len += 1;
            }
            // SAFETY: the first `len` units were just read.
            Some(String::from_utf16_lossy(unsafe {
                std::slice::from_raw_parts(path, len)
            }))
        } else {
            None
        };
        // SAFETY: allocated by the shell with the COM allocator (or null).
        unsafe { CoTaskMemFree(path.cast()) };
        match text {
            Some(t) if !t.is_empty() => Ok(PathBuf::from(t)),
            _ => Err(io::Error::from_raw_os_error(hr)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `(Get-Acl $env:ProgramFiles).Sddl` on Windows 11 24H2.
    const PROGRAM_FILES: &str = "O:S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464G:S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464D:P(A;OICIIO;GA;;;CO)(A;OICIIO;GA;;;SY)(A;;0x1301bf;;;SY)(A;OICIIO;GA;;;BA)(A;;0x1301bf;;;BA)(A;OICIIO;GXGR;;;BU)(A;;0x1200a9;;;BU)(A;CIIO;GA;;;S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464)(A;;FA;;;S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464)(A;;0x1200a9;;;AC)(A;OICIIO;GXGR;;;AC)(A;;0x1200a9;;;S-1-15-2-2)(A;OICIIO;GXGR;;;S-1-15-2-2)";

    #[test]
    fn dacl_cases() {
        assert!(dacl_allows_only_admins(PROGRAM_FILES));
        assert!(!dacl_allows_only_admins(&format!(
            "{PROGRAM_FILES}(A;OICI;FA;;;BU)"
        )));
        assert!(dacl_allows_only_admins(&format!(
            "{PROGRAM_FILES}(A;OICI;0x1200a9;;;BU)"
        )));
        assert!(dacl_allows_only_admins(&format!(
            "{PROGRAM_FILES}(A;OICIIO;FA;;;CO)"
        )));
        for garbage in ["", "garbage", "D:P(A;;FA;;;SY", "D:P(A;;ZZ;;;BU)", "O:BA"] {
            assert!(!dacl_allows_only_admins(garbage), "{garbage:?}");
        }
    }

    #[test]
    fn dacl_refuses_every_write_right_to_users() {
        for rights in [
            "FA",
            "FW",
            "GA",
            "GW",
            "WD",
            "WO",
            "SD",
            "DC",
            "LC",
            "0x2",
            "0x4",
            "0x10",
            "0x40",
            "0x100",
            "0x10000",
            "0x40000",
            "0x80000",
            "0x10000000",
            "0x40000000",
        ] {
            let sddl = format!("O:BAD:P(A;;FA;;;SY)(A;;{rights};;;BU)");
            assert!(!dacl_allows_only_admins(&sddl), "{sddl}");
            // Inherit-only still grants it to new children.
            let sddl = format!("O:BAD:P(A;OICIIO;{rights};;;AU)");
            assert!(!dacl_allows_only_admins(&sddl), "{sddl}");
        }
        // CREATOR OWNER on the folder itself, a deny entry, a read entry.
        assert!(!dacl_allows_only_admins("D:(A;;FA;;;CO)"));
        assert!(dacl_allows_only_admins("D:(D;;FA;;;WD)(A;;FRFX;;;WD)"));
        assert!(dacl_allows_only_admins(
            "O:BAD:AI(A;OICIID;FA;;;SY)(A;OICIID;FA;;;BA)(A;OICIID;0x1200a9;;;BU)(A;OICIIOID;GA;;;CO)"
        ));
    }

    #[test]
    fn owner_is_parsed() {
        let sd = parse(PROGRAM_FILES).unwrap();
        assert_eq!(sd.owner.as_deref(), Some(TRUSTED_INSTALLER));
        assert_eq!(
            parse("O:BAG:SYD:P").unwrap().owner.as_deref(),
            Some(ADMINISTRATORS)
        );
        assert!(parse("O:XYD:P").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn installed_exe_is_under_program_files() {
        let exe = installed_exe().unwrap();
        assert!(exe.ends_with(r"Cari\cari.exe"), "{}", exe.display());
        let program_files = std::env::var("ProgramFiles").unwrap();
        let grandparent = exe.parent().and_then(Path::parent).unwrap();
        assert!(
            grandparent
                .to_string_lossy()
                .eq_ignore_ascii_case(&program_files),
            "{}",
            grandparent.display()
        );
        assert!(is_installed_copy(&exe));
        assert!(is_installed_copy(Path::new(
            &exe.to_string_lossy().to_uppercase()
        )));
        assert!(!is_installed_copy(&std::env::current_exe().unwrap()));
    }

    #[cfg(windows)]
    #[test]
    fn is_installed_copy_ignores_case_and_8dot3() {
        use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;
        let dir =
            std::env::temp_dir().join(format!("cari long folder name {}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cari with a long name.exe");
        std::fs::write(&file, b"x").unwrap();
        let wide: Vec<u16> = file.to_string_lossy().encode_utf16().chain([0]).collect();
        let mut buf = vec![0u16; 1024];
        // SAFETY: `wide` is NUL-terminated and `buf.len()` is its capacity.
        let len = unsafe { GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) }
            as usize;
        assert!(len > 0 && len < buf.len(), "{}", io::Error::last_os_error());
        let short = PathBuf::from(String::from_utf16_lossy(&buf[..len]));
        let upper = PathBuf::from(file.to_string_lossy().to_uppercase());
        let verbatim = PathBuf::from(format!(r"\\?\{}", file.display()));
        assert!(is_same_file_path(&upper, &file));
        assert!(is_same_file_path(&verbatim, &file));
        assert!(is_same_file_path(&short, &file), "{}", short.display());
        assert!(!is_same_file_path(&dir.join("other.exe"), &file));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn a_missing_install_dir_is_an_error() {
        let dir = std::env::temp_dir().join(format!("cari-no-such-dir-{}", std::process::id()));
        assert!(install_dir_is_protected(&dir).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn a_user_folder_is_not_protected() {
        let dir = std::env::temp_dir().join(format!("cari-install-check-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let r = install_dir_is_protected(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!r.unwrap());
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "needs an elevated terminal"]
    fn fresh_install_dir_is_protected() {
        let program_files = installed_exe()
            .unwrap()
            .parent()
            .and_then(Path::parent)
            .unwrap()
            .to_path_buf();
        let dir = program_files.join(format!("CariTest-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let r = install_dir_is_protected(&dir);
        std::fs::remove_dir(&dir).unwrap();
        assert!(r.unwrap());
    }
}
