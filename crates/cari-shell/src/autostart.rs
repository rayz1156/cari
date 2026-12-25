//! Start with Windows (spec §7.1, §7.11-1): the per-user Task Scheduler
//! task that starts the installed indexer elevated at logon without a UAC
//! prompt, the HKCU Run entry that starts the window hidden, and starting
//! the indexer through that task.
//!
//! The task `\Cari\<sid>` runs `"<Program Files>\Cari\cari.exe" --indexer`
//! with the highest privileges at that user's logon. Its descriptor lets
//! Administrators and SYSTEM change it and the user only read and run it,
//! so a running window can start the indexer through it (no UAC) but not
//! change what it runs. Registering or deleting it needs an elevated
//! token; reading and running it does not.
//!
//! Task Scheduler is COM. Every call runs on a short-lived helper thread of
//! its own, in the multithreaded apartment, so it never meets the
//! single-threaded apartment of the window's thread or of the UAC launch
//! (`OleInitialize`), and that apartment is gone again before a fallback
//! UAC launch runs on the calling thread.

use std::io;
use std::path::Path;

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, RPC_E_CHANGED_MODE};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows::Win32::System::TaskScheduler::{
    ITaskService, TASK_CREATE_OR_UPDATE, TASK_ENUM_HIDDEN, TASK_LOGON_INTERACTIVE_TOKEN,
    TaskScheduler,
};
use windows::Win32::System::Variant::{VARIANT, VT_BSTR, VariantClear};
use windows::core::{BSTR, PCWSTR};

use crate::elevate::{LaunchOutcome, Launched, launch_indexer_elevated};
use crate::wide;

/// The Task Scheduler folder that holds one task per user.
pub const TASK_FOLDER: &str = r"\Cari";
/// The name of the HKCU Run value.
pub const RUN_VALUE: &str = "Cari";
/// The per-user Run key.
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// What the task passes to the installed exe.
const INDEXER_ARGS: &str = "--indexer";
/// Debug builds only: the name of the HKCU Run value to use instead of
/// [`RUN_VALUE`], so tests never touch the real entry.
pub const RUN_VALUE_ENV: &str = "CARI_RUN_VALUE";
/// Debug builds only: tasks go in `\CariTest\<value>` instead of
/// [`TASK_FOLDER`], so tests never touch the real tasks.
pub const TASK_FOLDER_ENV: &str = "CARI_TASK_FOLDER";

/// The value of the test hook `name`, in a debug build, when set.
fn debug_hook(name: &str) -> Option<String> {
    if !cfg!(debug_assertions) {
        return None;
    }
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// [`TASK_FOLDER`], or the test folder of [`TASK_FOLDER_ENV`].
fn task_folder() -> String {
    match debug_hook(TASK_FOLDER_ENV) {
        Some(test) => format!(r"\CariTest\{test}"),
        None => TASK_FOLDER.to_string(),
    }
}

/// [`RUN_VALUE`], or the test value of [`RUN_VALUE_ENV`].
fn run_value() -> String {
    debug_hook(RUN_VALUE_ENV).unwrap_or_else(|| RUN_VALUE.to_string())
}

/// The task of user `sid`: `\Cari\<sid>`.
pub fn task_path(sid: &str) -> String {
    format!(r"{TASK_FOLDER}\{sid}")
}

/// The task's descriptor: full control for Administrators and SYSTEM, read
/// and run for the user.
fn task_sddl(sid: &str) -> String {
    format!("D:P(A;;FA;;;BA)(A;;FA;;;SY)(A;;FRFX;;;{sid})")
}

/// The task folder's descriptor (final review M4): full control for
/// Administrators and SYSTEM, read for every signed-in user, so no user can
/// put a task in it. It does not inherit the root folder's, which lets
/// users create tasks; a folder found with other permissions is reset to
/// it when a task is registered.
const FOLDER_SDDL: &str = "D:P(A;;FA;;;BA)(A;;FA;;;SY)(A;;FRFX;;;AU)";

/// `ITaskFolder::SetSecurityDescriptor` flag: add no ACE for the caller.
const TASK_DONT_ADD_PRINCIPAL_ACE: i32 = 0x10;

/// The definition of the task of user `sid`, which starts `exe --indexer`
/// with the highest privileges at that user's logon (schema 1.4).
pub fn task_xml(sid: &str, exe: &Path) -> String {
    task_xml_with(sid, exe, INDEXER_ARGS)
}

fn task_xml_with(sid: &str, exe: &Path, args: &str) -> String {
    let sid = xml_escape(sid);
    let command = xml_escape(&exe.to_string_lossy());
    let args = xml_escape(args);
    format!(
        r#"<Task version="1.4" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Cari: pengindeks fail / file indexer</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{sid}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{sid}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>6</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{command}</Command>
      <Arguments>{args}</Arguments>
    </Exec>
  </Actions>
</Task>
"#
    )
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

/// Registers (or replaces) the task of user `sid` to start `exe --indexer`.
/// Needs an elevated token.
pub fn register_task(sid: &str, exe: &Path) -> io::Result<()> {
    register_task_in(&task_folder(), sid, exe, INDEXER_ARGS)
}

/// Deletes the task of user `sid` (none is fine). `true` when `\Cari` then
/// holds no task, and the folder was deleted too; `false` when another
/// user's task remains. Needs an elevated token.
pub fn delete_task(sid: &str) -> io::Result<bool> {
    delete_task_in(&task_folder(), sid)
}

/// Whether the task of user `sid` is registered (and this user may see
/// it). Any failure counts as not registered; [`task_state`] tells a
/// failure apart.
pub fn task_registered(sid: &str) -> bool {
    task_state(sid).unwrap_or(false)
}

/// Whether the task of user `sid` is registered: `Ok(false)` only when the
/// scheduler says the task (or its folder) does not exist, an error when
/// it cannot tell (no access, no scheduler, a malformed SID).
pub fn task_state(sid: &str) -> io::Result<bool> {
    task_state_in(&task_folder(), sid)
}

/// Starts the task of user `sid` now. `Ok(false)` when it is not
/// registered.
pub fn run_task(sid: &str) -> io::Result<bool> {
    run_task_in(&task_folder(), sid)
}

/// A SID as a token gives it (`S-1-` and digits): nothing else may reach
/// the task's name, definition or descriptor.
fn check_sid(sid: &str) -> io::Result<()> {
    let ok = sid.strip_prefix("S-1-").is_some_and(|rest| {
        rest.split('-')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    });
    if ok {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("not a SID: {sid:?}"),
        ))
    }
}

/// `folder` as a name relative to the root folder.
fn relative(folder: &str) -> BSTR {
    BSTR::from(folder.trim_start_matches('\\'))
}

fn register_task_in(folder: &str, sid: &str, exe: &Path, args: &str) -> io::Result<()> {
    check_sid(sid)?;
    let xml = task_xml_with(sid, exe, args);
    let sddl = task_sddl(sid);
    let (folder, sid) = (folder.to_string(), sid.to_string());
    with_scheduler(move |svc| {
        // SAFETY: COM calls on interfaces this thread created; every
        // argument lives across its call.
        unsafe {
            let root = svc.GetFolder(&BSTR::from(r"\"))?;
            let dir = match root.GetFolder(&BSTR::from(folder.as_str())) {
                Ok(dir) => dir,
                Err(e) if is_not_found(&e) => {
                    root.CreateFolder(&relative(&folder), &BstrVariant::new(FOLDER_SDDL).0)?
                }
                Err(e) => return Err(e),
            };
            // Made or found, the folder gets exactly FOLDER_SDDL: no ACE
            // for the calling admin's own SID, which the user's filtered
            // (unelevated) token still holds.
            dir.SetSecurityDescriptor(&BSTR::from(FOLDER_SDDL), TASK_DONT_ADD_PRINCIPAL_ACE)?;
            let sddl = BstrVariant::new(&sddl);
            dir.RegisterTask(
                &BSTR::from(sid.as_str()),
                &BSTR::from(xml.as_str()),
                TASK_CREATE_OR_UPDATE.0,
                &VARIANT::default(),
                &VARIANT::default(),
                TASK_LOGON_INTERACTIVE_TOKEN,
                &sddl.0,
            )?;
        }
        Ok(())
    })
}

fn delete_task_in(folder: &str, sid: &str) -> io::Result<bool> {
    check_sid(sid)?;
    let (folder, sid) = (folder.to_string(), sid.to_string());
    with_scheduler(move |svc| {
        // SAFETY: as in register_task_in.
        unsafe {
            let root = svc.GetFolder(&BSTR::from(r"\"))?;
            let dir = match root.GetFolder(&BSTR::from(folder.as_str())) {
                Ok(dir) => dir,
                Err(e) if is_not_found(&e) => return Ok(true),
                Err(e) => return Err(e),
            };
            match dir.DeleteTask(&BSTR::from(sid.as_str()), 0) {
                Ok(()) => {}
                Err(e) if is_not_found(&e) => {}
                Err(e) => return Err(e),
            }
            let tasks = dir.GetTasks(TASK_ENUM_HIDDEN.0)?.Count()?;
            let folders = dir.GetFolders(0)?.Count()?;
            if tasks > 0 || folders > 0 {
                return Ok(false);
            }
            drop(dir);
            root.DeleteFolder(&relative(&folder), 0)?;
        }
        Ok(true)
    })
}

fn task_state_in(folder: &str, sid: &str) -> io::Result<bool> {
    check_sid(sid)?;
    let (folder, sid) = (folder.to_string(), sid.to_string());
    with_scheduler(move |svc| {
        // SAFETY: as in register_task_in.
        unsafe {
            match svc
                .GetFolder(&BSTR::from(folder.as_str()))
                .and_then(|dir| dir.GetTask(&BSTR::from(sid.as_str())))
            {
                Ok(_) => Ok(true),
                Err(e) if is_not_found(&e) => Ok(false),
                Err(e) => Err(e),
            }
        }
    })
}

fn run_task_in(folder: &str, sid: &str) -> io::Result<bool> {
    check_sid(sid)?;
    let (folder, sid) = (folder.to_string(), sid.to_string());
    with_scheduler(move |svc| {
        // SAFETY: as in register_task_in.
        unsafe {
            let task = match svc
                .GetFolder(&BSTR::from(folder.as_str()))
                .and_then(|dir| dir.GetTask(&BSTR::from(sid.as_str())))
            {
                Ok(task) => task,
                Err(e) if is_not_found(&e) => return Ok(false),
                Err(e) => return Err(e),
            };
            task.Run(&VARIANT::default())?;
        }
        Ok(true)
    })
}

/// A missing folder or task (`ERROR_FILE_NOT_FOUND`, `ERROR_PATH_NOT_FOUND`
/// as HRESULTs).
fn is_not_found(e: &windows::core::Error) -> bool {
    matches!(e.code().0 as u32, 0x8007_0002 | 0x8007_0003)
}

/// Runs `f` with a connected Task Scheduler on a helper thread of its own,
/// in the multithreaded apartment.
fn with_scheduler<T, F>(f: F) -> io::Result<T>
where
    T: Send + 'static,
    F: FnOnce(&ITaskService) -> windows::core::Result<T> + Send + 'static,
{
    let worker = std::thread::Builder::new()
        .name("cari-tasks".into())
        .spawn(move || -> io::Result<T> {
            // Dropped last: every interface below is released before COM
            // is let go.
            let _com = Com::init()?;
            // SAFETY: COM is initialised on this thread; empty VARIANTs
            // connect to this computer as this user.
            let svc: ITaskService = unsafe {
                let svc: ITaskService =
                    CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
                svc.Connect(
                    &VARIANT::default(),
                    &VARIANT::default(),
                    &VARIANT::default(),
                    &VARIANT::default(),
                )?;
                svc
            };
            Ok(f(&svc)?)
        })?;
    worker
        .join()
        .unwrap_or_else(|_| Err(io::Error::other("the Task Scheduler thread panicked")))
}

/// COM in the multithreaded apartment while it lives. A thread already in
/// the single-threaded apartment (`RPC_E_CHANGED_MODE`) keeps it, and is
/// left as it was on drop.
struct Com(bool);

impl Com {
    fn init() -> io::Result<Com> {
        // SAFETY: balanced in Drop on this thread when it succeeded.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == RPC_E_CHANGED_MODE {
            return Ok(Com(false));
        }
        hr.ok()?;
        Ok(Com(true))
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: CoInitializeEx succeeded on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// A `VT_BSTR` VARIANT, cleared on drop.
struct BstrVariant(VARIANT);

impl BstrVariant {
    fn new(text: &str) -> BstrVariant {
        let mut v = VARIANT::default();
        // SAFETY: a zeroed VARIANT is VT_EMPTY; writing the tag and the
        // matching field makes a valid VT_BSTR that VariantClear frees.
        unsafe {
            let inner = &mut *v.Anonymous.Anonymous;
            inner.vt = VT_BSTR;
            inner.Anonymous.bstrVal = std::mem::ManuallyDrop::new(BSTR::from(text));
        }
        BstrVariant(v)
    }
}

impl Drop for BstrVariant {
    fn drop(&mut self) {
        // SAFETY: a valid VARIANT that owns its BSTR.
        let _ = unsafe { VariantClear(&mut self.0) };
    }
}

/// The Run entry's command: `"<exe>" --hidden`.
pub fn run_command(exe: &Path) -> String {
    format!("\"{}\" --hidden", exe.display())
}

/// Sets the HKCU Run value `Cari` to [`run_command`] of `exe`.
pub fn set_run_entry(exe: &Path) -> io::Result<()> {
    set_run_entry_named(&run_value(), exe)
}

/// Removes the HKCU Run value `Cari`; one that is not there is fine.
pub fn remove_run_entry() -> io::Result<()> {
    remove_run_entry_named(&run_value())
}

/// The HKCU Run value `Cari`, when set.
pub fn run_entry() -> Option<String> {
    run_entry_named(&run_value())
}

fn set_run_entry_named(name: &str, exe: &Path) -> io::Result<()> {
    let key = wide(RUN_KEY);
    let name = wide(name);
    let data = wide(&run_command(exe));
    // SAFETY: the strings are NUL-terminated; `data` holds `cbdata` bytes
    // (its NUL included, as REG_SZ wants).
    unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(name.as_ptr()),
            REG_SZ.0,
            Some(data.as_ptr().cast()),
            (data.len() * 2) as u32,
        )
    }
    .ok()?;
    Ok(())
}

fn remove_run_entry_named(name: &str) -> io::Result<()> {
    let key = wide(RUN_KEY);
    let name = wide(name);
    // SAFETY: the strings are NUL-terminated.
    let status = unsafe {
        RegDeleteKeyValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(name.as_ptr()),
        )
    };
    if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(status.0 as i32))
    }
}

fn run_entry_named(name: &str) -> Option<String> {
    let key = wide(RUN_KEY);
    let name = wide(name);
    let mut buf = vec![0u16; 1024];
    for _ in 0..2 {
        let mut bytes = (buf.len() * 2) as u32;
        // SAFETY: the strings are NUL-terminated; `buf` holds `bytes` bytes.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                PCWSTR(key.as_ptr()),
                PCWSTR(name.as_ptr()),
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut bytes),
            )
        };
        if status == ERROR_SUCCESS {
            let len = (bytes as usize / 2).min(buf.len());
            let text = &buf[..len];
            let end = text.iter().position(|&c| c == 0).unwrap_or(len);
            return Some(String::from_utf16_lossy(&text[..end]));
        }
        // ERROR_MORE_DATA: `bytes` is the size needed; try that once.
        if status.0 != 234 {
            return None;
        }
        buf.resize((bytes as usize).div_ceil(2) + 1, 0);
    }
    None
}

/// Starts the indexer: through the task when it is registered for the
/// current user (no UAC), else with [`launch_indexer_elevated`] (UAC). A
/// task start is not tracked (`Launched::untracked`).
pub fn launch_indexer() -> io::Result<LaunchOutcome> {
    launch_with(
        &|| run_task(&cari_win::current_user_sid()?),
        &launch_indexer_elevated,
    )
}

/// [`launch_indexer`] with the task start and the UAC launch passed in. A
/// task that cannot be read or started falls back to UAC too.
fn launch_with(
    task: &dyn Fn() -> io::Result<bool>,
    runas: &dyn Fn() -> io::Result<LaunchOutcome>,
) -> io::Result<LaunchOutcome> {
    match task() {
        Ok(true) => Ok(LaunchOutcome::Started(Launched::untracked())),
        Ok(false) | Err(_) => runas(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::path::PathBuf;

    const SID: &str = "S-1-5-21-1-2-3-1001";

    #[test]
    fn task_xml_has_logon_trigger_highest_and_exe() {
        let exe = Path::new(r"C:\Program Files\Cari\cari.exe");
        let xml = task_xml(SID, exe);
        for part in [
            r#"<Task version="1.4" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">"#,
            "<Description>Cari: pengindeks fail / file indexer</Description>",
            "<LogonTrigger>",
            "<UserId>S-1-5-21-1-2-3-1001</UserId>",
            "<LogonType>InteractiveToken</LogonType>",
            "<RunLevel>HighestAvailable</RunLevel>",
            "<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>",
            "<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>",
            "<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>",
            "<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>",
            "<Priority>6</Priority>",
            "<AllowHardTerminate>true</AllowHardTerminate>",
            r"<Command>C:\Program Files\Cari\cari.exe</Command>",
            "<Arguments>--indexer</Arguments>",
        ] {
            assert!(xml.contains(part), "missing {part}\n{xml}");
        }
        // The trigger and the principal both name the user.
        assert_eq!(
            xml.matches("<UserId>S-1-5-21-1-2-3-1001</UserId>").count(),
            2
        );

        let odd = task_xml(SID, Path::new(r"C:\A&B <x>\cari.exe"));
        assert!(
            odd.contains(r"<Command>C:\A&amp;B &lt;x&gt;\cari.exe</Command>"),
            "{odd}"
        );
        assert!(!odd.contains("A&B"));
    }

    #[test]
    fn folder_descriptor_gives_users_no_write() {
        assert_eq!(FOLDER_SDDL, "D:P(A;;FA;;;BA)(A;;FA;;;SY)(A;;FRFX;;;AU)");
    }

    #[test]
    fn task_names_and_descriptor() {
        assert_eq!(task_path(SID), r"\Cari\S-1-5-21-1-2-3-1001");
        assert_eq!(
            task_sddl(SID),
            "D:P(A;;FA;;;BA)(A;;FA;;;SY)(A;;FRFX;;;S-1-5-21-1-2-3-1001)"
        );
        assert_eq!(
            run_command(Path::new(r"C:\Program Files\Cari\cari.exe")),
            r#""C:\Program Files\Cari\cari.exe" --hidden"#
        );
    }

    #[test]
    fn only_sids_reach_the_task() {
        assert!(check_sid(SID).is_ok());
        assert!(check_sid("S-1-5-18").is_ok());
        for bad in [
            "",
            "S-1-",
            "S-1-5-",
            "S-1-5-18)(A;;FA;;;WD",
            r"..\x",
            "S-1-5-1a",
        ] {
            assert!(check_sid(bad).is_err(), "{bad:?}");
            assert!(!task_registered(bad));
            assert!(run_task(bad).is_err());
        }
    }

    #[test]
    fn run_entry_roundtrip() {
        let name = format!("CariTest-{}", std::process::id());
        /// Removes the test value however the test ends.
        struct Cleanup<'a>(&'a str);
        impl Drop for Cleanup<'_> {
            fn drop(&mut self) {
                let _ = remove_run_entry_named(self.0);
            }
        }
        let _cleanup = Cleanup(&name);
        let exe = PathBuf::from(r"C:\Program Files\Cari\cari.exe");
        assert_eq!(run_entry_named(&name), None);
        set_run_entry_named(&name, &exe).unwrap();
        assert_eq!(run_entry_named(&name), Some(run_command(&exe)));
        // Set again: replaced, not added.
        let other = PathBuf::from(r"D:\Elsewhere\cari.exe");
        set_run_entry_named(&name, &other).unwrap();
        assert_eq!(run_entry_named(&name), Some(run_command(&other)));
        remove_run_entry_named(&name).unwrap();
        assert_eq!(run_entry_named(&name), None);
        // Removing what is not there is fine.
        remove_run_entry_named(&name).unwrap();
    }

    #[test]
    fn unregistered_task_is_not_run() {
        // Never the real `\Cari` (final review M3): a test folder that does
        // not exist, so neither does the task.
        let sid = "S-1-5-21-1-2-3-999";
        let folder = format!(r"\CariTest\{}", std::process::id());
        assert!(!run_task_in(&folder, sid).unwrap());
        assert!(!task_state_in(&folder, sid).unwrap());
    }

    #[test]
    fn task_state_tells_a_failure_from_no_task() {
        let folder = format!(r"\CariTest\{}", std::process::id());
        assert!(!task_state_in(&folder, "S-1-5-21-1-2-3-999").unwrap());
        assert!(task_state_in(&folder, "not-a-sid").is_err());
        assert!(task_state("not-a-sid").is_err());
        assert!(!task_registered("not-a-sid"));
    }

    #[test]
    fn launch_prefers_the_task() {
        let runas_calls = Cell::new(0);
        let runas = || {
            runas_calls.set(runas_calls.get() + 1);
            Ok(LaunchOutcome::Refused)
        };
        let started = launch_with(&|| Ok(true), &runas).unwrap();
        assert!(matches!(started, LaunchOutcome::Started(ref p) if p.pid().is_none()));
        assert_eq!(runas_calls.get(), 0);

        let r = launch_with(&|| Ok(false), &runas).unwrap();
        assert!(matches!(r, LaunchOutcome::Refused));
        assert_eq!(runas_calls.get(), 1);

        // A task that cannot be read falls back to UAC too.
        let r = launch_with(&|| Err(io::Error::other("no scheduler")), &runas).unwrap();
        assert!(matches!(r, LaunchOutcome::Refused));
        assert_eq!(runas_calls.get(), 2);
    }

    #[test]
    fn scheduler_calls_work_from_a_single_threaded_apartment() {
        // The window's thread and the UAC launch use OLE; a task query from
        // there must neither fail nor leave that apartment changed.
        let _ole = crate::Ole::init().unwrap();
        let folder = format!(r"\CariTest\{}", std::process::id());
        assert!(!run_task_in(&folder, "S-1-5-21-1-2-3-999").unwrap());
        drop(_ole);
        let _ole = crate::Ole::init().unwrap();
    }

    /// The DACL of task folder `folder`, as SDDL.
    fn folder_dacl(folder: &str) -> io::Result<String> {
        const DACL_SECURITY_INFORMATION: i32 = 4;
        let folder = folder.to_string();
        with_scheduler(move |svc| unsafe {
            Ok(svc
                .GetFolder(&BSTR::from(folder.as_str()))?
                .GetSecurityDescriptor(DACL_SECURITY_INFORMATION)?
                .to_string())
        })
    }

    /// Deletes test folder `folder` (and `\CariTest` when empty).
    fn remove_test_folder(folder: &str, sid: &str) {
        let _ = delete_task_in(folder, sid);
        let folder = folder.to_string();
        let _ = with_scheduler(move |svc| unsafe {
            let root = svc.GetFolder(&BSTR::from(r"\"))?;
            let _ = root.DeleteFolder(&relative(&folder), 0);
            root.DeleteFolder(&BSTR::from("CariTest"), 0)
        });
    }

    /// Final review M4: the folder is admin-only, made so or reset to it.
    #[test]
    #[ignore = "needs an elevated terminal"]
    fn task_folder_is_admin_only() {
        let sid = cari_win::current_user_sid().unwrap();
        let folder = format!(r"\CariTest\{}-folder", std::process::id());
        let cmd = Path::new(r"C:\Windows\System32\cmd.exe");
        /// Removes the test folder however the test ends.
        struct Cleanup<'a>(&'a str, &'a str);
        impl Drop for Cleanup<'_> {
            fn drop(&mut self) {
                remove_test_folder(self.0, self.1);
            }
        }
        let _cleanup = Cleanup(&folder, &sid);
        // Made by registering.
        register_task_in(&folder, &sid, cmd, "/c exit 0").unwrap();
        let made = folder_dacl(&folder).unwrap();
        assert!(admin_only(&made), "{made}");
        remove_test_folder(&folder, &sid);

        // Found with users' write: reset.
        let open = "D:P(A;;FA;;;BA)(A;;FA;;;SY)(A;;FA;;;AU)";
        let made_open = folder.clone();
        with_scheduler(move |svc| unsafe {
            svc.GetFolder(&BSTR::from(r"\"))?
                .CreateFolder(&relative(&made_open), &BstrVariant::new(open).0)
                .map(|_| ())
        })
        .unwrap();
        let before = folder_dacl(&folder).unwrap();
        assert!(!admin_only(&before), "{before}");
        register_task_in(&folder, &sid, cmd, "/c exit 0").unwrap();
        let reset = folder_dacl(&folder).unwrap();
        assert!(admin_only(&reset), "{reset}");
    }

    /// The access mask of an SDDL rights field: hex (`0x1200a9`, as
    /// Windows usually prints it) or two-letter tokens (`FRFX`). `None` for
    /// a token not known here, which the check counts as unsafe.
    fn rights_mask(rights: &str) -> Option<u32> {
        if let Some(hex) = rights
            .strip_prefix("0x")
            .or_else(|| rights.strip_prefix("0X"))
        {
            return u32::from_str_radix(hex, 16).ok();
        }
        if !rights.len().is_multiple_of(2) || !rights.is_ascii() {
            return None;
        }
        (0..rights.len()).step_by(2).try_fold(0u32, |mask, i| {
            let bits = match &rights[i..i + 2] {
                "GA" => 0x1000_0000,
                "GR" => 0x8000_0000,
                "GW" => 0x4000_0000,
                "GX" => 0x2000_0000,
                "FA" => 0x001F_01FF,
                "FR" => 0x0012_0089,
                "FW" => 0x0012_0116,
                "FX" => 0x0012_00A0,
                "RC" => 0x0002_0000,
                "SD" => 0x0001_0000,
                "WD" => 0x0004_0000,
                "WO" => 0x0008_0000,
                _ => return None,
            };
            Some(mask | bits)
        })
    }

    /// Whether an access mask lets its holder change the folder: write or
    /// append data, write EA or attributes, DELETE, WRITE_DAC, WRITE_OWNER,
    /// GENERIC_WRITE or GENERIC_ALL (FA and FW include some of these).
    fn writes(mask: u32) -> bool {
        const WRITE_BITS: u32 = 0x0000_0002 // FILE_WRITE_DATA (add file)
            | 0x0000_0004 // FILE_APPEND_DATA (add subfolder)
            | 0x0000_0010 // FILE_WRITE_EA
            | 0x0000_0100 // FILE_WRITE_ATTRIBUTES
            | 0x0001_0000 // DELETE
            | 0x0004_0000 // WRITE_DAC
            | 0x0008_0000 // WRITE_OWNER
            | 0x4000_0000 // GENERIC_WRITE
            | 0x1000_0000; // GENERIC_ALL
        mask & WRITE_BITS != 0
    }

    /// Whether DACL `dacl` (SDDL) is admin-only: protected, full control
    /// for BA and SY, and no other allow ACE with a write right.
    fn admin_only(dacl: &str) -> bool {
        const FULL: u32 = 0x001F_01FF;
        let Some(aces) = dacl.strip_prefix("D:P") else {
            return false;
        };
        let aces: Vec<Vec<&str>> = aces
            .split('(')
            .skip(1)
            .filter_map(|ace| ace.strip_suffix(')'))
            .map(|ace| ace.split(';').collect())
            .collect();
        let full_for = |who: &str| {
            aces.iter().any(|f| {
                f.len() == 6
                    && f[0] == "A"
                    && f[5] == who
                    && rights_mask(f[2]).is_some_and(|m| m & FULL == FULL || m & 0x1000_0000 != 0)
            })
        };
        let others_read_only = aces
            .iter()
            .filter(|f| f.first() == Some(&"A"))
            .filter(|f| f.len() != 6 || (f[5] != "BA" && f[5] != "SY"))
            .all(|f| f.len() == 6 && rights_mask(f[2]).is_some_and(|m| !writes(m)));
        full_for("BA") && full_for("SY") && others_read_only
    }

    #[test]
    fn admin_only_decodes_the_folder_rights() {
        let with = |ace: &str| format!("D:P(A;;FA;;;BA)(A;;FA;;;SY){ace}");
        // As made, as Windows prints it, and with read-only extras.
        assert!(admin_only(FOLDER_SDDL));
        assert!(admin_only(&with("(A;;0x1200a9;;;AU)")));
        assert!(admin_only(&with("(A;;FR;;;AU)(A;;GRGX;;;BU)")));
        assert!(admin_only(
            "D:P(A;;0x1f01ff;;;BA)(A;;0x1f01ff;;;SY)(A;;0x1200a9;;;AU)"
        ));
        // Any write for anyone else fails, however it is written.
        for bad in [
            "(A;;0x120116;;;AU)",
            "(A;;FA;;;AU)",
            "(A;;FW;;;AU)",
            "(A;;GA;;;AU)",
            "(A;;0x40000;;;AU)",
            "(A;;0x1200a9;;;S-1-5-21-1-2-3-1001)(A;;0x2;;;S-1-5-21-1-2-3-1001)",
            "(A;;ZZ;;;AU)",
            "(A;;0xnothex;;;AU)",
        ] {
            assert!(!admin_only(&with(bad)), "{bad}");
        }
        // Not protected, or no full control for BA or SY.
        assert!(!admin_only("D:(A;;FA;;;BA)(A;;FA;;;SY)"));
        assert!(!admin_only("D:P(A;;FA;;;SY)(A;;0x1200a9;;;AU)"));
        assert!(!admin_only("D:P(A;;FR;;;BA)(A;;FA;;;SY)"));
    }

    #[test]
    #[ignore = "needs an elevated terminal"]
    fn register_run_delete_roundtrip() {
        let sid = cari_win::current_user_sid().unwrap();
        let folder = format!(r"\CariTest\{}", std::process::id());
        let cmd = Path::new(r"C:\Windows\System32\cmd.exe");
        register_task_in(&folder, &sid, cmd, "/c exit 0").unwrap();
        let outcome = (|| -> io::Result<()> {
            assert!(task_state_in(&folder, &sid)?);
            assert!(run_task_in(&folder, &sid)?);
            Ok(())
        })();
        let emptied = delete_task_in(&folder, &sid);
        // The parent test folder goes too when nothing else is in it.
        let _ = with_scheduler(|svc| unsafe {
            svc.GetFolder(&BSTR::from(r"\"))?
                .DeleteFolder(&BSTR::from("CariTest"), 0)
        });
        outcome.unwrap();
        assert!(emptied.unwrap());
        assert!(!task_state_in(&folder, &sid).unwrap());
        let gone = with_scheduler(move |svc| {
            unsafe { svc.GetFolder(&BSTR::from(folder.as_str())) }.map(|_| ())
        })
        .is_err();
        assert!(gone, "the test folder is still there");
    }
}
