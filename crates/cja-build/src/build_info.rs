//! Bake the build's git SHA into the crate as `GIT_SHA`, for
//! `cja::build_info!()` to read.
//!
//! Precedence: the `GIT_SHA` env var (set from a Docker build arg in
//! production), then `git rev-parse HEAD` for local builds, then the literal
//! `"unknown"`. Never fails the build — an unidentifiable build is better
//! than an unbuildable one.
//!
//! Deliberately emits no `cargo:rerun-if-changed` for git metadata: `.git/HEAD`
//! and `.git/refs` are unreliable rerun keys (`git gc`/`actions/checkout` pack
//! refs away), and tracking them would rerun this script — and any frontend
//! asset compilation sharing the build script — on every `cargo check`. The
//! locally-detected SHA is best-effort; production correctness comes from the
//! build arg.

/// Emit `GIT_SHA` for the crate being built. Call from `build.rs`.
///
/// Emits `cargo:rerun-if-env-changed=GIT_SHA` (so Docker build-arg changes
/// rebuild) and `cargo:rustc-env=GIT_SHA=<sha>`.
pub fn emit_build_info() {
    println!("cargo:rerun-if-env-changed=GIT_SHA");
    let sha = resolve_sha(
        std::env::var("GIT_SHA").ok(),
        git_head_sha_in(std::path::Path::new(".")),
    );
    println!("cargo:rustc-env=GIT_SHA={sha}");
}

fn resolve_sha(env_sha: Option<String>, git_sha: Option<String>) -> String {
    env_sha
        .map(|sha| sha.trim().to_owned())
        .filter(|sha| !sha.is_empty())
        .or(git_sha)
        .unwrap_or_else(|| "unknown".to_owned())
}

fn git_head_sha_in(dir: &std::path::Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sha = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (!sha.is_empty()).then_some(sha)
}

#[cfg(test)]
mod tests {
    use super::resolve_sha;

    #[test]
    fn env_beats_git() {
        assert_eq!(
            resolve_sha(Some("envsha".to_owned()), Some("gitsha".to_owned())),
            "envsha"
        );
    }

    #[test]
    fn env_is_trimmed() {
        assert_eq!(
            resolve_sha(Some("  envsha\n".to_owned()), Some("gitsha".to_owned())),
            "envsha"
        );
    }

    #[test]
    fn blank_env_falls_through_to_git() {
        assert_eq!(
            resolve_sha(Some(String::new()), Some("gitsha".to_owned())),
            "gitsha"
        );
        assert_eq!(
            resolve_sha(Some("  \n".to_owned()), Some("gitsha".to_owned())),
            "gitsha"
        );
    }

    #[test]
    fn missing_env_uses_git() {
        assert_eq!(resolve_sha(None, Some("gitsha".to_owned())), "gitsha");
    }

    #[test]
    fn nothing_is_unknown() {
        assert_eq!(resolve_sha(None, None), "unknown");
        assert_eq!(resolve_sha(Some(" ".to_owned()), None), "unknown");
    }
}
