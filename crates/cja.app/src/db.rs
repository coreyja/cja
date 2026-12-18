use cja::color_eyre::eyre::eyre;
use sqlx::{PgPool, postgres::PgPoolOptions};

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
    const MIGRATION_LOCK_ID: i64 = 0xDB_DB_DB_DB_DB_DB_DB;

    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(database_url)
        .await?;

    // Advisory locks belong to a session: take and release this one on the
    // same connection, while the migrators use other pool connections.
    let mut lock_conn = pool.acquire().await?;
    sqlx::query!("SELECT pg_advisory_lock($1)", MIGRATION_LOCK_ID)
        .execute(&mut *lock_conn)
        .await?;

    migrate_with(&pool, app_migrator).await?;

    let unlock_result = sqlx::query!("SELECT pg_advisory_unlock($1)", MIGRATION_LOCK_ID)
        .fetch_one(&mut *lock_conn)
        .await?
        .pg_advisory_unlock;
    drop(lock_conn);

    match unlock_result {
        Some(b) => {
            if b {
                tracing::info!("Migration lock unlocked");
            } else {
                tracing::info!("Failed to unlock migration lock");
            }
        }
        None => return Err(eyre!("Failed to unlock migration lock")),
    }

    Ok(pool)
}

/// Runs cja's framework migrations, then this app's own. Both migrators share
/// `_sqlx_migrations`, so each ignores versions it does not know.
pub async fn migrate(pool: &PgPool) -> cja::Result<()> {
    migrate_with(pool, sqlx::migrate!()).await
}

async fn migrate_with(pool: &PgPool, mut app_migrator: sqlx::migrate::Migrator) -> cja::Result<()> {
    cja::db::run_migrations(pool).await?;

    app_migrator.set_ignore_missing(true);
    app_migrator.run(pool).await?;

    Ok(())
}
