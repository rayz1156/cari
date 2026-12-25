//! The Cari search window (egui): the view, its backend (the indexer over
//! the pipe, or this process's own index in slow mode) and the settings.
//!
//! Shell actions (open, copy files, Recycle Bin, context menu, drag-out,
//! icons, elevating the indexer) are [`ShellHooks`] and
//! [`backend::BackendDeps`] function pointers, filled from `cari-shell`
//! ([`ShellHooks::real`]) and replaceable in tests.
//!
//! The window stays resident: closing it or pressing Esc hides it, and the
//! tray icon or the global hotkey (`cari_shell::Tray`, its own thread)
//! shows it again at once. Only the tray menu's Keluar/Exit ends the
//! process, and it also tells the indexer to stop (spec §7.11-3). A second
//! `cari.exe` shows this window and exits 0 ([`run_ui`]).

pub mod backend;
pub mod fonts;
pub mod settings_view;
pub mod state;
pub mod view;

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use cari_core::i18n::Lang;
use cari_engine::log::{Level, UI_LOG_FILE, init_log, log};
use cari_engine::settings::Settings;
use cari_ipc::proto::Request;
use cari_shell::{Tray, TrayEvent};
use eframe::egui;

use backend::{BackendDeps, BackendHandle, WakeFn};
use settings_view::{HotkeyCheck, Outcome, SettingsDraft};
use state::Command;
use view::{Action, View};

/// How the window is started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiOptions {
    /// The Windows UI language, used unless the settings name one.
    pub lang: Lang,
}

/// `CARI_UI_SMOKE=1`: the window closes itself, for the smoke tests.
/// Without `CARI_UI_SMOKE_QUERY` after its first frame; with it, once the
/// first results of that query are drawn (exit 3 if none come in time).
const SMOKE_ENV: &str = "CARI_UI_SMOKE";
const SMOKE_QUERY_ENV: &str = "CARI_UI_SMOKE_QUERY";
/// With `CARI_UI_SMOKE=1`: the window hides itself, prints
/// `cari-ui smoke: tray ready`, and once the tray shows it (a second
/// launch) prints `cari-ui smoke: shown`, hides again and exits as the
/// tray menu's Exit does.
const SMOKE_STAY_ENV: &str = "CARI_UI_SMOKE_STAY";
/// How long the smoke test waits for its results.
const SMOKE_DEADLINE: Duration = Duration::from_secs(20);

/// The shell's actions on the selected files. Each returns an error when
/// it could not be done; the window then says so under the banner.
#[derive(Clone, Copy)]
pub struct ShellHooks {
    /// Opens the files (at most [`OPEN_MAX`]); returns how many it opened.
    pub open: fn(&[String]) -> io::Result<usize>,
    /// Shows the folder holding the path, with the path selected.
    pub open_folder: fn(&str) -> io::Result<()>,
    /// Puts the files on the clipboard, as Explorer's Copy does.
    pub copy_files: fn(&[String]) -> io::Result<()>,
    pub recycle: fn(&[String]) -> io::Result<()>,
    /// Explorer's context menu for the files, at the mouse pointer.
    pub context_menu: fn(&[String]) -> io::Result<()>,
    /// Drags the files out of the window while the button is held;
    /// `Ok(true)` when they were dropped somewhere.
    pub drag_out: fn(&[String]) -> io::Result<bool>,
    /// The shell's icon for an extension or a folder.
    pub icon: view::IconFn,
}

/// The most files Enter opens at once (Explorer asks beyond about this).
pub const OPEN_MAX: usize = 16;

impl ShellHooks {
    /// Hooks that do nothing but fail (for tests without a shell).
    pub fn unsupported() -> ShellHooks {
        fn open(_: &[String]) -> io::Result<usize> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn many(_: &[String]) -> io::Result<()> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn one(_: &str) -> io::Result<()> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn drag(_: &[String]) -> io::Result<bool> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn no_icon(_: &str, _: bool) -> Option<(u32, u32, Vec<u8>)> {
            None
        }
        ShellHooks {
            open,
            open_folder: one,
            copy_files: many,
            recycle: many,
            context_menu: many,
            drag_out: drag,
            icon: no_icon,
        }
    }

    /// The Windows shell's actions (`cari-shell`). Call them on the
    /// window's thread: the menu and the drag run modal loops there.
    #[cfg(windows)]
    pub fn real() -> ShellHooks {
        ShellHooks {
            open: open_some,
            open_folder: cari_shell::open_folder_select,
            copy_files: cari_shell::copy_files,
            recycle: cari_shell::recycle,
            context_menu: menu_at_pointer,
            drag_out: drag_files,
            icon: cari_shell::icon_rgba,
        }
    }
}

/// Drags the files out; `true` unless the drag was cancelled.
#[cfg(windows)]
fn drag_files(paths: &[String]) -> io::Result<bool> {
    Ok(cari_shell::drag_out(paths)? != cari_shell::DropResult::Cancelled)
}

/// Opens the first [`OPEN_MAX`] files with the shell.
#[cfg(windows)]
fn open_some(paths: &[String]) -> io::Result<usize> {
    open_capped(paths, cari_shell::open)
}

/// Opens the first [`OPEN_MAX`] of `paths` with `open_one`, stopping at the
/// first failure; returns how many it opened.
pub fn open_capped(
    paths: &[String],
    mut open_one: impl FnMut(&str) -> io::Result<()>,
) -> io::Result<usize> {
    let mut opened = 0;
    for p in paths.iter().take(OPEN_MAX) {
        open_one(p)?;
        opened += 1;
    }
    Ok(opened)
}

/// Puts a release of the primary button at the front of this frame's
/// input. DoDragDrop swallows the button-up that ends a drag, so egui
/// would otherwise think the button is still held.
fn release_primary(raw: &mut egui::RawInput, (pos, modifiers): (egui::Pos2, egui::Modifiers)) {
    raw.events.insert(
        0,
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers,
        },
    );
}

/// Explorer's context menu at the mouse pointer, owned by this thread's
/// active window (the search window).
#[cfg(windows)]
fn menu_at_pointer(paths: &[String]) -> io::Result<()> {
    let (x, y) = cari_shell::cursor_pos()?;
    cari_shell::show_context_menu(cari_shell::active_window(), paths, x, y)
}

/// The window's language: the settings' if they name one, else `os`.
pub fn lang_of(settings: &Settings, os: Lang) -> Lang {
    match settings.lang.as_deref() {
        Some(l) if l.eq_ignore_ascii_case("ms") => Lang::Ms,
        Some(l) if l.eq_ignore_ascii_case("en") => Lang::En,
        _ => os,
    }
}

/// The tray window's class and the session mutex that make one window per
/// session. A window talking to a test pipe (`CARI_PIPE`) gets names of
/// its own, so test windows neither find each other nor a real Cari.
pub fn instance_names(pipe: Option<&str>) -> (String, String) {
    match pipe {
        None => (
            cari_shell::TRAY_CLASS.to_string(),
            r"Local\Cari-UI".to_string(),
        ),
        Some(p) => {
            // FNV-1a: stable across runs, unlike the std hasher.
            let h = p.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
                (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
            });
            (
                format!("{}-{h:016x}", cari_shell::TRAY_CLASS),
                format!(r"Local\Cari-UI-{h:016x}"),
            )
        }
    }
}

/// How long a launch that lost the race for the session mutex waits for
/// the winner's window before giving up.
const OTHER_WINDOW_WAIT: Duration = Duration::from_secs(10);

/// Makes this process the session's Cari window, or shows the one that
/// is. `None`: another window was shown (or holds the lock); this launch
/// should exit 0. `Some(lock)`: go on, holding the lock while the window
/// lives (`Some(None)` when no lock could be made, which is logged).
fn become_the_window(class: &str, mutex: &str) -> Option<Option<cari_shell::InstanceLock>> {
    if cari_shell::signal_instance(class) {
        log(Level::Info, "another Cari window is open: showed it");
        return None;
    }
    match cari_shell::claim_instance(mutex) {
        Ok(Some(lock)) => Some(Some(lock)),
        Ok(None) => {
            // Started at the same moment as another: its window is coming,
            // unless that process ends first (then the lock is free).
            let until = Instant::now() + OTHER_WINDOW_WAIT;
            while Instant::now() < until {
                if cari_shell::signal_instance(class) {
                    log(
                        Level::Info,
                        "another Cari window opened meanwhile: showed it",
                    );
                    return None;
                }
                if let Ok(Some(lock)) = cari_shell::claim_instance(mutex) {
                    log(
                        Level::Info,
                        "the other Cari let the window lock go: this is the window",
                    );
                    return Some(Some(lock));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            log(
                Level::Warn,
                "another Cari holds the window lock but shows no window",
            );
            None
        }
        Err(e) => {
            log(Level::Warn, &format!("single-instance lock: {e}"));
            Some(None)
        }
    }
}

/// The hotkey to register at start: the settings' if it parses, else the
/// default one, with the notice to show.
pub fn startup_hotkey(lang: Lang, text: &str) -> ((u32, u32), Option<String>) {
    match cari_shell::parse_hotkey(text) {
        Ok(hk) => (hk, None),
        Err(e) => {
            let fallback = Settings::default().hotkey;
            let hk = cari_shell::parse_hotkey(&fallback).unwrap_or((0, 0));
            let notice = cari_core::i18n::t(lang, cari_core::i18n::Msg::UiHotkeyInvalid)
                .replace("{detail}", &format!("{} → {fallback}", e.text(lang)));
            (hk, Some(notice))
        }
    }
}

/// The notice to show at start. An elevated window (which Cari never asks
/// for, and does not relaunch) is said first: drag-out fails and whatever
/// it opens runs elevated. `other` (a hotkey notice) follows it.
pub fn startup_notice(lang: Lang, elevated: bool, other: Option<String>) -> Option<String> {
    if !elevated {
        return other;
    }
    let first = cari_core::i18n::t(lang, cari_core::i18n::Msg::UiElevatedWindow).to_string();
    Some(match other {
        Some(o) => format!("{first}. {o}"),
        None => first,
    })
}

/// The text shown when Windows refuses the hotkey `key`.
fn hotkey_taken(lang: Lang, key: &str, e: &io::Error) -> String {
    cari_core::i18n::t(lang, cari_core::i18n::Msg::UiHotkeyTaken)
        .replace("{key}", key)
        .replace("{detail}", &e.to_string())
}

/// Opens the search window and runs until the tray's Exit (or, without a
/// tray, until the window is closed). If another Cari window is open in
/// this session, shows it instead and returns at once.
pub fn run_ui(opts: UiOptions) -> eframe::Result<()> {
    let data_dir = cari_engine::paths::data_dir().ok();
    if let Some(dir) = &data_dir {
        init_log(&dir.join(UI_LOG_FILE), "ui");
    }
    let pipe = std::env::var(cari_ipc::pipe::PIPE_ENV).ok();
    let (class, mutex) = instance_names(pipe.as_deref());
    let Some(_instance) = become_the_window(&class, &mutex) else {
        return Ok(());
    };
    let settings = match &data_dir {
        Some(dir) => {
            let (s, warning) = Settings::load(dir);
            if let Some(w) = &warning {
                log(Level::Warn, w);
            }
            s
        }
        None => Settings::default(),
    };
    let smoke = smoke_from_env();
    let native = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Cari")
            .with_inner_size([860.0, 520.0])
            .with_min_inner_size([420.0, 240.0]),
        ..Default::default()
    };
    let ran = eframe::run_native(
        "Cari",
        native,
        Box::new(move |cc| {
            let started = Instant::now();
            let report = fonts::install_fonts(&cc.egui_ctx);
            log(
                Level::Info,
                &format!(
                    "fonts {:?} in {:?} (missing {:?}, not fonts {:?})",
                    report.loaded,
                    started.elapsed(),
                    report.missing,
                    report.rejected
                ),
            );
            // Follow Windows' light/dark setting as it changes; the
            // registry decides when the system theme cannot be read.
            let fallback = if theme::apps_use_light_theme() {
                egui::Theme::Light
            } else {
                egui::Theme::Dark
            };
            cc.egui_ctx.options_mut(|o| {
                o.theme_preference = egui::ThemePreference::System;
                o.fallback_theme = fallback;
            });
            let lang = lang_of(&settings, opts.lang);
            let hwnd = window_hwnd(cc);
            let (hotkey, hotkey_notice) = startup_hotkey(lang, &settings.hotkey);
            // Smoke-test windows leave the real hotkey alone.
            let hotkey = if smoke.is_some() { (0, 0) } else { hotkey };
            let (tray_tx, tray_events) = mpsc::channel();
            let ctx = cc.egui_ctx.clone();
            let tray = match Tray::start_as(
                &class,
                hotkey,
                lang,
                tray_tx,
                Box::new(move || ctx.request_repaint()),
            ) {
                // A tray that cannot show the window would hide it for
                // good: without its handle, go without the tray.
                Ok(_) if hwnd == 0 => {
                    log(
                        Level::Error,
                        "tray: the window has no handle; going without the tray",
                    );
                    None
                }
                Ok(t) => {
                    t.set_window(hwnd);
                    Some(t)
                }
                Err(e) => {
                    // The window still works; it just cannot hide.
                    log(Level::Error, &format!("tray: {e}"));
                    None
                }
            };
            let mut notice = hotkey_notice;
            let registered = match tray.as_ref().map(|t| t.hotkey_error()) {
                Some(None) if hotkey != (0, 0) => Some(hotkey),
                Some(Some(e)) => {
                    log(Level::Warn, &format!("hotkey {}: {e}", settings.hotkey));
                    notice = Some(hotkey_taken(lang, &settings.hotkey, e));
                    None
                }
                _ => None,
            };
            let ctx = cc.egui_ctx.clone();
            let wake: WakeFn = Arc::new(move || ctx.request_repaint());
            let backend = BackendHandle::start(settings.clone(), BackendDeps::real(), wake)?;
            let mut app = CariApp {
                view: View::new(lang),
                backend,
                os_lang: opts.lang,
                settings,
                data_dir,
                shell: ShellHooks::real(),
                hotkey_check: settings_view::hotkey_parses,
                editing: None,
                smoke,
                release_pending: None,
                tray,
                tray_events,
                hwnd,
                registered,
                exiting: false,
                resync_at: None,
            };
            if cari_win::is_elevated() {
                log(
                    Level::Warn,
                    "the window runs elevated; drag-out will not work",
                );
            }
            if let Some(n) = startup_notice(lang, cari_win::is_elevated(), notice) {
                app.view.set_notice(n);
            }
            app.view.set_icons(app.shell.icon);
            app.view.state.show_all = app.settings.show_all_files;
            app.view.state.show_system = app.settings.show_hidden_system;
            if let Some(Smoke { query: Some(q), .. }) = &app.smoke {
                let actions = app.view.search_now(q.clone());
                for a in actions {
                    app.act(a, &cc.egui_ctx, Instant::now());
                }
            }
            Ok(Box::new(app))
        }),
    );
    // An Exit during an indexer launch finishes stopping it here, with the
    // window gone.
    backend::finish_exit();
    ran
}

/// The window's `HWND` (0 if it cannot be had).
fn window_hwnd(cc: &eframe::CreationContext<'_>) -> isize {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match cc.window_handle().map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(h)) => h.hwnd.get(),
        _ => 0,
    }
}

/// What the smoke test asked for.
struct Smoke {
    query: Option<String>,
    deadline: Instant,
    /// `CARI_UI_SMOKE_STAY`: where the window is in that test.
    stay: Option<Stay>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stay {
    /// Hiding itself.
    Hiding,
    /// Hidden; waiting for the tray to show it.
    Waiting,
}

fn smoke_from_env() -> Option<Smoke> {
    if std::env::var_os(SMOKE_ENV).is_none_or(|v| v != "1") {
        return None;
    }
    Some(Smoke {
        query: std::env::var(SMOKE_QUERY_ENV)
            .ok()
            .filter(|q| !q.is_empty()),
        deadline: Instant::now() + SMOKE_DEADLINE,
        stay: std::env::var_os(SMOKE_STAY_ENV)
            .is_some_and(|v| v == "1")
            .then_some(Stay::Hiding),
    })
}

struct CariApp {
    view: View,
    backend: BackendHandle,
    /// The Windows UI language.
    os_lang: Lang,
    settings: Settings,
    /// Where the settings are saved; `None` when it could not be found.
    data_dir: Option<PathBuf>,
    shell: ShellHooks,
    hotkey_check: HotkeyCheck,
    /// The settings view, while open.
    editing: Option<SettingsDraft>,
    smoke: Option<Smoke>,
    /// Where the pointer was when a drag out ended: the next frame gets a
    /// synthetic button release there.
    release_pending: Option<(egui::Pos2, egui::Modifiers)>,
    /// The tray (icon, hotkey); `None` if it could not start, and then
    /// the window closes instead of hiding.
    tray: Option<Tray>,
    tray_events: Receiver<TrayEvent>,
    /// This window's `HWND`.
    hwnd: isize,
    /// The hotkey Windows gave the tray, if any.
    registered: Option<(u32, u32)>,
    /// The window is closing for good.
    exiting: bool,
    /// When to read back whether the hotkey showed or hid the window (the
    /// tray does it asynchronously).
    resync_at: Option<Instant>,
}

/// How long after the hotkey the window's state is read back.
const RESYNC_AFTER: Duration = Duration::from_millis(100);

impl eframe::App for CariApp {
    /// Runs even while the window is hidden: the tray's events and the
    /// close button are handled here.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        loop {
            match self.tray_events.try_recv() {
                Ok(ev) => self.on_tray(ev, ctx),
                Err(mpsc::TryRecvError::Empty) => break,
                // The tray's thread ended (its window was destroyed): no
                // icon and no hotkey any more, so the window must not hide.
                Err(mpsc::TryRecvError::Disconnected) => {
                    if self.tray.take().is_some() {
                        log(Level::Warn, "the tray ended; going on without it");
                        self.registered = None;
                    }
                    break;
                }
            }
        }
        if let Some(at) = self.resync_at {
            let now = Instant::now();
            if now >= at {
                self.resync_at = None;
                self.follow_window(ctx, TrayEvent::Toggle);
            } else {
                ctx.request_repaint_after(at - now);
            }
        }
        let close = ctx.input(|i| i.viewport().close_requested());
        if close && !self.exiting && self.tray.is_some() {
            // Closing hides: the hotkey must find the window resident.
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.hide(ctx);
        }
        self.smoke_stay(ctx);
    }

    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if let Some(at) = self.release_pending.take() {
            release_primary(raw_input, at);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let now = Instant::now();
        let ctx = ui.ctx().clone();
        let mut actions = Vec::new();
        while let Some(ev) = self.backend.poll() {
            actions.extend(self.view.on_event(ev));
        }
        if let Some(draft) = &mut self.editing {
            match draft.ui(ui, self.view.state.lang, self.hotkey_check) {
                Outcome::Editing => {}
                Outcome::Cancel => {
                    self.editing = None;
                    self.view.focus_query();
                }
                Outcome::Save(s) => actions.extend(self.save_settings(s)),
            }
        } else {
            actions.extend(self.view.ui(ui, now));
        }
        for a in actions {
            self.act(a, &ctx, now);
        }
        self.smoke_check(&ctx, now);
    }
}

impl CariApp {
    /// Hides the window (the tray brings it back); without a tray it is
    /// only minimised, or it could never come back.
    fn hide(&mut self, ctx: &egui::Context) {
        if self.tray.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        }
    }

    /// The tray showed or hid the window (or asks for the settings, or to
    /// exit).
    fn on_tray(&mut self, ev: TrayEvent, ctx: &egui::Context) {
        if ev == TrayEvent::Exit {
            self.quit(ctx, true);
            return;
        }
        // The tray thread showed or hid the window (asynchronously); tell
        // eframe, which keeps its own idea of it. Show and Settings always
        // show it; after the hotkey, look once the window has followed.
        match ev {
            TrayEvent::Toggle => {
                self.resync_at = Some(Instant::now() + RESYNC_AFTER);
                ctx.request_repaint_after(RESYNC_AFTER);
            }
            _ => self.follow_window(ctx, ev),
        }
        ctx.request_repaint();
        // Shown while still hiding counts too: a launch at the same moment
        // may signal before this window has hidden.
        if let Some(Smoke { stay: Some(_), .. }) = self.smoke
            && ev == TrayEvent::Show
        {
            eprintln!("cari-ui smoke: shown");
            self.hide(ctx);
            self.quit(ctx, true);
        }
    }

    /// Tells eframe whether the window is shown after the tray event
    /// `ev` (Show and Settings always show it; after Toggle, the window
    /// is asked). A shown window gets the cursor in the query, and the
    /// settings view for Settings.
    fn follow_window(&mut self, ctx: &egui::Context, ev: TrayEvent) {
        let visible = match ev {
            TrayEvent::Toggle => cari_shell::window_visible(self.hwnd),
            _ => true,
        };
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(visible));
        if visible {
            self.view.focus_query();
            if ev == TrayEvent::Settings && self.editing.is_none() {
                self.editing = Some(SettingsDraft::from_settings(&self.settings));
            }
        }
    }

    /// Ends Cari: the tray icon goes, the hotkey is let go and the window
    /// closes. `stop_indexer`: the indexer is told to stop too (the tray's
    /// Exit; in local mode that ends this process's own index).
    fn quit(&mut self, ctx: &egui::Context, stop_indexer: bool) {
        if self.exiting {
            return;
        }
        self.exiting = true;
        self.tray = None;
        self.registered = None;
        if stop_indexer {
            self.backend.send(Request::Shutdown);
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        ctx.request_repaint();
    }

    /// `CARI_UI_SMOKE_STAY`: hides the window, then says when it is hidden.
    fn smoke_stay(&mut self, ctx: &egui::Context) {
        let Some(smoke) = &mut self.smoke else {
            return;
        };
        match smoke.stay {
            Some(_) if Instant::now() >= smoke.deadline => {
                eprintln!("cari-ui smoke: not shown within {SMOKE_DEADLINE:?}");
                std::process::exit(3);
            }
            Some(Stay::Hiding) if !cari_shell::window_visible(self.hwnd) => {
                smoke.stay = Some(Stay::Waiting);
                eprintln!("cari-ui smoke: tray ready");
            }
            Some(Stay::Hiding) => self.hide(ctx),
            _ => {}
        }
        if self.smoke.as_ref().is_some_and(|s| s.stay.is_some()) {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
    }

    fn act(&mut self, a: Action, ctx: &egui::Context, now: Instant) {
        match a {
            Action::Backend(r) => self.backend.send(r),
            Action::LaunchElevated => self.backend.launch_elevated(),
            Action::OpenSettings => {
                self.editing = Some(SettingsDraft::from_settings(&self.settings))
            }
            Action::Shell(c) => {
                if let Err(e) = self.shell_action(c, ctx, now) {
                    log(Level::Warn, &format!("shell action failed: {e}"));
                    self.view
                        .action_failed(&cari_shell::error_text(self.view.state.lang, &e));
                }
            }
            // Blocks until the drop: DoDragDrop runs its own loop.
            Action::DragOut(paths) => {
                let result = (self.shell.drag_out)(&paths);
                let at = ctx.input(|i| (i.pointer.latest_pos().unwrap_or_default(), i.modifiers));
                self.release_pending = Some(at);
                ctx.request_repaint();
                match result {
                    Ok(dropped) => self.view.drag_ended(dropped, Instant::now()),
                    Err(e) => {
                        log(Level::Warn, &format!("drag failed: {e}"));
                        self.view.action_failed(&e.to_string());
                    }
                }
            }
        }
    }

    fn shell_action(&mut self, c: Command, ctx: &egui::Context, now: Instant) -> io::Result<()> {
        match c {
            Command::Open(p) => {
                let opened = (self.shell.open)(&p)?;
                if opened < p.len() {
                    self.view.opened_some(opened, p.len());
                }
                Ok(())
            }
            Command::OpenFolder(p) => (self.shell.open_folder)(&p),
            Command::CopyFiles(p) => (self.shell.copy_files)(&p),
            Command::CopyPaths(p) => {
                ctx.copy_text(p.join("\r\n"));
                Ok(())
            }
            Command::Recycle(p) => {
                (self.shell.recycle)(&p)?;
                self.view.refresh_soon(now);
                Ok(())
            }
            Command::Hide => {
                self.hide(ctx);
                Ok(())
            }
            // The menu may rename, delete or move: search again after it.
            Command::ContextMenu(p) => {
                (self.shell.context_menu)(&p)?;
                self.view.refresh_soon(now);
                Ok(())
            }
            // The view sends these to the backend itself.
            Command::Search(_) | Command::Page { .. } => Ok(()),
        }
    }

    /// Saves `new` and applies what changed. On failure the settings view
    /// stays open with the reason.
    fn save_settings(&mut self, new: Settings) -> Vec<Action> {
        let lang = self.view.state.lang;
        // The new hotkey first: if Windows refuses it, nothing is saved.
        let before = self.registered;
        if let Some(tray) = &self.tray {
            match change_hotkey(tray, before, &new.hotkey) {
                Ok(now) => self.registered = now,
                Err(e) => {
                    if let Some(d) = &mut self.editing {
                        d.error = Some(match e {
                            HotkeyRefused::Invalid(why) => {
                                cari_core::i18n::t(lang, cari_core::i18n::Msg::UiHotkeyInvalid)
                                    .replace("{detail}", &why.text(lang))
                            }
                            HotkeyRefused::Taken(e) => hotkey_taken(lang, &new.hotkey, &e),
                        });
                    }
                    return Vec::new();
                }
            }
        }
        if let Some(dir) = &self.data_dir
            && let Err(e) = new.save(dir)
        {
            if let Some(tray) = &self.tray {
                self.registered = restore_hotkey(tray, before, self.registered);
            }
            if let Some(d) = &mut self.editing {
                d.error = Some(
                    cari_core::i18n::t(lang, cari_core::i18n::Msg::UiSaveFailed)
                        .replace("{detail}", &e.to_string()),
                );
            }
            return Vec::new();
        }
        let old = std::mem::replace(&mut self.settings, new);
        let new = &self.settings;
        self.editing = None;
        self.view.focus_query();
        self.view.state.lang = lang_of(new, self.os_lang);
        if let Some(tray) = &self.tray {
            tray.set_lang(self.view.state.lang);
        }
        if old.excluded_volumes != new.excluded_volumes
            || old.excluded_folders != new.excluded_folders
        {
            self.backend.reindex(new.clone());
        }
        let state = &mut self.view.state;
        if (state.show_all, state.show_system) != (new.show_all_files, new.show_hidden_system) {
            state.show_all = new.show_all_files;
            state.show_system = new.show_hidden_system;
            if state.seq != 0 {
                return self.view.search_now(self.view.state.query.clone());
            }
        }
        Vec::new()
    }

    /// Closes the smoke test's window once it has what it waited for.
    fn smoke_check(&mut self, ctx: &egui::Context, now: Instant) {
        let Some(smoke) = &self.smoke else {
            return;
        };
        let done = match &smoke.query {
            None if smoke.stay.is_some() => false,
            None => true,
            Some(_) if self.view.state.results_shown() => {
                eprintln!(
                    "cari-ui smoke: {} rows ({:?})",
                    self.view.state.rows.len(),
                    self.view.mode()
                );
                true
            }
            Some(_) if now >= smoke.deadline => {
                eprintln!("cari-ui smoke: no results within {SMOKE_DEADLINE:?}");
                std::process::exit(3);
            }
            Some(_) => {
                ctx.request_repaint_after(Duration::from_millis(50));
                false
            }
        };
        if done {
            self.smoke = None;
            self.quit(ctx, false);
        }
    }
}

/// Why a new hotkey was not taken.
#[derive(Debug)]
pub enum HotkeyRefused {
    /// The text does not parse.
    Invalid(cari_shell::HotkeyError),
    /// Windows refused it (another program has it).
    Taken(io::Error),
}

/// Puts back the hotkey registered `before` (none: no hotkey) after a
/// change to `now` could not be saved; returns what is registered.
pub fn restore_hotkey(
    tray: &Tray,
    before: Option<(u32, u32)>,
    now: Option<(u32, u32)>,
) -> Option<(u32, u32)> {
    if now == before {
        return now;
    }
    match tray.set_hotkey(before.unwrap_or((0, 0))) {
        Ok(()) => before,
        Err(e) => {
            log(Level::Warn, &format!("hotkey not restored: {e}"));
            now
        }
    }
}

/// Registers the hotkey written `text` with the tray unless it is the
/// one already registered (`registered`); returns what is registered
/// afterwards. On failure the old hotkey stays.
pub fn change_hotkey(
    tray: &Tray,
    registered: Option<(u32, u32)>,
    text: &str,
) -> Result<Option<(u32, u32)>, HotkeyRefused> {
    let hk = cari_shell::parse_hotkey(text).map_err(HotkeyRefused::Invalid)?;
    if registered == Some(hk) {
        return Ok(registered);
    }
    tray.set_hotkey(hk).map_err(HotkeyRefused::Taken)?;
    Ok(Some(hk))
}

/// Shows an error in a message box, for when there is no console to print
/// it to (a double-clicked `cari.exe` that could not open its window).
#[cfg(windows)]
pub fn error_box(text: &str) {
    if let Err(e) = cari_win::ui::error_box("Cari", text) {
        log(Level::Error, &format!("message box: {e}; {text}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_settings_language_wins_over_windows() {
        let mut s = Settings::default();
        assert_eq!(lang_of(&s, Lang::Ms), Lang::Ms);
        s.lang = Some("en".into());
        assert_eq!(lang_of(&s, Lang::Ms), Lang::En);
        s.lang = Some("MS".into());
        assert_eq!(lang_of(&s, Lang::En), Lang::Ms);
        s.lang = Some("fr".into());
        assert_eq!(lang_of(&s, Lang::En), Lang::En);
    }

    #[test]
    fn unfilled_shell_hooks_fail_instead_of_doing_nothing() {
        let h = ShellHooks::unsupported();
        let paths = vec![r"C:\a".to_string()];
        assert!((h.open)(&paths).is_err());
        assert!((h.open_folder)(r"C:\a").is_err());
        assert!((h.copy_files)(&paths).is_err());
        assert!((h.recycle)(&paths).is_err());
        assert!((h.context_menu)(&paths).is_err());
        assert!((h.drag_out)(&paths).is_err());
        assert!((h.icon)("txt", false).is_none());
    }

    #[test]
    fn open_stops_at_the_cap_and_at_the_first_failure() {
        let paths: Vec<String> = (0..20).map(|i| format!(r"C:\f{i}.txt")).collect();
        let mut seen = Vec::new();
        let n = open_capped(&paths, |p| {
            seen.push(p.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(n, OPEN_MAX);
        assert_eq!(seen, paths[..OPEN_MAX]);

        let mut calls = 0;
        let few = &paths[..3];
        assert_eq!(
            open_capped(few, |_| {
                calls += 1;
                Ok(())
            })
            .unwrap(),
            3
        );
        assert_eq!(calls, 3);

        let mut calls = 0;
        let e = open_capped(&paths, |_| {
            calls += 1;
            if calls == 2 {
                Err(io::Error::other("no"))
            } else {
                Ok(())
            }
        });
        assert!(e.is_err());
        assert_eq!(calls, 2);
    }

    #[test]
    fn test_pipes_get_window_names_of_their_own() {
        let (class, mutex) = instance_names(None);
        assert_eq!(class, "CariTrayWnd");
        assert_eq!(mutex, r"Local\Cari-UI");
        let a = instance_names(Some(r"\\.\pipe\cari-test-a"));
        let b = instance_names(Some(r"\\.\pipe\cari-test-b"));
        assert_ne!(a, b);
        assert_ne!(a.0, class);
        assert_eq!(a, instance_names(Some(r"\\.\pipe\cari-test-a")), "stable");
        assert!(a.0.starts_with("CariTrayWnd-") && a.1.starts_with(r"Local\Cari-UI-"));
        assert!(!a.1[6..].contains('\\'), "one namespace prefix only");
    }

    #[test]
    fn an_elevated_window_says_so_at_start() {
        assert_eq!(startup_notice(Lang::En, false, None), None);
        assert_eq!(
            startup_notice(Lang::En, false, Some("x".into())),
            Some("x".into())
        );
        let ms = startup_notice(Lang::Ms, true, None).unwrap();
        assert!(ms.contains("pentadbir") && ms.contains("menyeret"), "{ms}");
        let en = startup_notice(Lang::En, true, Some("Invalid hotkey: y".into())).unwrap();
        assert!(en.starts_with("This window runs as administrator"), "{en}");
        assert!(en.ends_with(". Invalid hotkey: y"), "{en}");
    }

    #[test]
    fn a_bad_hotkey_in_the_settings_falls_back_to_the_default() {
        let default = cari_shell::parse_hotkey("Ctrl+Alt+Space").unwrap();
        assert_eq!(startup_hotkey(Lang::En, "Ctrl+Alt+Space"), (default, None));
        let win_f = cari_shell::parse_hotkey("Win+F").unwrap();
        assert_eq!(startup_hotkey(Lang::En, "Win+F"), (win_f, None));
        let (hk, notice) = startup_hotkey(Lang::En, "Ctrl+Foo");
        assert_eq!(hk, default);
        let notice = notice.unwrap();
        assert!(notice.starts_with("Invalid hotkey: "), "{notice}");
        assert!(notice.contains("Ctrl+Alt+Space"), "{notice}");
    }

    #[test]
    fn a_hotkey_another_program_holds_is_refused_and_the_old_one_stays() {
        let class = |t: &str| format!("CariUiTest-{t}-{}", std::process::id());
        let (tx, _rx) = mpsc::channel();
        let other = Tray::start_as(
            &class("other"),
            (0, 0),
            Lang::En,
            tx.clone(),
            Box::new(|| {}),
        )
        .unwrap();
        let taken = cari_shell::parse_hotkey("Ctrl+Alt+Shift+F19").unwrap();
        other.set_hotkey(taken).unwrap();
        let ours = Tray::start_as(&class("ours"), (0, 0), Lang::En, tx, Box::new(|| {})).unwrap();
        let first = change_hotkey(&ours, None, "Ctrl+Alt+Shift+F18").unwrap();
        assert_eq!(
            first,
            Some(cari_shell::parse_hotkey("Ctrl+Alt+Shift+F18").unwrap())
        );
        assert!(matches!(
            change_hotkey(&ours, first, "Ctrl+Alt+Shift+F19"),
            Err(HotkeyRefused::Taken(_))
        ));
        assert!(matches!(
            change_hotkey(&ours, first, "Ctrl+Nope"),
            Err(HotkeyRefused::Invalid(_))
        ));
        // Unchanged text: nothing to register.
        assert_eq!(
            change_hotkey(&ours, first, "ctrl+alt+shift+f18").unwrap(),
            first
        );
        // The old one is still ours: the other tray cannot take it.
        assert!(other.set_hotkey(first.unwrap()).is_err());
        let text = hotkey_taken(Lang::Ms, "Ctrl+Alt+Shift+F19", &io::Error::other("x"));
        assert!(text.starts_with("Kekunci pantas Ctrl+Alt+Shift+F19 sudah digunakan"));
    }

    #[test]
    fn a_launch_waiting_for_the_lock_takes_it_when_the_holder_ends() {
        let id = std::process::id();
        let (class, mutex) = (
            format!("CariUiTest-nobody-{id}"),
            format!(r"Local\CariUiTest-lock-{id}"),
        );
        let held = cari_shell::claim_instance(&mutex).unwrap().unwrap();
        let waiter = std::thread::spawn(move || become_the_window(&class, &mutex));
        std::thread::sleep(Duration::from_millis(300));
        assert!(!waiter.is_finished(), "it waits while the lock is held");
        drop(held); // the holder ended without a window
        let got = waiter.join().unwrap();
        assert!(
            matches!(got, Some(Some(_))),
            "it became the window, holding the lock"
        );
    }

    #[test]
    fn a_hotkey_that_could_not_be_saved_is_rolled_back_even_to_none() {
        let class = format!("CariUiTest-rollback-{}", std::process::id());
        let (tx, _rx) = mpsc::channel();
        let ours = Tray::start_as(&class, (0, 0), Lang::En, tx, Box::new(|| {})).unwrap();
        let f15 = cari_shell::parse_hotkey("Ctrl+Alt+Shift+F15").unwrap();
        let now = change_hotkey(&ours, None, "Ctrl+Alt+Shift+F15").unwrap();
        assert_eq!(now, Some(f15));
        // No hotkey before the change: rolling back lets F15 go.
        assert_eq!(restore_hotkey(&ours, None, now), None);
        let (tx, _rx2) = mpsc::channel();
        let other = Tray::start_as(
            &format!("{class}-other"),
            (0, 0),
            Lang::En,
            tx,
            Box::new(|| {}),
        )
        .unwrap();
        assert!(other.set_hotkey(f15).is_ok(), "F15 was let go");
        // Nothing changed: nothing to do.
        assert_eq!(restore_hotkey(&ours, None, None), None);
    }

    #[test]
    fn a_finished_drag_releases_the_button_first() {
        let mut raw = egui::RawInput {
            events: vec![egui::Event::PointerMoved(egui::pos2(1.0, 1.0))],
            ..Default::default()
        };
        release_primary(&mut raw, (egui::pos2(5.0, 6.0), egui::Modifiers::SHIFT));
        assert_eq!(raw.events.len(), 2);
        assert_eq!(
            raw.events[0],
            egui::Event::PointerButton {
                pos: egui::pos2(5.0, 6.0),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::SHIFT,
            }
        );
    }
}

/// Windows' app colour mode.
mod theme {
    /// `true` when Windows apps use the light theme (`AppsUseLightTheme` is
    /// not 0). Light when the value cannot be read, as Windows defaults to.
    #[cfg(windows)]
    pub fn apps_use_light_theme() -> bool {
        cari_win::ui::user_dword(
            r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
            "AppsUseLightTheme",
        )
        .map_or(true, |v| v != 0)
    }

    #[cfg(not(windows))]
    pub fn apps_use_light_theme() -> bool {
        true
    }
}
