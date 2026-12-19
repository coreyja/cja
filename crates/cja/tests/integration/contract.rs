//! Schema contract check: `cja::db::check_schema` against real databases.
//! Every test gets its own scratch database.

use cja::db::{ContractError, Group, check_schema, check_schema_for};
use sqlx::postgres::PgPoolOptions;
use sqlx::{Connection as _, PgPool};

async fn migrated_db() -> (PgPool, cja::testing::test_db::TestDatabaseGuard) {
    let (pool, guard) = cja::testing::test_db::create_test_database("cja_contract_")
        .await
        .unwrap();
    cja::db::run_migrations(&pool).await.unwrap();
    (pool, guard)
}

fn mismatch_text(error: &ContractError) -> (usize, String) {
    let ContractError::Mismatch(problems) = error else {
        panic!("expected a mismatch, got {error}");
    };
    (problems.len(), error.to_string())
}

#[tokio::test]
async fn fresh_database_passes() {
    let (pool, _guard) = migrated_db().await;
    check_schema(&pool).await.unwrap();
    check_schema_for(&pool, &[Group::Jobs]).await.unwrap();
}

#[tokio::test]
async fn dropped_column_fails_and_names_it() {
    let (pool, _guard) = migrated_db().await;
    sqlx::query("ALTER TABLE jobs DROP COLUMN error_count")
        .execute(&pool)
        .await
        .unwrap();

    let error = check_schema(&pool).await.unwrap_err();
    let (_, text) = mismatch_text(&error);
    assert!(text.contains("jobs.claim"), "{text}");
    assert!(text.contains("error_count"), "{text}");
    assert!(text.contains("`cja migrate run`"), "{text}");
    assert!(!text.contains("sync-migrations"), "{text}");
}

#[tokio::test]
async fn every_problem_is_reported_in_one_pass() {
    let (pool, _guard) = migrated_db().await;
    sqlx::query("ALTER TABLE jobs DROP COLUMN error_count")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE sessions DROP COLUMN updated_at")
        .execute(&pool)
        .await
        .unwrap();

    let error = check_schema(&pool).await.unwrap_err();
    let (count, text) = mismatch_text(&error);
    assert!(count >= 2, "{text}");
    assert!(text.contains("jobs.claim"), "{text}");
    assert!(text.contains("sessions.prune"), "{text}");
    assert!(text.contains("sessions.touch"), "{text}");
}

#[tokio::test]
async fn changed_result_column_type_is_a_mismatch_naming_both_types() {
    let (pool, _guard) = migrated_db().await;
    sqlx::query("ALTER TABLE jobs ALTER COLUMN priority TYPE bigint")
        .execute(&pool)
        .await
        .unwrap();

    let error = check_schema(&pool).await.unwrap_err();
    let (_, text) = mismatch_text(&error);
    assert!(text.contains("jobs.claim"), "{text}");
    assert!(text.contains("priority"), "{text}");
    assert!(text.contains("int4"), "{text}");
    assert!(text.contains("int8"), "{text}");
    assert!(text.contains("jobs.enqueue"), "{text}");
    assert!(text.contains("parameter $4"), "{text}");
}

#[tokio::test]
async fn changed_parameter_type_is_a_mismatch_naming_the_position() {
    let (pool, _guard) = migrated_db().await;
    sqlx::query("ALTER TABLE sessions ALTER COLUMN session_id DROP DEFAULT")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE sessions ALTER COLUMN session_id TYPE text")
        .execute(&pool)
        .await
        .unwrap();

    let error = check_schema(&pool).await.unwrap_err();
    let (_, text) = mismatch_text(&error);
    assert!(text.contains("sessions.touch"), "{text}");
    assert!(text.contains("parameter $1"), "{text}");
}

#[tokio::test]
async fn text_column_that_stops_being_numeric_is_rejected_by_postgres() {
    let (pool, _guard) = migrated_db().await;
    sqlx::query("ALTER TABLE jobs ALTER COLUMN error_count DROP DEFAULT")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE jobs ALTER COLUMN error_count TYPE text")
        .execute(&pool)
        .await
        .unwrap();

    let error = check_schema(&pool).await.unwrap_err();
    let (_, text) = mismatch_text(&error);
    assert!(text.contains("jobs."), "{text}");
}

#[tokio::test]
async fn app_added_column_on_a_cja_table_passes() {
    let (pool, _guard) = migrated_db().await;
    sqlx::query("ALTER TABLE sessions ADD COLUMN app_marker text")
        .execute(&pool)
        .await
        .unwrap();
    check_schema(&pool).await.unwrap();
}

#[tokio::test]
async fn jobs_group_does_not_need_other_groups_tables() {
    let (pool, _guard) = migrated_db().await;
    sqlx::query("DROP TABLE cron_pauses")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DROP TABLE sessions")
        .execute(&pool)
        .await
        .unwrap();

    check_schema_for(&pool, &[Group::Jobs]).await.unwrap();
    let error = check_schema(&pool).await.unwrap_err();
    let (_, text) = mismatch_text(&error);
    assert!(text.contains("crons.is_paused"), "{text}");
    assert!(text.contains("sessions.prune"), "{text}");
}

#[tokio::test]
async fn closed_pool_is_unverified_not_a_mismatch() {
    let (pool, _guard) = migrated_db().await;
    pool.close().await;
    let error = check_schema(&pool).await.unwrap_err();
    assert!(
        matches!(error, ContractError::Unverified(sqlx::Error::PoolClosed)),
        "{error}"
    );
}

/// The check clears the pooled connection's statement cache, so a schema
/// change under a long-lived connection is seen without the caller doing
/// anything.
#[tokio::test]
async fn cached_statement_metadata_does_not_hide_a_schema_change() {
    let (setup, _guard) = migrated_db().await;
    let opts = setup.connect_options().as_ref().clone();
    let single = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .unwrap();

    check_schema(&single).await.unwrap();
    let cached = {
        let conn = single.acquire().await.unwrap();
        conn.cached_statements_size()
    };
    assert!(cached > 0, "check should leave statements cached");
    let pid_before: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&single)
        .await
        .unwrap();

    sqlx::query("ALTER TABLE jobs ALTER COLUMN priority TYPE bigint")
        .execute(&setup)
        .await
        .unwrap();

    let error = check_schema(&single).await.unwrap_err();
    let pid_after: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&single)
        .await
        .unwrap();
    assert_eq!(pid_before, pid_after, "the same backend must be reused");
    let (_, text) = mismatch_text(&error);
    assert!(text.contains("int8"), "{text}");
    single.close().await;
}

/// The check runs on the supplied pool's own connections: a pool whose
/// `after_connect` hook points `search_path` at an empty schema sees missing
/// tables even though the public schema is healthy, and a closed pool is
/// unverified.
#[tokio::test]
async fn check_uses_the_supplied_pools_connections() {
    let (setup, _guard) = migrated_db().await;
    sqlx::query("CREATE SCHEMA cja_empty")
        .execute(&setup)
        .await
        .unwrap();
    let opts = setup.connect_options().as_ref().clone();
    let hooked = PgPoolOptions::new()
        .max_connections(1)
        .after_connect(|conn, _meta| {
            Box::pin(async move {
                sqlx::query("SET search_path TO cja_empty")
                    .execute(&mut *conn)
                    .await?;
                Ok(())
            })
        })
        .connect_with(opts)
        .await
        .unwrap();

    let error = check_schema(&hooked).await.unwrap_err();
    let (_, text) = mismatch_text(&error);
    assert!(text.contains("jobs.claim"), "{text}");

    hooked.close().await;
    let error = check_schema(&hooked).await.unwrap_err();
    assert!(
        matches!(error, ContractError::Unverified(sqlx::Error::PoolClosed)),
        "{error}"
    );
}
