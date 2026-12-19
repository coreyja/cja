pub mod db;
pub mod observability;

// `cja_site::MIGRATOR`: cja's + this app's migrations, for `#[sqlx::test]` only.
// Boot paths pass the raw `sqlx::migrate!()` to `cja::db::connect_and_migrate`.
cja::combined_migrator!();
