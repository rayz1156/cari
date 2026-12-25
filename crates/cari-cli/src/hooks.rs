//! The test hooks (`CARI_PIPE`, `CARI_DATA_DIR`, `CARI_ROOTS`,
//! `CARI_RUN_VALUE`, `CARI_TASK_FOLDER`) and the
//! elevated process's own folder, shared by the indexer and the command
//! line.
//!
//! An elevated release build ignores the hooks, so nobody can point a
//! privileged process at other files or a pipe of their choosing. An
//! elevated process keeps its index files in the protected
//! `<data>\indexer` folder ([`cari_win::secure_dir`]), so the elevated
//! command line and the elevated indexer share them.

use std::io;
use std::path::{Path, PathBuf};

use cari_engine::load::ROOTS_ENV;
use cari_engine::paths::{DATA_DIR_ENV, indexer_dir};
use cari_ipc::pipe::PIPE_ENV;
use cari_shell::autostart::{RUN_VALUE_ENV, TASK_FOLDER_ENV};
use cari_win::secure_dir::{ProtectedDir, open_protected_dir};

/// Whether the test hooks may be used: not by an elevated release build.
pub fn test_hooks_allowed(elevated: bool, debug_build: bool) -> bool {
    !elevated || debug_build
}

/// Removes the test hooks from the environment when they may not be used,
/// and returns the names of those that were set.
///
/// # Safety
/// No other thread may be running: the environment is changed.
pub unsafe fn drop_test_hooks(elevated: bool) -> Vec<&'static str> {
    let mut ignored = Vec::new();
    if test_hooks_allowed(elevated, cfg!(debug_assertions)) {
        return ignored;
    }
    for name in [
        PIPE_ENV,
        DATA_DIR_ENV,
        ROOTS_ENV,
        RUN_VALUE_ENV,
        TASK_FOLDER_ENV,
    ] {
        if std::env::var_os(name).is_some() {
            // SAFETY: the caller guarantees no other thread runs.
            unsafe { std::env::remove_var(name) };
            ignored.push(name);
        }
    }
    ignored
}

/// The protected folder of an elevated process for `data_dir`
/// ([`indexer_dir`]: inside it, or under `%LOCALAPPDATA%` when its volume
/// keeps no access control lists).
pub fn protected_dir(data_dir: &Path, sid: &str) -> io::Result<ProtectedDir> {
    open_protected_dir(&indexer_dir(data_dir), sid)
}

/// What to tell the user when [`protected_dir`] fails.
pub fn protected_dir_problem(data_dir: &Path, e: &io::Error) -> String {
    let own: PathBuf = indexer_dir(data_dir);
    format!(
        "{e}. Delete the folder {0} (as administrator) and start Cari again. / \
         Padam folder {0} (sebagai pentadbir) dan mulakan semula Cari.",
        own.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hooks_are_off_only_in_an_elevated_release_build() {
        assert!(test_hooks_allowed(false, false));
        assert!(test_hooks_allowed(false, true));
        assert!(test_hooks_allowed(true, true));
        assert!(!test_hooks_allowed(true, false));
    }

    #[test]
    fn problem_names_the_folder_to_delete() {
        let text = protected_dir_problem(
            Path::new(r"C:\Users\A\AppData\Local\Cari"),
            &io::Error::other("is a reparse point"),
        );
        assert!(text.contains(r"Delete the folder C:\Users\A\AppData\Local\Cari\indexer"));
        assert!(text.contains("Padam folder"));
    }
}
