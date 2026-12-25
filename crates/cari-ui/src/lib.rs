//! The Cari search window (egui): the view, its backend (the indexer over
//! the pipe, or this process's own index in slow mode) and the settings.
//!
//! Shell actions (open, copy files, Recycle Bin, context menu, elevating
//! the indexer) are [`ShellHooks`] and [`backend::BackendDeps`] function
//! pointers; the shell task fills them. The tray and the global hotkey
//! (which show and hide this window) come later too.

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
    pub open: fn(&[String]) -> io::Result<()>,
    /// Shows the folder holding the path, with the path selected.
    pub open_folder: fn(&str) -> io::Result<()>,
    /// Puts the files on the clipboard, as Explorer's Copy does.
    pub copy_files: fn(&[String]) -> io::Result<()>,
    pub recycle: fn(&[String]) -> io::Result<()>,
    pub context_menu: fn(&[String]) -> io::Result<()>,
}

impl ShellHooks {
    /// Hooks that do nothing but fail, until the shell task fills them.
    pub fn unsupported() -> ShellHooks {
        fn many(_: &[String]) -> io::Result<()> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn one(_: &str) -> io::Result<()> {
            Err(io::ErrorKind::Unsupported.into())
        }
        ShellHooks {
            open: many,
            open_folder: one,
            copy_files: many,
            recycle: many,
            context_menu: many,
        }
    }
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
                shell: ShellHooks::unsupported(),
                hotkey_check: settings_view::hotkey_not_empty,
                editing: None,
                smoke,
            };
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
}

impl eframe::App for CariApp {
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
        }
    }

    fn shell_action(&mut self, c: Command, ctx: &egui::Context, now: Instant) -> io::Result<()> {
        match c {
            Command::Open(p) => (self.shell.open)(&p),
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
            Command::ContextMenu(p) => (self.shell.context_menu)(&p),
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
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    let wide = |s: &str| {
        s.encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<u16>>()
    };
    let text = wide(text);
    let title = wide("Cari");
    // SAFETY: both strings are NUL-terminated and outlive the call; no
    // owner window.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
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
    }
}

mod theme {
    /// `true` when Windows apps use the light theme (`AppsUseLightTheme` is
    /// not 0). Light when the value cannot be read, as Windows defaults to.
    #[cfg(windows)]
    pub fn apps_use_light_theme() -> bool {
        use windows_sys::Win32::Foundation::ERROR_SUCCESS;
        use windows_sys::Win32::System::Registry::{
            HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW,
        };

        let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
        let value = wide("AppsUseLightTheme");
        let mut data: u32 = 1;
        let mut size = std::mem::size_of::<u32>() as u32;
        // SAFETY: both strings are NUL-terminated; `data` is a u32 whose size
        // is passed in `size`; the type pointer may be null.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                (&raw mut data).cast(),
                &mut size,
            )
        };
        status != ERROR_SUCCESS || data != 0
    }

    #[cfg(not(windows))]
    pub fn apps_use_light_theme() -> bool {
        true
    }

    #[cfg(windows)]
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }
}
