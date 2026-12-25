//! Fonts: Segoe UI for Latin text, one CJK font and Segoe UI Emoji as
//! fallbacks, all read from the Windows fonts folder. egui's built-in fonts
//! stay behind them, so a missing file never leaves the window without text.

use std::path::{Path, PathBuf};

use std::sync::Arc;

use eframe::egui::epaint::text::Blob;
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
    /// Files found but not fonts egui can parse (it would panic on them).
    pub rejected: Vec<String>,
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
/// are listed in [`FontReport::missing`], files that are not fonts in
/// [`FontReport::rejected`]; egui's built-in fonts cover them.
pub fn install_fonts_from(dir: &Path, ctx: &egui::Context) -> FontReport {
    let mut defs = FontDefinitions::default();
    let mut report = FontReport::default();
    for (group_no, group) in CANDIDATES.iter().enumerate() {
        for name in group.iter().copied() {
            let Ok(bytes) = std::fs::read(dir.join(name)) else {
                report.missing.push(name.to_string());
                continue;
            };
            let blob: Blob = Arc::new(bytes);
            if !parses_as_font(&blob) {
                report.rejected.push(name.to_string());
                continue;
            }
            defs.font_data
                .insert(name.to_string(), FontData::from_blob(blob, 0).into());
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

/// Whether `bytes` start like a TrueType/OpenType font or collection.
pub fn looks_like_font(bytes: &[u8]) -> bool {
    matches!(
        bytes.get(..4),
        Some([0, 1, 0, 0] | b"OTTO" | b"true" | b"ttcf")
    )
}

/// Whether `blob` holds a whole font egui can use: the two parsers egui
/// runs accept it (egui panics at the first frame on one they refuse), and
/// every table its directory lists lies inside the file (a cut-short file
/// passes the parsers but has no glyphs to draw).
fn parses_as_font(blob: &Blob) -> bool {
    let bytes: &[u8] = (**blob).as_ref();
    if !looks_like_font(bytes) {
        return false;
    }
    let Ok(font) = skrifa::FontRef::from_index(bytes, 0) else {
        return false;
    };
    let whole = font.table_directory.table_records().iter().all(|r| {
        (r.offset() as usize)
            .checked_add(r.length() as usize)
            .is_some_and(|end| end <= bytes.len())
    });
    whole && harfrust::Font::new(Arc::clone(blob), 0).is_some()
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
    fn a_file_that_is_not_a_font_is_skipped_and_text_still_draws() {
        let dir = std::env::temp_dir().join(format!("cari-ui-junkfont-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("segoeui.ttf"), b"this is not a font at all").unwrap();
        std::fs::write(dir.join("msyh.ttc"), b"").unwrap();
        let ctx = egui::Context::default();
        let report = install_fonts_from(&dir, &ctx);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            report.rejected,
            vec!["segoeui.ttf".to_string(), "msyh.ttc".to_string()]
        );
        assert!(report.loaded.is_empty());
        ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.label("Cari ✓ 中文");
        })
        .drop_without_applying_deltas();
    }

    #[test]
    fn a_truncated_font_is_skipped_and_text_still_draws() {
        // A real font (one of egui's own), cut short after its header.
        let defs = FontDefinitions::default();
        let real = defs.font_data.values().next().unwrap();
        let whole: &[u8] = (*real.font).as_ref();
        assert!(parses_as_font(&real.font));
        let dir = std::env::temp_dir().join(format!("cari-ui-cutfont-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("segoeui.ttf"), &whole[..whole.len().min(4096)]).unwrap();
        let ctx = egui::Context::default();
        let report = install_fonts_from(&dir, &ctx);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(report.rejected, vec!["segoeui.ttf".to_string()]);
        ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.label("Cari");
        })
        .drop_without_applying_deltas();
    }

    #[test]
    fn font_magic_numbers() {
        assert!(looks_like_font(&[0, 1, 0, 0, 9]));
        assert!(looks_like_font(b"OTTO...."));
        assert!(looks_like_font(b"true...."));
        assert!(looks_like_font(b"ttcf...."));
        assert!(!looks_like_font(b""));
        assert!(!looks_like_font(b"OTT"));
        assert!(!looks_like_font(b"<html>"));
    }

    /// Prints how long the real Windows fonts take to load and lay out
    /// the first frame (the hotkey target is 200 ms).
    #[test]
    #[ignore = "measures the real Windows fonts"]
    fn real_fonts_load_time() {
        let t0 = std::time::Instant::now();
        let ctx = egui::Context::default();
        let report = install_fonts(&ctx);
        let read = t0.elapsed();
        ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.label("Cari laporan 中文 ✓");
        })
        .drop_without_applying_deltas();
        eprintln!(
            "fonts {:?}: read {read:?}, first frame {:?}",
            report.loaded,
            t0.elapsed()
        );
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
