//! The engine behind the indexer, the UI's slow mode and the command line:
//! where the index files live, how each volume is loaded, caught up or
//! rescanned, and the search service that answers clients with per-user
//! privacy masks.

#[cfg(windows)]
pub mod live;
#[cfg(windows)]
pub mod load;
pub mod paths;
#[cfg(windows)]
pub mod privacy;
#[cfg(windows)]
pub mod refresh;
#[cfg(windows)]
pub mod service;
