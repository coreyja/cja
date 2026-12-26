//! Test helpers.
//!
//! # `#[sqlx::test]` with cja's migrations
//!
//! `#[sqlx::test]` only sees `./migrations` by default, which is why apps used
//! to vendor copies of cja's migrations. In your lib crate declare the merged
//! cja + app migrator once:
//!
//! ```rust,ignore
//! // src/lib.rs
//! cja::combined_migrator!(); // emits `pub static MIGRATOR`
//!
//! #[sqlx::test(migrator = "crate::MIGRATOR")]
//! async fn my_test(pool: sqlx::PgPool) { /* cja + app schema applied */ }
//! ```
//!
//! The macro must live in a lib target (use `combined_migrator!(NAME)` if you
//! already have a `MIGRATOR`). A bin-only app uses
//! `#[sqlx::test(migrations = false)]` and calls `cja::db::migrate_all(&pool,
//! &sqlx::migrate!())` in a test helper. Boot paths should pass the raw
//! `sqlx::migrate!()` to `cja::db::connect_and_migrate` instead of the static.
//!
//! Apps that use cja-passport declare `cja_passport::combined_migrator!()`
//! instead, which adds its migrations.

#[cfg(feature = "testing")]
pub mod mock_oauth;
#[cfg(feature = "postgres")]
pub mod test_db;

/// Remove inherited telemetry credentials and TLS test settings from a child.
pub fn scrub_telemetry_env(cmd: &mut std::process::Command) -> &mut std::process::Command {
    for (key, _) in std::env::vars_os() {
        if ["POSTHOG_", "EYES_", "OTEL_", "SSL_CERT_"]
            .iter()
            .any(|prefix| key.to_string_lossy().starts_with(prefix))
        {
            cmd.env_remove(key);
        }
    }
    cmd
}
