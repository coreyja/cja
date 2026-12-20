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
    check_schema_for(&pool, &[Group::Sessions]).await.unwrap();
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

#[tokio::test]
async fn session_contract_never_executes() {
    let (p, _guard) = migrated_db().await;
    sqlx::raw_sql("INSERT INTO sessions DEFAULT VALUES; INSERT INTO sessions(user_id,flash_message,flash_type) VALUES(gen_random_uuid(),'hi','info');
 ALTER TABLE sessions DISABLE TRIGGER update_sessions_updated_at; UPDATE sessions SET updated_at=now()-interval '30 days'; ALTER TABLE sessions ENABLE TRIGGER update_sessions_updated_at").execute(&p).await.unwrap();
    let snapshot = || {
        sqlx::query_as::<_, (String, String)>(
            "SELECT row_to_json(s)::text,xmin::text FROM sessions s ORDER BY session_id",
        )
        .fetch_all(&p)
    };
    let rows = snapshot().await.unwrap();
    assert_eq!(rows.len(), 2);
    for _ in 0..2 {
        check_schema(&p).await.unwrap();
        assert_eq!(rows, snapshot().await.unwrap());
        check_schema_for(&p, &[Group::Sessions]).await.unwrap();
        assert_eq!(rows, snapshot().await.unwrap());
    }
}
#[tokio::test]
async fn session_contract_detects_column_drift() {
    use cja::contract::{check_statements, for_groups};
    for column in ["user_id", "flash_message", "flash_type"] {
        for drop_column in [true, false] {
            let (p, _guard) = migrated_db().await;
            let user = column == "user_id";
            let action = if drop_column {
                format!("DROP COLUMN {column}")
            } else if user {
                "DROP CONSTRAINT sessions_user_id_not_nil, ALTER user_id TYPE text USING user_id::text".into()
            } else {
                format!("ALTER {column} TYPE varchar")
            };
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "ALTER TABLE sessions {action}"
            )))
            .execute(&p)
            .await
            .unwrap();
            check_statements(
                &p,
                for_groups(&[Group::Sessions])
                    .filter(|s| matches!(s.name, "sessions.prune" | "sessions.touch")),
            )
            .await
            .unwrap();
            for groups in [
                &[Group::Jobs][..],
                &[Group::Crons],
                &[Group::Jobs, Group::Crons],
            ] {
                check_schema_for(&p, groups).await.unwrap();
            }
            for result in [
                check_schema(&p).await,
                check_schema_for(&p, &[Group::Sessions]).await,
            ] {
                let (_, text) = mismatch_text(&result.unwrap_err());
                let names = if user {
                    ["load", "create", "login_fresh", "rotate_insert"]
                } else {
                    ["rotate_take", "rotate_insert", "set_flash", "lock_flash"]
                };
                for name in names {
                    assert!(text.contains(&format!("sessions.{name}")), "{text}");
                }
                assert!(text.contains(column), "{text}");
                if !user && drop_column {
                    assert!(text.contains("sessions.clear_flash"), "{text}");
                }
                if !drop_column {
                    for ty in ["text", if user { "uuid" } else { "varchar" }] {
                        assert!(text.to_lowercase().contains(ty), "{text}");
                    }
                }
            }
        }
    }
    let (p, _guard) = migrated_db().await;
    sqlx::query("ALTER TABLE jobs DROP COLUMN error_count")
        .execute(&p)
        .await
        .unwrap();
    check_schema_for(&p, &[Group::Sessions]).await.unwrap();
}
