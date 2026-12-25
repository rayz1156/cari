//! The tray icon, the global hotkey and the single-instance window (spec
//! §7.3, §7.11-3).
//!
//! [`Tray`] runs a thread of its own with a hidden top-level window of
//! class [`TRAY_CLASS`] ("CariTrayWnd"). That window:
//! - owns the notification-area icon (left click shows the search window,
//!   right click opens the menu Tunjuk/Show, Tetapan/Settings,
//!   Keluar/Exit) and adds it again when Explorer restarts
//!   (`TaskbarCreated`);
//! - owns the global hotkey (`RegisterHotKey`), which toggles the window;
//! - is what a second `cari.exe` finds with `FindWindowW` and asks, with
//!   [`WM_CARI_SHOW`], to show the window ([`signal_existing_instance`]).
//!
//! The search window is shown (and brought to the front) by the tray
//! thread itself, so a hidden window reacts at once whatever its own
//! thread is doing; the hotkey and a second launch give this process the
//! right to take the foreground. The window's thread then hears of it as
//! a [`TrayEvent`] (and through `wake`).
//!
//! Two launches at the same moment can both miss the window: the
//! [`InstanceLock`], a mutex named in the session (`Local\`), tells the
//! later one to wait for the window and signal it instead.

use std::cell::Cell;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicIsize, AtomicU8, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

use cari_core::i18n::{Lang, Msg, t};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_CLASS_ALREADY_EXISTS, GetLastError, HANDLE, HWND,
    LPARAM, LRESULT, WIN32_ERROR, WPARAM,
};
use windows::Win32::Security::{EqualSid, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
    UnregisterHotKey,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION,
    NOTIFYICON_VERSION_4, NOTIFYICONDATAW, SHGSI_ICON, SHGSI_SMALLICON, SHGetStockIconInfo,
    SHSTOCKICONINFO, SIID_FIND, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, AppendMenuW, CREATESTRUCTW, ChangeWindowMessageFilterEx,
    CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow,
    DispatchMessageW, FindWindowExW, GWLP_USERDATA, GetForegroundWindow, GetMessageW,
    GetWindowLongPtrW, GetWindowThreadProcessId, HICON, IDI_APPLICATION, IsIconic, IsWindowVisible,
    LoadIconW, MF_SEPARATOR, MF_STRING, MSG, MSGFLT_ALLOW, PostMessageW, PostQuitMessage,
    RegisterClassExW, RegisterWindowMessageW, SW_HIDE, SW_RESTORE, SW_SHOW, SendMessageW,
    SetForegroundWindow, SetMenuDefaultItem, SetWindowLongPtrW, ShowWindowAsync, TPM_BOTTOMALIGN,
    TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx, TranslateMessage, WM_APP,
    WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_HOTKEY, WM_NCCREATE, WM_NCDESTROY, WM_NULL,
    WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use crate::wide;

/// The class of the tray's hidden window, found by a second launch.
pub const TRAY_CLASS: &str = "CariTrayWnd";

/// Posted to the tray window to show the search window (a second launch).
pub const WM_CARI_SHOW: u32 = WM_APP + 1;
/// The notification icon's callback.
const WM_TRAY_ICON: u32 = WM_APP + 2;
/// Sent by the owner: wParam = vk << 16 | modifiers, lParam = cookie.
/// Answers 0, or the Windows error code.
const WM_SET_HOTKEY: u32 = WM_APP + 3;
/// Posted by the owner (wParam = cookie): remove the icon, let the hotkey
/// go and end the thread.
const WM_TRAY_QUIT: u32 = WM_APP + 4;

/// With `NOTIFYICON_VERSION_4`: the icon was clicked, or chosen with the
/// keyboard.
const NIN_SELECT: u32 = 0x400;
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;

const ICON_ID: u32 = 1;
/// The hotkey's id alternates between these, so a new one can be
/// registered before the old one is let go.
const HOTKEY_IDS: [i32; 2] = [1, 2];

const MENU_SHOW: usize = 1;
const MENU_SETTINGS: usize = 2;
const MENU_EXIT: usize = 3;

/// How long dropping a [`Tray`] waits for its thread.
const QUIT_WAIT: Duration = Duration::from_secs(2);

/// What the tray asks the window to do. For `Toggle`, `Show` and
/// `Settings` the tray thread has already shown or hidden the window
/// registered with [`Tray::set_window`]; the window only follows up
/// (focus, its own idea of being visible, the settings view).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    /// The hotkey was pressed: the window was hidden if it was in front,
    /// shown otherwise.
    Toggle,
    /// Show the window (tray click, menu, or a second launch).
    Show,
    /// The menu's Tetapan/Settings: show the window with its settings.
    Settings,
    /// The menu's Keluar/Exit: end Cari.
    Exit,
}

/// Why a hotkey written in the settings was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyError {
    Empty,
    /// An empty part in the text (`"Ctrl+"`).
    EmptyPart(String),
    /// A modifier written twice.
    Repeated(String),
    /// More than one key in the text.
    TwoKeys(String),
    /// A key with no known name.
    UnknownKey(String),
    /// Only modifiers.
    NoKey,
    /// A key used for typing, with no modifier but Shift.
    TypingKey,
}

impl HotkeyError {
    /// The reason in `lang`.
    pub fn text(&self, lang: Lang) -> String {
        match self {
            HotkeyError::Empty => t(lang, Msg::HotkeyEmpty).to_string(),
            HotkeyError::EmptyPart(s) => t(lang, Msg::HotkeyEmptyPart).replace("{text}", s),
            HotkeyError::Repeated(p) => t(lang, Msg::HotkeyRepeated).replace("{part}", p),
            HotkeyError::TwoKeys(s) => t(lang, Msg::HotkeyTwoKeys).replace("{text}", s),
            HotkeyError::UnknownKey(p) => t(lang, Msg::HotkeyUnknownKey).replace("{part}", p),
            HotkeyError::NoKey => t(lang, Msg::HotkeyNoKey).to_string(),
            HotkeyError::TypingKey => t(lang, Msg::HotkeyTypingKey).to_string(),
        }
    }
}

impl std::fmt::Display for HotkeyError {
    /// In English, for the log.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text(Lang::En))
    }
}

/// Parses a hotkey as written in the settings ("Ctrl+Alt+Space",
/// "Win+Shift+F") into `RegisterHotKey`'s modifiers (with `MOD_NOREPEAT`)
/// and virtual key. Case and spaces around the parts do not matter.
///
/// Refused ([`HotkeyError`]): no key, an unknown or repeated part, two
/// keys, and a key that would stop ordinary typing (no modifier, or only
/// Shift, except on F1–F24). Whether Windows lets Cari have it is only
/// known when it is registered ([`Tray::set_hotkey`]).
pub fn parse_hotkey(s: &str) -> Result<(u32, u32), HotkeyError> {
    if s.trim().is_empty() {
        return Err(HotkeyError::Empty);
    }
    let mut mods = 0u32;
    let mut key = None;
    for part in s.split('+').map(str::trim) {
        if part.is_empty() {
            return Err(HotkeyError::EmptyPart(s.to_string()));
        }
        let lower = part.to_ascii_lowercase();
        let m = match lower.as_str() {
            "ctrl" | "control" => MOD_CONTROL.0,
            "alt" => MOD_ALT.0,
            "shift" => MOD_SHIFT.0,
            "win" | "windows" => MOD_WIN.0,
            _ => 0,
        };
        if m != 0 {
            if mods & m != 0 {
                return Err(HotkeyError::Repeated(part.to_string()));
            }
            mods |= m;
            continue;
        }
        if key.is_some() {
            return Err(HotkeyError::TwoKeys(s.to_string()));
        }
        key = Some(virtual_key(&lower).ok_or_else(|| HotkeyError::UnknownKey(part.to_string()))?);
    }
    let vk = key.ok_or(HotkeyError::NoKey)?;
    let function_key = (VK_F1..=VK_F1 + 23).contains(&vk);
    if !function_key && (mods == 0 || mods == MOD_SHIFT.0) {
        return Err(HotkeyError::TypingKey);
    }
    Ok((mods | MOD_NOREPEAT.0, vk))
}

const VK_F1: u32 = 0x70;

/// The virtual key named `name` (lower case).
fn virtual_key(name: &str) -> Option<u32> {
    let mut chars = name.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return match c {
            'a'..='z' => Some(c.to_ascii_uppercase() as u32),
            '0'..='9' => Some(c as u32),
            ';' => Some(0xBA),
            '=' => Some(0xBB),
            ',' => Some(0xBC),
            '-' => Some(0xBD),
            '.' => Some(0xBE),
            '/' => Some(0xBF),
            '`' => Some(0xC0),
            '[' => Some(0xDB),
            '\\' => Some(0xDC),
            ']' => Some(0xDD),
            '\'' => Some(0xDE),
            _ => None,
        };
    }
    if let Some(n) = name.strip_prefix('f').and_then(|n| n.parse::<u32>().ok()) {
        return (1..=24).contains(&n).then(|| VK_F1 + n - 1);
    }
    if let Some(n) = name
        .strip_prefix("numpad")
        .and_then(|n| n.parse::<u32>().ok())
    {
        return (n <= 9).then_some(0x60 + n);
    }
    Some(match name {
        "space" => 0x20,
        "enter" | "return" => 0x0D,
        "tab" => 0x09,
        "esc" | "escape" => 0x1B,
        "backspace" => 0x08,
        "insert" | "ins" => 0x2D,
        "delete" | "del" => 0x2E,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "pgup" => 0x21,
        "pagedown" | "pgdn" => 0x22,
        "up" => 0x26,
        "down" => 0x28,
        "left" => 0x25,
        "right" => 0x27,
        "pause" => 0x13,
        "printscreen" | "prtsc" => 0x2C,
        _ => return None,
    })
}

/// State shared by the owner and the tray thread.
struct Shared {
    /// The search window (0 until [`Tray::set_window`]).
    target: AtomicIsize,
    lang: AtomicU8,
    /// The id the current hotkey is registered under (WM_HOTKEY's wParam).
    hotkey_id: AtomicI32,
}

fn lang_code(lang: Lang) -> u8 {
    match lang {
        Lang::Ms => 0,
        Lang::En => 1,
    }
}

fn lang_of_code(code: u8) -> Lang {
    if code == 0 { Lang::Ms } else { Lang::En }
}

/// The tray thread and its window. Dropping it removes the icon, lets the
/// hotkey go and ends the thread.
pub struct Tray {
    hwnd: isize,
    cookie: usize,
    shared: Arc<Shared>,
    hotkey_error: Option<io::Error>,
    done: mpsc::Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

impl Tray {
    /// Starts the tray: its window of class [`TRAY_CLASS`], the icon and
    /// the hotkey (`(0, 0)` for none). A hotkey Windows refuses does not
    /// stop the tray: see [`Tray::hotkey_error`]. `wake` is called after
    /// every event sent to `events`.
    pub fn start(
        hotkey: (u32, u32),
        lang: Lang,
        events: Sender<TrayEvent>,
        wake: Box<dyn Fn() + Send>,
    ) -> io::Result<Tray> {
        Tray::start_as(TRAY_CLASS, hotkey, lang, events, wake)
    }

    /// [`Tray::start`] with a window class of its own (tests, and windows
    /// that talk to a test pipe, so they do not find each other).
    pub fn start_as(
        class: &str,
        hotkey: (u32, u32),
        lang: Lang,
        events: Sender<TrayEvent>,
        wake: Box<dyn Fn() + Send>,
    ) -> io::Result<Tray> {
        let cookie = (RandomState::new().build_hasher().finish() as usize) | 1;
        let shared = Arc::new(Shared {
            target: AtomicIsize::new(0),
            lang: AtomicU8::new(lang_code(lang)),
            hotkey_id: AtomicI32::new(HOTKEY_IDS[0]),
        });
        let (ready_tx, ready) = mpsc::channel();
        let (done_tx, done) = mpsc::channel();
        let state = State {
            events,
            wake,
            shared: Arc::clone(&shared),
            cookie,
            hotkey: Cell::new(None),
            icon: 0,
            own_icon: false,
            taskbar_created: 0,
        };
        let class = class.to_string();
        let thread = std::thread::Builder::new()
            .name("cari-tray".into())
            .spawn(move || {
                run_tray(&class, hotkey, state, ready_tx);
                let _ = done_tx.send(());
            })?;
        let (hwnd, hotkey_error) = match ready.recv() {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                let _ = thread.join();
                return Err(e);
            }
            Err(_) => {
                let _ = thread.join();
                return Err(io::Error::other("the tray thread ended"));
            }
        };
        Ok(Tray {
            hwnd,
            cookie,
            shared,
            hotkey_error,
            done,
            thread: Some(thread),
        })
    }

    /// Replaces the hotkey (`(0, 0)` for none). Fails, keeping the old
    /// one, when Windows refuses it (another program has it).
    pub fn set_hotkey(&self, hk: (u32, u32)) -> io::Result<()> {
        if hk.0 > 0xFFFF || hk.1 > 0xFFFF {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a hotkey"));
        }
        let packed = ((hk.1 as usize) << 16) | hk.0 as usize;
        // SAFETY: the tray's window lives as long as `self`; the tray
        // thread answers sent messages while it waits for messages.
        let code = unsafe {
            SendMessageW(
                HWND(self.hwnd as *mut _),
                WM_SET_HOTKEY,
                Some(WPARAM(packed)),
                Some(LPARAM(self.cookie as isize)),
            )
        };
        match code.0 {
            0 => Ok(()),
            c => Err(io::Error::from_raw_os_error(c as i32)),
        }
    }

    /// Why the hotkey given to [`Tray::start`] could not be registered.
    pub fn hotkey_error(&self) -> Option<&io::Error> {
        self.hotkey_error.as_ref()
    }

    /// The search window to show and hide (its `HWND`).
    pub fn set_window(&self, hwnd: isize) {
        self.shared.target.store(hwnd, Ordering::SeqCst);
    }

    /// The language of the menu.
    pub fn set_lang(&self, lang: Lang) {
        self.shared.lang.store(lang_code(lang), Ordering::SeqCst);
    }

    #[cfg(test)]
    fn hwnd(&self) -> isize {
        self.hwnd
    }

    /// The id the current hotkey is registered under.
    #[cfg(test)]
    fn hotkey_id(&self) -> usize {
        self.shared.hotkey_id.load(Ordering::SeqCst) as usize
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        // No more showing the window from here on.
        self.shared.target.store(0, Ordering::SeqCst);
        // SAFETY: posting to our own window; if it is gone, so is the thread.
        let posted = unsafe {
            PostMessageW(
                Some(HWND(self.hwnd as *mut _)),
                WM_TRAY_QUIT,
                WPARAM(self.cookie),
                LPARAM(0),
            )
        };
        // The thread may be showing the window, which waits on this
        // thread: do not wait for it for ever.
        if (posted.is_err() || self.done.recv_timeout(QUIT_WAIT).is_ok())
            && let Some(t) = self.thread.take()
        {
            let _ = t.join();
        }
    }
}

/// The tray thread's side, behind the window's `GWLP_USERDATA`. Only
/// ever borrowed shared (`&State`): handlers show menus and windows, which
/// pump messages and so re-enter `tray_proc`; what changes is in cells.
struct State {
    events: Sender<TrayEvent>,
    wake: Box<dyn Fn() + Send>,
    shared: Arc<Shared>,
    cookie: usize,
    /// The registered hotkey, if any.
    hotkey: Cell<Option<(u32, u32)>>,
    /// The tray icon (an `HICON`).
    icon: isize,
    /// `icon` is ours to destroy.
    own_icon: bool,
    /// The message Explorer broadcasts when it (re)starts.
    taskbar_created: u32,
}

impl State {
    fn emit(&self, ev: TrayEvent) {
        if self.events.send(ev).is_ok() {
            (self.wake)();
        }
    }

    fn target(&self) -> Option<HWND> {
        let t = self.shared.target.load(Ordering::SeqCst);
        (t != 0).then_some(HWND(t as *mut _))
    }

    fn hotkey_id(&self) -> i32 {
        self.shared.hotkey_id.load(Ordering::SeqCst)
    }
}

thread_local! {
    /// Set by WM_NCCREATE when the window takes the boxed [`State`]; from
    /// then on WM_NCDESTROY frees it, even if CreateWindowExW then fails.
    static STATE_TAKEN: Cell<bool> = const { Cell::new(false) };
}

type Ready = io::Result<(isize, Option<io::Error>)>;

fn run_tray(class: &str, hotkey: (u32, u32), state: State, ready: Sender<Ready>) {
    let hwnd = match create_window(class, state) {
        Ok(h) => h,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let hotkey_error = if hotkey == (0, 0) {
        None
    } else {
        // SAFETY: the window was just created on this thread.
        match unsafe { state_of(hwnd).as_ref() } {
            Some(s) => s.register(hwnd, hotkey).err(),
            None => Some(io::Error::other("no tray state")),
        }
    };
    // SAFETY: as above.
    if let Some(s) = unsafe { state_of(hwnd).as_ref() } {
        // Explorer may not be running yet: TaskbarCreated adds it later.
        let _ = add_icon(hwnd, HICON(s.icon as *mut _));
    }
    let _ = ready.send(Ok((hwnd.0 as isize, hotkey_error)));
    let mut msg = MSG::default();
    // SAFETY: a plain message loop for this thread's window; it ends with
    // WM_QUIT (from WM_DESTROY) or an error.
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn create_window(class: &str, mut state: State) -> io::Result<HWND> {
    // SAFETY: the module handle of this exe.
    let instance = unsafe { GetModuleHandleW(PCWSTR::null()) }?;
    let class_w = wide(class);
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(tray_proc),
        hInstance: instance.into(),
        lpszClassName: PCWSTR(class_w.as_ptr()),
        ..Default::default()
    };
    // SAFETY: `wc` is filled and its strings outlive the call.
    if unsafe { RegisterClassExW(&wc) } == 0 {
        // SAFETY: no arguments.
        let e = unsafe { GetLastError() };
        // Another tray of this class in this process: same procedure.
        if e != ERROR_CLASS_ALREADY_EXISTS {
            return Err(io::Error::from_raw_os_error(e.0 as i32));
        }
    }
    // SAFETY: no arguments; registered once per name.
    state.taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    let (icon, own) = tray_icon();
    (state.icon, state.own_icon) = (icon.0 as isize, own);
    let taskbar_created = state.taskbar_created;
    let boxed = Box::into_raw(Box::new(state));
    STATE_TAKEN.with(|t| t.set(false));
    // SAFETY: the class was registered above; `boxed` is handed to the
    // window in WM_NCCREATE and freed in WM_NCDESTROY.
    let created = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            PCWSTR(class_w.as_ptr()),
            w!("Cari"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            Some(boxed as *const _),
        )
    };
    let hwnd = match created {
        Ok(h) => h,
        Err(e) => {
            if !STATE_TAKEN.with(Cell::get) {
                // SAFETY: the window never took it (no WM_NCCREATE), so
                // nothing else frees it.
                drop(unsafe { Box::from_raw(boxed) });
            }
            return Err(e.into());
        }
    };
    // An elevated Cari still hears Explorer and a second, unelevated launch.
    for msg in [taskbar_created, WM_CARI_SHOW] {
        // SAFETY: our own window.
        let _ = unsafe { ChangeWindowMessageFilterEx(hwnd, msg, MSGFLT_ALLOW, None) };
    }
    Ok(hwnd)
}

/// The shell's magnifier icon, or the generic application icon. The bool
/// says whether the icon must be destroyed.
fn tray_icon() -> (HICON, bool) {
    let mut info = SHSTOCKICONINFO {
        cbSize: size_of::<SHSTOCKICONINFO>() as u32,
        ..Default::default()
    };
    let _icons = crate::shell_icons();
    // SAFETY: `info` is sized; on success its icon is ours.
    if unsafe { SHGetStockIconInfo(SIID_FIND, SHGSI_ICON | SHGSI_SMALLICON, &mut info) }.is_ok()
        && !info.hIcon.is_invalid()
    {
        return (info.hIcon, true);
    }
    // SAFETY: a shared system icon (never destroyed).
    let icon = unsafe { LoadIconW(None, IDI_APPLICATION) }.unwrap_or_default();
    (icon, false)
}

fn state_of(hwnd: HWND) -> *mut State {
    // SAFETY: reading this window's user data, set in WM_NCCREATE.
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State }
}

/// The icon's data with the fields every call needs.
fn icon_data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: ICON_ID,
        ..Default::default()
    }
}

/// Puts the icon in the notification area (or updates it if it is there).
fn add_icon(hwnd: HWND, icon: HICON) -> io::Result<()> {
    let mut data = icon_data(hwnd);
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    data.uCallbackMessage = WM_TRAY_ICON;
    data.hIcon = icon;
    for (slot, c) in data.szTip.iter_mut().zip("Cari".encode_utf16()) {
        *slot = c;
    }
    // SAFETY: `data` is a filled NOTIFYICONDATAW for our window.
    let added = unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool()
        || unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) }.as_bool();
    if !added {
        return Err(io::Error::other("the notification area refused the icon"));
    }
    data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    // SAFETY: as above.
    let _ = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &data) };
    Ok(())
}

fn remove_icon(hwnd: HWND) {
    let data = icon_data(hwnd);
    // SAFETY: `data` names our icon; removing a missing one is harmless.
    let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
}

/// Whether the notification area holds the tray icon of `hwnd`.
#[cfg(test)]
fn icon_present(hwnd: isize) -> bool {
    let mut data = icon_data(HWND(hwnd as *mut _));
    data.uFlags = NIF_TIP;
    // SAFETY: modifying nothing visible (an empty tip change).
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) }.as_bool()
}

#[cfg(test)]
fn taskbar_created() -> u32 {
    // SAFETY: no arguments.
    unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) }
}

impl State {
    /// Registers `hk` under the other id, then lets the old one go.
    fn register(&self, hwnd: HWND, hk: (u32, u32)) -> io::Result<()> {
        if self.hotkey.get() == Some(hk) || (hk == (0, 0) && self.hotkey.get().is_none()) {
            return Ok(());
        }
        let next = if self.hotkey_id() == HOTKEY_IDS[0] {
            HOTKEY_IDS[1]
        } else {
            HOTKEY_IDS[0]
        };
        if hk != (0, 0) {
            // SAFETY: our own window, on its thread.
            unsafe { RegisterHotKey(Some(hwnd), next, HOT_KEY_MODIFIERS(hk.0), hk.1) }?;
        }
        self.unregister(hwnd);
        if hk != (0, 0) {
            self.hotkey.set(Some(hk));
            self.shared.hotkey_id.store(next, Ordering::SeqCst);
        }
        Ok(())
    }

    fn unregister(&self, hwnd: HWND) {
        if self.hotkey.take().is_some() {
            // SAFETY: our own registration, on the window's thread.
            let _ = unsafe { UnregisterHotKey(Some(hwnd), self.hotkey_id()) };
        }
    }

    /// Shows the search window in front, then tells the window's thread.
    fn show(&self, ev: TrayEvent) {
        if let Some(target) = self.target() {
            bring_to_front(target);
        }
        self.emit(ev);
    }

    fn toggle(&self) {
        if let Some(target) = self.target() {
            // SAFETY: plain queries on a window handle (a stale one
            // answers false).
            let (visible, iconic, front) = unsafe {
                (
                    IsWindowVisible(target).as_bool(),
                    IsIconic(target).as_bool(),
                    GetForegroundWindow() == target,
                )
            };
            match toggle_action(visible, iconic, front) {
                ToggleAction::Show => bring_to_front(target),
                // SAFETY: as above.
                ToggleAction::Hide => unsafe {
                    let _ = ShowWindowAsync(target, SW_HIDE);
                },
            }
        }
        self.emit(TrayEvent::Toggle);
    }

    /// The right-click menu at (x, y). The choice is returned by the menu
    /// itself, not sent as WM_COMMAND, so no other process can pick it.
    fn menu(&self, hwnd: HWND, x: i32, y: i32) {
        // SAFETY: a menu we create, show and destroy here.
        let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
            return;
        };
        let lang = lang_of_code(self.shared.lang.load(Ordering::SeqCst));
        for (id, label) in menu_items(lang) {
            if id == MENU_EXIT {
                // SAFETY: as above.
                let _ = unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()) };
            }
            let label = wide(label);
            // SAFETY: as above; `label` outlives the call (it is copied).
            let _ = unsafe { AppendMenuW(menu, MF_STRING, id, PCWSTR(label.as_ptr())) };
        }
        // SAFETY: as above.
        let chosen = unsafe {
            let _ = SetMenuDefaultItem(menu, MENU_SHOW as u32, 0);
            // The menu closes when the user clicks elsewhere only if its
            // owner is in front.
            let _ = SetForegroundWindow(hwnd);
            let chosen = TrackPopupMenuEx(
                menu,
                (TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_RETURNCMD | TPM_NONOTIFY).0,
                x,
                y,
                hwnd,
                None,
            );
            let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);
            chosen.0
        };
        self.on_menu(chosen as usize);
    }

    /// Acts on the menu item `id` (0: nothing was chosen).
    fn on_menu(&self, id: usize) {
        match id {
            MENU_SHOW => self.show(TrayEvent::Show),
            MENU_SETTINGS => self.show(TrayEvent::Settings),
            MENU_EXIT => self.emit(TrayEvent::Exit),
            _ => {}
        }
    }
}

/// Shows `hwnd` (restoring it if minimised) and puts it in front.
fn bring_to_front(hwnd: HWND) {
    // SAFETY: plain calls on a window handle; a stale one fails harmlessly.
    unsafe {
        // Async: the window's thread may be busy (or waiting on us).
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
        } else {
            let _ = ShowWindowAsync(hwnd, SW_SHOW);
        }
        let _ = SetForegroundWindow(hwnd);
    }
}

extern "system" fn tray_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        // SAFETY: lParam is the CREATESTRUCTW whose lpCreateParams is the
        // boxed State from create_window.
        unsafe {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        }
        STATE_TAKEN.with(|t| t.set(true));
        // SAFETY: default handling.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    if msg == WM_NCDESTROY {
        let state = state_of(hwnd);
        // SAFETY: our window; the state is taken out once.
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) };
        if !state.is_null() {
            // SAFETY: the box handed over in WM_NCCREATE, freed once.
            let state = unsafe { Box::from_raw(state) };
            if state.own_icon {
                // SAFETY: the stock icon we were given.
                let _ = unsafe { DestroyIcon(HICON(state.icon as *mut _)) };
            }
        }
        // SAFETY: default handling.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    // SAFETY: set in WM_NCCREATE, freed only in WM_NCDESTROY, used only
    // on this (the window's) thread.
    let Some(state) = (unsafe { state_of(hwnd).as_ref() }) else {
        // SAFETY: default handling.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    match msg {
        WM_HOTKEY if wparam.0 == state.hotkey_id() as usize && state.hotkey.get().is_some() => {
            state.toggle();
        }
        WM_CARI_SHOW => state.show(TrayEvent::Show),
        WM_TRAY_ICON => match (lparam.0 as u32) & 0xFFFF {
            NIN_SELECT | NIN_KEYSELECT => state.show(TrayEvent::Show),
            WM_CONTEXTMENU => {
                // wParam holds the anchor point (x low, y high), signed.
                let x = (wparam.0 & 0xFFFF) as u16 as i16 as i32;
                let y = ((wparam.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
                state.menu(hwnd, x, y);
            }
            _ => {}
        },
        WM_SET_HOTKEY => {
            if lparam.0 as usize != state.cookie {
                return LRESULT(5); // ERROR_ACCESS_DENIED
            }
            let hk = (
                (wparam.0 & 0xFFFF) as u32,
                ((wparam.0 >> 16) & 0xFFFF) as u32,
            );
            return match state.register(hwnd, hk) {
                Ok(()) => LRESULT(0),
                Err(e) => LRESULT(e.raw_os_error().unwrap_or(1) as isize),
            };
        }
        WM_TRAY_QUIT if wparam.0 == state.cookie => {
            // SAFETY: our own window, on its thread.
            let _ = unsafe { DestroyWindow(hwnd) };
        }
        // Someone asks the window to close (taskkill without /F, a
        // shutdown): Cari ends the way the menu's Exit ends it. The window
        // stays until its owner drops the tray.
        WM_CLOSE => {
            state.emit(TrayEvent::Exit);
            return LRESULT(0);
        }
        // However the window goes, the icon and the hotkey go with it.
        WM_DESTROY => {
            remove_icon(hwnd);
            state.unregister(hwnd);
            // SAFETY: ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
        }
        m if m == state.taskbar_created && m != 0 => {
            let _ = add_icon(hwnd, HICON(state.icon as *mut _));
        }
        _ => {}
    }
    // SAFETY: default handling (also for the handled messages, which have
    // no default behaviour that matters).
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Whether the window `hwnd` is shown (not hidden; it may be minimised).
pub fn window_visible(hwnd: isize) -> bool {
    // SAFETY: a plain query; a stale handle answers false.
    unsafe { IsWindowVisible(HWND(hwnd as *mut _)) }.as_bool()
}

/// Asks a running Cari window to show itself: finds the tray window of
/// class [`TRAY_CLASS`], lets its process take the foreground and posts
/// [`WM_CARI_SHOW`]. `true` if one existed.
pub fn signal_existing_instance() -> bool {
    signal_instance(TRAY_CLASS)
}

/// [`signal_existing_instance`] for the tray window of class `class`.
/// Only a window of this same program (the same exe) run by this same
/// user counts; any other window of that class is skipped.
pub fn signal_instance(class: &str) -> bool {
    let class = wide(class);
    let me = std::env::current_exe().ok();
    let mut after: Option<HWND> = None;
    loop {
        // SAFETY: `class` is NUL-terminated; no title; `after` is a window
        // this loop found (or none, to start).
        let found = unsafe { FindWindowExW(None, after, PCWSTR(class.as_ptr()), PCWSTR::null()) };
        let hwnd = match found {
            Ok(h) if !h.is_invalid() => h,
            _ => return false,
        };
        after = Some(hwnd);
        let mut pid = 0u32;
        // SAFETY: a plain query on the found window.
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid == 0 || !process_is_ours(pid, me.as_deref()) {
            continue;
        }
        // SAFETY: plain calls on the found window. Allowing the foreground
        // only works while this process may give it (it was just started
        // by the user); otherwise the window may only flash.
        unsafe {
            let _ = AllowSetForegroundWindow(pid);
            let _ = PostMessageW(Some(hwnd), WM_CARI_SHOW, WPARAM(0), LPARAM(0));
        }
        return true;
    }
}

/// Whether process `pid` runs the exe `me` under this process's user.
fn process_is_ours(pid: u32, me: Option<&Path>) -> bool {
    let Some(me) = me else { return false };
    let Ok(process) = OpenHandle::process(pid) else {
        return false;
    };
    let same_exe = process_image(process.0).is_ok_and(|p| same_path(&p, me));
    // SAFETY: the pseudo handle of this process needs no closing.
    let mine = unsafe { GetCurrentProcess() };
    same_exe
        && matches!((token_user(process.0), token_user(mine)), (Ok(a), Ok(b)) if sid_equal(&a, &b))
}

/// A handle closed on drop.
struct OpenHandle(HANDLE);

impl OpenHandle {
    fn process(pid: u32) -> io::Result<OpenHandle> {
        // SAFETY: plain open with the least right that names the image.
        let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }?;
        Ok(OpenHandle(h))
    }
}

impl Drop for OpenHandle {
    fn drop(&mut self) {
        // SAFETY: our own handle, closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// The full path of the process's exe.
fn process_image(process: HANDLE) -> io::Result<PathBuf> {
    let mut buf = vec![0u16; 32_768];
    let mut len = buf.len() as u32;
    // SAFETY: `buf` holds `len` units; the handle allows the query.
    unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    }?;
    buf.truncate(len as usize);
    Ok(PathBuf::from(String::from_utf16_lossy(&buf)))
}

/// Paths compared as Windows does: case does not matter, and `\\?\` or a
/// different spelling of the same file is resolved where possible.
fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        std::fs::canonicalize(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .to_lowercase()
    };
    norm(a) == norm(b)
}

/// The process token's user (a `TOKEN_USER` with its SID, in a buffer).
fn token_user(process: HANDLE) -> io::Result<Vec<u64>> {
    let mut token = HANDLE::default();
    // SAFETY: `token` receives a handle we close below.
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }?;
    let token = OpenHandle(token);
    let mut need = 0u32;
    // SAFETY: asking the size first (fails with the size filled in).
    let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut need) };
    if need == 0 {
        return Err(io::Error::other("no token user"));
    }
    // u64s keep the TOKEN_USER aligned.
    let mut buf = vec![0u64; (need as usize).div_ceil(8)];
    // SAFETY: `buf` holds `need` bytes.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            need,
            &mut need,
        )
    }?;
    Ok(buf)
}

fn sid_equal(a: &[u64], b: &[u64]) -> bool {
    // SAFETY: both buffers hold a TOKEN_USER filled by GetTokenInformation,
    // whose SID points into the same buffer.
    unsafe {
        let a = &*(a.as_ptr() as *const TOKEN_USER);
        let b = &*(b.as_ptr() as *const TOKEN_USER);
        EqualSid(a.User.Sid, b.User.Sid).is_ok()
    }
}

/// Proof that this process is the session's Cari window; released on drop
/// (or when the process ends).
pub struct InstanceLock(HANDLE);

// SAFETY: a mutex handle may be closed from any thread.
unsafe impl Send for InstanceLock {}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        // SAFETY: our own handle, closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Claims the named mutex `name` (e.g. `Local\Cari-UI`, one per session).
/// `None` when another process holds it.
pub fn claim_instance(name: &str) -> io::Result<Option<InstanceLock>> {
    let name = wide(name);
    // SAFETY: `name` is NUL-terminated; the handle is closed by the lock
    // (or right here when it already existed).
    let handle = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }?;
    // SAFETY: no arguments; read right after the call that set it.
    let existed: WIN32_ERROR = unsafe { GetLastError() };
    if existed == ERROR_ALREADY_EXISTS {
        // SAFETY: our own handle.
        let _ = unsafe { CloseHandle(handle) };
        return Ok(None);
    }
    Ok(Some(InstanceLock(handle)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToggleAction {
    Show,
    Hide,
}

/// The hotkey hides the window only when it is shown, not minimised and
/// in front; otherwise it brings it to the front.
fn toggle_action(visible: bool, iconic: bool, in_front: bool) -> ToggleAction {
    if visible && !iconic && in_front {
        ToggleAction::Hide
    } else {
        ToggleAction::Show
    }
}

/// The menu's items in `lang`: (command id, label).
fn menu_items(lang: Lang) -> [(usize, &'static str); 3] {
    [
        (MENU_SHOW, t(lang, Msg::TrayShow)),
        (MENU_SETTINGS, t(lang, Msg::TraySettings)),
        (MENU_EXIT, t(lang, Msg::TrayExit)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{self, Receiver};
    use std::time::Duration;

    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey, UnregisterHotKey,
        VK_SPACE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DispatchMessageW, GetMessageW, IsWindowVisible, MSG, PostMessageW,
        PostThreadMessageW, SW_HIDE, SendMessageW, ShowWindow, TranslateMessage, WM_CLOSE,
        WM_COMMAND, WM_HOTKEY, WM_QUIT, WS_EX_TOOLWINDOW, WS_POPUP,
    };
    use windows::core::w;

    const WAIT: Duration = Duration::from_secs(5);

    fn class(tag: &str) -> String {
        format!("CariTrayTest-{tag}-{}", std::process::id())
    }

    fn start(tag: &str, hk: (u32, u32)) -> (Tray, Receiver<TrayEvent>) {
        let (tx, rx) = mpsc::channel();
        let tray = Tray::start_as(&class(tag), hk, Lang::En, tx, Box::new(|| {})).unwrap();
        (tray, rx)
    }

    fn hk(s: &str) -> (u32, u32) {
        parse_hotkey(s).unwrap()
    }

    fn send(tray: &Tray, msg: u32, w: usize, l: isize) -> isize {
        // SAFETY: the tray's window lives as long as `tray`.
        unsafe {
            SendMessageW(
                HWND(tray.hwnd() as *mut _),
                msg,
                Some(WPARAM(w)),
                Some(LPARAM(l)),
            )
        }
        .0
    }

    #[test]
    fn parse_hotkey_cases() {
        let ctrl_alt = (MOD_CONTROL | MOD_ALT | MOD_NOREPEAT).0;
        assert_eq!(
            parse_hotkey("Ctrl+Alt+Space"),
            Ok((ctrl_alt, VK_SPACE.0 as u32))
        );
        assert_eq!(
            parse_hotkey("win+shift+f"),
            Ok(((MOD_WIN | MOD_SHIFT | MOD_NOREPEAT).0, 'F' as u32))
        );
        assert_eq!(
            parse_hotkey(" Control + alt + 7 "),
            Ok((ctrl_alt, '7' as u32))
        );
        assert_eq!(
            parse_hotkey("Alt+F4"),
            Ok(((MOD_ALT | MOD_NOREPEAT).0, 0x73))
        );
        assert_eq!(parse_hotkey("F9"), Ok((MOD_NOREPEAT.0, 0x78)));
        assert_eq!(
            parse_hotkey("Ctrl+PgDn"),
            Ok(((MOD_CONTROL | MOD_NOREPEAT).0, 0x22))
        );
        assert_eq!(parse_hotkey("Ctrl+Alt+/"), Ok((ctrl_alt, 0xBF)));
        for bad in [
            "",
            "   ",
            "Ctrl+",
            "+Space",
            "Ctrl+Foo",
            "Ctrl+Alt",
            "Ctrl+Ctrl+X",
            "Ctrl+A+B",
            "Space",
            "Q",
            "Shift+Q",
            "Ctrl+F25",
        ] {
            let e = parse_hotkey(bad);
            assert!(e.is_err(), "{bad:?} gave {e:?}");
            let e = e.unwrap_err();
            assert_ne!(
                e.text(Lang::Ms),
                e.text(Lang::En),
                "{bad:?}: in each language"
            );
            assert!(
                !e.text(Lang::Ms).contains(" / "),
                "{bad:?}: one language at a time"
            );
        }
    }

    #[test]
    fn toggle_hides_only_a_window_in_front() {
        assert_eq!(toggle_action(true, false, true), ToggleAction::Hide);
        assert_eq!(toggle_action(true, false, false), ToggleAction::Show);
        assert_eq!(toggle_action(false, false, false), ToggleAction::Show);
        assert_eq!(toggle_action(true, true, true), ToggleAction::Show);
    }

    #[test]
    fn the_menu_is_in_the_tray_language() {
        let ms: Vec<&str> = menu_items(Lang::Ms).iter().map(|i| i.1).collect();
        let en: Vec<&str> = menu_items(Lang::En).iter().map(|i| i.1).collect();
        assert_eq!(ms, ["Tunjuk", "Tetapan", "Keluar"]);
        assert_eq!(en, ["Show", "Settings", "Exit"]);
    }

    #[test]
    fn tray_starts_and_signal_finds_it() {
        assert_eq!(TRAY_CLASS, "CariTrayWnd");
        let (tray, rx) = start("signal", (0, 0));
        assert!(signal_instance(&class("signal")));
        assert_eq!(rx.recv_timeout(WAIT), Ok(TrayEvent::Show));
        assert!(!signal_instance(&class("nobody")));
        drop(tray);
        assert!(
            !signal_instance(&class("signal")),
            "the window goes with the tray"
        );
    }

    #[test]
    fn hotkey_conflict_reported() {
        let first = hk("Ctrl+Alt+Shift+F24");
        let (a, _ra) = start("conflict-a", first);
        assert!(a.hotkey_error().is_none());
        let (b, _rb) = start("conflict-b", first);
        assert!(b.hotkey_error().is_some(), "the second registration fails");
        assert!(b.set_hotkey(first).is_err());
        assert!(b.set_hotkey(hk("Ctrl+Alt+Shift+F23")).is_ok());
        drop(a);
        assert!(
            b.set_hotkey(first).is_ok(),
            "freed when the first tray ends"
        );
        // The old one (F23) was let go when F24 was taken.
        // SAFETY: plain registration on this thread, undone below.
        unsafe { RegisterHotKey(None, 77, MOD_CONTROL | MOD_ALT | MOD_SHIFT, 0x86) }.unwrap();
        unsafe { UnregisterHotKey(None, 77) }.unwrap();
    }

    #[test]
    fn the_tray_window_answers_its_messages() {
        let (tray, rx) = start("messages", hk("Ctrl+Alt+Shift+F21"));
        send(&tray, WM_HOTKEY, tray.hotkey_id(), 0);
        assert_eq!(rx.recv_timeout(WAIT), Ok(TrayEvent::Toggle));
        send(&tray, WM_TRAY_ICON, 0, NIN_SELECT as isize);
        assert_eq!(rx.recv_timeout(WAIT), Ok(TrayEvent::Show));
        send(&tray, WM_TRAY_ICON, 0, NIN_KEYSELECT as isize);
        assert_eq!(rx.recv_timeout(WAIT), Ok(TrayEvent::Show));
        // The menu's choice is not a WM_COMMAND: one sent by anyone else
        // (any process can post it) does nothing.
        for id in [MENU_SHOW, MENU_SETTINGS, MENU_EXIT] {
            send(&tray, WM_COMMAND, id, 0);
        }
        assert!(rx.try_recv().is_err(), "a WM_COMMAND is ignored");
        // Only the tray's owner may change the hotkey or end it.
        assert_ne!(send(&tray, WM_SET_HOTKEY, 0, 12345), 0);
        // SAFETY: posting to a live window.
        unsafe {
            PostMessageW(
                Some(HWND(tray.hwnd() as *mut _)),
                WM_TRAY_QUIT,
                WPARAM(1),
                LPARAM(0),
            )
        }
        .unwrap();
        assert!(
            signal_instance(&class("messages")),
            "a foreign quit is ignored"
        );
        assert_eq!(rx.recv_timeout(WAIT), Ok(TrayEvent::Show));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn menu_choices_become_events() {
        let (tx, rx) = mpsc::channel();
        let state = State {
            events: tx,
            wake: Box::new(|| {}),
            shared: Arc::new(Shared {
                target: AtomicIsize::new(0),
                lang: AtomicU8::new(0),
                hotkey_id: AtomicI32::new(HOTKEY_IDS[0]),
            }),
            cookie: 1,
            hotkey: Cell::new(None),
            icon: 0,
            own_icon: false,
            taskbar_created: 0,
        };
        for (id, want) in [
            (MENU_SHOW, TrayEvent::Show),
            (MENU_SETTINGS, TrayEvent::Settings),
            (MENU_EXIT, TrayEvent::Exit),
        ] {
            state.on_menu(id);
            assert_eq!(rx.try_recv(), Ok(want));
        }
        state.on_menu(0); // the menu was dismissed
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn closing_the_tray_window_asks_to_exit_and_destroying_it_cleans_up() {
        let (tray, rx) = start("close", hk("Ctrl+Alt+Shift+F17"));
        let hwnd = tray.hwnd();
        assert!(icon_present(hwnd));
        // SAFETY: posting to a live window.
        unsafe { PostMessageW(Some(HWND(hwnd as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0)) }
            .unwrap();
        assert_eq!(rx.recv_timeout(WAIT), Ok(TrayEvent::Exit));
        assert!(
            icon_present(hwnd),
            "WM_CLOSE alone leaves the window to its owner"
        );
        drop(tray);
        assert!(!icon_present(hwnd), "the icon is gone");
        // SAFETY: plain registration on this thread, undone below.
        unsafe { RegisterHotKey(None, 79, MOD_CONTROL | MOD_ALT | MOD_SHIFT, 0x80) }
            .expect("the hotkey is free again");
        unsafe { UnregisterHotKey(None, 79) }.unwrap();
    }

    #[test]
    fn destroying_the_window_any_way_removes_the_icon_and_hotkey() {
        let (tray, rx) = start("destroy", hk("Ctrl+Alt+Shift+F16"));
        let hwnd = tray.hwnd();
        assert!(icon_present(hwnd));
        // The quit message only calls DestroyWindow; the clean-up is in
        // WM_DESTROY, so it happens however the window is destroyed.
        // SAFETY: posting to a live window.
        unsafe {
            PostMessageW(
                Some(HWND(hwnd as *mut _)),
                WM_TRAY_QUIT,
                WPARAM(tray.cookie),
                LPARAM(0),
            )
        }
        .unwrap();
        // The thread ends, so the events channel closes.
        assert_eq!(
            rx.recv_timeout(WAIT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert!(!icon_present(hwnd), "WM_DESTROY removed the icon");
        // SAFETY: plain registration on this thread, undone below.
        unsafe { RegisterHotKey(None, 80, MOD_CONTROL | MOD_ALT | MOD_SHIFT, 0x7F) }
            .expect("WM_DESTROY let the hotkey go");
        unsafe { UnregisterHotKey(None, 80) }.unwrap();
        drop(tray);
    }

    #[test]
    fn a_window_of_the_class_in_another_program_is_not_signalled() {
        // Explorer's taskbar: another exe (and maybe no rights to look).
        assert!(!signal_instance("Shell_TrayWnd"));
        // This test program's own process passes the check.
        let me = std::env::current_exe().unwrap();
        assert!(process_is_ours(std::process::id(), Some(&me)));
        assert!(!process_is_ours(
            std::process::id(),
            Some(Path::new(r"C:\Windows\explorer.exe"))
        ));
    }

    #[test]
    fn explorer_restart_adds_the_icon_again() {
        let (tray, _rx) = start("taskbar", (0, 0));
        assert!(icon_present(tray.hwnd()), "the icon is in the tray");
        remove_icon(HWND(tray.hwnd() as *mut _));
        assert!(!icon_present(tray.hwnd()));
        send(&tray, taskbar_created(), 0, 0);
        assert!(icon_present(tray.hwnd()), "TaskbarCreated adds it again");
    }

    #[test]
    fn exit_removes_the_icon_and_frees_the_hotkey() {
        let (tray, _rx) = start("exit", hk("Ctrl+Alt+Shift+F22"));
        let hwnd = tray.hwnd();
        assert!(icon_present(hwnd));
        drop(tray);
        assert!(!icon_present(hwnd), "the icon left the tray");
        // SAFETY: plain registration on this thread, undone below.
        unsafe { RegisterHotKey(None, 78, MOD_CONTROL | MOD_ALT | MOD_SHIFT, 0x85) }
            .expect("the hotkey is free again");
        unsafe { UnregisterHotKey(None, 78) }.unwrap();
    }

    /// A plain hidden window on a thread of its own, as the search window
    /// is on the UI thread.
    struct Target {
        hwnd: isize,
        thread: Option<std::thread::JoinHandle<()>>,
        thread_id: u32,
    }

    impl Target {
        fn new() -> Target {
            let (tx, rx) = mpsc::channel();
            let thread = std::thread::spawn(move || {
                // SAFETY: a STATIC window owned by this thread, pumped below.
                let hwnd = unsafe {
                    CreateWindowExW(
                        WS_EX_TOOLWINDOW,
                        w!("STATIC"),
                        w!("cari tray test"),
                        WS_POPUP,
                        0,
                        0,
                        1,
                        1,
                        None,
                        None,
                        None,
                        None,
                    )
                }
                .unwrap();
                let id = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
                tx.send((hwnd.0 as isize, id)).unwrap();
                let mut msg = MSG::default();
                while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            });
            let (hwnd, thread_id) = rx.recv().unwrap();
            Target {
                hwnd,
                thread: Some(thread),
                thread_id,
            }
        }

        fn visible(&self) -> bool {
            unsafe { IsWindowVisible(HWND(self.hwnd as *mut _)) }.as_bool()
        }

        /// Waits for the window (shown or hidden asynchronously) to be
        /// `want`.
        fn becomes(&self, want: bool) -> bool {
            let end = std::time::Instant::now() + WAIT;
            while std::time::Instant::now() < end {
                if self.visible() == want {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            false
        }
    }

    impl Drop for Target {
        fn drop(&mut self) {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.hwnd as *mut _)),
                    WM_CLOSE,
                    WPARAM(0),
                    LPARAM(0),
                );
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    #[test]
    fn show_and_toggle_bring_back_the_hidden_window() {
        let target = Target::new();
        let (tray, rx) = start("target", hk("Ctrl+Alt+Shift+F20"));
        tray.set_window(target.hwnd);
        assert!(!target.visible());
        assert!(signal_instance(&class("target")));
        assert_eq!(rx.recv_timeout(WAIT), Ok(TrayEvent::Show));
        assert!(
            target.becomes(true),
            "Show shows the window from the tray thread"
        );
        unsafe {
            let _ = ShowWindow(HWND(target.hwnd as *mut _), SW_HIDE);
        }
        assert!(!target.visible());
        send(&tray, WM_HOTKEY, tray.hotkey_id(), 0);
        assert_eq!(rx.recv_timeout(WAIT), Ok(TrayEvent::Toggle));
        assert!(target.becomes(true), "the hotkey shows a hidden window");
        assert!(window_visible(target.hwnd));
    }

    #[test]
    fn a_second_claim_of_the_instance_lock_is_refused() {
        let name = format!(r"Local\CariTrayTest-lock-{}", std::process::id());
        let first = claim_instance(&name).unwrap();
        assert!(first.is_some());
        assert!(claim_instance(&name).unwrap().is_none());
        drop(first);
        assert!(claim_instance(&name).unwrap().is_some());
    }

    /// Run by hand: `cargo test -p cari-shell -- --ignored --nocapture
    /// tray_by_hand`. Uses Ctrl+Alt+Shift+K.
    #[test]
    #[ignore = "interactive: needs a person at the tray"]
    fn tray_by_hand() {
        let (tray, rx) = start("hand", hk("Ctrl+Alt+Shift+K"));
        println!(
            "Press Ctrl+Alt+Shift+K, left-click the icon, right-click it and pick \
             Settings, then Exit (60 s)."
        );
        let mut seen = Vec::new();
        while let Ok(ev) = rx.recv_timeout(Duration::from_secs(60)) {
            println!("event: {ev:?}");
            seen.push(ev);
            if ev == TrayEvent::Exit {
                break;
            }
        }
        drop(tray);
        for want in [
            TrayEvent::Toggle,
            TrayEvent::Show,
            TrayEvent::Settings,
            TrayEvent::Exit,
        ] {
            assert!(seen.contains(&want), "{want:?} not seen in {seen:?}");
        }
    }
}
