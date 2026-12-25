//! The Cari search window (egui): the view, its backend (the indexer over
//! the pipe, or this process's own index in slow mode) and the settings.
//!
//! Shell actions (open, copy files, Recycle Bin, context menu, drag-out,
//! icons, elevating the indexer) are [`ShellHooks`] and
//! [`backend::BackendDeps`] function pointers, filled from `cari-shell`
//! ([`ShellHooks::real`]) and replaceable in tests. The tray and the global
//! hotkey (which show and hide this window) come later.

pub mod backend;
pub mod fonts;
pub mod settings_view;
pub mod state;
pub mod view;

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cari_core::i18n::Lang;
use cari_engine::log::{Level, UI_LOG_FILE, init_log, log};
use cari_engine::settings::Settings;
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

/// Opens the search window and runs until it is closed.
pub fn run_ui(opts: UiOptions) -> eframe::Result<()> {
    let data_dir = cari_engine::paths::data_dir().ok();
    if let Some(dir) = &data_dir {
        init_log(&dir.join(UI_LOG_FILE), "ui");
    }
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
    eframe::run_native(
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
            let ctx = cc.egui_ctx.clone();
            let wake: WakeFn = Arc::new(move || ctx.request_repaint());
            let backend = BackendHandle::start(settings.clone(), BackendDeps::real(), wake)?;
            let mut app = CariApp {
                view: View::new(lang_of(&settings, opts.lang)),
                backend,
                os_lang: opts.lang,
                settings,
                data_dir,
                shell: ShellHooks::real(),
                hotkey_check: settings_view::hotkey_not_empty,
                editing: None,
                smoke,
                release_pending: None,
            };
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
    )
}

/// What the smoke test asked for.
struct Smoke {
    query: Option<String>,
    deadline: Instant,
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
}

impl eframe::App for CariApp {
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
                    self.view.action_failed(&e.to_string());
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
            // The tray task hides the window instead.
            Command::Hide => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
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
        if let Some(dir) = &self.data_dir
            && let Err(e) = new.save(dir)
        {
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
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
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
