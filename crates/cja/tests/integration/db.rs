//! Helper acceptance tests for `cja::db::{migrate_all, combined_migrator}` and
//! hazard-documentation tests for the lock shapes the helper replaces.
//!
//! Every test uses its own database. `pg_locks` / `pg_stat_activity` are
//! cluster-wide while advisory locks are database-scoped, so every assertion
//! scopes to `current_database()`.

use std::time::{Duration, Instant};

use cja::db::{MIGRATION_LOCK_ID, merge_migrators, migrate_all, migrate_all_with};
use sqlx::SqlSafeStr as _;
use sqlx::migrate::{Migration, MigrationType, Migrator};
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Row as _};

const CJA_VERSION_COUNT: i64 = 9;

fn app_fixture() -> Migrator {
    sqlx::migrate!("./tests/fixtures/app_migrations")
}

async fn test_db() -> (PgPool, cja::testing::test_db::TestDatabaseGuard) {
    cja::testing::test_db::create_test_database("cja_test_db_")
        .await
        .unwrap()
}

async fn second_pool(pool: &PgPool) -> PgPool {
    let db_name: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(pool)
        .await
        .unwrap();
    let opts = pool.connect_options().as_ref().clone().database(&db_name);
    PgPoolOptions::new()
        .max_connections(5)
        .connect_with(opts)
        .await
        .unwrap()
}

fn split_key(key: i64) -> (i64, i64) {
    let key = u64::try_from(key).unwrap();
    (
        i64::try_from(key >> 32).unwrap(),
        i64::try_from(key & 0xFFFF_FFFF).unwrap(),
    )
}

async fn boot_lock_rows(pool: &PgPool) -> i64 {
    let (high, low) = split_key(MIGRATION_LOCK_ID);
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
         WHERE l.locktype = 'advisory' AND l.classid::bigint = $1 AND l.objid::bigint = $2 \
           AND a.datname = current_database()",
    )
    .bind(high)
    .bind(low)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn any_advisory_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
         WHERE l.locktype = 'advisory' AND a.datname = current_database()",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn wait_until_no_advisory_locks(pool: &PgPool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while any_advisory_rows(pool).await != 0 {
        assert!(Instant::now() < deadline, "advisory locks never released");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn versions(pool: &PgPool) -> Vec<i64> {
    sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn table_exists(pool: &PgPool, name: &str) -> bool {
    let found: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
        .bind(format!("public.{name}"))
        .fetch_one(pool)
        .await
        .unwrap();
    found.is_some()
}

mod hazards {
    use super::*;

    #[tokio::test]
    async fn pool_level_unlock_leaks_the_lock() {
        let (pool, _guard) = test_db().await;
        let mut conn_a = pool.acquire().await.unwrap();
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(MIGRATION_LOCK_ID)
            .execute(&mut *conn_a)
            .await
            .unwrap();
        let backend: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *conn_a)
            .await
            .unwrap();

        let mut churn = Vec::new();
        for _ in 0..3 {
            churn.push(pool.acquire().await.unwrap());
        }
        drop(churn);

        let unlocked: Option<bool> = sqlx::query_scalar("SELECT pg_advisory_unlock($1)")
            .bind(MIGRATION_LOCK_ID)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(unlocked, Some(false));
        assert_eq!(boot_lock_rows(&pool).await, 1);
        let holder: i32 = sqlx::query_scalar(
            "SELECT l.pid FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
             WHERE l.locktype = 'advisory' AND l.granted AND l.objid::bigint = $1 \
               AND a.datname = current_database()",
        )
        .bind(split_key(MIGRATION_LOCK_ID).1)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(holder, backend);

        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(MIGRATION_LOCK_ID)
            .execute(&mut *conn_a)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn dropped_failure_path_leaks_lock_on_idle_connection() {
        let (pool, _guard) = test_db().await;
        let mut conn = pool.acquire().await.unwrap();
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(MIGRATION_LOCK_ID)
            .execute(&mut *conn)
            .await
            .unwrap();
        // What `?` does on the failure path: drop without close_on_drop.
        drop(conn);

        assert!(boot_lock_rows(&pool).await >= 1);
        let other = second_pool(&pool).await;
        let probe: Option<bool> = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(MIGRATION_LOCK_ID)
            .fetch_one(&other)
            .await
            .unwrap();
        assert_eq!(probe, Some(false));
        other.close().await;
        pool.close().await;
    }

    #[tokio::test]
    #[ignore = "diagnostic: reproduces the CIC deadlock a blocking pg_advisory_lock booter causes; run explicitly"]
    async fn blocking_boot_lock_deadlocks_concurrent_index_build() {
        let (pool, _guard) = test_db().await;
        let mut conn_a = pool.acquire().await.unwrap();
        let mut conn_b = pool.acquire().await.unwrap();
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(MIGRATION_LOCK_ID)
            .execute(&mut *conn_a)
            .await
            .unwrap();

        let waiter = tokio::spawn(async move {
            let r = tokio::time::timeout(
                Duration::from_secs(10),
                sqlx::query("SELECT pg_advisory_lock($1)")
                    .bind(MIGRATION_LOCK_ID)
                    .execute(&mut *conn_b),
            )
            .await;
            // Close so a still-parked backend is not left behind.
            let _ = conn_b.close().await;
            r.is_ok()
        });

        let mut parked = false;
        for _ in 0..100 {
            let n: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity WHERE pid <> pg_backend_pid() \
                 AND wait_event_type = 'Lock' AND wait_event = 'advisory' \
                 AND datname = current_database()",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            if n > 0 {
                parked = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(parked, "waiter never parked on the advisory lock");

        sqlx::query("CREATE TABLE deadlock_probe (id BIGINT)")
            .execute(&mut *conn_a)
            .await
            .unwrap();
        // Outcome depends on the server's snapshot/wait behavior; this is a
        // diagnostic, so record what happened and only insist that a failure
        // is the detected deadlock.
        let outcome =
            sqlx::query("CREATE INDEX CONCURRENTLY idx_deadlock_probe ON deadlock_probe (id)")
                .execute(&mut *conn_a)
                .await;
        match outcome {
            Err(err) => {
                let code = err
                    .as_database_error()
                    .and_then(|e| e.code().map(|c| c.to_string()));
                assert_eq!(code.as_deref(), Some("40P01"), "{err}");
                eprintln!("diagnostic: CIC deadlock reproduced (40P01)");
            }
            Ok(_) => eprintln!("diagnostic: CIC deadlock NOT reproduced (CIC completed)"),
        }

        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(MIGRATION_LOCK_ID)
            .execute(&mut *conn_a)
            .await
            .unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(15), waiter).await;
    }
}

#[tokio::test]
async fn migrate_all_applies_cja_and_app_migrations_in_one_ordering() {
    let (pool, _guard) = test_db().await;
    migrate_all(&pool, &app_fixture()).await.unwrap();

    let got = versions(&pool).await;
    assert_eq!(i64::try_from(got.len()).unwrap(), CJA_VERSION_COUNT + 1);
    assert!(got.windows(2).all(|w| w[0] < w[1]));
    assert_eq!(*got.last().unwrap(), 20_271_108_000_001);
    for table in [
        "jobs",
        "crons",
        "sessions",
        "dead_letter_jobs",
        "cron_pauses",
        "scaffold_things",
    ] {
        assert!(table_exists(&pool, table).await, "{table} missing");
    }
    wait_until_no_advisory_locks(&pool).await;
}

#[tokio::test]
async fn second_migrate_all_run_is_a_noop() {
    let (pool, _guard) = test_db().await;
    migrate_all(&pool, &app_fixture()).await.unwrap();
    let before = versions(&pool).await;
    migrate_all(&pool, &app_fixture()).await.unwrap();
    assert_eq!(versions(&pool).await, before);
}

#[tokio::test]
async fn migrate_all_upgrades_a_database_migrated_the_old_way() {
    let (pool, _guard) = test_db().await;
    sqlx::migrate!("./tests/fixtures/stale_copy_migrations")
        .run(&pool)
        .await
        .unwrap();
    assert_eq!(versions(&pool).await.len(), 2);

    let stale = sqlx::migrate!("./tests/fixtures/stale_copy_migrations");
    migrate_all(&pool, &stale).await.unwrap();
    assert_eq!(
        i64::try_from(versions(&pool).await.len()).unwrap(),
        CJA_VERSION_COUNT
    );
}

#[tokio::test]
async fn migrate_all_tolerates_sibling_rows_but_not_checksum_drift() {
    let (pool, _guard) = test_db().await;
    migrate_all(&pool, &app_fixture()).await.unwrap();

    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES (99990101000000, 'sibling', true, decode('00','hex'), -1)",
    )
    .execute(&pool)
    .await
    .unwrap();
    migrate_all(&pool, &app_fixture()).await.unwrap();

    let updated = sqlx::query(
        "UPDATE _sqlx_migrations SET checksum = checksum || checksum WHERE version = 20231210151519",
    )
    .execute(&pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(updated, 1);
    let before = versions(&pool).await;
    let err = migrate_all(&pool, &app_fixture()).await.unwrap_err();
    assert!(format!("{err:#}").contains("20231210151519"), "{err:#}");
    assert_eq!(versions(&pool).await, before);
    wait_until_no_advisory_locks(&pool).await;
}

#[tokio::test]
async fn migrate_all_rejects_applied_checksum_drift_before_applying_pending_migrations() {
    let (pool, _guard) = test_db().await;
    let app_sql = "CREATE TABLE app_between (id INT);";
    let app = || {
        Migrator::with_migrations(vec![Migration::new(
            20_260_801_000_000,
            "AppBetween".into(),
            MigrationType::Simple,
            app_sql.into_sql_str(),
            false,
        )])
    };
    sqlx::migrate!("./migrations")
        .run_to(20_251_109_000_000, &pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES (20260801000000, 'AppBetween', true, decode('00','hex'), -1)",
    )
    .execute(&pool)
    .await
    .unwrap();

    let err = migrate_all(&pool, &app()).await.unwrap_err();
    assert!(format!("{err:#}").contains("20260801000000"), "{err:#}");
    assert!(!table_exists(&pool, "dead_letter_jobs").await);
    assert!(!table_exists(&pool, "app_between").await);
    assert_eq!(versions(&pool).await.len(), 5);

    let checksum = app().iter().next().unwrap().checksum.to_vec();
    sqlx::query("UPDATE _sqlx_migrations SET checksum = $2 WHERE version = $1")
        .bind(20_260_801_000_000_i64)
        .bind(checksum)
        .execute(&pool)
        .await
        .unwrap();
    migrate_all(&pool, &app()).await.unwrap();
    assert_eq!(versions(&pool).await.len(), 10);
    assert!(table_exists(&pool, "dead_letter_jobs").await);
    // The hand-inserted ledger row marks the app migration as applied, so its
    // DDL is (correctly) never run.
    assert!(!table_exists(&pool, "app_between").await);
}

#[tokio::test]
async fn two_concurrent_boots_complete_without_deadlock_or_lock_leak() {
    let (pool, _guard) = test_db().await;
    let other = second_pool(&pool).await;

    let (app_a, app_b) = (app_fixture(), app_fixture());
    let (a, b) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(migrate_all(&pool, &app_a), migrate_all(&other, &app_b))
    })
    .await
    .expect("concurrent boots must not hang");
    a.unwrap();
    b.unwrap();
    assert_eq!(
        i64::try_from(versions(&pool).await.len()).unwrap(),
        CJA_VERSION_COUNT + 1
    );
    wait_until_no_advisory_locks(&pool).await;
    other.close().await;
}

#[tokio::test]
async fn migrate_all_failure_releases_the_lock() {
    let (pool, _guard) = test_db().await;
    let other = second_pool(&pool).await;
    let boom = Migrator::with_migrations(vec![Migration::new(
        20_990_101_000_000,
        "boom".into(),
        MigrationType::Simple,
        "CREATE TABLE definitely_missing_parent (id INT REFERENCES no_such_table(id));"
            .into_sql_str(),
        false,
    )]);

    let err = migrate_all(&pool, &boom).await.unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("no_such_table"), "unexpected error: {text}");
    assert!(!text.contains("release"), "unexpected error: {text}");

    // Both the boot lock and sqlx's internal lock must be gone, as seen from a
    // separate pool.
    let deadline = Instant::now() + Duration::from_secs(5);
    while any_advisory_rows(&other).await != 0 {
        assert!(Instant::now() < deadline, "locks leaked after failure");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    tokio::time::timeout(Duration::from_secs(30), migrate_all(&other, &app_fixture()))
        .await
        .expect("retry must not block")
        .unwrap();
    let row = sqlx::query("SELECT count(*) AS n FROM _sqlx_migrations")
        .fetch_one(&other)
        .await
        .unwrap();
    assert_eq!(row.get::<i64, _>("n"), CJA_VERSION_COUNT + 1);
    other.close().await;
}

#[tokio::test]
async fn migrate_all_rejects_a_conflicting_app_set_before_touching_the_database() {
    let (pool, _guard) = test_db().await;
    let app = Migrator::with_migrations(vec![Migration::new(
        20_231_210_151_519,
        "AddJobsTable".into(),
        MigrationType::Simple,
        "CREATE TABLE not_jobs (id INT);".into_sql_str(),
        false,
    )]);

    let err = migrate_all(&pool, &app).await.unwrap_err().to_string();
    assert!(err.contains("conflicts"), "{err}");
    assert!(err.contains("20231210151519"), "{err}");

    let ledger: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('public._sqlx_migrations')::text")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(ledger.is_none(), "ledger must not exist: {ledger:?}");
    assert_eq!(boot_lock_rows(&pool).await, 0);
    assert_eq!(any_advisory_rows(&pool).await, 0);
}

/// `merge_migrators` + `migrate_all_with` is what `migrate_all` is made of and
/// what `cja migrate run` calls: same end state.
#[tokio::test]
async fn migrate_all_with_a_merged_set_matches_migrate_all() {
    let (via_all, _guard_a) = test_db().await;
    migrate_all(&via_all, &app_fixture()).await.unwrap();

    let (via_with, _guard_b) = test_db().await;
    let merged = merge_migrators(&sqlx::migrate!("./migrations"), &app_fixture()).unwrap();
    migrate_all_with(&via_with, &merged).await.unwrap();

    let ledger = |pool: PgPool| async move {
        sqlx::query_as::<_, (i64, String, Vec<u8>)>(
            "SELECT version, description, checksum FROM _sqlx_migrations ORDER BY version",
        )
        .fetch_all(&pool)
        .await
        .unwrap()
    };
    let a = ledger(via_all.clone()).await;
    let b = ledger(via_with.clone()).await;
    assert_eq!(i64::try_from(a.len()).unwrap(), CJA_VERSION_COUNT + 1);
    assert_eq!(a, b);
    for table in ["jobs", "crons", "sessions", "scaffold_things"] {
        assert!(table_exists(&via_with, table).await, "{table} missing");
    }
    wait_until_no_advisory_locks(&via_with).await;

    // Same refusal before pending DDL as migrate_all.
    sqlx::query(
        "UPDATE _sqlx_migrations SET checksum = decode('00','hex') WHERE version = 20231210151519",
    )
    .execute(&via_with)
    .await
    .unwrap();
    let err = migrate_all_with(&via_with, &merged).await.unwrap_err();
    assert!(format!("{err:#}").contains("20231210151519"), "{err:#}");
}

#[tokio::test]
async fn merge_migrators_rejects_a_conflict_without_a_database() {
    let app = Migrator::with_migrations(vec![Migration::new(
        20_231_210_151_519,
        "AddJobsTable".into(),
        MigrationType::Simple,
        "CREATE TABLE not_jobs (id INT);".into_sql_str(),
        false,
    )]);
    let err = merge_migrators(&sqlx::migrate!("./migrations"), &app)
        .unwrap_err()
        .to_string();
    assert!(err.contains("conflicts"), "{err}");
}

/// A cja set other than the embedded one (what the CLI reads from the app's
/// locked cja checkout) is merged as given.
#[tokio::test]
async fn merge_migrators_uses_the_supplied_cja_set() {
    let only_one = Migrator::with_migrations(vec![Migration::new(
        20_269_999_000_000,
        "FixtureLocked".into(),
        MigrationType::Simple,
        "CREATE TABLE fixture_locked (id INT);".into_sql_str(),
        false,
    )]);
    let merged = merge_migrators(&only_one, &app_fixture()).unwrap();
    let got: Vec<i64> = merged.iter().map(|m| m.version).collect();
    assert_eq!(got, vec![20_269_999_000_000, 20_271_108_000_001]);
}
