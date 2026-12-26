use sqlx::PgPool;
#[cfg(feature = "migrations")]
use sqlx::migrate::Migrator;

/// Merge cja's, cja-passport's and `app`'s migrations into one migrator, in
/// version order.
///
/// Pure and synchronous: conflicts are rejected before any database contact.
/// Same merge contract as [`cja::db::merge_migrators`].
#[cfg(feature = "migrations")]
pub fn combined_migrator(app: &Migrator) -> cja::Result<Migrator> {
    let passport = sqlx::migrate!("./migrations");
    cja::db::combined_migrator_with(
        &[cja::db::MigrationSet {
            name: "cja-passport",
            migrator: &passport,
        }],
        app,
    )
}

/// Apply cja's, cja-passport's and `app`'s migrations as one merged set, under
/// cja's boot advisory lock. Pass the RAW app migrator (`&sqlx::migrate!()`).
#[cfg(feature = "migrations")]
pub async fn migrate_all(pool: &PgPool, app: &Migrator) -> cja::Result<()> {
    let merged = combined_migrator(app)?;
    cja::db::migrate_all_with(pool, &merged).await
}

/// Connect a pool and apply cja's, cja-passport's and `app`'s migrations as
/// one merged set. Point it at a direct Postgres endpoint, like
/// [`cja::db::connect_and_migrate`].
#[cfg(feature = "migrations")]
pub async fn connect_and_migrate(database_url: &str, app: &Migrator) -> cja::Result<PgPool> {
    let merged = combined_migrator(app)?;
    // This merges cja's set a second time, which is a no-op: identical entries
    // deduplicate. Going through cja keeps its pool setup and endpoint rules.
    cja::db::connect_and_migrate(database_url, &merged).await
}

/// Declare a `pub static MIGRATOR` merging the invoking crate's
/// `sqlx::migrate!()` with cja's and cja-passport's, for
/// `#[sqlx::test(migrator = "crate::MIGRATOR")]`.
///
/// `combined_migrator!(NAME)` picks another static name. The macro must live in
/// a lib target. Reserved for tests, like `cja::combined_migrator!`: boot paths
/// pass the raw `sqlx::migrate!()` to [`connect_and_migrate`] / [`migrate_all`].
#[cfg(feature = "migrations")]
#[macro_export]
macro_rules! combined_migrator {
    ($name:ident) => {
        /// Combined cja + cja-passport + app migrations for `#[sqlx::test(migrator = …)]`.
        pub static $name: ::std::sync::LazyLock<::sqlx::migrate::Migrator> =
            ::std::sync::LazyLock::new(|| {
                $crate::db::combined_migrator(&::sqlx::migrate!()).expect(
                    "cja_passport::combined_migrator!: app migrations conflict with cja's or \
                     cja-passport's",
                )
            });
    };
    () => {
        $crate::combined_migrator!(MIGRATOR);
    };
}

pub async fn prune_auth_artifacts(pool: &PgPool) -> cja::Result<u64> {
    let mut count = 0;
    for query in [
        "DELETE FROM passport_oauth_login_transactions WHERE expires_at <= now()",
        "DELETE FROM passport_oauth_pending_consents WHERE expires_at <= now()",
        "DELETE FROM passport_oauth_authorization_codes WHERE expires_at <= now()",
        "DELETE FROM passport_oauth_access_tokens WHERE expires_at <= now()",
    ] {
        count += sqlx::query(query).execute(pool).await?.rows_affected();
    }
    count += sqlx::query("DELETE FROM passport_oauth_refresh_tokens WHERE expires_at <= now() AND consumed_at IS NULL")
        .execute(pool).await?.rows_affected();
    count += sqlx::query("DELETE FROM passport_oauth_grants WHERE expires_at <= now()")
        .execute(pool)
        .await?
        .rows_affected();
    count += sqlx::query("DELETE FROM passport_oauth_grants g WHERE NOT EXISTS (SELECT 1 FROM passport_oauth_refresh_tokens r WHERE r.grant_id=g.id) AND NOT EXISTS (SELECT 1 FROM passport_oauth_authorization_codes c WHERE c.grant_id=g.id AND c.expires_at>now())")
        .execute(pool)
        .await?
        .rows_affected();
    count += sqlx::query("DELETE FROM passport_oauth_clients c WHERE GREATEST(c.created_at,COALESCE(c.last_used_at,c.created_at)) < now()-interval '6 hours' AND NOT EXISTS (SELECT 1 FROM passport_oauth_grants g WHERE g.oauth_client_id=c.id) AND NOT EXISTS (SELECT 1 FROM passport_oauth_login_transactions t WHERE t.oauth_client_id=c.id) AND NOT EXISTS (SELECT 1 FROM passport_oauth_consents s WHERE s.oauth_client_id=c.id) AND NOT EXISTS (SELECT 1 FROM passport_oauth_pending_consents p WHERE p.oauth_client_id=c.id)")
        .execute(pool).await?.rows_affected();
    let attempts = sqlx::query("DELETE FROM passport_login_attempts WHERE expires_at <= now()")
        .execute(pool)
        .await?
        .rows_affected();
    let handoffs = sqlx::query("DELETE FROM passport_handoffs WHERE expires_at <= now()")
        .execute(pool)
        .await?
        .rows_affected();
    Ok(count + attempts + handoffs)
}
