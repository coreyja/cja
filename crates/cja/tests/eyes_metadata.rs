//! Exercise the public builder in isolation so workspace dependencies cannot enable cron.
#![cfg(feature = "jobs")]

use cja::{
    app_state::AppState, eyes_manifest::build_boot_manifest_from_state, server::cookies::CookieKey,
};

#[derive(Clone)]
struct State;

impl AppState for State {
    fn version(&self) -> &'static str {
        "test"
    }

    fn git_sha(&self) -> &'static str {
        "deadbeef"
    }

    fn db(&self) -> &sqlx::PgPool {
        unreachable!("building a manifest needs no database")
    }

    fn cookie_key(&self) -> &CookieKey {
        unreachable!("building a manifest needs no cookies")
    }
}

cja::impl_job_registry!(State,);

#[test]
fn state_build_metadata_defaults_and_overrides() {
    for (version, sha, expected_version, expected_sha) in [
        (None, None, "test", "deadbeef"),
        (Some("2.0.0"), None, "2.0.0", "deadbeef"),
        (None, Some("abc123"), "test", "abc123"),
        (Some("2.0.0"), Some("abc123"), "2.0.0", "abc123"),
    ] {
        let manifest = build_boot_manifest_from_state::<Jobs, State>(
            &State,
            version,
            sha,
            #[cfg(feature = "cron")]
            None,
        )
        .unwrap();
        assert_eq!(manifest.app_version.as_deref(), Some(expected_version));
        assert_eq!(manifest.git_sha.as_deref(), Some(expected_sha));
    }
}
