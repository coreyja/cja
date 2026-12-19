//! The one-line contract test an adopting app writes: drift between the
//! database the app migrates and the SQL cja (and cja-passkey) run fails CI.

#[sqlx::test(migrator = "cja_site::MIGRATOR")]
async fn schema_contract_passes(pool: sqlx::PgPool) {
    cja::db::check_schema(&pool).await.unwrap();
    cja_passkey::check_schema(&pool).await.unwrap();
}
