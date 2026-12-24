//! The `cari` command line: where the index files live and how each volume
//! is loaded, caught up or rescanned. `main.rs` holds the commands.

#[cfg(windows)]
pub mod load;
pub mod paths;
