use cja_passkey::{ContractError, check_schema};
use sqlx::Connection as _;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

/// The host tables the passkey schema references, then the schema itself.
async fn setup(pool: &PgPool) {
    sqlx::raw_sql(
        "CREATE TABLE users(user_id uuid PRIMARY KEY,app_id bigint UNIQUE);
CREATE TABLE sessions(session_id uuid PRIMARY KEY);",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::raw_sql(cja_passkey::SCHEMA_SQL)
        .execute(pool)
        .await
        .unwrap();
}

fn text_of(error: &ContractError) -> String {
    assert!(
        matches!(error, ContractError::Mismatch(_)),
        "expected a mismatch, got {error}"
    );
    error.to_string()
}

#[sqlx::test(migrations = false)]
async fn fresh_schema_passes(pool: PgPool) {
    setup(&pool).await;
    check_schema(&pool).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn dropped_column_fails_naming_the_statement(pool: PgPool) {
    setup(&pool).await;
    sqlx::query("ALTER TABLE passkey_credentials DROP COLUMN last_used_at")
        .execute(&pool)
        .await
        .unwrap();
    let text = text_of(&check_schema(&pool).await.unwrap_err());
    assert!(text.contains("passkey.credentials.list"), "{text}");
    assert!(text.contains("last_used_at"), "{text}");
}

#[sqlx::test(migrations = false)]
async fn every_problem_is_reported(pool: PgPool) {
    setup(&pool).await;
    sqlx::query("ALTER TABLE passkey_credentials DROP COLUMN last_used_at")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE webauthn_challenges DROP COLUMN is_cli_auth")
        .execute(&pool)
        .await
        .unwrap();
    let text = text_of(&check_schema(&pool).await.unwrap_err());
    assert!(text.contains("passkey.credentials.list"), "{text}");
    assert!(text.contains("passkey.challenges.store"), "{text}");
    assert!(text.contains("passkey.challenges.consume"), "{text}");
}

#[sqlx::test(migrations = false)]
async fn closed_pool_is_unverified(pool: PgPool) {
    setup(&pool).await;
    pool.close().await;
    let error = check_schema(&pool).await.unwrap_err();
    assert!(
        matches!(error, ContractError::Unverified(sqlx::Error::PoolClosed)),
        "{error}"
    );
}

#[sqlx::test(migrations = false)]
async fn cached_statement_metadata_does_not_hide_a_schema_change(pool: PgPool) {
    setup(&pool).await;
    let single = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(pool.connect_options().as_ref().clone())
        .await
        .unwrap();
    check_schema(&single).await.unwrap();
    let cached = single.acquire().await.unwrap().cached_statements_size();
    assert!(cached > 0);
    let pid_before: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&single)
        .await
        .unwrap();

    sqlx::query("ALTER TABLE passkey_credentials ALTER COLUMN name TYPE varchar(200)")
        .execute(&pool)
        .await
        .unwrap();

    let error = check_schema(&single).await.unwrap_err();
    let pid_after: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&single)
        .await
        .unwrap();
    assert_eq!(pid_before, pid_after);
    let text = text_of(&error);
    assert!(text.contains("varchar"), "{text}");
    single.close().await;
}

#[sqlx::test(migrations = false)]
async fn check_uses_the_supplied_pools_connections(pool: PgPool) {
    setup(&pool).await;
    sqlx::query("CREATE SCHEMA passkey_empty")
        .execute(&pool)
        .await
        .unwrap();
    let hooked = PgPoolOptions::new()
        .max_connections(1)
        .after_connect(|conn, _meta| {
            Box::pin(async move {
                sqlx::query("SET search_path TO passkey_empty")
                    .execute(&mut *conn)
                    .await?;
                Ok(())
            })
        })
        .connect_with(pool.connect_options().as_ref().clone())
        .await
        .unwrap();
    let text = text_of(&check_schema(&hooked).await.unwrap_err());
    assert!(text.contains("passkey.credentials.list"), "{text}");
    hooked.close().await;
    assert!(matches!(
        check_schema(&hooked).await.unwrap_err(),
        ContractError::Unverified(sqlx::Error::PoolClosed)
    ));
}
