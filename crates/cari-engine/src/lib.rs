//! The engine behind the indexer, the UI's slow mode and the command line:
//! where the index files live, how each volume is loaded, caught up or
//! rescanned, the search service that answers clients with per-user
//! privacy masks, the user's settings and the local log.

#[cfg(windows)]
pub mod live;
#[cfg(windows)]
pub mod load;
pub mod log;
pub mod paths;
#[cfg(windows)]
pub mod privacy;
#[cfg(windows)]
pub mod refresh;
#[cfg(windows)]
pub mod service;
pub mod settings;
