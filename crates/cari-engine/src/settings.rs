//! The user's settings (spec §7.9), kept in `settings.toml` in the data
//! folder.
//!
//! A missing file means the defaults. A file that does not parse, or whose
//! values have the wrong type, also means the defaults, with a warning for
//! the log; it is left as it is until the settings are saved. Keys this
//! version does not know are ignored, and keys missing from the file take
//! their default, so files written by older or newer versions still load.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// File name of the settings, in the data folder.
pub const SETTINGS_FILE: &str = "settings.toml";

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(default)]
pub struct Settings {
    /// `"ms"`, `"en"`, or `None` for the Windows UI language.
    pub lang: Option<String>,
    /// The global hotkey that shows the window.
    pub hotkey: String,
    /// Stored only; acted on in Plan 3.
    pub start_with_windows: bool,
    /// Stored only; acted on in Plan 3.
    pub auto_update: bool,
    /// Volume roots (`D:\`) not indexed.
    pub excluded_volumes: Vec<String>,
    /// Folders not indexed, with everything below them.
    pub excluded_folders: Vec<String>,
    pub show_hidden_system: bool,
    /// "Papar semua fail": no privacy filtering.
    pub show_all_files: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            lang: None,
            hotkey: "Ctrl+Alt+Space".to_string(),
            start_with_windows: false,
            auto_update: true,
            excluded_volumes: Vec::new(),
            excluded_folders: Vec::new(),
            show_hidden_system: false,
            show_all_files: false,
        }
    }
}

impl Settings {
    /// The settings in `dir`, and a warning when the file was there but
    /// could not be used (the defaults are returned then).
    pub fn load(dir: &Path) -> (Settings, Option<String>) {
        let path = dir.join(SETTINGS_FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return (Settings::default(), None),
            Err(e) => {
                let warning = format!("{}: cannot be read ({e}); defaults used", path.display());
                return (Settings::default(), Some(warning));
            }
        };
        match toml::from_str(&text) {
            Ok(s) => (s, None),
            Err(e) => {
                let detail = e.message().trim().to_string();
                let warning = format!("{}: not valid ({detail}); defaults used", path.display());
                (Settings::default(), Some(warning))
            }
        }
    }

    /// Writes the settings to `dir`, creating it if needed. The file is
    /// written beside the old one and then moved over it, so a reader sees
    /// the old settings or the new ones, never part of a file.
    pub fn save(&self, dir: &Path) -> io::Result<()> {
        let text = toml::to_string(self).map_err(io::Error::other)?;
        std::fs::create_dir_all(dir)?;
        let path = dir.join(SETTINGS_FILE);
        let tmp = dir.join(format!("{SETTINGS_FILE}.tmp"));
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &path).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
    }

    /// [`Settings::excluded_folders`] as paths, without blank entries.
    pub fn excluded_folder_paths(&self) -> Vec<PathBuf> {
        self.excluded_folders
            .iter()
            .map(|f| f.trim())
            .filter(|f| !f.is_empty())
            .map(PathBuf::from)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);

    impl Temp {
        fn new(tag: &str) -> Temp {
            let p =
                std::env::temp_dir().join(format!("cari-settings-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Temp(p)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn settings_roundtrip() {
        let dir = Temp::new("roundtrip");
        let s = Settings {
            lang: Some("ms".into()),
            hotkey: "Ctrl+Shift+F".into(),
            start_with_windows: true,
            auto_update: false,
            excluded_volumes: vec![r"E:\".into()],
            excluded_folders: vec![r"C:\Users\Siti\ラポール 🙂".into(), r#"D:\a "b""#.into()],
            show_hidden_system: true,
            show_all_files: true,
        };
        s.save(&dir.0).unwrap();
        assert_eq!(Settings::load(&dir.0), (s.clone(), None));
        assert!(!dir.0.join("settings.toml.tmp").exists());
        // Saving again replaces the file.
        let d = Settings::default();
        d.save(&dir.0).unwrap();
        assert_eq!(Settings::load(&dir.0), (d, None));
    }

    #[test]
    fn missing_file_is_defaults_without_warning() {
        let dir = Temp::new("missing");
        let (s, warning) = Settings::load(&dir.0);
        assert_eq!(s, Settings::default());
        assert_eq!(s.hotkey, "Ctrl+Alt+Space");
        assert!(s.auto_update);
        assert!(warning.is_none());
    }

    #[test]
    fn invalid_file_is_defaults_with_warning() {
        let dir = Temp::new("invalid");
        for text in [
            "this is = = not toml",
            "hotkey = 5",
            "excluded_volumes = \"C:\"",
        ] {
            std::fs::write(dir.0.join(SETTINGS_FILE), text).unwrap();
            let (s, warning) = Settings::load(&dir.0);
            assert_eq!(s, Settings::default(), "{text}");
            let warning = warning.expect("a warning");
            assert!(warning.contains("settings.toml"), "{warning}");
        }
    }

    #[test]
    fn missing_and_unknown_keys() {
        let dir = Temp::new("partial");
        std::fs::write(
            dir.0.join(SETTINGS_FILE),
            "show_all_files = true\nfuture_key = [1, 2]\n",
        )
        .unwrap();
        let (s, warning) = Settings::load(&dir.0);
        assert!(warning.is_none());
        assert_eq!(
            s,
            Settings {
                show_all_files: true,
                ..Settings::default()
            }
        );
    }

    #[test]
    fn excluded_folder_paths_skip_blanks() {
        let s = Settings {
            excluded_folders: vec!["  ".into(), r" C:\tmp ".into(), String::new()],
            ..Settings::default()
        };
        assert_eq!(s.excluded_folder_paths(), vec![PathBuf::from(r"C:\tmp")]);
    }
}
