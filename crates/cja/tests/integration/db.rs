//! Helper acceptance tests for `cja::db::{migrate_all, combined_migrator}` and
//! hazard-documentation tests for the lock shapes the helper replaces.
//!
//! Every test uses its own database. `pg_locks` / `pg_stat_activity` are
//! cluster-wide while advisory locks are database-scoped, so every assertion
//! scopes to `current_database()`.

use std::time::{Duration, Instant};

use cja::db::{
    MIGRATION_LOCK_ID, MigrationSet, connect_and_migrate, merge_migrators, migrate_all,
    migrate_all_with,
};
use sqlx::SqlSafeStr as _;
use sqlx::migrate::{Migration, MigrationType, Migrator};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{PgPool, Row as _};

const CJA_VERSION_COUNT: i64 = 10;

fn app_fixture() -> Migrator {
    sqlx::migrate!("./tests/fixtures/app_migrations")
}

fn merge_cja_and_app(cja: &Migrator, app: &Migrator) -> cja::Result<Migrator> {
    merge_migrators(&[
        MigrationSet {
            name: "cja",
            migrator: cja,
        },
        MigrationSet {
            name: "app",
            migrator: app,
        },
    ])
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
    wait_until_no_advisory_locks(&pool).await;
}

#[tokio::test]
async fn migrate_all_refuses_a_neon_pooler_host_before_connecting() {
    let options: PgConnectOptions = "postgres://u:p@ep-x-pooler.us-east-2.aws.neon.tech:5432/d"
        .parse()
        .unwrap();
    let pool = PgPoolOptions::new().connect_lazy_with(options);
    let result = tokio::time::timeout(Duration::from_secs(5), migrate_all(&pool, &app_fixture()))
        .await
        .expect("refusal must not attempt a network connection");
    let err = format!("{:#}", result.unwrap_err());
    assert!(err.contains("use the direct endpoint"), "{err}");
    assert!(err.contains("ep-x-pooler.us-east-2.aws.neon.tech"), "{err}");
    assert_eq!(pool.size(), 0, "no connection should have been opened");
}

#[tokio::test]
async fn connect_and_migrate_refuses_a_neon_pooler_url_before_connecting() {
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        connect_and_migrate("postgres://u:p@ep-x-pooler.invalid:5432/d", &app_fixture()),
    )
    .await
    .expect("refusal must not attempt a network connection");
    let err = format!("{:#}", result.unwrap_err());
    assert!(err.contains("use the direct endpoint"), "{err}");
    assert!(!err.contains("failed to connect to the database"), "{err}");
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
    assert_eq!(
        versions(&pool).await.len(),
        usize::try_from(CJA_VERSION_COUNT + 1).unwrap()
    );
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
    let merged = merge_cja_and_app(&sqlx::migrate!("./migrations"), &app_fixture()).unwrap();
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
    let err = merge_cja_and_app(&sqlx::migrate!("./migrations"), &app)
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
    let merged = merge_cja_and_app(&only_one, &app_fixture()).unwrap();
    let got: Vec<i64> = merged.iter().map(|m| m.version).collect();
    assert_eq!(got, vec![20_269_999_000_000, 20_271_108_000_001]);
}

async fn old_sessions(pool: &PgPool) {
    Migrator::with_migrations(
        sqlx::migrate!("./migrations")
            .iter()
            .filter(|m| m.version < 20_261_219_120_000)
            .cloned()
            .collect(),
    )
    .run(pool)
    .await
    .unwrap();
}
async fn session_rows(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT row_to_json(s)::text FROM sessions s ORDER BY session_id")
        .fetch_all(pool)
        .await
        .unwrap()
}
async fn constraints(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT conname || pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid='sessions'::regclass AND convalidated ORDER BY conname").fetch_all(pool).await.unwrap()
}
async fn session_ledger(pool: &PgPool) -> Vec<(i64, Vec<u8>)> {
    sqlx::query_as("SELECT version,checksum FROM _sqlx_migrations ORDER BY version")
        .fetch_all(pool)
        .await
        .unwrap()
}
async fn repeat_sessions(pool: &PgPool) {
    let before = session_rows(pool).await;
    let checks = constraints(pool).await;
    let ledger = session_ledger(pool).await;
    assert_eq!(ledger.len(), 10);
    assert_eq!(ledger.last().unwrap().0, 20_261_219_120_000);
    assert_eq!(
        checks
            .iter()
            .filter(|s| s.starts_with("sessions_user_id_not_nil"))
            .count(),
        1
    );
    cja::db::run_migrations(pool).await.unwrap();
    assert_eq!(before, session_rows(pool).await);
    assert_eq!(checks, constraints(pool).await);
    assert_eq!(ledger, session_ledger(pool).await);
    cja::db::check_schema(pool).await.unwrap();
}
#[tokio::test]
async fn session_columns_fresh_and_repeat() {
    let (p, _guard) = test_db().await;
    cja::db::run_migrations(&p).await.unwrap();
    let columns: Vec<(String,String)> = sqlx::query_as("SELECT column_name::text,data_type::text FROM information_schema.columns WHERE table_name='sessions' AND column_name IN ('user_id','flash_type','flash_message') AND is_nullable='YES' ORDER BY column_name").fetch_all(&p).await.unwrap();
    assert_eq!(
        columns,
        [
            ("flash_message".into(), "text".into()),
            ("flash_type".into(), "text".into()),
            ("user_id".into(), "uuid".into())
        ]
    );
    assert!(sqlx::query_scalar::<_,bool>("INSERT INTO sessions DEFAULT VALUES RETURNING user_id IS NULL AND flash_type IS NULL AND flash_message IS NULL").fetch_one(&p).await.unwrap());
    sqlx::query("INSERT INTO sessions(user_id) VALUES(gen_random_uuid())")
        .execute(&p)
        .await
        .unwrap();
    repeat_sessions(&p).await;
    for q in [
        "INSERT INTO sessions(user_id) VALUES($1)",
        "UPDATE sessions SET user_id=$1",
    ] {
        let err = sqlx::query(q)
            .bind(uuid::Uuid::nil())
            .execute(&p)
            .await
            .unwrap_err();
        assert_eq!(
            err.as_database_error().unwrap().constraint(),
            Some("sessions_user_id_not_nil")
        );
    }
}
#[tokio::test]
async fn session_columns_preserve_existing_data() {
    let (p, _guard) = test_db().await;
    old_sessions(&p).await;
    sqlx::raw_sql("CREATE TABLE people(id uuid PRIMARY KEY); INSERT INTO people VALUES(gen_random_uuid());
 ALTER TABLE sessions ADD user_id uuid DEFAULT NULL REFERENCES people, ADD flash_message text, ADD flash_type text CHECK(flash_type='info');
 INSERT INTO sessions(user_id,flash_message,flash_type) SELECT id,'hello','info' FROM people; INSERT INTO sessions DEFAULT VALUES;").execute(&p).await.unwrap();
    let rows = session_rows(&p).await;
    let checks = constraints(&p).await;
    let ledger = session_ledger(&p).await;
    cja::db::run_migrations(&p).await.unwrap();
    assert_eq!(rows, session_rows(&p).await);
    assert!(session_ledger(&p).await.starts_with(&ledger));
    let after = constraints(&p).await;
    assert!(checks.iter().all(|c| after.contains(c)));
    repeat_sessions(&p).await;
    for (q, code) in [
        ("UPDATE sessions SET user_id=gen_random_uuid()", "23503"),
        ("UPDATE sessions SET flash_type='invalid'", "23514"),
    ] {
        assert_eq!(
            sqlx::query(q)
                .execute(&p)
                .await
                .unwrap_err()
                .as_database_error()
                .unwrap()
                .code()
                .as_deref(),
            Some(code)
        );
    }
}
#[tokio::test]
async fn session_columns_reject_incompatible_schema_atomically() {
    for (definition, name, repair) in [
        ("user_id text", "user_id", "DROP user_id"),
        (
            "flash_message varchar",
            "flash_message",
            "DROP flash_message",
        ),
        ("flash_type varchar", "flash_type", "DROP flash_type"),
        ("flash_type text NOT NULL", "flash_type", "DROP flash_type"),
        (
            "user_id uuid DEFAULT gen_random_uuid()",
            "user_id",
            "DROP user_id",
        ),
        (
            "flash_message text GENERATED ALWAYS AS ('x'::text) STORED",
            "flash_message",
            "DROP flash_message",
        ),
        (
            "CONSTRAINT sessions_user_id_not_nil CHECK(true)",
            "sessions_user_id_not_nil",
            "DROP CONSTRAINT sessions_user_id_not_nil",
        ),
        (
            "user_id uuid DEFAULT '00000000-0000-0000-0000-000000000000'",
            "sessions_user_id_not_nil",
            "DROP user_id",
        ),
    ] {
        let (p, _guard) = test_db().await;
        old_sessions(&p).await;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "ALTER TABLE sessions ADD {definition}"
        )))
        .execute(&p)
        .await
        .unwrap();
        // A non-null default would independently fail the migration's default check.
        let seed = if definition.contains("NOT NULL") {
            "INSERT INTO sessions (flash_type) VALUES ('info')"
        } else {
            "INSERT INTO sessions DEFAULT VALUES"
        };
        sqlx::query(seed).execute(&p).await.unwrap();
        if definition.contains("00000000") {
            sqlx::query("ALTER TABLE sessions ALTER user_id DROP DEFAULT")
                .execute(&p)
                .await
                .unwrap();
        }
        let rows = session_rows(&p).await;
        let checks = constraints(&p).await;
        let ledger = session_ledger(&p).await;
        // SQLx retains its session advisory lock on failure. Retry like a new process.
        let attempt = second_pool(&p).await;
        let err = cja::db::run_migrations(&attempt).await.unwrap_err();
        attempt.close().await;
        assert!(format!("{err:?}").contains(name), "{err:?}");
        assert_eq!(rows, session_rows(&p).await);
        assert_eq!(checks, constraints(&p).await);
        assert_eq!(ledger, session_ledger(&p).await);
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "ALTER TABLE sessions {repair}"
        )))
        .execute(&p)
        .await
        .unwrap();
        cja::db::run_migrations(&p).await.unwrap();
    }
}

/// Runs only in the `pgbouncer-refusal` CI job, which starts `PgBouncer` in
/// transaction mode with three FIFO-rotated server backends in front of a
/// dedicated database that `DATABASE_URL` reaches directly.
mod pgbouncer {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use super::*;

    async fn migrations_table_exists(direct: &PgPool) -> bool {
        let found: Option<String> =
            sqlx::query_scalar("SELECT to_regclass('public._sqlx_migrations')::text")
                .fetch_one(direct)
                .await
                .unwrap();
        found.is_some()
    }

    #[tokio::test]
    #[ignore = "needs CJA_TEST_PGBOUNCER_URL; run by the pgbouncer-refusal CI job"]
    async fn transaction_mode_pooler_is_refused() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let pooled_url =
                std::env::var("CJA_TEST_PGBOUNCER_URL").expect("CJA_TEST_PGBOUNCER_URL is unset");
            let direct_url = std::env::var("DATABASE_URL").expect("DATABASE_URL is unset");
            let direct = PgPoolOptions::new()
                .max_connections(1)
                .connect(&direct_url)
                .await
                .unwrap();

            // Both URLs must reach the same database.
            sqlx::query("CREATE TABLE IF NOT EXISTS cja_pgbouncer_marker (token text)")
                .execute(&direct)
                .await
                .unwrap();
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let token = format!("{}-{nanos}", std::process::id());
            sqlx::query("INSERT INTO cja_pgbouncer_marker (token) VALUES ($1)")
                .bind(&token)
                .execute(&direct)
                .await
                .unwrap();
            let probe = PgPoolOptions::new()
                .max_connections(1)
                .connect(&pooled_url)
                .await
                .unwrap();
            let seen: i64 =
                sqlx::query_scalar("SELECT count(*) FROM cja_pgbouncer_marker WHERE token = $1")
                    .bind(&token)
                    .fetch_one(&probe)
                    .await
                    .unwrap();
            probe.close().await;
            assert_eq!(
                seen, 1,
                "CJA_TEST_PGBOUNCER_URL and DATABASE_URL do not reach the same database"
            );
            assert!(
                !migrations_table_exists(&direct).await,
                "_sqlx_migrations already exists; the refusal test needs a fresh database"
            );

            // Force PgBouncer to open exactly three server backends.
            let warm = PgPoolOptions::new()
                .max_connections(3)
                .connect(&pooled_url)
                .await
                .unwrap();
            let (t1, t2, t3) = tokio::try_join!(warm.begin(), warm.begin(), warm.begin()).unwrap();
            let mut pids = Vec::new();
            for mut tx in [t1, t2, t3] {
                let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                    .fetch_one(&mut *tx)
                    .await
                    .unwrap();
                pids.push((pid, tx));
            }
            let distinct: std::collections::BTreeSet<i32> =
                pids.iter().map(|(pid, _)| *pid).collect();
            assert_eq!(distinct.len(), 3, "expected three distinct server backends");
            for (_, tx) in pids {
                tx.commit().await.unwrap();
            }
            warm.close().await;

            // One client, and cold statements rotate across backends.
            let pooled = PgPoolOptions::new()
                .max_connections(1)
                .connect(&pooled_url)
                .await
                .unwrap();
            let a: i32 = sqlx::query_scalar("SELECT pg_backend_pid() WHERE $1::int4 = 1 /* sanity-a */")
                .bind(1_i32)
                .fetch_one(&pooled)
                .await
                .unwrap();
            let b: i32 = sqlx::query_scalar("SELECT pg_backend_pid() WHERE $1::int4 = 1 /* sanity-b */")
                .bind(1_i32)
                .fetch_one(&pooled)
                .await
                .unwrap();
            assert_ne!(
                a, b,
                "PgBouncer is not rotating three servers (check server_round_robin / default_pool_size)"
            );

            let migrator =
                merge_cja_and_app(&sqlx::migrate!("./migrations"), &app_fixture()).unwrap();
            let err = migrate_all_with(&pooled, &migrator).await.unwrap_err();
            let err = format!("{err:#}");
            assert!(err.contains("use the direct endpoint"), "{err}");
            assert!(err.contains("transaction-mode pooler"), "{err}");
            assert!(
                !migrations_table_exists(&direct).await,
                "migration DDL ran before the refusal"
            );

            pooled.close().await;
            direct.close().await;
        })
        .await
        .expect("pgbouncer refusal test timed out");
    }
}
