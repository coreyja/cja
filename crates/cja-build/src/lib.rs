//! Compile-time build helpers for cja apps.
//!
//! `emit_build_info()` bakes the git SHA into the crate for
//! `cja::build_info!()`. With the default `assets` feature this crate also
//! builds and content-hashes frontend assets (`AssetsBuilder`).

#[cfg(feature = "assets")]
pub mod assets;
#[cfg(feature = "assets")]
pub use assets::{AssetsBuilder, BuildError, Entry, EntryFormat, Tailwind};

mod build_info;
pub use build_info::emit_build_info;
