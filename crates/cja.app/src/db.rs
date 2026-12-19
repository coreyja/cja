use sqlx::PgPool;

/// Connects and migrates — cja's framework migrations plus this app's own —
/// under the boot advisory lock.
///
/// Lives in the lib (not the bin) so integration tests under `tests/` can
/// exercise the REAL boot path: an integration test links only the lib, and
/// items defined in the binary's `main.rs` are not importable from `tests/`.
#[tracing::instrument(err, skip(database_url))]
pub async fn setup_db_pool(database_url: &str) -> cja::Result<PgPool> {
    setup_db_pool_with_migrator(database_url, sqlx::migrate!()).await
}

/// Test seam: the same boot path with an explicit app migrator, so tests can
/// drive fixture migration sets (e.g. a `-- no-transaction` CIC set) through
/// the real code instead of a re-implementation. Takes the migrator by
/// value: sqlx 0.9's `Migrator` is not `Clone` and the boot body mutates it
/// (`set_ignore_missing`); every call site constructs a fresh one from the
/// compile-time `migrate!` embed, so this is free.
#[tracing::instrument(err, skip(database_url, app_migrator))]
pub async fn setup_db_pool_with_migrator(
    database_url: &str,
    app_migrator: sqlx::migrate::Migrator,
) -> cja::Result<PgPool> {
    // cja's framework tables plus the app's migrations, applied as ONE merged
    // migrator under cja's boot advisory lock (cja::db docs).
    cja::db::connect_and_migrate(database_url, &app_migrator).await
}
