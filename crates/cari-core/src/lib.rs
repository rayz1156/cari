//! Platform-free index, query language, search and persistence for Cari.

pub mod i18n;
pub mod index;
pub mod model;
pub mod query;

pub use index::VolumeIndex;
pub use model::*;
