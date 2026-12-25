//! Platform-free index, query language, search and persistence for Cari.

mod frn_table;
pub mod fuzzy;
pub mod i18n;
pub mod index;
pub mod model;
pub mod persist;
pub mod privacy;
pub mod query;
pub mod search;
#[cfg(any(test, feature = "testing"))]
#[doc(hidden)]
pub mod testing;

pub use index::VolumeIndex;
pub use model::*;
