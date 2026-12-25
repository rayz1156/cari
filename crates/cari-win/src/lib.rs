//! Windows-specific helpers: elevation, user profiles, UI language.

#[cfg(windows)]
pub mod device;
pub mod install;
pub mod secure_dir;
pub mod session;
#[cfg(windows)]
pub mod ui;
#[cfg(windows)]
pub mod userfile;

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use cari_core::i18n::Lang;

/// Children of `Users` that belong to no single user.
const SHARED_USERS_FOLDERS: [&str; 4] = ["public", "default", "default user", "all users"];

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

/// The SID of the user that process `pid` runs as, from its token.
#[cfg(windows)]
pub fn process_user_sid(pid: u32) -> std::io::Result<String> {
    sys::process_user_sid(pid)
}

#[cfg(not(windows))]
pub fn process_user_sid(_pid: u32) -> std::io::Result<String> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Whether process `pid` is still running. One that may not be opened
/// (access denied), or whose wait fails, counts as running: only a process
/// seen to exit is dead.
#[cfg(windows)]
pub fn process_alive(pid: u32) -> bool {
    sys::process_alive(pid)
}

/// Not known off Windows, so nothing is taken for dead.
#[cfg(not(windows))]
pub fn process_alive(_pid: u32) -> bool {
    true
}

/// The user SID of the client at the other end of the server end `pipe`
/// of a named pipe, from its own token: the server thread impersonates the
/// client (`ImpersonateNamedPipeClient`), reads the thread's token and
/// reverts. Unlike asking for the client's process id, this names the
/// account that opened the pipe even when the process is gone or its id
/// was reused.
#[cfg(windows)]
pub fn pipe_client_sid(pipe: std::os::windows::io::RawHandle) -> std::io::Result<String> {
    sys::pipe_client_sid(pipe as _)
}

/// The full Win32 path of the executable of process `pid`.
#[cfg(windows)]
pub fn process_image_path(pid: u32) -> std::io::Result<std::path::PathBuf> {
    sys::process_image_path(pid)
}

#[cfg(not(windows))]
pub fn process_image_path(_pid: u32) -> std::io::Result<std::path::PathBuf> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// `(SID, profile folder)` of every profile Windows knows of, and whether the
/// registry was enumerated in full. A folder that cannot be read is empty; a
/// folder with 8.3 names is listed in both forms.
#[cfg(windows)]
fn profile_list() -> (Vec<(String, String)>, bool) {
    let (entries, complete) = sys::profile_list();
    let entries = entries
        .into_iter()
        .flat_map(|(sid, path)| {
            with_long_form(path, sys::long_path)
                .into_iter()
                .map(move |p| (sid.clone(), p))
        })
        .collect();
    (entries, complete)
}

#[cfg(not(windows))]
fn profile_list() -> (Vec<(String, String)>, bool) {
    (Vec::new(), false)
}

/// `path`, and its long form too if it holds 8.3 names.
fn with_long_form(path: String, long: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let expanded = if path.contains('~') {
        long(&path)
    } else {
        None
    };
    let mut forms = vec![path];
    forms.extend(expanded.filter(|l| *l != forms[0]));
    forms
}

/// The profile folders of every user but `current_sid`, on any drive:
/// lowercased, without a trailing backslash, sorted.
pub fn other_profile_dirs(current_sid: &str) -> Vec<String> {
    other_dirs(current_sid, &profile_list().0)
}

/// What to hide from the user `current_sid` on the volume mounted at `root`
/// (e.g. `C:\`): other users' profiles and recycle bins,
/// `System Volume Information` and the offline files cache. On the system
/// drive every other folder in `<root>Users` is hidden too. The user's own
/// profile and bin are never hidden.
///
/// When ProfileList cannot be read in full ([`HiddenPaths::incomplete`]), a
/// profile kept outside `<root>Users` may be unknown, so every top-level
/// folder of `root` that holds an `NTUSER.DAT` (or may: it cannot be
/// checked) is hidden too, except the user's own.
///
/// Reads the registry and lists a few folders, so call it once per volume,
/// not per search. A folder that exists but cannot be listed is hidden
/// whole.
pub fn default_hidden_prefixes(root: &str, current_sid: &str) -> HiddenPaths {
    let (profiles, complete) = profile_list();
    let profiles = if complete {
        Ok(profiles)
    } else {
        Err(profiles)
    };
    default_hidden_prefixes_with(root, current_sid, profiles)
}

/// ProfileList as `(SID key, profile folder)` pairs.
pub type ProfileEntries = Vec<(String, String)>;

/// [`default_hidden_prefixes`] with ProfileList given: `Ok` with every
/// `(SID, profile folder)` entry, or `Err` with those read before the
/// enumeration failed.
pub fn default_hidden_prefixes_with(
    root: &str,
    current_sid: &str,
    profile_list: Result<ProfileEntries, ProfileEntries>,
) -> HiddenPaths {
    // USERPROFILE describes this process, so it says nothing about the
    // folder of any other SID.
    let is_me = current_user_sid().is_ok_and(|me| me.eq_ignore_ascii_case(current_sid));
    let (profiles, enumeration_failed) = match profile_list {
        Ok(profiles) => (profiles, false),
        Err(profiles) => (profiles, true),
    };
    let own_profile = std::env::var_os("USERPROFILE")
        .filter(|_| is_me)
        .map(|p| p.to_string_lossy().into_owned());
    let machine = Machine {
        profiles,
        recycle_bins: list(&Path::new(root).join("$Recycle.Bin")),
        users: list(&Path::new(root).join("Users")),
        own_profile,
        enumeration_failed,
        system_drive: system_drive(),
    };
    let on_system_drive = machine
        .system_drive
        .as_deref()
        .is_none_or(|drive| folded(drive) == folded(root));
    let mut p = hidden_prefixes_from(root, current_sid, &machine);
    if p.incomplete {
        // Plan 1 Task 14 carry: the indexer serves other users, so it must
        // fail closed when a profile outside `Users` may be unknown. On the
        // system drive every other folder in `Users` is hidden already.
        let found = cached_hive_folders(Path::new(root), !on_system_drive, Instant::now());
        p.hide
            .extend(found.into_iter().filter(|dir| !p.allow.contains(dir)));
        p.hide.sort_unstable();
        p.hide.dedup();
    }
    p
}

/// How long a [`profile_hive_folders`] result is reused.
const HIVE_SCAN_TTL: Duration = Duration::from_secs(60);

/// A scan of one root, with what it was made from.
struct HiveScan {
    at: Instant,
    with_users: bool,
    /// Last-write times of the root and of its `Users`: a folder added or
    /// removed there changes them, and the scan is made again.
    stamps: (Option<SystemTime>, Option<SystemTime>),
    found: Vec<String>,
}

fn dir_stamp(dir: &Path) -> Option<SystemTime> {
    std::fs::metadata(dir).and_then(|m| m.modified()).ok()
}

/// [`profile_hive_folders`], reused per root for [`HIVE_SCAN_TTL`] while the
/// root's and its `Users` folder's listings stay the same. The result does
/// not depend on the user, so it is shared by every SID.
fn cached_hive_folders(root: &Path, with_users: bool, now: Instant) -> Vec<String> {
    static CACHE: Mutex<Option<HashMap<String, HiveScan>>> = Mutex::new(None);
    let key = folded(&root.to_string_lossy());
    let stamps = (dir_stamp(root), dir_stamp(&root.join("Users")));
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    let cache = cache.get_or_insert_with(HashMap::new);
    if let Some(scan) = cache.get(&key)
        && scan.with_users == with_users
        && scan.stamps == stamps
        && now.saturating_duration_since(scan.at) < HIVE_SCAN_TTL
    {
        return scan.found.clone();
    }
    let found = profile_hive_folders(root, with_users);
    cache.insert(
        key,
        HiveScan {
            at: now,
            with_users,
            stamps,
            found: found.clone(),
        },
    );
    found
}

/// The folders (folded) that may be someone's profile: they hold
/// `NTUSER.DAT`, or whether they do cannot be told. Looks at the top-level
/// folders of `root` and, with `with_users`, at those of `<root>Users`. A
/// folder that cannot be listed is returned itself (for `root`: the whole
/// root), so that only the user's own folders stay visible.
fn profile_hive_folders(root: &Path, with_users: bool) -> Vec<String> {
    let mut out = Vec::new();
    hive_children(root, &mut out);
    let users = root.join("Users");
    if with_users && users.is_dir() {
        hive_children(&users, &mut out);
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Adds the folders in `dir` that may hold a profile to `out`, or `dir`
/// itself when it cannot be listed.
fn hive_children(dir: &Path, out: &mut Vec<String>) {
    let whole = |out: &mut Vec<String>| out.push(folded(&dir.to_string_lossy()));
    let Ok(entries) = std::fs::read_dir(dir) else {
        return whole(out);
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return whole(out);
        };
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let child = entry.path();
        let maybe_profile = match std::fs::symlink_metadata(child.join("NTUSER.DAT")) {
            Ok(_) => true,
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        };
        if maybe_profile {
            out.push(folded(&child.to_string_lossy()));
        }
    }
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

/// The folders ProfileList gives for `sid`, folded.
fn own_folders(sid: &str, profiles: &[(String, String)]) -> Vec<String> {
    profiles
        .iter()
        .filter(|(key, _)| is_same_user(key, sid))
        .map(|(_, path)| folded(path))
        .filter(|path| !path.is_empty())
        .collect()
}

fn other_dirs(current_sid: &str, profiles: &[(String, String)]) -> Vec<String> {
    // Never hide the user's own folder, even if another key names it too.
    let own = own_folders(current_sid, profiles);
    let mut dirs: Vec<String> = profiles
        .iter()
        .filter(|(key, _)| !is_same_user(key, current_sid))
        .map(|(_, path)| folded(path))
        .filter(|path| !path.is_empty() && !own.contains(path))
        .collect();
    dirs.sort_unstable();
    dirs.dedup();
    dirs
}

/// What to hide from one user, for `cari_core::privacy::hidden_subtrees`.
/// All paths are lowercased, without a trailing backslash.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct HiddenPaths {
    /// Folders to hide, with everything below them.
    pub hide: Vec<String>,
    /// Folders to show although a folder above them is hidden.
    pub allow: Vec<String>,
    /// ProfileList could not be read in full, so a profile kept outside
    /// `<root>Users` may be missing from `hide`.
    pub incomplete: bool,
}

/// The names in a folder.
enum Listing {
    Names(Vec<String>),
    /// The folder exists but cannot be listed.
    Unreadable,
}

impl Default for Listing {
    fn default() -> Self {
        Listing::Names(Vec::new())
    }
}

impl Listing {
    fn names(&self) -> &[String] {
        match self {
            Listing::Names(names) => names,
            Listing::Unreadable => &[],
        }
    }
}

/// What `default_hidden_prefixes` reads from the machine.
#[derive(Default)]
struct Machine {
    /// `(SID, profile folder)` from ProfileList.
    profiles: Vec<(String, String)>,
    /// Names of the folders in `<root>$Recycle.Bin`.
    recycle_bins: Listing,
    /// Names of the children of `<root>Users`.
    users: Listing,
    /// Enumerating ProfileList failed, partly or wholly.
    enumeration_failed: bool,
    /// The drive Windows is on, e.g. `C:`; `None` if unknown.
    system_drive: Option<String>,
    /// The profile folder of `current_sid`, if known without ProfileList.
    own_profile: Option<String>,
}

/// The names in `dir`. Listing `$Recycle.Bin` works without elevation,
/// although opening other users' bins does not.
fn list(dir: &Path) -> Listing {
    let names = std::fs::read_dir(dir).and_then(|entries| {
        entries
            .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect()
    });
    match names {
        Ok(names) => Listing::Names(names),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Listing::Names(Vec::new()),
        Err(_) => Listing::Unreadable,
    }
}

#[cfg(windows)]
fn long_path(path: &str) -> Option<String> {
    sys::long_path(path)
}

#[cfg(not(windows))]
fn long_path(_path: &str) -> Option<String> {
    None
}

#[cfg(windows)]
fn system_drive() -> Option<String> {
    sys::system_drive()
}

#[cfg(not(windows))]
fn system_drive() -> Option<String> {
    None
}

/// `default_hidden_prefixes` for what was read from the machine.
fn hidden_prefixes_from(root: &str, current_sid: &str, machine: &Machine) -> HiddenPaths {
    let profiles = &machine.profiles;
    let root = folded(root);
    let under_root = format!("{root}\\");
    let users = format!("{root}\\users");
    let bins = format!("{root}\\$recycle.bin");

    let mut own = own_folders(current_sid, profiles);
    if let Some(path) = &machine.own_profile {
        own.extend(
            with_long_form(path.clone(), long_path)
                .iter()
                .map(|p| folded(p)),
        );
    }

    let mut hide = other_dirs(current_sid, profiles);
    hide.retain(|dir| dir.starts_with(&under_root));
    // ProfileList names the known accounts; the listing also finds the bins
    // of deleted ones.
    let known = profiles.iter().map(|(key, _)| key_sid(key));
    let listed = machine
        .recycle_bins
        .names()
        .iter()
        .map(|n| n.to_lowercase());
    hide.extend(
        known
            .chain(listed)
            .filter(|sid| !sid.eq_ignore_ascii_case(current_sid))
            .map(|sid| format!("{bins}\\{sid}")),
    );
    // On the system drive `Users` holds profiles, so this also covers
    // leftover folders of deleted accounts and users whose ProfileList entry
    // is missing or unreadable. Elsewhere it may hold anyone's files. An
    // unknown system drive counts as this one.
    let on_system_drive = machine
        .system_drive
        .as_deref()
        .is_none_or(|drive| folded(drive) == root);
    if on_system_drive {
        hide.extend(
            machine
                .users
                .names()
                .iter()
                .map(|name| name.to_lowercase())
                .filter(|name| !SHARED_USERS_FOLDERS.contains(&name.as_str()))
                .map(|name| format!("{users}\\{name}")),
        );
    }
    hide.push(format!("{root}\\system volume information"));
    hide.push(format!("{root}\\windows\\csc"));

    // Hidden folders that hold the user's own are opened up again by `allow`.
    let mut allow: Vec<String> = own
        .iter()
        .filter(|dir| dir.starts_with(&under_root) && **dir != users)
        .cloned()
        .collect();
    if !current_sid.is_empty() {
        allow.push(format!("{bins}\\{}", current_sid.to_lowercase()));
    }
    if matches!(machine.recycle_bins, Listing::Unreadable) {
        hide.push(bins);
    }
    if on_system_drive && matches!(machine.users, Listing::Unreadable) {
        allow.extend(SHARED_USERS_FOLDERS.map(|name| format!("{users}\\{name}")));
        hide.push(users);
    }

    // An own folder is not hidden itself; `<root>Users` is the exception,
    // as hiding it covers other people.
    let users_itself = format!("{root}\\users");
    hide.retain(|dir| !own.contains(dir) || *dir == users_itself);
    for list in [&mut hide, &mut allow] {
        list.sort_unstable();
        list.dedup();
    }
    let unread = profiles
        .iter()
        .any(|(key, path)| path.is_empty() && !is_same_user(key, current_sid));
    HiddenPaths {
        hide,
        allow,
        incomplete: machine.enumeration_failed || unread,
    }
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
    /// The drive of the Windows directory, e.g. `C:`.
    pub(crate) fn system_drive() -> Option<String> {
        let mut buf = [0u16; 260];
        // SAFETY: `buf.len()` is the capacity of `buf`.
        let len =
            unsafe { GetSystemWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
        let dir = buf.get(..len)?;
        match dir {
            [letter, colon, ..] if *colon == u16::from(b':') => {
                Some(String::from_utf16_lossy(&[*letter, *colon]))
            }
            _ => None,
        }
    }

    /// The path with 8.3 names expanded; `None` if Windows cannot resolve it.
    pub(crate) fn long_path(path: &str) -> Option<String> {
        let path = wide(path);
        let mut buf = vec![0u16; 260];
        // A too small buffer reports the size needed; try that once.
        for _ in 0..2 {
            // SAFETY: `path` is NUL-terminated and `buf.len()` is the
            // capacity of `buf`.
            let len = unsafe { GetLongPathNameW(path.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) }
                as usize;
            if len == 0 {
                return None;
            }
            if len < buf.len() {
                return Some(String::from_utf16_lossy(&buf[..len]));
            }
            buf.resize(len, 0);
        }
        None
    }

    use std::io;

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS,
        HANDLE, LocalFree, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{
        GetTokenInformation, PSID, TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER, TokenElevation,
        TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::GetLongPathNameW;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW,
        RegGetValueW, RegOpenKeyExW,
    };
    use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW,
        WaitForSingleObject,
    };

    const PROFILE_LIST: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList";

    /// Closes the token handle on every path.
    struct Token(HANDLE);

    impl Token {
        /// The token of this process, open for queries.
        fn current() -> io::Result<Token> {
            // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no
            // closing and stays valid for the whole call.
            unsafe { Token::of(GetCurrentProcess()) }
        }

        /// The token of `process`, open for queries.
        ///
        /// # Safety
        /// `process` must be a valid process handle for the whole call.
        unsafe fn of(process: HANDLE) -> io::Result<Token> {
            let mut raw: HANDLE = std::ptr::null_mut();
            // SAFETY: the caller guarantees `process`; `raw` is a valid out
            // pointer.
            if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut raw) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Token(raw))
        }
    }

    /// Another process, open for limited queries; closed on every path.
    struct Process(HANDLE);

    impl Process {
        fn open(pid: u32) -> io::Result<Process> {
            // SAFETY: plain call; a failure returns null.
            let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
            if raw.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(Process(raw))
        }
    }

    impl Drop for Process {
        fn drop(&mut self) {
            // SAFETY: the handle came from a successful OpenProcess and is
            // closed exactly once.
            unsafe { CloseHandle(self.0) };
        }
    }

    pub(crate) fn process_alive(pid: u32) -> bool {
        // SAFETY: plain call; a failure returns null.
        let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if raw.is_null() {
            return io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED as i32);
        }
        let process = Process(raw);
        // Only a signalled handle is an exited process: a failed wait
        // (WAIT_FAILED) is no proof, so it counts as running.
        // SAFETY: `process` holds an open handle with the SYNCHRONIZE right.
        unsafe { WaitForSingleObject(process.0, 0) != WAIT_OBJECT_0 }
    }

    pub(crate) fn process_user_sid(pid: u32) -> io::Result<String> {
        let process = Process::open(pid)?;
        // SAFETY: `process` holds an open process handle until it drops.
        let token = unsafe { Token::of(process.0) }?;
        token_sid(&token)
    }

    pub(crate) fn process_image_path(pid: u32) -> io::Result<std::path::PathBuf> {
        use std::os::windows::ffi::OsStringExt;

        let process = Process::open(pid)?;
        // Win32 paths can exceed MAX_PATH; 32 Ki units is the hard limit.
        let mut buf = vec![0u16; 32 * 1024];
        let mut len = buf.len() as u32;
        // SAFETY: `len` is the capacity of `buf`; on success it is set to the
        // characters written, without the NUL.
        let ok = unsafe {
            QueryFullProcessImageNameW(process.0, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len)
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(std::ffi::OsString::from_wide(&buf[..len as usize]).into())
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
        token_sid(&Token::current()?)
    }

    pub(crate) fn pipe_client_sid(pipe: HANDLE) -> io::Result<String> {
        use windows_sys::Win32::Security::RevertToSelf;
        use windows_sys::Win32::System::Pipes::ImpersonateNamedPipeClient;
        use windows_sys::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};

        // SAFETY: `pipe` is a connected server end of a named pipe.
        if unsafe { ImpersonateNamedPipeClient(pipe) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut h: HANDLE = std::ptr::null_mut();
        // SAFETY: the current thread's pseudo-handle; `h` is writable. Open
        // as this process (OpenAsSelf), not as the client.
        let opened = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut h) };
        let open_error = io::Error::last_os_error();
        // SAFETY: no arguments. A thread that cannot stop impersonating
        // must not go on: it would act as the client.
        if unsafe { RevertToSelf() } == 0 {
            std::process::abort();
        }
        if opened == 0 {
            return Err(open_error);
        }
        token_sid(&Token(h))
    }

    /// The user SID of `token`.
    fn token_sid(token: &Token) -> io::Result<String> {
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

    /// `(SID, profile folder)` for every subkey of ProfileList, and whether
    /// the enumeration was complete. A folder that cannot be read is empty.
    pub(crate) fn profile_list() -> (Vec<(String, String)>, bool) {
        let path = wide(PROFILE_LIST);
        let mut raw: HKEY = std::ptr::null_mut();
        // SAFETY: `path` is NUL-terminated and `raw` a valid out pointer.
        let status =
            unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, KEY_READ, &mut raw) };
        if status != ERROR_SUCCESS {
            return (Vec::new(), false);
        }
        let key = Key(raw);

        let mut out = Vec::new();
        let mut complete = true;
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
                ERROR_NO_MORE_ITEMS => break,
                ERROR_MORE_DATA => {
                    complete = false;
                    continue;
                }
                // It would likely repeat at every further index.
                _ => {
                    complete = false;
                    break;
                }
            }
            let sid = String::from_utf16_lossy(&name[..len as usize]);
            let folder = string_value(&key, &sid, "ProfileImagePath").unwrap_or_default();
            out.push((sid, folder));
        }
        (out, complete)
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

    #[cfg(windows)]
    #[test]
    fn own_process_sid_and_image() {
        let pid = std::process::id();
        assert_eq!(process_user_sid(pid).unwrap(), current_user_sid().unwrap());
        let exe = std::env::current_exe().unwrap();
        let image = process_image_path(pid).unwrap();
        assert_eq!(
            image.to_string_lossy().to_lowercase(),
            exe.to_string_lossy().to_lowercase()
        );
    }

    #[cfg(windows)]
    #[test]
    fn process_alive_tells_running_from_exited() {
        assert!(process_alive(std::process::id()));
        // Held open after it exits, so its id cannot be reused meanwhile.
        let mut child = std::process::Command::new("cmd")
            .args(["/c", "exit"])
            .spawn()
            .unwrap();
        child.wait().unwrap();
        assert!(!process_alive(child.id()));
        assert!(!process_alive(4_000_000));
    }

    /// System (pid 4) is running; a normal user may not open it, which
    /// counts as running too (T1 deferred item).
    #[cfg(windows)]
    #[test]
    fn process_alive_counts_system_as_running() {
        assert!(process_alive(4));
    }

    #[cfg(windows)]
    #[test]
    fn missing_process_is_an_error() {
        // The kernel ignores the low 2 bits of a process id (3 would mean the
        // idle process, 0), so use a large multiple of 4 that is never
        // handed out in practice.
        let pid = u32::MAX - 3;
        assert!(process_user_sid(pid).is_err());
        assert!(process_image_path(pid).is_err());
    }

    const ME: &str = "S-1-5-21-1-2-3-1001";
    const OTHER: &str = "S-1-5-21-1-2-3-1002";

    fn profiles(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(s, p)| (s.to_string(), p.to_string()))
            .collect()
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
            hidden_prefixes_from("C:\\", ME, &machine(list)).hide,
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
        let out = hidden_prefixes_from("C:\\", &ME.to_lowercase(), &machine(list)).hide;
        assert_eq!(
            out,
            [
                r"c:\$recycle.bin\s-1-5-21-1-2-3-1002",
                r"c:\system volume information",
                r"c:\windows\csc",
            ]
        );
    }

    fn machine(profiles: Vec<(String, String)>) -> Machine {
        Machine {
            profiles,
            ..Machine::default()
        }
    }

    fn listed(list: &[&str]) -> Listing {
        Listing::Names(list.iter().map(|n| n.to_string()).collect())
    }

    #[test]
    fn recycle_bins_of_deleted_accounts_are_hidden() {
        let m = Machine {
            recycle_bins: listed(&[ME, OTHER, "S-1-5-21-9-9-9-500"]),
            ..machine(profiles(&[(ME, r"c:\users\ali"), (OTHER, r"c:\users\abu")]))
        };
        assert_eq!(
            hidden_prefixes_from("C:\\", &ME.to_lowercase(), &m).hide,
            [
                r"c:\$recycle.bin\s-1-5-21-1-2-3-1002",
                r"c:\$recycle.bin\s-1-5-21-9-9-9-500",
                r"c:\system volume information",
                r"c:\users\abu",
                r"c:\windows\csc",
            ]
        );
    }

    const USERS: [&str; 7] = [
        "Ali",
        "Élise",
        "Public",
        "Default",
        "Default User",
        "All Users",
        "Siti",
    ];

    #[test]
    fn other_users_folders_are_hidden_even_with_a_good_profile_list() {
        // "Siti" is a leftover folder of a deleted account.
        let m = Machine {
            users: listed(&USERS),
            ..machine(profiles(&[(ME, r"c:\users\ali"), (OTHER, r"d:\abu")]))
        };
        let out = hidden_prefixes_from("C:\\", ME, &m);
        assert_eq!(
            out.hide,
            [
                r"c:\$recycle.bin\s-1-5-21-1-2-3-1002",
                r"c:\system volume information",
                r"c:\users\siti",
                r"c:\users\élise",
                r"c:\windows\csc",
            ]
        );
        assert_eq!(
            out.allow,
            [r"c:\$recycle.bin\s-1-5-21-1-2-3-1001", r"c:\users\ali"]
        );
        assert!(!out.incomplete);
    }

    #[test]
    fn a_partly_read_profile_list_is_reported() {
        let full = [(ME, r"c:\users\ali"), (OTHER, r"c:\users\abu")];
        let mut m = machine(profiles(&full));
        assert!(!hidden_prefixes_from("C:\\", ME, &m).incomplete);
        m.enumeration_failed = true;
        assert!(hidden_prefixes_from("C:\\", ME, &m).incomplete);
        // Another user's unreadable path counts; the user's own does not.
        let m = machine(profiles(&[(ME, r"c:\users\ali"), (OTHER, "")]));
        assert!(hidden_prefixes_from("C:\\", ME, &m).incomplete);
        let m = machine(profiles(&[(ME, ""), (OTHER, r"c:\users\abu")]));
        assert!(!hidden_prefixes_from("C:\\", ME, &m).incomplete);
    }

    /// A scratch folder standing for a volume root, removed on drop.
    struct TempRoot(std::path::PathBuf);

    impl TempRoot {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("cari-win-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            TempRoot(dir)
        }

        fn touch(&self, rel: &str) {
            let path = self.0.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"x").unwrap();
        }

        fn folded(&self, rel: &str) -> String {
            folded(&self.0.join(rel).to_string_lossy())
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn ntuser_dirs_hidden_when_incomplete() {
        let x = TempRoot::new("ntuser");
        x.touch(r"Data\NTUSER.DAT");
        x.touch(r"Data\nota.txt");
        x.touch(r"Saya\NTUSER.DAT");
        x.touch(r"Kerja\laporan.docx");
        x.touch("NTUSER.DAT"); // a file, not a folder
        let root = format!("{}\\", x.0.display());
        let own = vec![(ME.to_string(), x.0.join("Saya").display().to_string())];

        let p = default_hidden_prefixes_with(&root, ME, Err(own.clone()));
        assert!(p.incomplete);
        assert!(p.hide.contains(&x.folded("Data")), "{:?}", p.hide);
        // The user's own profile and plain folders stay visible.
        assert!(!p.hide.contains(&x.folded("Saya")), "{:?}", p.hide);
        assert!(p.allow.contains(&x.folded("Saya")), "{:?}", p.allow);
        assert!(!p.hide.contains(&x.folded("Kerja")), "{:?}", p.hide);

        // A complete profile list names every profile: no scan.
        let p = default_hidden_prefixes_with(&root, ME, Ok(own));
        assert!(!p.incomplete);
        assert!(!p.hide.contains(&x.folded("Data")), "{:?}", p.hide);
    }

    #[test]
    fn an_unlistable_root_hides_the_root() {
        let x = TempRoot::new("hive-missing");
        let missing = x.0.join("tiada");
        assert_eq!(
            profile_hive_folders(&missing, true),
            [folded(&missing.to_string_lossy())]
        );
    }

    #[test]
    fn ntuser_dirs_in_users_hidden_off_the_system_drive() {
        let x = TempRoot::new("ntuser-users");
        x.touch(r"Users\Lain\NTUSER.DAT");
        x.touch(r"Users\Saya\NTUSER.DAT");
        x.touch(r"Users\Kongsi\nota.txt");
        let root = format!("{}\\", x.0.display());
        let own = vec![(
            ME.to_string(),
            x.0.join(r"Users\Saya").display().to_string(),
        )];
        let p = default_hidden_prefixes_with(&root, ME, Err(own));
        assert!(p.hide.contains(&x.folded(r"Users\Lain")), "{:?}", p.hide);
        assert!(!p.hide.contains(&x.folded(r"Users\Saya")), "{:?}", p.hide);
        assert!(!p.hide.contains(&x.folded(r"Users\Kongsi")), "{:?}", p.hide);
        // Without `Users` (the system drive hides all of it but the user's
        // own anyway), only the top level is looked at.
        assert_eq!(profile_hive_folders(&x.0, false), Vec::<String>::new());
    }

    #[test]
    fn hive_scans_are_reused_until_stale_or_the_listing_changes() {
        let x = TempRoot::new("hive-cache");
        x.touch(r"Data\NTUSER.DAT");
        x.touch(r"Kerja\laporan.docx");
        let t0 = Instant::now();
        assert_eq!(cached_hive_folders(&x.0, true, t0), [x.folded("Data")]);
        // A hive in a folder that was there: the listing is the same, so
        // the scan is reused until it is a minute old.
        x.touch(r"Kerja\NTUSER.DAT");
        let soon = t0 + Duration::from_secs(30);
        assert_eq!(cached_hive_folders(&x.0, true, soon), [x.folded("Data")]);
        let later = t0 + HIVE_SCAN_TTL + Duration::from_secs(1);
        assert_eq!(
            cached_hive_folders(&x.0, true, later),
            [x.folded("Data"), x.folded("Kerja")]
        );
        // A new top-level folder changes the root's listing: scanned again.
        x.touch(r"Baru\NTUSER.DAT");
        assert_eq!(
            cached_hive_folders(&x.0, true, later),
            [x.folded("Baru"), x.folded("Data"), x.folded("Kerja")]
        );
    }

    #[test]
    fn an_unlistable_folder_is_hidden_whole_but_own_folders_stay() {
        let m = Machine {
            users: Listing::Unreadable,
            recycle_bins: Listing::Unreadable,
            own_profile: Some(r"C:\Users\Ali".to_string()),
            ..Machine::default()
        };
        let out = hidden_prefixes_from("C:\\", ME, &m);
        assert_eq!(
            out.hide,
            [
                r"c:\$recycle.bin",
                r"c:\system volume information",
                r"c:\users",
                r"c:\windows\csc",
            ]
        );
        assert_eq!(
            out.allow,
            [
                r"c:\$recycle.bin\s-1-5-21-1-2-3-1001",
                r"c:\users\ali",
                r"c:\users\all users",
                r"c:\users\default",
                r"c:\users\default user",
                r"c:\users\public",
            ]
        );
    }

    #[test]
    fn an_own_profile_that_is_the_users_folder_itself_is_not_allowed() {
        let m = Machine {
            users: Listing::Unreadable,
            ..machine(profiles(&[(ME, r"c:\users")]))
        };
        let out = hidden_prefixes_from("C:\\", ME, &m);
        assert!(out.hide.contains(&r"c:\users".to_string()));
        assert!(!out.allow.contains(&r"c:\users".to_string()));
    }

    #[test]
    fn an_empty_sid_opens_up_no_recycle_bin() {
        let m = Machine {
            recycle_bins: Listing::Unreadable,
            ..Machine::default()
        };
        let out = hidden_prefixes_from("C:\\", "", &m);
        assert!(out.allow.is_empty(), "{:?}", out.allow);
    }

    #[test]
    fn users_folders_are_hidden_only_on_the_system_drive() {
        let on = |root: &str, users: Listing| {
            let m = Machine {
                users,
                system_drive: Some("C:".to_string()),
                ..machine(profiles(&[(ME, r"c:\users\ali"), (OTHER, r"d:\users\abu")]))
            };
            hidden_prefixes_from(root, ME, &m)
        };
        let users = || listed(&["Ali", "Abu", "Projek"]);
        assert!(
            on("c:\\", users())
                .hide
                .contains(&r"c:\users\projek".to_string())
        );
        assert_eq!(
            on("D:\\", users()).hide,
            [
                r"d:\$recycle.bin\s-1-5-21-1-2-3-1002",
                r"d:\system volume information",
                r"d:\users\abu",
                r"d:\windows\csc",
            ]
        );
        // A folder mounted on the system drive is another volume.
        let mounted = on("C:\\mnt\\data\\", users()).hide;
        assert!(
            !mounted.iter().any(|p| p.contains(r"\users\")),
            "{mounted:?}"
        );

        assert!(
            on("C:\\", Listing::Unreadable)
                .hide
                .contains(&r"c:\users".to_string())
        );
        let data = on("D:\\", Listing::Unreadable);
        assert!(!data.hide.contains(&r"d:\users".to_string()), "{data:?}");
        assert!(
            !data.allow.iter().any(|p| p.ends_with("public")),
            "{data:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn the_system_drive_is_found() {
        let drive = sys::system_drive().expect("system drive");
        let env = std::env::var("SystemDrive").expect("SystemDrive");
        assert!(drive.eq_ignore_ascii_case(&env), "{drive}");
    }

    #[test]
    fn both_forms_of_a_short_path_are_kept() {
        let long = |p: &str| Some(p.replace("ABCDEF~1", "Abcdefgh"));
        assert_eq!(
            with_long_form(r"C:\Users\ABCDEF~1".to_string(), long),
            [r"C:\Users\ABCDEF~1", r"C:\Users\Abcdefgh"]
        );
        assert_eq!(
            with_long_form(r"C:\Users\a~b".to_string(), |_| None),
            [r"C:\Users\a~b"]
        );
        let never = |_: &str| -> Option<String> { panic!("no '~', no lookup") };
        assert_eq!(
            with_long_form(r"C:\Users\ali".to_string(), never),
            [r"C:\Users\ali"]
        );
    }

    #[cfg(windows)]
    #[test]
    fn short_names_are_expanded_by_windows() {
        // 8.3 names can be switched off; then there is nothing to check.
        if std::path::Path::new(r"C:\PROGRA~1").exists() {
            let long = sys::long_path(r"C:\PROGRA~1").expect("long form");
            assert!(long.eq_ignore_ascii_case(r"C:\Program Files"), "{long}");
        }
    }

    #[test]
    fn only_a_missing_folder_counts_as_empty() {
        let missing = Path::new(env!("CARGO_MANIFEST_DIR")).join("no-such-folder");
        assert!(matches!(list(&missing), Listing::Names(n) if n.is_empty()));
        // A file cannot be listed, and the error is not NotFound.
        let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        assert!(matches!(list(&file), Listing::Unreadable));
    }

    #[test]
    fn without_profile_list_every_other_users_folder_is_hidden() {
        // The list is unreadable, or lacks the current user.
        let lists = [
            Vec::new(),
            profiles(&[(OTHER, r"c:\users\siti"), ("S-1-5-18", r"c:\users\ali")]),
        ];
        for list in lists {
            let m = Machine {
                users: listed(&USERS),
                own_profile: Some("C:\\Users\\Ali\\".to_string()),
                ..machine(list)
            };
            let mut out = hidden_prefixes_from("C:\\", ME, &m).hide;
            out.retain(|p| !p.contains("$recycle.bin"));
            assert_eq!(
                out,
                [
                    r"c:\system volume information",
                    r"c:\users\siti",
                    r"c:\users\élise",
                    r"c:\windows\csc",
                ]
            );
        }
    }

    #[test]
    fn without_a_known_own_folder_every_users_folder_is_hidden() {
        let m = Machine {
            users: listed(&["Ali", "Public"]),
            ..Machine::default()
        };
        assert_eq!(
            hidden_prefixes_from("C:\\", ME, &m).hide,
            [
                r"c:\system volume information",
                r"c:\users\ali",
                r"c:\windows\csc"
            ]
        );
    }

    #[cfg(windows)]
    #[test]
    fn own_folders_are_not_hidden_on_this_machine() {
        let me = current_user_sid().expect("token user");
        let root = format!("{}\\", std::env::var("SystemDrive").expect("SystemDrive"));
        let paths = default_hidden_prefixes(&root, &me);
        assert!(
            paths
                .allow
                .contains(&folded(&std::env::var("USERPROFILE").unwrap()))
        );
        let hidden = paths.hide;
        let own = folded(&std::env::var("USERPROFILE").expect("USERPROFILE"));
        assert!(!hidden.contains(&own), "{hidden:?}");
        assert!(!hidden.iter().any(|p| p.ends_with(&me.to_lowercase())));
        // Every other bin that exists is hidden.
        let bins = std::fs::read_dir(format!("{root}$Recycle.Bin")).expect("list bins");
        for entry in bins {
            let name = entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned();
            if !name.eq_ignore_ascii_case(&me) {
                let bin = folded(&format!("{root}$recycle.bin\\{name}"));
                assert!(hidden.contains(&bin), "{bin}");
            }
        }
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
        assert!(
            dirs.iter()
                .all(|d| !d.contains('%') && !d.ends_with('\\') && *d == d.to_lowercase())
        );
        assert!(dirs.is_sorted() && dirs.windows(2).all(|w| w[0] != w[1]));
        let mine = current_user_sid().expect("token user");
        assert!(other_profile_dirs(&mine).len() < dirs.len());
    }
}
