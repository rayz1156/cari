//! Logoff and shutdown for a process that has no console to be told by.
//!
//! A console handler never hears of logoff or shutdown in a process that
//! loads `user32.dll` (Windows sends those to its windows instead), and a
//! process that let go of its console hears nothing at all. So
//! [`on_session_end`] creates a hidden top-level window (message-only
//! windows are not asked): it agrees to `WM_QUERYENDSESSION`, and on
//! `WM_ENDSESSION` that ends the session it shows the reason the session
//! waits ([`ShutdownBlockReasonCreate`]) while the handler runs.

use std::io;

/// Class name of the hidden window, so a test can find it (with the
/// process id).
pub const SESSION_WINDOW_CLASS: &str = "CariIndexerSession";

/// Calls `handler` on the window's own thread when the session ends
/// (logoff, shutdown, restart), with `reason` shown as what the session
/// waits for. Windows ends the process soon after the handler returns,
/// within about five seconds in all, so the handler should do its work
/// (save) and return. Only the first call sets a handler; a later one
/// fails with `AlreadyExists`.
#[cfg(windows)]
pub fn on_session_end(handler: fn(), reason: &str) -> io::Result<()> {
    sys::start(handler, reason)
}

#[cfg(not(windows))]
pub fn on_session_end(_handler: fn(), _reason: &str) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(windows)]
mod sys {
    use std::io;
    use std::sync::OnceLock;
    use std::sync::mpsc;

    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Shutdown::{
        ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, MSG, RegisterClassW,
        TranslateMessage, WM_ENDSESSION, WM_QUERYENDSESSION, WNDCLASSW, WS_OVERLAPPED,
    };

    struct Handler {
        call: fn(),
        /// NUL-terminated.
        reason: Vec<u16>,
    }

    static HANDLER: OnceLock<Handler> = OnceLock::new();

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    pub(super) fn start(call: fn(), reason: &str) -> io::Result<()> {
        if HANDLER
            .set(Handler {
                call,
                reason: wide(reason),
            })
            .is_err()
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "a session handler is already set",
            ));
        }
        let (tx, rx) = mpsc::channel::<io::Result<()>>();
        std::thread::Builder::new()
            .name("cari-session".into())
            .spawn(move || {
                let hwnd = match create_window() {
                    Ok(h) => h,
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        return;
                    }
                };
                let _ = tx.send(Ok(()));
                pump(hwnd);
            })?;
        rx.recv()
            .unwrap_or_else(|_| Err(io::Error::other("the session thread ended")))
    }

    fn create_window() -> io::Result<HWND> {
        let class = wide(super::SESSION_WINDOW_CLASS);
        // SAFETY: a null name gives this module's handle, never freed.
        let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            // SAFETY: all other fields may be zero.
            ..unsafe { std::mem::zeroed() }
        };
        // SAFETY: `wc` and the class name it points to live across the
        // call. A failure (class already registered) shows at creation.
        unsafe { RegisterClassW(&wc) };
        let title = wide("Cari");
        // SAFETY: the class was registered above; the strings live across
        // the call. No parent: a top-level window, never shown.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            )
        };
        if hwnd.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(hwnd)
    }

    /// The window's messages, until the process ends.
    fn pump(_hwnd: HWND) {
        // SAFETY: `msg` is a valid out structure; a null window takes
        // every message of this thread.
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            // The session may end: Cari never stands in its way.
            WM_QUERYENDSESSION => 1,
            WM_ENDSESSION => {
                if wparam != 0
                    && let Some(h) = HANDLER.get()
                {
                    // SAFETY: `hwnd` is this thread's window; the reason is
                    // NUL-terminated and static.
                    unsafe { ShutdownBlockReasonCreate(hwnd, h.reason.as_ptr()) };
                    (h.call)();
                    // SAFETY: as above.
                    unsafe { ShutdownBlockReasonDestroy(hwnd) };
                }
                0
            }
            // SAFETY: the arguments are those Windows passed.
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }
}
