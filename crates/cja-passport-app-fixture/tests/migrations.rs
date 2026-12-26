//! Boot and the test migrator must build the same database for a cja-passport
//! app, and an existing database must not notice the change of order. The CLI
//! half lives in `crates/cli/tests/migrate_tests.rs`.

use std::collections::BTreeSet;

use cja::testing::test_db::{TestDatabaseGuard, create_test_database};
use cja_passport_app_fixture::{MIGRATOR, connect, expected_versions, schema_snapshot};
use sqlx::migrate::{Migration, Migrator};
use sqlx::{ConnectOptions as _, PgPool, SqlSafeStr as _};

/// cja's migration that adds `sessions.user_id`, newer than Passport's files.
const ADD_SESSION_USER: i64 = 20_261_219_120_000;

async fn scratch() -> (PgPool, TestDatabaseGuard, String) {
    let (pool, guard) = create_test_database("cja_passport_fx_").await.unwrap();
    let url = pool.connect_options().to_url_lossy().to_string();
    (pool, guard, url)
}

fn passport_set() -> Migrator {
    sqlx::migrate!("../cja-passport/migrations")
}

fn no_migrations() -> Migrator {
    Migrator::with_migrations(Vec::new())
}

/// Run one set on its own, the way each step of the old order did.
async fn run_separately(pool: &PgPool, mut set: Migrator) {
    set.set_ignore_missing(true);
    set.run(pool).await.unwrap();
}

/// A database last migrated in the old order, before cja shipped
/// `ADD_SESSION_USER`.
async fn build_old_database(pool: &PgPool) {
    let old_cja = sqlx::migrate!("../cja/migrations")
        .iter()
        .filter(|m| m.version < ADD_SESSION_USER)
        .cloned()
        .collect();
    run_separately(pool, Migrator::with_migrations(old_cja)).await;
    run_separately(pool, passport_set()).await;
    run_separately(pool, sqlx::migrate!()).await;
}

async fn ledger(pool: &PgPool) -> Vec<(i64, String, Vec<u8>)> {
    sqlx::query_as("SELECT version, description, checksum FROM _sqlx_migrations ORDER BY version")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// Whole ledger rows, including `installed_on` and `execution_time`.
async fn full_ledger(pool: &PgPool) -> Vec<(i64, String)> {
    sqlx::query_as("SELECT version, to_jsonb(m)::text FROM _sqlx_migrations m ORDER BY version")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// A dropped and recreated table keeps its definition but not its OID.
async fn relation_oids(pool: &PgPool) -> BTreeSet<(String, i64)> {
    sqlx::query_as::<_, (String, i64)>(
        "SELECT relname::text, oid::bigint FROM pg_class \
         WHERE relnamespace = 'public'::regnamespace",
    )
    .fetch_all(pool)
    .await
    .unwrap()
    .into_iter()
    .collect()
}

async fn boot(url: &str) {
    connect(url).await.unwrap().close().await;
}

/// The app set is empty on purpose: the fixture's `DropLegacySessionUser` runs
/// after `ADD_SESSION_USER` in the old order and drops cja's own column, so
/// including it would make the two orders differ by design.
#[tokio::test]
async fn merged_order_builds_the_same_schema_as_the_old_order() {
    let (old, _old_guard, _) = scratch().await;
    cja::db::run_migrations(&old).await.unwrap();
    run_separately(&old, passport_set()).await;

    let (merged, _merged_guard, _) = scratch().await;
    cja_passport::migrate_all(&merged, &no_migrations())
        .await
        .unwrap();

    let schema = schema_snapshot(&merged).await.unwrap();
    assert!(
        schema
            .iter()
            .any(|row| row.starts_with("column passport_users.user_id ")),
        "{schema:#?}"
    );
    assert_eq!(schema, schema_snapshot(&old).await.unwrap());
    assert_eq!(ledger(&merged).await, ledger(&old).await);
}

#[tokio::test]
async fn boot_and_test_migrator_agree() {
    let (via_boot, _boot_guard, url) = scratch().await;
    boot(&url).await;
    let (via_tests, _tests_guard, _) = scratch().await;
    MIGRATOR.run(&via_tests).await.unwrap();

    let schema = schema_snapshot(&via_boot).await.unwrap();
    assert_eq!(schema, schema_snapshot(&via_tests).await.unwrap());
    let rows = ledger(&via_boot).await;
    assert_eq!(rows, ledger(&via_tests).await);
    let versions: BTreeSet<i64> = rows.iter().map(|row| row.0).collect();
    assert_eq!(versions, expected_versions());

    // The app's cleanup ran before cja added the column, not after.
    assert!(
        schema
            .iter()
            .any(|row| row.starts_with("column sessions.user_id ")),
        "{schema:#?}"
    );
    cja::db::check_schema(&via_boot).await.unwrap();
}

#[tokio::test]
async fn existing_passport_database_is_unchanged() {
    let (pool, _guard, url) = scratch().await;
    build_old_database(&pool).await;
    cja::db::run_migrations(&pool).await.unwrap();

    let schema = schema_snapshot(&pool).await.unwrap();
    let oids = relation_oids(&pool).await;
    let rows = full_ledger(&pool).await;
    let versions: BTreeSet<i64> = rows.iter().map(|row| row.0).collect();
    assert_eq!(versions, expected_versions());

    for attempt in 1..=2 {
        boot(&url).await;
        assert_eq!(
            schema_snapshot(&pool).await.unwrap(),
            schema,
            "boot {attempt}"
        );
        assert_eq!(relation_oids(&pool).await, oids, "boot {attempt}");
        assert_eq!(full_ledger(&pool).await, rows, "boot {attempt}");
    }
}

#[tokio::test]
async fn upgrade_adds_only_the_missing_cja_migration() {
    let (pool, _guard, url) = scratch().await;
    build_old_database(&pool).await;
    let before = full_ledger(&pool).await;
    assert!(before.iter().all(|row| row.0 != ADD_SESSION_USER));

    boot(&url).await;
    let after = full_ledger(&pool).await;
    let (added, kept): (Vec<_>, Vec<_>) = after
        .iter()
        .cloned()
        .partition(|row| row.0 == ADD_SESSION_USER);
    assert_eq!(added.len(), 1);
    assert_eq!(kept, before);
    cja::db::check_schema(&pool).await.unwrap();

    let schema = schema_snapshot(&pool).await.unwrap();
    let oids = relation_oids(&pool).await;
    boot(&url).await;
    assert_eq!(full_ledger(&pool).await, after);
    assert_eq!(schema_snapshot(&pool).await.unwrap(), schema);
    assert_eq!(relation_oids(&pool).await, oids);
}

/// Passport's own files with one forward migration edited, and its version.
fn drifted_copies() -> (Migrator, i64) {
    let mut copies: Vec<Migration> = passport_set().iter().cloned().collect();
    let edited = copies
        .iter_mut()
        .find(|m| !m.migration_type.is_down_migration())
        .unwrap();
    let version = edited.version;
    *edited = Migration::new(
        version,
        edited.description.clone(),
        edited.migration_type,
        "CREATE TABLE edited (id INT);".into_sql_str(),
        false,
    );
    (Migrator::with_migrations(copies), version)
}

#[track_caller]
fn assert_drift_error(error: &str, version: i64) {
    assert!(
        error.contains(&format!("version {version} conflicts: cja-passport has")),
        "{error}"
    );
    assert!(error.contains("but app has"), "{error}");
}

#[test]
fn vendored_passport_copies_dedupe_and_drifted_copies_are_refused() {
    let without_copies = cja_passport::combined_migrator(&no_migrations()).unwrap();
    let with_copies = cja_passport::combined_migrator(&passport_set()).unwrap();
    assert_eq!(with_copies.iter().count(), without_copies.iter().count());

    let (drifted, version) = drifted_copies();
    let error = cja_passport::combined_migrator(&drifted).unwrap_err();
    assert_drift_error(&error.to_string(), version);
}

/// The URL can't be parsed, so reporting the conflict instead of a connection
/// error proves boot merges before it connects.
#[tokio::test]
async fn boot_refuses_a_drifted_copy_before_connecting() {
    let (drifted, version) = drifted_copies();
    let error = cja_passport::connect_and_migrate("not a database url", &drifted)
        .await
        .unwrap_err();
    assert_drift_error(&error.to_string(), version);
}

#[sqlx::test(migrator = "cja_passport_app_fixture::MIGRATOR")]
async fn sqlx_test_harness_accepts_the_merged_migrator(pool: PgPool) {
    let inserted = sqlx::query(
        "WITH u AS (INSERT INTO passport_users (issuer, subject) \
                    VALUES ('https://idp.test', 'userid:1') RETURNING user_id) \
         INSERT INTO fixture_notes (user_id, body) SELECT user_id, 'hello' FROM u",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(inserted.rows_affected(), 1);
}
