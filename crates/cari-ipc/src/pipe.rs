//! The named-pipe transport between the indexer (server) and the UI and CLI
//! (clients).
//!
//! The pipe is a plain byte stream (`PIPE_TYPE_BYTE`); messages are framed
//! by [`crate::proto`]. Each connection is meant to be served on its own
//! thread with blocking calls. Handles are opened for overlapped I/O and
//! every call waits for its own completion, so a connection and its
//! [`PipeConn::try_clone`] can read and write at the same time from two
//! threads (synchronous handles would serialise the two).
//!
//! Security:
//! - only `allowed_sid` and SYSTEM may open the pipe (DACL), remote clients
//!   are refused (`PIPE_REJECT_REMOTE_CLIENTS`), and the first instance is
//!   created with `FILE_FLAG_FIRST_PIPE_INSTANCE`, so binding a name another
//!   process already owns fails;
//! - [`PipeServer::accept`] reports the client's user SID from its process
//!   token, never from anything the client sends;
//! - [`PipeClient::connect`] refuses a server whose executable is not Cari,
//!   so a process squatting the name cannot pose as the indexer.

use std::io::{self, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_NO_DATA,
    ERROR_OPERATION_ABORTED, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED,
    ERROR_SEM_TIMEOUT, HANDLE, INVALID_HANDLE_VALUE, LocalFree, WAIT_FAILED, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FlushFileBuffers,
    OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
    WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeServerProcessId,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
    PIPE_WAIT, WaitNamedPipeW,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects,
};

/// Kernel buffer of each direction of a pipe instance, in bytes.
const BUFFER: u32 = 64 * 1024;
/// Pause between attempts while the pipe does not exist yet.
const RETRY: Duration = Duration::from_millis(20);
/// What a client may do with the pipe: FILE_READ_DATA | FILE_WRITE_DATA |
/// FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES | SYNCHRONIZE. Not
/// FILE_CREATE_PIPE_INSTANCE (0x4, which `GENERIC_WRITE` would include as
/// FILE_APPEND_DATA) nor WRITE_DAC.
const CLIENT_ACCESS: u32 = 0x0010_0183;
/// [`CLIENT_ACCESS`] plus READ_CONTROL: what the elevated server's DACL
/// grants the user.
const USER_GRANT: u32 = CLIENT_ACCESS | 0x0002_0000;
/// Where the installed copy is when Program Files cannot be looked up.
const INSTALLED_EXE_FALLBACK: &str = r"C:\Program Files\Cari\cari.exe";

/// The pipe of the indexer serving user `sid`: `\\.\pipe\cari-<sid>`.
pub fn pipe_name(sid: &str) -> String {
    format!(r"\\.\pipe\cari-{sid}")
}

/// Test-only override of the indexer's pipe name, so tests never meet a
/// real indexer. It is not a user setting. A value without the
/// `\\.\pipe\` prefix gets it.
pub const PIPE_ENV: &str = "CARI_PIPE";

/// The pipe the indexer of user `sid` listens on and clients connect to:
/// [`PIPE_ENV`] when it is set and not blank, else [`pipe_name`].
pub fn indexer_pipe_name(sid: &str) -> String {
    pipe_name_from(std::env::var(PIPE_ENV).ok(), sid)
}

fn pipe_name_from(env: Option<String>, sid: &str) -> String {
    const PREFIX: &str = r"\\.\pipe\";
    match env.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
        Some(v)
            if v.get(..PREFIX.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(PREFIX)) =>
        {
            v.to_string()
        }
        Some(v) => format!("{PREFIX}{v}"),
        None => pipe_name(sid),
    }
}

/// The server end: owns the pipe name for as long as it lives.
///
/// Exactly one instance is listening at any time (created by `bind`,
/// replaced as soon as a client takes it), so the name never lapses while
/// the server runs and another process cannot take it over between
/// connections. Keeping a single listening instance also means a client can
/// never land on an instance no `accept` will pick up.
pub struct PipeServer {
    name: Vec<u16>,
    security: SecurityDescriptor,
    /// Held locked for the whole of an `accept`, so concurrent calls take
    /// turns.
    listening: Mutex<Listening>,
    stop: Arc<Stop>,
}

/// The listening instance, or why the last attempt to create one failed.
struct Listening {
    instance: Option<OwnedHandle>,
    error: Option<io::Error>,
}

/// Stops a [`PipeServer`]'s `accept` calls from another thread.
#[derive(Clone)]
pub struct PipeWaker {
    stop: Arc<Stop>,
}

/// The shared stop signal: a flag, and a manual-reset event that wakes
/// every thread blocked in `accept`.
struct Stop {
    flag: AtomicBool,
    event: OwnedHandle,
}

impl PipeServer {
    /// Creates the first instance of `name`, open only to `allowed_sid` and
    /// SYSTEM. Fails with `AlreadyExists` when another process (or another
    /// `PipeServer`) owns the name, and with `InvalidInput` when
    /// `allowed_sid` is not a SID.
    pub fn bind(name: &str, allowed_sid: &str) -> io::Result<PipeServer> {
        if !is_sid(allowed_sid) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("not a SID: {allowed_sid:?}"),
            ));
        }
        let sddl = pipe_sddl(allowed_sid, cari_win::is_elevated());
        PipeServer::bind_sddl(name, &sddl)
    }

    /// `bind` with an explicit security descriptor.
    fn bind_sddl(name: &str, sddl: &str) -> io::Result<PipeServer> {
        let security = SecurityDescriptor::from_sddl(sddl)?;
        let name = wide(name);
        let first = create_instance(&name, &security, true).map_err(|e| {
            match e.raw_os_error().map(|c| c as u32) {
                Some(ERROR_ACCESS_DENIED | ERROR_PIPE_BUSY) => io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "the pipe name is already in use by another process",
                ),
                _ => e,
            }
        })?;
        Ok(PipeServer {
            name,
            security,
            listening: Mutex::new(Listening {
                instance: Some(first),
                error: None,
            }),
            stop: Arc::new(Stop {
                flag: AtomicBool::new(false),
                event: manual_reset_event()?,
            }),
        })
    }

    /// Blocks until a client connects; returns the connection and the
    /// client's user SID (from its process token).
    ///
    /// May be called from several threads; the calls take turns. A client
    /// that hangs up before it is accepted, or whose user cannot be
    /// determined, is dropped and the wait goes on. After
    /// [`PipeWaker::wake`], blocked and later calls return `Interrupted`.
    pub fn accept(&self) -> io::Result<(PipeConn, String)> {
        let mut listening = self.listening.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if self.stop.is_set() {
                return Err(interrupted());
            }
            let instance = match listening.instance.take() {
                Some(h) => h,
                None => match listening.error.take() {
                    // Report why the replacement could not be made.
                    Some(e) => return Err(e),
                    None => create_instance(&self.name, &self.security, false)?,
                },
            };
            let waited = wait_for_client(&instance, &self.stop);
            match waited {
                Ok(Waited::Stopped) => {
                    // A cancelled wait leaves the instance listening; keep it
                    // to hold the name.
                    listening.instance = Some(instance);
                    return Err(interrupted());
                }
                // Connected just as the server stopped: drop the client.
                Ok(Waited::StoppedConnected) => return Err(interrupted()),
                Err(e) => return Err(e),
                Ok(Waited::Client | Waited::Left) => {}
            }
            // Replace it before it is handed out or dropped, so the name
            // stays ours. A failure is reported by the next call; the
            // instance in hand holds the name meanwhile.
            match create_instance(&self.name, &self.security, false) {
                Ok(h) => listening.instance = Some(h),
                Err(e) => listening.error = Some(e),
            }
            if matches!(waited, Ok(Waited::Left)) {
                continue;
            }
            if self.stop.is_set() {
                return Err(interrupted());
            }
            let conn = PipeConn::new(instance, true)?;
            // Fail closed: a client we cannot attribute to a user is dropped.
            if let Ok(sid) = client_sid(&conn) {
                return Ok((conn, sid));
            }
        }
    }

    /// A handle that stops this server's `accept` calls; see
    /// [`PipeWaker::wake`].
    pub fn waker(&self) -> PipeWaker {
        PipeWaker {
            stop: self.stop.clone(),
        }
    }
}

impl PipeWaker {
    /// Makes every `accept` of the server, blocked now or called later,
    /// return `Interrupted`. Connections already accepted are not touched.
    /// Used to shut the indexer down.
    pub fn wake(&self) {
        self.stop.flag.store(true, Ordering::SeqCst);
        // SAFETY: the event handle is owned by `Stop` and open.
        unsafe { SetEvent(raw(&self.stop.event)) };
    }
}

impl Stop {
    fn is_set(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

/// How a wait for a client ended.
enum Waited {
    Client,
    /// The client hung up before it was accepted.
    Left,
    /// The server was stopped; the instance is still listening.
    Stopped,
    /// The server was stopped, but a client connected first.
    StoppedConnected,
}

/// Waits for a client on `instance`, or until the server is stopped.
fn wait_for_client(instance: &OwnedHandle, stop: &Stop) -> io::Result<Waited> {
    let event = manual_reset_event()?;
    let mut ov = overlapped(&event);
    let h = raw(instance);
    // SAFETY: `h` is a pipe instance opened for overlapped I/O; `ov` and its
    // event stay alive until the operation is complete or cancelled below.
    if unsafe { ConnectNamedPipe(h, &mut ov) } != 0 {
        return Ok(Waited::Client);
    }
    match last_error() {
        ERROR_PIPE_CONNECTED => return Ok(Waited::Client),
        ERROR_NO_DATA => return Ok(Waited::Left),
        ERROR_IO_PENDING => {}
        _ => return Err(io::Error::last_os_error()),
    }
    let events = [raw(&event), raw(&stop.event)];
    // SAFETY: both handles are open events.
    let woke = unsafe { WaitForMultipleObjects(2, events.as_ptr(), 0, INFINITE) };
    let wait_error = (woke == WAIT_FAILED).then(io::Error::last_os_error);
    let mut n = 0u32;
    if woke != WAIT_OBJECT_0 {
        // Stopped (or the wait failed): cancel, then wait for the
        // cancellation so `ov` is no longer in use when it goes away.
        // SAFETY: `ov` is the pending operation on `h`.
        let connected = unsafe {
            CancelIoEx(h, &ov);
            GetOverlappedResult(h, &ov, &mut n, 1) != 0
        };
        return match wait_error {
            Some(e) => Err(e),
            None if connected => Ok(Waited::StoppedConnected),
            None => Ok(Waited::Stopped),
        };
    }
    // SAFETY: the operation is complete, so this does not block.
    if unsafe { GetOverlappedResult(h, &ov, &mut n, 0) } != 0 {
        return Ok(Waited::Client);
    }
    match last_error() {
        ERROR_NO_DATA | ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED | ERROR_OPERATION_ABORTED => {
            Ok(Waited::Left)
        }
        _ => Err(io::Error::last_os_error()),
    }
}

/// The user SID of the client at the other end of a server connection,
/// from the client's own token (impersonated for a moment), not looked up
/// by its process id.
fn client_sid(conn: &PipeConn) -> io::Result<String> {
    cari_win::pipe_client_sid(raw(&conn.handle))
}

/// Whether a pipe called `name` exists, asked without connecting to it
/// (`WaitNamedPipeW` with the shortest wait): a server that is stopping
/// gets no connection it would have to answer. The pipe exists until its
/// server has dropped its last instance.
pub fn pipe_exists(name: &str) -> io::Result<bool> {
    let name = wide(name);
    // SAFETY: `name` is NUL-terminated.
    if unsafe { WaitNamedPipeW(name.as_ptr(), 1) } != 0 {
        return Ok(true);
    }
    match last_error() {
        ERROR_FILE_NOT_FOUND => Ok(false),
        // Every instance busy: it exists.
        ERROR_SEM_TIMEOUT => Ok(true),
        code => Err(io::Error::from_raw_os_error(code as i32)),
    }
}

/// Opens client connections.
pub struct PipeClient;

impl PipeClient {
    /// Connects within `timeout`, then checks that the server process's exe
    /// is this executable or the installed copy
    /// (`cari_win::install::installed_exe`, `C:\Program Files\Cari\cari.exe`
    /// if that fails), or one of them renamed aside by a self-update while
    /// running; anything else gives `PermissionDenied` ("not the Cari
    /// indexer").
    pub fn connect(name: &str, timeout: Duration) -> io::Result<PipeConn> {
        let installed = cari_win::install::installed_exe()
            .unwrap_or_else(|_| PathBuf::from(INSTALLED_EXE_FALLBACK));
        let mut allowed = vec![installed];
        if let Ok(exe) = std::env::current_exe() {
            allowed.push(exe);
        }
        PipeClient::connect_expecting(name, timeout, &allowed)
    }

    /// Like [`PipeClient::connect`] with an explicit list of acceptable
    /// server executables. Paths are compared canonicalised, without a
    /// `\\?\` prefix and ignoring case. An exe that a self-update renamed
    /// while it ran (`<stem>.old.exe`, `<stem>.old-<digits>.exe`, in the same
    /// folder as an allowed exe) is accepted too.
    pub fn connect_expecting(
        name: &str,
        timeout: Duration,
        allowed: &[PathBuf],
    ) -> io::Result<PipeConn> {
        let conn = PipeClient::connect_unchecked(name, timeout)?;
        let server = server_exe(&conn).map_err(|e| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("not the Cari indexer: cannot identify the server ({e})"),
            )
        })?;
        if server_allowed(&server, allowed) {
            Ok(conn)
        } else {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("not the Cari indexer: {}", server.display()),
            ))
        }
    }

    /// Connects within `timeout` without checking who the server is (for
    /// tests that run the server in the test executable).
    ///
    /// While the pipe does not exist the attempt is repeated every 20 ms;
    /// while every instance is busy it waits for one. When time runs out
    /// the error is `NotFound` if the pipe did not exist at the last try,
    /// else `TimedOut`. Any other failure, such as a DACL refusal
    /// (`PermissionDenied`), is returned at once.
    pub fn connect_unchecked(name: &str, timeout: Duration) -> io::Result<PipeConn> {
        let name = wide(name);
        let deadline = Instant::now() + timeout;
        loop {
            // SAFETY: `name` is NUL-terminated; the security attributes and
            // template may be null.
            let h = unsafe {
                CreateFileW(
                    name.as_ptr(),
                    CLIENT_ACCESS,
                    0,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    // The server may identify but never impersonate us.
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    std::ptr::null_mut(),
                )
            };
            if h != INVALID_HANDLE_VALUE {
                // SAFETY: a fresh handle from CreateFileW, owned from here on.
                let handle = unsafe { OwnedHandle::from_raw_handle(h) };
                return PipeConn::new(handle, false);
            }
            // Whether the pipe exists now: it can come and go between tries.
            let exists = match last_error() {
                ERROR_FILE_NOT_FOUND => false,
                ERROR_PIPE_BUSY => true,
                // ERROR_ACCESS_DENIED (the DACL) gives PermissionDenied.
                code => return Err(io::Error::from_raw_os_error(code as i32)),
            };
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(if exists {
                    io::Error::new(io::ErrorKind::TimedOut, "the indexer is busy")
                } else {
                    io::Error::new(io::ErrorKind::NotFound, "the indexer is not running")
                });
            }
            if exists {
                let ms = u32::try_from(left.as_millis()).unwrap_or(u32::MAX).max(1);
                // A false return (timeout, or the pipe went away) just goes
                // round the loop again.
                // SAFETY: `name` is NUL-terminated.
                unsafe { WaitNamedPipeW(name.as_ptr(), ms) };
            } else {
                std::thread::sleep(RETRY.min(left));
            }
        }
    }
}

/// The executable of the process at the other end of a client connection.
fn server_exe(conn: &PipeConn) -> io::Result<PathBuf> {
    let mut pid = 0u32;
    // SAFETY: the handle is a connected client end; `pid` is a valid out
    // pointer.
    if unsafe { GetNamedPipeServerProcessId(raw(&conn.handle), &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    cari_win::process_image_path(pid)
}

/// Whether `server` is one of `allowed`, or one of them renamed aside by
/// `cari_update::swap::install` (same folder, an exact old name).
fn server_allowed(server: &Path, allowed: &[PathBuf]) -> bool {
    let server_key = path_key(server);
    let server_dir = server.parent().map(path_key);
    allowed.iter().any(|a| {
        path_key(a) == server_key
            || (server
                .file_name()
                .is_some_and(|n| cari_update::swap::is_old_name(a, n))
                && server_dir.is_some()
                && a.parent().map(path_key) == server_dir)
    })
}

/// `path` canonicalised when it exists, without a verbatim prefix,
/// lowercased: two paths to one file give the same key.
fn path_key(path: &Path) -> String {
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let text = canon.to_string_lossy();
    let plain = if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        text.strip_prefix(r"\\?\").unwrap_or(&text).to_string()
    };
    plain.to_lowercase()
}

/// One end of a connection: `Read + Write + Send`.
///
/// Dropping the last clone of a server end flushes what is still unread
/// (waiting for the client to read it) and disconnects the client.
pub struct PipeConn {
    handle: OwnedHandle,
    /// Signals completion of this clone's I/O; one per clone because each
    /// clone may have an operation in flight.
    event: OwnedHandle,
    _end: Arc<End>,
}

/// The original handle of a connection, shared by all its clones.
struct End {
    handle: OwnedHandle,
    server: bool,
    /// Set by [`PipeConn::shutdown`]; no further I/O is started.
    shut: AtomicBool,
}

impl Drop for End {
    fn drop(&mut self) {
        if self.server {
            let h = raw(&self.handle);
            // SAFETY: `h` is an open server instance; both calls only fail
            // (harmlessly) when the client is already gone.
            unsafe {
                FlushFileBuffers(h);
                DisconnectNamedPipe(h);
            }
        }
    }
}

impl PipeConn {
    fn new(handle: OwnedHandle, server: bool) -> io::Result<PipeConn> {
        let own = handle.try_clone()?;
        Ok(PipeConn {
            handle: own,
            event: manual_reset_event()?,
            _end: Arc::new(End {
                handle,
                server,
                shut: AtomicBool::new(false),
            }),
        })
    }

    /// Another handle to the same connection (`DuplicateHandle`), e.g. for
    /// a reader thread while this one writes.
    pub fn try_clone(&self) -> io::Result<PipeConn> {
        Ok(PipeConn {
            handle: self.handle.try_clone()?,
            event: manual_reset_event()?,
            _end: self._end.clone(),
        })
    }

    /// Cancels every read and write in progress on this connection, from
    /// any clone and any thread, and makes all later ones fail with
    /// `ConnectionAborted`. Lets another thread unblock a stuck reader or
    /// writer; the connection is closed when the clones are dropped.
    pub fn shutdown(&self) {
        self._end.shut.store(true, Ordering::SeqCst);
        // SAFETY: the handle is open; a null OVERLAPPED cancels all of this
        // process's I/O on the connection.
        unsafe { CancelIoEx(raw(&self.handle), std::ptr::null()) };
    }

    /// Runs one overlapped read or write and waits for it.
    fn io(&mut self, op: impl FnOnce(HANDLE, *mut OVERLAPPED) -> i32) -> io::Result<u32> {
        if self._end.shut.load(Ordering::SeqCst) {
            return Err(shut_down());
        }
        let h = raw(&self.handle);
        let mut ov = overlapped(&self.event);
        let mut n = 0u32;
        if op(h, &mut ov) == 0 && last_error() != ERROR_IO_PENDING {
            return Err(io::Error::last_os_error());
        }
        // `shutdown` sets the flag before cancelling, so either its cancel
        // caught this operation or the flag is visible now.
        if self._end.shut.load(Ordering::SeqCst) {
            // SAFETY: `ov` is the operation just started on `h`.
            unsafe { CancelIoEx(h, &ov) };
        }
        // SAFETY: `ov` belongs to the operation just started on `h`; waiting
        // here keeps it alive until that operation is complete.
        if unsafe { GetOverlappedResult(h, &ov, &mut n, 1) } == 0 {
            let e = io::Error::last_os_error();
            return Err(if last_error_of(&e) == ERROR_OPERATION_ABORTED {
                shut_down()
            } else {
                e
            });
        }
        Ok(n)
    }
}

impl Read for PipeConn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        let ptr = buf.as_mut_ptr();
        // SAFETY: `ptr` points to `len` writable bytes that outlive the
        // operation, since `io` waits for it.
        let result = self.io(|h, ov| unsafe { ReadFile(h, ptr, len, std::ptr::null_mut(), ov) });
        match result {
            Ok(n) => Ok(n as usize),
            // The other end hung up: end of stream.
            Err(e)
                if matches!(
                    e.raw_os_error().map(|c| c as u32),
                    Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED | ERROR_NO_DATA)
                ) =>
            {
                Ok(0)
            }
            Err(e) => Err(e),
        }
    }
}

impl Write for PipeConn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        let ptr = buf.as_ptr();
        // SAFETY: `ptr` points to `len` readable bytes that outlive the
        // operation, since `io` waits for it.
        let n = self.io(|h, ov| unsafe { WriteFile(h, ptr, len, std::ptr::null_mut(), ov) })?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        Ok(n as usize)
    }

    fn flush(&mut self) -> io::Result<()> {
        // Writes complete only once the bytes are in the pipe.
        Ok(())
    }
}

/// A security descriptor made from SDDL, freed on drop.
struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

// SAFETY: the descriptor is never written after creation and only read by
// CreateNamedPipeW, so sharing it between threads is sound.
unsafe impl Send for SecurityDescriptor {}
// SAFETY: as above.
unsafe impl Sync for SecurityDescriptor {}

impl SecurityDescriptor {
    fn from_sddl(sddl: &str) -> io::Result<SecurityDescriptor> {
        let sddl = wide(sddl);
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `sddl` is NUL-terminated; `sd` is a valid out pointer and
        // the size out parameter may be null.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(SecurityDescriptor(sd))
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by the system with LocalAlloc, freed once.
        unsafe { LocalFree(self.0) };
    }
}

/// Creates one instance of the pipe `name` with `security`.
fn create_instance(
    name: &[u16],
    security: &SecurityDescriptor,
    first: bool,
) -> io::Result<OwnedHandle> {
    let attrs = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: security.0,
        bInheritHandle: 0,
    };
    let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if first {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    // SAFETY: `name` is NUL-terminated and `attrs` points to a live
    // descriptor for the whole call.
    let h = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            BUFFER,
            BUFFER,
            0,
            &attrs,
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a fresh handle from CreateNamedPipeW, owned from here on.
    Ok(unsafe { OwnedHandle::from_raw_handle(h) })
}

fn manual_reset_event() -> io::Result<OwnedHandle> {
    // SAFETY: null attributes and name are allowed.
    let h = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    if h.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a fresh event handle, owned from here on.
    Ok(unsafe { OwnedHandle::from_raw_handle(h) })
}

fn overlapped(event: &OwnedHandle) -> OVERLAPPED {
    // SAFETY: OVERLAPPED is plain data and all zeroes is its initial state.
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.hEvent = raw(event);
    ov
}

fn raw(h: &OwnedHandle) -> HANDLE {
    h.as_raw_handle()
}

fn last_error() -> u32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32
}

fn last_error_of(e: &io::Error) -> u32 {
    e.raw_os_error().unwrap_or(0) as u32
}

fn shut_down() -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionAborted,
        "the connection was shut down",
    )
}

/// The DACL of the pipe for user `allowed_sid`.
///
/// Elevated (the real indexer): SYSTEM and Administrators get full access,
/// which the elevated server uses to create later instances; the user gets
/// only [`USER_GRANT`], so a same-user process can connect but can neither
/// add instances to the name (denying service to the UI) nor rewrite the
/// DACL.
///
/// Not elevated (tests, development): the server runs as the user, so
/// there is no privilege boundary to defend, and the user needs full access
/// for the server to create later instances.
fn pipe_sddl(allowed_sid: &str, elevated: bool) -> String {
    if elevated {
        format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x{USER_GRANT:x};;;{allowed_sid})")
    } else {
        format!("D:P(A;;GA;;;{allowed_sid})(A;;GA;;;SY)")
    }
}

fn interrupted() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "the pipe server is stopping")
}

/// `S-<digits>(-<digits>)+`, so it cannot change the meaning of the SDDL it
/// is pasted into.
fn is_sid(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("S-") else {
        return false;
    };
    let parts: Vec<&str> = rest.split('-').collect();
    parts.len() >= 2
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;
    use windows_sys::Win32::System::Pipes::SetNamedPipeHandleState;

    fn unique_name() -> String {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        pipe_name(&format!("unit-{}-{n}", std::process::id()))
    }

    #[test]
    fn pipe_env_overrides_the_name() {
        let sid = "S-1-5-21-1-2-3-1001";
        assert_eq!(pipe_name_from(None, sid), pipe_name(sid));
        assert_eq!(pipe_name_from(Some("  ".into()), sid), pipe_name(sid));
        assert_eq!(
            pipe_name_from(Some(r"\\.\pipe\cari-test-1".into()), sid),
            r"\\.\pipe\cari-test-1"
        );
        assert_eq!(
            pipe_name_from(Some(r"\\.\PIPE\x".into()), sid),
            r"\\.\PIPE\x"
        );
        assert_eq!(
            pipe_name_from(Some("cari-test-2".into()), sid),
            r"\\.\pipe\cari-test-2"
        );
        assert_eq!(pipe_name_from(Some("ラ".into()), sid), r"\\.\pipe\ラ");
    }

    #[test]
    fn sddl_for_elevated_and_plain_servers() {
        let sid = "S-1-5-21-1-2-3-1001";
        assert_eq!(
            pipe_sddl(sid, true),
            "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x120183;;;S-1-5-21-1-2-3-1001)"
        );
        assert_eq!(
            pipe_sddl(sid, false),
            "D:P(A;;GA;;;S-1-5-21-1-2-3-1001)(A;;GA;;;SY)"
        );
        // No FILE_CREATE_PIPE_INSTANCE, no WRITE_DAC for the user.
        assert_eq!(USER_GRANT & 0x4, 0);
        assert_eq!(USER_GRANT & 0x0004_0000, 0);
    }

    /// The elevated DACL, tried from this process: the user's client rights
    /// are enough to talk over the pipe and set its handle state.
    #[test]
    fn elevated_dacl_lets_the_user_connect() {
        let sid = cari_win::current_user_sid().unwrap();
        let name = unique_name();
        let server = PipeServer::bind_sddl(&name, &pipe_sddl(&sid, true)).unwrap();
        let t = std::thread::spawn(move || {
            let (mut conn, _) = server.accept().unwrap();
            let mut b = [0u8; 2];
            conn.read_exact(&mut b).unwrap();
            conn.write_all(&b).unwrap();
        });
        let mut client = PipeClient::connect_unchecked(&name, Duration::from_secs(5)).unwrap();
        let mode = PIPE_READMODE_BYTE | PIPE_WAIT;
        // SAFETY: open client handle; the other arguments may be null.
        let ok = unsafe {
            SetNamedPipeHandleState(
                raw(&client.handle),
                &mode,
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        assert_ne!(ok, 0, "{}", io::Error::last_os_error());
        client.write_all(b"hi").unwrap();
        let mut b = [0u8; 2];
        client.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"hi");
        t.join().unwrap();
    }

    #[test]
    fn same_user_cannot_add_an_instance_under_the_elevated_dacl() {
        if cari_win::is_elevated() {
            return;
        }
        let sid = cari_win::current_user_sid().unwrap();
        let name = unique_name();
        let _server = PipeServer::bind_sddl(&name, &pipe_sddl(&sid, true)).unwrap();
        let security = SecurityDescriptor::from_sddl(&pipe_sddl(&sid, false)).unwrap();
        let err = create_instance(&wide(&name), &security, false)
            .err()
            .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
    }

    #[test]
    fn failed_replacement_is_reported_by_the_next_accept() {
        if cari_win::is_elevated() {
            return;
        }
        // Under the elevated DACL this unelevated server cannot create a
        // second instance, so replacing the first one fails.
        let sid = cari_win::current_user_sid().unwrap();
        let name = unique_name();
        let server = PipeServer::bind_sddl(&name, &pipe_sddl(&sid, true)).unwrap();
        let client = PipeClient::connect_unchecked(&name, Duration::from_secs(5)).unwrap();
        let (conn, _) = server.accept().unwrap();
        let err = server.accept().err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
        drop((conn, client));
    }

    #[test]
    fn path_key_matches_short_names() {
        let exe = std::env::current_exe().unwrap();
        let long = wide(&exe.to_string_lossy());
        let mut buf = vec![0u16; 32 * 1024];
        // SAFETY: `long` is NUL-terminated and `buf.len()` is its capacity.
        let len = unsafe { GetShortPathNameW(long.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) }
            as usize;
        assert!(len > 0 && len < buf.len(), "{}", io::Error::last_os_error());
        let short = PathBuf::from(String::from_utf16_lossy(&buf[..len]));
        if short == exe {
            return; // 8.3 names are off on this volume.
        }
        assert_eq!(path_key(&short), path_key(&exe));
    }

    #[test]
    fn sid_shape() {
        assert!(is_sid("S-1-5-18"));
        assert!(is_sid("S-1-5-21-1-2-3-1001"));
        assert!(!is_sid("S-1"));
        assert!(!is_sid("S-1-5-"));
        assert!(!is_sid("s-1-5-18"));
        assert!(!is_sid("S-1-5-18)(A;;GA;;;WD"));
        assert!(!is_sid(""));
    }

    #[test]
    fn old_names_of_an_allowed_exe_are_accepted() {
        let allowed = [
            PathBuf::from(r"C:\Nowhere\Cari\cari.exe"),
            PathBuf::from(r"D:\Portable\cari.exe"),
        ];
        for ok in [
            r"C:\Nowhere\Cari\cari.exe",
            r"c:\nowhere\cari\CARI.EXE",
            r"C:\Nowhere\Cari\cari.old.exe",
            r"C:\Nowhere\Cari\cari.old-1767000000.exe",
            r"\\?\D:\Portable\cari.OLD.exe",
        ] {
            assert!(server_allowed(Path::new(ok), &allowed), "{ok}");
        }
        for refused in [
            // Another folder, even with an old name.
            r"C:\Users\A\Downloads\cari.old.exe",
            r"C:\Nowhere\cari.old.exe",
            // Not exactly an old name.
            r"C:\Nowhere\Cari\cari.older.exe",
            r"C:\Nowhere\Cari\cari.old-.exe",
            r"C:\Nowhere\Cari\cari.old-12a.exe",
            r"C:\Nowhere\Cari\cari.new.exe",
            r"C:\Nowhere\Cari\evil.exe",
        ] {
            assert!(!server_allowed(Path::new(refused), &allowed), "{refused}");
        }
    }

    #[test]
    fn path_key_drops_verbatim_prefix_and_case() {
        assert_eq!(
            path_key(Path::new(r"\\?\C:\Nowhere\Cari.EXE")),
            path_key(Path::new(r"c:\nowhere\cari.exe"))
        );
        assert_eq!(
            path_key(Path::new(r"\\?\UNC\srv\share\x.exe")),
            r"\\srv\share\x.exe"
        );
    }
}
