//! `update-state.toml`: when the last check was, and what an update already
//! put on disk.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use crate::Version;

/// The state file's name, in the folder of the indexer or window that
/// updates.
pub const STATE_FILE: &str = "update-state.toml";
/// The wait after a check that worked.
pub const CHECK_EVERY_S: i64 = 86_400;
/// The wait after a check that failed.
pub const RETRY_AFTER_FAIL_S: i64 = 21_600;

/// A last check this far ahead of the clock means the clock was moved back.
const CLOCK_SLACK_S: i64 = 300;
/// A larger state file is not one Cari wrote.
const MAX_STATE: u64 = 64 << 10;

/// Times are Unix seconds.
#[derive(Serialize, Deserialize, Default, Debug, Clone, PartialEq)]
#[serde(default)]
pub struct UpdateState {
    pub last_check: Option<i64>,
    pub last_ok: bool,
    /// The version an update put on disk. Read it through
    /// [`pending_version`](UpdateState::pending_version): it says nothing
    /// about another exe, or one that was replaced since.
    pub pending: Option<String>,
    pending_exe: Option<String>,
    /// Size and write time of the installed exe, to see it being replaced.
    pending_len: Option<u64>,
    pending_modified: Option<u64>,
}

impl UpdateState {
    /// The defaults when the file is missing, unreadable or too large.
    pub fn load(path: &Path) -> UpdateState {
        let read = || -> Option<UpdateState> {
            let mut text = String::new();
            File::open(path)
                .ok()?
                .take(MAX_STATE + 1)
                .read_to_string(&mut text)
                .ok()?;
            if text.len() as u64 > MAX_STATE {
                return None;
            }
            toml::from_str(&text).ok()
        };
        read().unwrap_or_default()
    }

    /// Replaces the file through a temporary one beside it.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let text = toml::to_string(self).map_err(io::Error::other)?;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        let written = File::create(&tmp)
            .and_then(|mut file| {
                file.write_all(text.as_bytes())?;
                file.sync_all()
            })
            .and_then(|()| fs::rename(&tmp, path));
        if written.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        written
    }

    pub fn is_due(&self, now: i64) -> bool {
        let Some(last) = self.last_check else {
            return true;
        };
        let wait = if self.last_ok {
            CHECK_EVERY_S
        } else {
            RETRY_AFTER_FAIL_S
        };
        last > now.saturating_add(CLOCK_SLACK_S) || now.saturating_sub(last) >= wait
    }

    /// The version already installed at `target_exe`, if the exe there is
    /// still the one that was installed.
    pub fn pending_version(&self, target_exe: &Path) -> Option<Version> {
        let exe = self.pending_exe.as_ref()?;
        if exe.to_lowercase() != target_exe.to_string_lossy().to_lowercase() {
            return None;
        }
        let (len, modified) = stamp(target_exe)?;
        if (self.pending_len, self.pending_modified) != (Some(len), Some(modified)) {
            return None;
        }
        Version::parse(self.pending.as_deref()?)
    }

    /// Records that `version` was just installed at `target_exe`.
    pub(crate) fn set_pending(&mut self, version: Version, target_exe: &Path) {
        let stamp = stamp(target_exe);
        self.pending = Some(version.to_string());
        self.pending_exe = Some(target_exe.to_string_lossy().into_owned());
        self.pending_len = stamp.map(|(len, _)| len);
        self.pending_modified = stamp.map(|(_, modified)| modified);
    }
}

/// Size, and write time in nanoseconds since 1970.
fn stamp(exe: &Path) -> Option<(u64, u64)> {
    let meta = fs::metadata(exe).ok()?;
    let modified = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some((meta.len(), u64::try_from(modified.as_nanos()).ok()?))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn checked(last: i64, ok: bool) -> UpdateState {
        UpdateState {
            last_check: Some(last),
            last_ok: ok,
            ..UpdateState::default()
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir =
                std::env::temp_dir().join(format!("cari-state-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn failure_retries_after_six_hours() {
        assert!(UpdateState::default().is_due(NOW));
        let failed = checked(NOW, false);
        assert!(!failed.is_due(NOW));
        assert!(!failed.is_due(NOW + 6 * 3600 - 1));
        assert!(failed.is_due(NOW + 6 * 3600));
        let worked = checked(NOW, true);
        assert!(!worked.is_due(NOW + 6 * 3600));
        assert!(!worked.is_due(NOW + 24 * 3600 - 1));
        assert!(worked.is_due(NOW + 24 * 3600));
    }

    #[test]
    fn clock_moved_back_is_due() {
        assert!(!checked(NOW + 300, true).is_due(NOW));
        assert!(checked(NOW + 301, true).is_due(NOW));
        // A hand-edited file must not overflow.
        assert!(checked(i64::MIN, true).is_due(NOW));
        assert!(checked(i64::MAX, true).is_due(NOW));
    }

    #[test]
    fn garbage_state_file_means_due() {
        let dir = TempDir::new("garbage");
        let path = dir.0.join("update-state.toml");
        assert_eq!(UpdateState::load(&path), UpdateState::default());
        let huge = format!("last_check = {NOW}\nlast_ok = true\n#{}", "x".repeat(65536));
        for bad in [
            &b"not = = toml"[..],
            b"last_check = \"soon\"",
            b"\xff\xfe",
            huge.as_bytes(),
        ] {
            fs::write(&path, bad).unwrap();
            let state = UpdateState::load(&path);
            assert_eq!(state, UpdateState::default());
            assert!(state.is_due(NOW));
        }
    }

    #[test]
    fn save_and_load_roundtrip_without_leftovers() {
        let dir = TempDir::new("roundtrip");
        // The data folder may not exist yet.
        let path = dir.0.join("sub").join("update-state.toml");
        let exe = dir.0.join("cari.exe");
        fs::write(&exe, b"v2").unwrap();
        let mut state = checked(NOW, true);
        state.set_pending(Version::parse("1.2.0").unwrap(), &exe);
        state.save(&path).unwrap();
        state.save(&path).unwrap();
        assert_eq!(UpdateState::load(&path), state);
        assert_eq!(fs::read_dir(dir.0.join("sub")).unwrap().count(), 1);
    }

    #[test]
    fn pending_counts_only_for_the_exe_it_installed() {
        let dir = TempDir::new("pending");
        let exe = dir.0.join("cari.exe");
        let other = dir.0.join("copy.exe");
        fs::write(&exe, b"new exe").unwrap();
        fs::write(&other, b"new exe").unwrap();
        let v = Version::parse("1.2.0").unwrap();
        let mut state = UpdateState::default();
        assert_eq!(state.pending_version(&exe), None);
        state.set_pending(v, &exe);
        assert_eq!(state.pending.as_deref(), Some("1.2.0"));
        assert_eq!(state.pending_version(&exe), Some(v));
        let upper = PathBuf::from(exe.to_str().unwrap().to_uppercase());
        assert_eq!(state.pending_version(&upper), Some(v));
        assert_eq!(state.pending_version(&other), None);
        // Another file was copied over it, as turning on autostart does.
        fs::write(&exe, b"an older exe").unwrap();
        assert_eq!(state.pending_version(&exe), None);
        fs::remove_file(&exe).unwrap();
        assert_eq!(state.pending_version(&exe), None);
    }
}
