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

/// Largest settings file read; a larger one is ignored (defaults used).
pub const MAX_FILE_BYTES: u64 = 1 << 20;
/// Most entries kept in each list; the rest are ignored.
pub const MAX_LIST: usize = 256;

/// The text of `path`, refusing a file over [`MAX_FILE_BYTES`].
fn read_capped(path: &Path) -> io::Result<String> {
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open(path)?
        .take(MAX_FILE_BYTES + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > MAX_FILE_BYTES {
        return Err(io::Error::other(format!(
            "too large (over {MAX_FILE_BYTES} bytes)"
        )));
    }
    Ok(text)
}

/// [`read_capped`] for an elevated process (see [`Settings::load_for`]).
#[cfg(windows)]
fn read_safely(path: &Path) -> io::Result<String> {
    let bytes = cari_win::userfile::read_user_file_safely(path, MAX_FILE_BYTES)?;
    String::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

impl Settings {
    /// Cuts each list to [`MAX_LIST`] entries; returns the names of the
    /// lists that were cut.
    fn cap_lists(&mut self) -> Vec<&'static str> {
        let mut cut = Vec::new();
        for (name, list) in [
            ("excluded_volumes", &mut self.excluded_volumes),
            ("excluded_folders", &mut self.excluded_folders),
        ] {
            if list.len() > MAX_LIST {
                list.truncate(MAX_LIST);
                cut.push(name);
            }
        }
        cut
    }

    /// The settings in `dir`, and a warning when the file was there but
    /// could not be used (the defaults are returned then).
    pub fn load(dir: &Path) -> (Settings, Option<String>) {
        Settings::load_with(dir, &read_capped)
    }

    /// [`Settings::load`], read safely when `elevated`: the data folder is
    /// the user's, so an elevated process opens the file with
    /// [`cari_win::userfile::read_user_file_safely`] (no final link
    /// followed, identification-only impersonation, an ordinary disk file
    /// only). A file refused that way means the defaults, with a warning.
    pub fn load_for(dir: &Path, elevated: bool) -> (Settings, Option<String>) {
        #[cfg(windows)]
        if elevated {
            return Settings::load_with(dir, &read_safely);
        }
        let _ = elevated;
        Settings::load(dir)
    }

    fn load_with(
        dir: &Path,
        read: &dyn Fn(&Path) -> io::Result<String>,
    ) -> (Settings, Option<String>) {
        let path = dir.join(SETTINGS_FILE);
        let text = match read(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return (Settings::default(), None),
            Err(e) => {
                let warning = format!("{}: cannot be read ({e}); defaults used", path.display());
                return (Settings::default(), Some(warning));
            }
        };
        match toml::from_str::<Settings>(&text) {
            Ok(mut s) => {
                let cut = s.cap_lists();
                let warning = (!cut.is_empty()).then(|| {
                    format!(
                        "{}: {} longer than {MAX_LIST} entries; the rest ignored",
                        path.display(),
                        cut.join(", ")
                    )
                });
                (s, warning)
            }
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

    /// Copies the settings file of the data folder `from` to the data folder
    /// `to` when `to` has none, so a copy of Cari with another data folder
    /// (the installed one, after start with Windows is turned on from a
    /// portable copy) keeps the user's choices, `auto_update = false`
    /// included. `Ok(true)` when it copied; a file at `to` is never
    /// replaced.
    pub fn copy_if_absent(from: &Path, to: &Path) -> io::Result<bool> {
        use std::io::{Read, Write};
        let src = from.join(SETTINGS_FILE);
        if !src.is_file() || std::path::absolute(from)? == std::path::absolute(to)? {
            return Ok(false);
        }
        let mut text = Vec::new();
        std::fs::File::open(&src)?
            .take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut text)?;
        if text.len() as u64 > MAX_FILE_BYTES {
            return Ok(false);
        }
        std::fs::create_dir_all(to)?;
        let dst = to.join(SETTINGS_FILE);
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dst)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
            Err(e) => return Err(e),
        };
        file.write_all(&text).inspect_err(|_| {
            let _ = std::fs::remove_file(&dst);
        })?;
        Ok(true)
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
    fn settings_are_copied_only_where_there_are_none() {
        let from = Temp::new("copy-from");
        let to = Temp::new("copy-to");
        let target = to.0.join("Cari");
        // Nothing to copy.
        assert!(!Settings::copy_if_absent(&from.0, &target).unwrap());
        let mine = Settings {
            auto_update: false,
            ..Settings::default()
        };
        mine.save(&from.0).unwrap();
        assert!(Settings::copy_if_absent(&from.0, &target).unwrap());
        assert_eq!(Settings::load(&target).0, mine);
        // Never over a file that is there.
        Settings::default().save(&target).unwrap();
        assert!(!Settings::copy_if_absent(&from.0, &target).unwrap());
        assert_eq!(Settings::load(&target).0, Settings::default());
        // Nor onto itself.
        assert!(!Settings::copy_if_absent(&from.0, &from.0).unwrap());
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
    fn oversized_file_is_defaults_with_warning() {
        let dir = Temp::new("big");
        let mut text = String::from("hotkey = \"Ctrl+Q\"\n");
        text.push_str(&"#".repeat(MAX_FILE_BYTES as usize));
        std::fs::write(dir.0.join(SETTINGS_FILE), text).unwrap();
        let (s, warning) = Settings::load(&dir.0);
        assert_eq!(s, Settings::default());
        assert!(warning.expect("a warning").contains("too large"));
    }

    #[test]
    fn long_lists_are_cut_with_warning() {
        let dir = Temp::new("long");
        let folders: Vec<String> = (0..300).map(|i| format!("\"C:\\\\d{i}\"")).collect();
        let text = format!(
            "excluded_folders = [{}]\nexcluded_volumes = [\"E:\\\\\"]",
            folders.join(",")
        );
        std::fs::write(dir.0.join(SETTINGS_FILE), text).unwrap();
        let (s, warning) = Settings::load(&dir.0);
        assert_eq!(s.excluded_folders.len(), MAX_LIST);
        assert_eq!(s.excluded_folders[0], r"C:\d0");
        assert_eq!(s.excluded_volumes, vec![r"E:\".to_string()]);
        assert!(warning.expect("a warning").contains("excluded_folders"));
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

    /// The elevated read: a plain file is read, a folder at the name means
    /// the defaults with a warning (and no hang).
    #[cfg(windows)]
    #[test]
    fn elevated_load_reads_files_and_refuses_other_objects() {
        let dir = Temp::new("elevated");
        std::fs::write(dir.0.join(SETTINGS_FILE), "auto_update = false\n").unwrap();
        let (s, warning) = Settings::load_for(&dir.0, true);
        assert!(!s.auto_update && warning.is_none(), "{warning:?}");
        assert_eq!(Settings::load_for(&dir.0, false).0, s);

        std::fs::remove_file(dir.0.join(SETTINGS_FILE)).unwrap();
        assert_eq!(
            Settings::load_for(&dir.0, true),
            (Settings::default(), None)
        );

        std::fs::create_dir(dir.0.join(SETTINGS_FILE)).unwrap();
        let (s, warning) = Settings::load_for(&dir.0, true);
        assert_eq!(s, Settings::default());
        assert!(warning.is_some_and(|w| w.contains("cannot be read")));
    }
}
