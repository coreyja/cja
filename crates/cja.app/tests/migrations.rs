//! DEV-2389: exercise the REAL cja.app boot path (`cja_site::db`) against a
//! real Postgres, with an independent observer connection.
//!
//! Evidence is observational (`pg_locks` / `pg_stat_activity`), never elapsed
//! time. Every wait is bounded; hung boots are aborted and joined; scratch-only
//! `statement_timeout` / `lock_timeout` ride the red test's URLs so a hung
//! backend cannot outlive the test by more than two minutes.

use std::time::{Duration, Instant};

use sqlx::{PgConnection, PgPool, postgres::PgPoolOptions};
use tokio::task::JoinHandle;

use cja::db::MIGRATION_LOCK_ID;
/// Taken by the fixture's barrier migration (`pg_advisory_xact_lock`).
const BARRIER_KEY: i64 = 9_182_736_455;

fn split_key(key: i64) -> (i64, i64) {
    let key = u64::try_from(key).unwrap();
    (
        i64::try_from(key >> 32).unwrap(),
        i64::try_from(key & 0xFFFF_FFFF).unwrap(),
    )
}

fn no_tx_migrator() -> sqlx::migrate::Migrator {
    sqlx::migrate!("./tests/fixtures/no_tx_migrations")
}

async fn url_for(pool: &PgPool) -> String {
    let db: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(pool)
        .await
        .unwrap();
    let base = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let (before_query, query) = match base.split_once('?') {
        Some((b, q)) => (b.to_string(), format!("?{q}")),
        None => (base.clone(), String::new()),
    };
    let prefix = before_query
        .rsplit_once('/')
        .map_or("", |(p, _)| p)
        .to_string();
    format!("{prefix}/{db}{query}")
}

fn with_scratch_timeouts(url: &str) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}options[statement_timeout]=120000&options[lock_timeout]=120000")
}

async fn migration_lock_held(pool: &PgPool) -> bool {
    let (high, low) = split_key(MIGRATION_LOCK_ID);
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
         WHERE l.locktype = 'advisory' AND l.classid::bigint = $1 AND l.objid::bigint = $2 \
           AND a.datname = current_database()",
    )
    .bind(high)
    .bind(low)
    .fetch_one(pool)
    .await
    .unwrap();
    count > 0
}

async fn wait_for_lock_release(pool: &PgPool, within: Duration) {
    let deadline = Instant::now() + within;
    while migration_lock_held(pool).await {
        assert!(
            Instant::now() < deadline,
            "migration lock still held after {within:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn any_advisory_locks(conn: &mut PgConnection) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
         WHERE l.locktype = 'advisory' AND a.datname = current_database()",
    )
    .fetch_one(conn)
    .await
    .unwrap()
}

async fn ungranted_lock_rows(conn: &mut PgConnection, key: i64) -> i64 {
    let (high, low) = split_key(key);
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
         WHERE l.locktype = 'advisory' AND NOT l.granted \
           AND l.classid::bigint = $1 AND l.objid::bigint = $2 \
           AND a.datname = current_database()",
    )
    .bind(high)
    .bind(low)
    .fetch_one(conn)
    .await
    .unwrap()
}

#[derive(Debug, Clone, Copy)]
enum BootWaitSignal {
    BlockingLockRow,
    TryLockPoller,
}

async fn wait_for_boot_b_waiting_on_the_migration_lock(
    observer: &mut PgConnection,
    deadline: Instant,
) -> Option<BootWaitSignal> {
    loop {
        if ungranted_lock_rows(observer, MIGRATION_LOCK_ID).await > 0 {
            return Some(BootWaitSignal::BlockingLockRow);
        }
        let pollers: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
             WHERE pid <> pg_backend_pid() AND datname = current_database() \
               AND query LIKE '%pg_try_advisory_lock%'",
        )
        .fetch_one(&mut *observer)
        .await
        .unwrap();
        if pollers > 0 {
            return Some(BootWaitSignal::TryLockPoller);
        }
        if Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[sqlx::test(migrations = false)]
async fn setup_db_pool_success_path_releases_the_migration_lock(pool: PgPool) {
    let booted = cja_site::db::setup_db_pool(&url_for(&pool).await)
        .await
        .expect("boot should succeed");
    wait_for_lock_release(&pool, Duration::from_secs(5)).await;

    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 13);
    let heartbeats: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('public.heartbeats')::text")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(heartbeats.is_some());
    booted.close().await;
}

#[sqlx::test(migrations = false)]
async fn setup_db_pool_failure_path_releases_the_migration_lock(pool: PgPool) {
    // The app's heartbeats migration is a bare CREATE TABLE, so a conflicting
    // table makes it fail deterministically.
    sqlx::query("CREATE TABLE heartbeats (dummy INT)")
        .execute(&pool)
        .await
        .unwrap();

    let failed = cja_site::db::setup_db_pool(&url_for(&pool).await).await;
    assert!(failed.is_err(), "boot should fail on the conflicting table");
    wait_for_lock_release(&pool, Duration::from_secs(5)).await;

    sqlx::query("DROP TABLE heartbeats")
        .execute(&pool)
        .await
        .unwrap();
    let retried = tokio::time::timeout(
        Duration::from_secs(15),
        cja_site::db::setup_db_pool(&url_for(&pool).await),
    )
    .await
    .expect("retry must not block on a leaked lock")
    .expect("retry should succeed once the conflict is gone");
    retried.close().await;
}

type BootHandle = JoinHandle<cja::Result<PgPool>>;

fn spawn_boot(url: String) -> BootHandle {
    tokio::spawn(
        async move { cja_site::db::setup_db_pool_with_migrator(&url, no_tx_migrator()).await },
    )
}

/// The scenario proper. Handles and pools live in the caller so cleanup can
/// always run, whatever this returns.
async fn concurrent_boot_scenario(
    pool: &PgPool,
    observer: &mut PgConnection,
    url: &str,
    handle_a: &mut Option<BootHandle>,
    handle_b: &mut Option<BootHandle>,
    booted: &mut Vec<PgPool>,
    barrier_released: &mut bool,
) -> Result<(), String> {
    *handle_a = Some(spawn_boot(url.to_string()));

    // Gate: boot A is parked on the barrier, holding the boot lock.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if ungranted_lock_rows(observer, BARRIER_KEY).await > 0 {
            break;
        }
        if Instant::now() >= deadline {
            return Err("boot A never parked at the barrier".into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    eprintln!("gate: boot A parked at barrier");

    *handle_b = Some(spawn_boot(url.to_string()));
    let signal = wait_for_boot_b_waiting_on_the_migration_lock(
        observer,
        Instant::now() + Duration::from_secs(10),
    )
    .await
    .ok_or("boot B never reached the migration lock")?;
    eprintln!("boot B waiting on migration lock: {signal:?}");

    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(BARRIER_KEY)
        .execute(&mut *observer)
        .await
        .map_err(|e| e.to_string())?;
    *barrier_released = true;
    eprintln!("barrier released");

    // Await by mutable reference: a handle moved into `timeout` would be
    // dropped (detached) on Elapsed.
    let deadline = Duration::from_secs(30);
    let (ra, rb) = tokio::join!(
        tokio::time::timeout(deadline, handle_a.as_mut().unwrap()),
        tokio::time::timeout(deadline, handle_b.as_mut().unwrap()),
    );
    if ra.is_ok() {
        *handle_a = None;
    }
    if rb.is_ok() {
        *handle_b = None;
    }
    let mut failures = Vec::new();
    for (name, r) in [("A", ra), ("B", rb)] {
        match r {
            Err(elapsed) => {
                failures.push(format!("boot {name} did not finish in 30s: {elapsed:?}"));
            }
            Ok(Err(join)) => failures.push(format!("boot {name} task failed: {join}")),
            Ok(Ok(Err(e))) => failures.push(format!("boot {name} errored: {e:#}")),
            Ok(Ok(Ok(p))) => booted.push(p),
        }
    }
    if !failures.is_empty() {
        return Err(failures.join("; "));
    }

    let valid: bool = sqlx::query_scalar(
        "SELECT indisvalid FROM pg_index WHERE indexrelid = 'idx_probe_things_tagged'::regclass",
    )
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    if !valid {
        return Err("idx_probe_things_tagged is INVALID".into());
    }
    let at_version: i64 =
        sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = 20271114000001")
            .fetch_one(pool)
            .await
            .map_err(|e| e.to_string())?;
    let total: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations")
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
    if at_version != 1 || total != 13 {
        return Err(format!(
            "ledger wrong: {at_version} at CIC version, {total} total"
        ));
    }
    let locks = any_advisory_locks(observer).await;
    if locks != 0 {
        return Err(format!("{locks} advisory locks left after both boots"));
    }
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn two_concurrent_boots_with_a_no_tx_index_migration_complete(pool: PgPool) {
    let url = with_scratch_timeouts(&url_for(&pool).await);
    let mut observer = pool.acquire().await.unwrap();
    sqlx::query("SET statement_timeout = '120s'")
        .execute(&mut *observer)
        .await
        .unwrap();
    sqlx::query("SET lock_timeout = '120s'")
        .execute(&mut *observer)
        .await
        .unwrap();
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(BARRIER_KEY)
        .execute(&mut *observer)
        .await
        .unwrap();

    let mut handle_a = None;
    let mut handle_b = None;
    let mut booted = Vec::new();
    let mut barrier_released = false;

    let result = concurrent_boot_scenario(
        &pool,
        &mut observer,
        &url,
        &mut handle_a,
        &mut handle_b,
        &mut booted,
        &mut barrier_released,
    )
    .await;

    // Always-run cleanup: abort + join anything still running, release the
    // barrier, close pools, then prove with the observer that nothing leaked.
    let mut aborted = false;
    for (name, handle) in [("A", &mut handle_a), ("B", &mut handle_b)] {
        if let Some(h) = handle.take() {
            if !h.is_finished() {
                h.abort();
                aborted = true;
            }
            let _ = h.await;
            eprintln!("cleanup: boot {name} aborted+joined");
        }
    }
    if !barrier_released {
        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(BARRIER_KEY)
            .execute(&mut *observer)
            .await
            .unwrap();
    }
    for p in booted {
        p.close().await;
    }
    if aborted {
        // A backend blocked in a lock wait does not notice its socket closing;
        // terminate the aborted boots' backends (identified by their advisory
        // lock rows) rather than waiting out the scratch timeouts.
        sqlx::query(
            "SELECT pg_terminate_backend(l.pid) FROM pg_locks l \
             JOIN pg_stat_activity a ON a.pid = l.pid \
             WHERE l.locktype = 'advisory' AND a.datname = current_database() \
               AND l.pid <> pg_backend_pid() GROUP BY l.pid",
        )
        .execute(&mut *observer)
        .await
        .unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut remaining = any_advisory_locks(&mut observer).await;
    while remaining != 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
        remaining = any_advisory_locks(&mut observer).await;
    }
    eprintln!("cleanup: {remaining} advisory locks remain (observer-verified)");
    assert_eq!(remaining, 0, "cleanup left advisory locks behind");

    if let Err(why) = result {
        panic!("concurrent boots failed: {why}");
    }
}

/// The pre-cja#98 shape, kept as the regression detector for the bug class the
/// helper eliminates: unlocking through the pool lands on the wrong session.
#[sqlx::test(migrations = false)]
async fn historical_unlock_through_pool_lands_on_the_wrong_session(pool: PgPool) {
    let mut conn_a = pool.acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(MIGRATION_LOCK_ID)
        .execute(&mut *conn_a)
        .await
        .unwrap();

    let mut churn = Vec::new();
    for _ in 0..3 {
        churn.push(pool.acquire().await.unwrap());
    }
    for c in &mut churn {
        sqlx::query("SELECT 1").execute(&mut **c).await.unwrap();
    }
    drop(churn);

    cja::db::run_migrations(&pool).await.unwrap();

    let unlocked: Option<bool> = sqlx::query_scalar("SELECT pg_advisory_unlock($1)")
        .bind(MIGRATION_LOCK_ID)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(unlocked, Some(false));
    assert!(migration_lock_held(&pool).await);

    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(MIGRATION_LOCK_ID)
        .execute(&mut *conn_a)
        .await
        .unwrap();
}

/// Retained pool + a connection dropped without unlocking (what `?` does on
/// the failure path) leaves the lock on an idle pooled session.
#[sqlx::test(migrations = false)]
async fn retained_pool_failure_path_leaks_lock(pool: PgPool) {
    let mut conn = pool.acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(MIGRATION_LOCK_ID)
        .execute(&mut *conn)
        .await
        .unwrap();
    drop(conn);

    assert!(migration_lock_held(&pool).await);

    let other = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url_for(&pool).await)
        .await
        .unwrap();
    let probe: Option<bool> = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(MIGRATION_LOCK_ID)
        .fetch_one(&other)
        .await
        .unwrap();
    assert_eq!(probe, Some(false));
    other.close().await;
}

#[sqlx::test(migrator = "cja_site::MIGRATOR")]
async fn combined_migrator_applies_cja_and_app_schema_under_sqlx_test(pool: PgPool) {
    for table in ["jobs", "heartbeats", "demo_users", "example_users"] {
        let found: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
            .bind(format!("public.{table}"))
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(found.is_some(), "{table} missing");
    }
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 13);
}
