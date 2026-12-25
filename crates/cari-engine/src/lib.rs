//! The engine behind the indexer, the UI's slow mode and the command line:
//! where the index files live, and how each volume is loaded, caught up or
//! rescanned.

#[cfg(windows)]
pub mod load;
pub mod paths;
