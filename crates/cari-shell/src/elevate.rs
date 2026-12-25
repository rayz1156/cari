//! Whether the user can elevate, and starting the indexer elevated.

use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Security::{
    CheckTokenMembership, CreateWellKnownSid, EqualSid, GetTokenInformation, PSID,
    SECURITY_MAX_SID_SIZE, SID_AND_ATTRIBUTES, TOKEN_ELEVATION_TYPE, TOKEN_GROUPS,
    TOKEN_LINKED_TOKEN, TOKEN_QUERY, TokenElevationType, TokenElevationTypeLimited, TokenGroups,
    TokenLinkedToken, WinBuiltinAdministratorsSid,
};
use windows::Win32::System::SystemServices::SE_GROUP_ENABLED;
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetExitCodeProcess, GetProcessId, OpenProcessToken,
};
use windows::Win32::UI::Shell::{
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowThreadProcessId, SW_HIDE,
};
use windows::core::{PCWSTR, w};

use crate::wide;

/// `ERROR_CANCELLED`: the user said no to UAC.
const ERROR_CANCELLED: i32 = 1223;

/// How a launch of the elevated indexer went.
#[derive(Debug)]
pub enum LaunchOutcome {
    /// It started; the process, to see whether it exits early.
    Started(Launched),
    /// The user said no to UAC.
    Refused,
}

/// A process just launched, held open so its exit code can be read after
/// it exits. Closed on drop.
#[derive(Debug)]
pub struct Launched(Option<OwnedHandle>);

/// `STILL_ACTIVE`: `GetExitCodeProcess` of a running process.
const STILL_ACTIVE: u32 = 259;

impl Launched {
    /// A launch whose process is not known (ShellExecute gave no handle).
    pub fn untracked() -> Launched {
        Launched(None)
    }

    /// A process started with [`std::process::Command`].
    pub fn from_child(child: std::process::Child) -> Launched {
        Launched(Some(OwnedHandle::from(child)))
    }

    /// Its process id, when known.
    pub fn pid(&self) -> Option<u32> {
        let h = self.0.as_ref()?;
        // SAFETY: an open process handle.
        let pid = unsafe { GetProcessId(HANDLE(h.as_raw_handle())) };
        (pid != 0).then_some(pid)
    }

    /// Its exit code once it has exited; `None` while it runs or when the
    /// process is not known.
    pub fn exit_code(&self) -> Option<u32> {
        let h = self.0.as_ref()?;
        let mut code = 0u32;
        // SAFETY: an open process handle; `code` is writable.
        unsafe { GetExitCodeProcess(HANDLE(h.as_raw_handle()), &mut code) }.ok()?;
        // A process that exits with 259 looks as if it runs: Cari's never do.
        (code != STILL_ACTIVE).then_some(code)
    }
}

/// Whether the user is in the Administrators group, elevated or not: with
/// UAC on, an administrator's window runs with a limited token whose
/// linked (elevated) token holds the group. `false` when it cannot be
/// told.
pub fn is_admin_member() -> bool {
    admin_member().unwrap_or(false)
}

fn admin_member() -> io::Result<bool> {
    let admins = admins_sid()?;
    let admins_psid = PSID(admins.as_ptr() as *mut _);
    let token = Token::of_this_process()?;
    let mut kind = TOKEN_ELEVATION_TYPE::default();
    token.query(TokenElevationType, &mut kind)?;
    if kind == TokenElevationTypeLimited {
        let mut linked = TOKEN_LINKED_TOKEN::default();
        token.query(TokenLinkedToken, &mut linked)?;
        let linked = Token(linked.LinkedToken);
        return linked.has_enabled_group(admins_psid);
    }
    // Elevated, or UAC off or a standard user: this token says.
    let mut member = Default::default();
    // SAFETY: `admins` is a valid SID; no token means this thread's own.
    unsafe { CheckTokenMembership(None, admins_psid, &mut member) }?;
    Ok(member.as_bool())
}

/// BUILTIN\Administrators.
fn admins_sid() -> io::Result<Vec<u8>> {
    let mut sid = vec![0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut size = SECURITY_MAX_SID_SIZE;
    // SAFETY: `sid` holds `size` bytes.
    unsafe {
        CreateWellKnownSid(
            WinBuiltinAdministratorsSid,
            None,
            Some(PSID(sid.as_mut_ptr() as *mut _)),
            &mut size,
        )
    }?;
    Ok(sid)
}

/// An access token, closed on drop.
struct Token(HANDLE);

impl Token {
    fn of_this_process() -> io::Result<Token> {
        let mut h = HANDLE::default();
        // SAFETY: the pseudo-handle needs no closing; `h` is closed in Drop.
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut h) }?;
        Ok(Token(h))
    }

    /// A fixed-size token information class into `out`.
    fn query<T>(
        &self,
        class: windows::Win32::Security::TOKEN_INFORMATION_CLASS,
        out: &mut T,
    ) -> io::Result<()> {
        let mut len = 0;
        // SAFETY: `out` is a valid T of the size given.
        unsafe {
            GetTokenInformation(
                self.0,
                class,
                Some(out as *mut T as *mut _),
                size_of::<T>() as u32,
                &mut len,
            )
        }?;
        Ok(())
    }

    /// Whether the token's groups hold `sid`, enabled.
    fn has_enabled_group(&self, sid: PSID) -> io::Result<bool> {
        let mut len = 0;
        // SAFETY: a size query; it fails with "insufficient buffer".
        let _ = unsafe { GetTokenInformation(self.0, TokenGroups, None, 0, &mut len) };
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        // u64 words keep the TOKEN_GROUPS header aligned.
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        // SAFETY: `buf` holds at least `len` bytes.
        unsafe {
            GetTokenInformation(
                self.0,
                TokenGroups,
                Some(buf.as_mut_ptr() as *mut _),
                len,
                &mut len,
            )
        }?;
        // SAFETY: the system wrote a TOKEN_GROUPS into `buf` (8-aligned):
        // GroupCount entries of SID_AND_ATTRIBUTES from `Groups`, all inside
        // the `len` bytes it reported; the SIDs point into `buf` too.
        let groups: &[SID_AND_ATTRIBUTES] = unsafe {
            let tg = &*(buf.as_ptr() as *const TOKEN_GROUPS);
            std::slice::from_raw_parts(tg.Groups.as_ptr(), tg.GroupCount as usize)
        };
        Ok(groups.iter().any(|g| {
            g.Attributes & SE_GROUP_ENABLED as u32 != 0
                // SAFETY: both are valid SIDs.
                && unsafe { EqualSid(g.Sid, sid) }.is_ok()
        }))
    }
}

impl Drop for Token {
    fn drop(&mut self) {
        // SAFETY: ours.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Starts this `cari.exe` with `--indexer`, elevated through UAC
/// (`ShellExecuteExW` "runas"), with its console hidden (`SW_HIDE`; the
/// indexer also lets go of a console it has alone). Returns once UAC was
/// answered and the process started, with its process
/// (`SEE_MASK_NOCLOSEPROCESS`) so the caller can see it exit early; it does
/// not wait for the indexer.
pub fn launch_indexer_elevated() -> io::Result<LaunchOutcome> {
    // ShellExecuteEx may use COM (it runs on the launch helper thread).
    let _ole = crate::Ole::init()?;
    let exe = std::env::current_exe()?;
    let file: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
    let dir: Option<Vec<u16>> = exe
        .parent()
        .map(|d| d.as_os_str().encode_wide().chain(Some(0)).collect());
    let params = wide("--indexer");
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        // Errors come back to the window, not as message boxes.
        fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI | SEE_MASK_NOCLOSEPROCESS,
        hwnd: own_foreground_window(),
        lpVerb: w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        lpDirectory: dir.as_ref().map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: `info` and the strings it points to live across the call.
    match unsafe { ShellExecuteExW(&mut info) } {
        Ok(()) if info.hProcess.is_invalid() => Ok(LaunchOutcome::Started(Launched::untracked())),
        // SAFETY: SEE_MASK_NOCLOSEPROCESS hands the process handle to us.
        Ok(()) => Ok(LaunchOutcome::Started(Launched(Some(unsafe {
            OwnedHandle::from_raw_handle(info.hProcess.0)
        })))),
        Err(e) => {
            let e = io::Error::from(e);
            if e.raw_os_error() == Some(ERROR_CANCELLED) {
                Ok(LaunchOutcome::Refused)
            } else {
                Err(e)
            }
        }
    }
}

/// The foreground window when it is ours, so the UAC prompt comes up in
/// front instead of blinking in the taskbar.
fn own_foreground_window() -> HWND {
    // SAFETY: no pointers but `pid`, a valid u32.
    unsafe {
        let w = GetForegroundWindow();
        let mut pid = 0;
        GetWindowThreadProcessId(w, Some(&mut pid));
        if pid == GetCurrentProcessId() {
            w
        } else {
            HWND::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_admin_member_agrees_with_whoami() {
        // `whoami /groups` lists BUILTIN\Administrators (S-1-5-32-544) for
        // an administrator, elevated or not ("deny only" when limited).
        let out = std::process::Command::new("whoami")
            .arg("/groups")
            .output()
            .unwrap();
        let listed = String::from_utf8_lossy(&out.stdout).contains("S-1-5-32-544");
        assert_eq!(is_admin_member(), listed);
    }

    #[test]
    fn a_launched_process_tells_its_exit_code() {
        let child = std::process::Command::new("cmd")
            .args(["/c", "exit", "3"])
            .spawn()
            .unwrap();
        let id = child.id();
        let p = Launched::from_child(child);
        assert_eq!(p.pid(), Some(id));
        let started = std::time::Instant::now();
        while p.exit_code().is_none() {
            assert!(started.elapsed().as_secs() < 10, "cmd did not exit");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(p.exit_code(), Some(3));
        assert_eq!(Launched::untracked().exit_code(), None);
    }

    #[test]
    #[ignore = "shows the UAC prompt; needs a person (Boss manual check)"]
    fn launch_indexer_elevated_asks_uac() {
        // Run from the test binary this starts the test binary with
        // --indexer; answer No to see Refused, Yes to see Started.
        let r = launch_indexer_elevated().unwrap();
        eprintln!("launch: {r:?}");
    }
}
