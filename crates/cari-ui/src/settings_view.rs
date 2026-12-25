//! The settings view (⚙): every field of [`Settings`], edited as a draft
//! that is saved or dropped as a whole, and the button that removes Cari.

use std::time::Instant;

use cari_core::i18n::{Lang, Msg, t};
use cari_engine::settings::Settings;
use eframe::egui;

use crate::autostart::{UninstallButton, autostart_editable};

/// Checks a hotkey's text; `Err` holds why it is not valid. Whether
/// Windows lets Cari have it is checked when the settings are saved (the
/// tray registers it).
/// The reason is in the language given.
pub type HotkeyCheck = fn(&str, Lang) -> Result<(), String>;

/// The real check: the text parses as a hotkey ([`cari_shell::parse_hotkey`]).
#[cfg(windows)]
pub fn hotkey_parses(text: &str, lang: Lang) -> Result<(), String> {
    cari_shell::parse_hotkey(text)
        .map(|_| ())
        .map_err(|e| e.text(lang))
}

/// The language choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LangChoice {
    /// The Windows UI language.
    Auto,
    Ms,
    En,
}

/// What the user did with the settings view this frame.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Still editing.
    Editing,
    /// Saved: these settings, checked.
    Save(Settings),
    Cancel,
    /// The uninstall button was clicked twice.
    Uninstall,
    /// After an uninstall: open the data folder.
    OpenFolder,
    /// After an uninstall: end Cari as the tray's Exit does.
    Exit,
}

/// The settings being edited.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsDraft {
    pub lang: LangChoice,
    pub hotkey: String,
    pub start_with_windows: bool,
    pub auto_update: bool,
    /// One volume per line.
    pub excluded_volumes: String,
    /// One folder per line.
    pub excluded_folders: String,
    pub show_system: bool,
    pub show_all: bool,
    /// Why the last save was refused (or a change failed).
    pub error: Option<String>,
    /// Whether the user is a member of Administrators: only they may
    /// change start with Windows (spec §7.11-2).
    pub is_admin: bool,
    /// A start-with-Windows change or an uninstall is under way.
    pub busy: bool,
    pub uninstall: UninstallButton,
    /// Cari was removed: the text that says so (the view then shows only
    /// it and its two buttons).
    pub uninstalled: Option<String>,
}

impl SettingsDraft {
    pub fn from_settings(s: &Settings) -> SettingsDraft {
        SettingsDraft {
            lang: match s.lang.as_deref() {
                Some(l) if l.eq_ignore_ascii_case("ms") => LangChoice::Ms,
                Some(l) if l.eq_ignore_ascii_case("en") => LangChoice::En,
                _ => LangChoice::Auto,
            },
            hotkey: s.hotkey.clone(),
            start_with_windows: s.start_with_windows,
            auto_update: s.auto_update,
            excluded_volumes: s.excluded_volumes.join("\n"),
            excluded_folders: s.excluded_folders.join("\n"),
            show_system: s.show_hidden_system,
            show_all: s.show_all_files,
            error: None,
            is_admin: false,
            busy: false,
            uninstall: UninstallButton::default(),
            uninstalled: None,
        }
    }

    /// The draft the window opens: for an administrator member or not, and
    /// with a change under way or not.
    pub fn for_window(s: &Settings, is_admin: bool, busy: bool) -> SettingsDraft {
        SettingsDraft {
            is_admin,
            busy,
            ..SettingsDraft::from_settings(s)
        }
    }

    /// Whether the start-with-Windows checkbox can be changed.
    pub fn autostart_editable(&self) -> bool {
        autostart_editable(self.is_admin, self.busy)
    }

    /// The settings this draft describes, or why they are not valid.
    pub fn to_settings(&self, lang: Lang, check: HotkeyCheck) -> Result<Settings, String> {
        let hotkey = self.hotkey.trim();
        check(hotkey, lang).map_err(|e| t(lang, Msg::UiHotkeyInvalid).replace("{detail}", &e))?;
        Ok(Settings {
            lang: match self.lang {
                LangChoice::Auto => None,
                LangChoice::Ms => Some("ms".to_string()),
                LangChoice::En => Some("en".to_string()),
            },
            hotkey: hotkey.to_string(),
            start_with_windows: self.start_with_windows,
            auto_update: self.auto_update,
            excluded_volumes: lines(&self.excluded_volumes),
            excluded_folders: lines(&self.excluded_folders),
            show_hidden_system: self.show_system,
            show_all_files: self.show_all,
        })
    }

    /// Draws the view; `lang` is the window's language.
    pub fn ui(&mut self, ui: &mut egui::Ui, lang: Lang, check: HotkeyCheck) -> Outcome {
        let mut outcome = Outcome::Editing;
        if let Some(text) = &self.uninstalled {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.heading(t(lang, Msg::UiSettings));
                ui.add_space(6.0);
                ui.label(text);
                if let Some(e) = &self.error {
                    ui.add_space(6.0);
                    ui.colored_label(ui.visuals().error_fg_color, e);
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button(t(lang, Msg::UiOpenFolder)).clicked() {
                        outcome = Outcome::OpenFolder;
                    }
                    if ui.button(t(lang, Msg::TrayExit)).clicked() {
                        outcome = Outcome::Exit;
                    }
                });
            });
            return outcome;
        }
        let now = Instant::now();
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.heading(t(lang, Msg::UiSettings));
                ui.add_space(6.0);
                egui::Grid::new("cari-settings")
                    .num_columns(2)
                    .spacing([12.0, 8.0])
                    .show(ui, |ui| {
                        ui.label(t(lang, Msg::UiSetLang));
                        egui::ComboBox::from_id_salt("cari-lang")
                            .selected_text(lang_label(lang, self.lang))
                            .show_ui(ui, |ui| {
                                for c in [LangChoice::Auto, LangChoice::Ms, LangChoice::En] {
                                    ui.selectable_value(&mut self.lang, c, lang_label(lang, c));
                                }
                            });
                        ui.end_row();

                        ui.label(t(lang, Msg::UiSetHotkey));
                        ui.text_edit_singleline(&mut self.hotkey);
                        ui.end_row();

                        ui.label(t(lang, Msg::UiSetExcludedVolumes));
                        ui.add(
                            egui::TextEdit::multiline(&mut self.excluded_volumes).desired_rows(2),
                        );
                        ui.end_row();

                        ui.label(t(lang, Msg::UiSetExcludedFolders));
                        ui.add(
                            egui::TextEdit::multiline(&mut self.excluded_folders).desired_rows(3),
                        );
                        ui.end_row();
                    });
                ui.add_space(6.0);
                ui.checkbox(&mut self.show_system, t(lang, Msg::UiSetShowSystem));
                ui.checkbox(&mut self.show_all, t(lang, Msg::UiSetShowAll));
                ui.add_enabled(
                    self.autostart_editable(),
                    egui::Checkbox::new(
                        &mut self.start_with_windows,
                        t(lang, Msg::UiSetStartWithWindows),
                    ),
                );
                if !self.is_admin {
                    ui.weak(t(lang, Msg::UiAutostartNeedsAdmin));
                }
                ui.checkbox(&mut self.auto_update, t(lang, Msg::UiSetAutoUpdate));
                if let Some(e) = &self.error {
                    ui.add_space(6.0);
                    ui.colored_label(ui.visuals().error_fg_color, e);
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button(t(lang, Msg::UiSave)).clicked() {
                        match self.to_settings(lang, check) {
                            Ok(s) => outcome = Outcome::Save(s),
                            Err(e) => self.error = Some(e),
                        }
                    }
                    if ui.button(t(lang, Msg::UiCancel)).clicked()
                        || ui.input(|i| i.key_pressed(egui::Key::Escape))
                    {
                        outcome = Outcome::Cancel;
                    }
                });
                ui.add_space(14.0);
                ui.separator();
                let label = if self.uninstall.armed(now) {
                    t(lang, Msg::UiUninstallConfirm)
                } else {
                    t(lang, Msg::UiUninstall)
                };
                if ui
                    .add_enabled(!self.busy, egui::Button::new(label))
                    .clicked()
                    && self.uninstall.click(now)
                {
                    outcome = Outcome::Uninstall;
                }
                // The armed label goes back by itself.
                if let Some(wait) = self.uninstall.disarms_in(now) {
                    ui.ctx().request_repaint_after(wait);
                }
            });
        });
        outcome
    }
}

fn lang_label(lang: Lang, c: LangChoice) -> &'static str {
    match c {
        LangChoice::Auto => t(lang, Msg::UiSetLangAuto),
        LangChoice::Ms => "Bahasa Melayu",
        LangChoice::En => "English",
    }
}

/// The non-blank lines of `text`, trimmed.
fn lines(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_draft_saves_the_settings_it_was_made_from() {
        let s = Settings {
            lang: Some("en".into()),
            hotkey: "Ctrl+Shift+F".into(),
            start_with_windows: true,
            auto_update: false,
            excluded_volumes: vec![r"D:\".into()],
            excluded_folders: vec![r"C:\tmp".into(), r"C:\build".into()],
            show_hidden_system: true,
            show_all_files: true,
        };
        let d = SettingsDraft::from_settings(&s);
        assert_eq!(d.lang, LangChoice::En);
        assert_eq!(d.excluded_folders, "C:\\tmp\nC:\\build");
        assert_eq!(d.to_settings(Lang::Ms, hotkey_parses), Ok(s));
        let auto = SettingsDraft::from_settings(&Settings::default());
        assert_eq!(auto.lang, LangChoice::Auto);
        assert_eq!(
            auto.to_settings(Lang::Ms, hotkey_parses),
            Ok(Settings::default())
        );
    }

    #[test]
    fn only_an_idle_administrator_can_change_start_with_windows() {
        let s = Settings::default();
        assert!(!SettingsDraft::for_window(&s, false, false).autostart_editable());
        assert!(!SettingsDraft::for_window(&s, true, true).autostart_editable());
        let d = SettingsDraft::for_window(&s, true, false);
        assert!(d.autostart_editable());
        // The flags are not settings.
        assert_eq!(d.to_settings(Lang::En, hotkey_parses), Ok(s));
    }

    #[test]
    fn lists_drop_blank_lines_and_spaces() {
        let mut d = SettingsDraft::from_settings(&Settings::default());
        d.excluded_folders = "  C:\\a  \n\n\tC:\\b\n   \n".into();
        d.excluded_volumes = "E:\\\r\n".into();
        let s = d.to_settings(Lang::En, hotkey_parses).unwrap();
        assert_eq!(
            s.excluded_folders,
            vec![r"C:\a".to_string(), r"C:\b".to_string()]
        );
        assert_eq!(s.excluded_volumes, vec![r"E:\".to_string()]);
    }

    #[test]
    fn an_invalid_hotkey_is_refused_with_its_reason() {
        let mut d = SettingsDraft::from_settings(&Settings::default());
        d.hotkey = "  ".into();
        assert_eq!(
            d.to_settings(Lang::Ms, hotkey_parses),
            Err("Kekunci pantas tidak sah: kosong".to_string())
        );
        d.hotkey = "Ctrl+Foo".into();
        assert_eq!(
            d.to_settings(Lang::En, hotkey_parses),
            Err("Invalid hotkey: unknown key \"Foo\"".to_string())
        );
        d.hotkey = " win + shift + f ".into();
        assert_eq!(
            d.to_settings(Lang::En, hotkey_parses).map(|s| s.hotkey),
            Ok("win + shift + f".to_string())
        );
        fn strict(_: &str, _: Lang) -> Result<(), String> {
            Err("no modifier".into())
        }
        d.hotkey = "F".into();
        assert_eq!(
            d.to_settings(Lang::En, strict),
            Err("Invalid hotkey: no modifier".to_string())
        );
    }
}
