//! Compile-time build metadata, read by the [`build_info!`](crate::build_info!) macro.
//!
//! Apps call `cja_build::emit_build_info()` from their `build.rs` (see
//! `cja-build`'s docs) and read the result here. Without a `build.rs`, the
//! macro still sees a `GIT_SHA` set in the ambient build environment (the
//! Docker build-arg path); with neither, `git_sha` is `"unknown"`.
//!
//! ```
//! let info = cja::build_info!();
//! assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
//! assert!(!info.git_sha.is_empty());
//! ```

/// The version and git SHA of the crate being compiled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildInfo {
    /// `CARGO_PKG_VERSION` of the crate the macro expands in.
    pub version: &'static str,
    /// `GIT_SHA` emitted by `cja_build::emit_build_info()` (or set in the
    /// ambient build environment); `"unknown"` when neither is present.
    pub git_sha: &'static str,
}

/// Build info for *this* crate. Expands `env!`/`option_env!` at the call
/// site, so it must be invoked in app code, never inside cja.
#[macro_export]
macro_rules! build_info {
    () => {
        $crate::build_info::BuildInfo {
            version: env!("CARGO_PKG_VERSION"),
            git_sha: match option_env!("GIT_SHA") {
                Some(sha) if !sha.trim().is_empty() => sha,
                _ => "unknown",
            },
        }
    };
}
