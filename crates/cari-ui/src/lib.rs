//! The Cari search window (egui). For now a window with an empty search box;
//! results, the backend and shell actions follow in later tasks.

pub mod fonts;
pub mod state;

use cari_core::i18n::{Lang, Msg, t};
use eframe::egui;

/// How the window is started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiOptions {
    pub lang: Lang,
}

/// Opens the search window and runs until it is closed.
///
/// With `CARI_UI_SMOKE=1` the window closes itself after its first frame
/// (used by the smoke test).
pub fn run_ui(opts: UiOptions) -> eframe::Result<()> {
    let smoke = std::env::var_os("CARI_UI_SMOKE").is_some_and(|v| v == "1");
    let native = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Cari")
            .with_inner_size([760.0, 480.0])
            .with_min_inner_size([360.0, 200.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Cari",
        native,
        Box::new(move |cc| {
            fonts::install_fonts(&cc.egui_ctx);
            cc.egui_ctx.set_theme(if theme::apps_use_light_theme() {
                egui::Theme::Light
            } else {
                egui::Theme::Dark
            });
            Ok(Box::new(CariApp {
                lang: opts.lang,
                query: String::new(),
                smoke,
                focused: false,
            }))
        }),
    )
}

struct CariApp {
    lang: Lang,
    query: String,
    smoke: bool,
    /// The search box has been given keyboard focus once.
    focused: bool,
}

impl eframe::App for CariApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ui, |ui| {
            let search = ui.add(
                egui::TextEdit::singleline(&mut self.query)
                    .hint_text(t(self.lang, Msg::UiSearchHint))
                    .desired_width(f32::INFINITY),
            );
            if !self.focused {
                search.request_focus();
                self.focused = true;
            }
        });
        if self.smoke {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

/// Windows' app colour mode.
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
