//! The `cari` command line: where the index files live, how each volume is
//! loaded, caught up or rescanned, and what the commands print. `main.rs`
//! holds the commands.

#[cfg(windows)]
pub mod load;
#[cfg(windows)]
pub mod output;
pub mod paths;
