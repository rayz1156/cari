//! Platform-free index, query language, search and persistence for Cari.

pub mod index;
pub mod model;

pub use index::VolumeIndex;
pub use model::*;
