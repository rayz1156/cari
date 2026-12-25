//! The `cari` command line: what the commands print, and the indexer role.
//! Volumes are loaded by [`cari_engine`]; `main.rs` holds the commands.

#[cfg(windows)]
pub mod hooks;
#[cfg(windows)]
pub mod indexer;
#[cfg(windows)]
pub mod output;
