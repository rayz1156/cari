//! Fonts: Segoe UI for Latin text, one CJK font and Segoe UI Emoji as
//! fallbacks, all read from the Windows fonts folder. egui's built-in fonts
//! stay behind them, so a missing file never leaves the window without text.

use std::path::{Path, PathBuf};

use eframe::egui::{self, FontData, FontDefinitions, FontFamily};

/// The font files tried, in groups. Within a group only the first file found
/// is loaded (one CJK font is enough; each is 10–20 MB).
const CANDIDATES: &[&[&str]] = &[
    &["segoeui.ttf"],
    &["msyh.ttc", "YuGothM.ttc", "malgun.ttf"],
    &["seguiemj.ttf"],
];

/// Which font files were loaded and which were not found or not readable.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FontReport {
    pub loaded: Vec<String>,
    pub missing: Vec<String>,
}

/// Every candidate file name, in the order they are tried.
pub fn font_candidates() -> impl Iterator<Item = &'static str> {
    CANDIDATES.iter().flat_map(|g| g.iter().copied())
}

/// Installs the fonts from `%WINDIR%\Fonts`.
pub fn install_fonts(ctx: &egui::Context) -> FontReport {
    install_fonts_from(&fonts_dir(), ctx)
}

/// Installs the fonts found in `dir`. Files that are missing or unreadable
/// are listed in [`FontReport::missing`]; egui's built-in fonts cover them.
pub fn install_fonts_from(dir: &Path, ctx: &egui::Context) -> FontReport {
    let mut defs = FontDefinitions::default();
    let mut report = FontReport::default();
    for (group_no, group) in CANDIDATES.iter().enumerate() {
        for name in group.iter().copied() {
            let Ok(bytes) = std::fs::read(dir.join(name)) else {
                report.missing.push(name.to_string());
                continue;
            };
            defs.font_data
                .insert(name.to_string(), FontData::from_owned(bytes).into());
            for family in [FontFamily::Proportional, FontFamily::Monospace] {
                let list = defs.families.entry(family.clone()).or_default();
                // Segoe UI leads proportional text; everything else is a
                // fallback after egui's own fonts.
                if group_no == 0 && family == FontFamily::Proportional {
                    list.insert(0, name.to_string());
                } else {
                    list.push(name.to_string());
                }
            }
            report.loaded.push(name.to_string());
            break;
        }
    }
    ctx.set_fonts(defs);
    report
}

/// `%WINDIR%\Fonts`, or `C:\Windows\Fonts` when `WINDIR` is unset.
fn fonts_dir() -> PathBuf {
    std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("Fonts")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn font_candidates_cover_latin_cjk_emoji() {
        let all: Vec<&str> = font_candidates().collect();
        assert!(all.contains(&"segoeui.ttf"));
        assert!(
            ["msyh.ttc", "YuGothM.ttc", "malgun.ttf"]
                .iter()
                .any(|f| all.contains(f))
        );
        assert!(all.contains(&"seguiemj.ttf"));
    }

    #[test]
    fn missing_font_files_are_reported_not_fatal() {
        let dir = std::env::temp_dir().join(format!("cari-ui-fonts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = egui::Context::default();
        let report = install_fonts_from(&dir, &ctx);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(report.loaded.is_empty());
        let expected: Vec<String> = font_candidates().map(str::to_string).collect();
        assert_eq!(report.missing, expected);
    }
}
