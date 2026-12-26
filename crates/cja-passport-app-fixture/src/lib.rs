//! A cja-passport app reduced to its migrations, for the tests in this crate
//! and in `crates/cli/tests/migrate_tests.rs`.

use std::collections::BTreeSet;
use std::path::Path;

use sqlx::PgPool;

cja_passport::combined_migrator!();

/// The app's boot path.
pub async fn connect(url: &str) -> cja::Result<PgPool> {
    cja_passport::connect_and_migrate(url, &sqlx::migrate!()).await
}

/// Every definition in the `public` schema as sorted text rows, for comparing
/// two databases. Sorted here rather than in SQL, where text order depends on
/// the server's collation.
pub async fn schema_snapshot(pool: &PgPool) -> sqlx::Result<Vec<String>> {
    let mut rows = Vec::new();
    for query in [
        "SELECT format('column %s.%s #%s %s notnull=%s default=%s', c.relname, a.attname, a.attnum, \
                format_type(a.atttypid, a.atttypmod), a.attnotnull, \
                pg_get_expr(d.adbin, d.adrelid)) \
         FROM pg_attribute a \
         JOIN pg_class c ON c.oid = a.attrelid \
         LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
         WHERE c.relnamespace = 'public'::regnamespace AND c.relkind IN ('r', 'p', 'v', 'm') \
           AND a.attnum > 0 AND NOT a.attisdropped",
        "SELECT format('constraint %s %s validated=%s %s', conrelid::regclass, conname, \
                convalidated, pg_get_constraintdef(oid)) \
         FROM pg_constraint WHERE connamespace = 'public'::regnamespace",
        "SELECT format('index valid=%s %s', i.indisvalid, pg_get_indexdef(i.indexrelid)) \
         FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid \
         WHERE c.relnamespace = 'public'::regnamespace",
        "SELECT format('trigger %s', pg_get_triggerdef(t.oid)) \
         FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid \
         WHERE c.relnamespace = 'public'::regnamespace AND NOT t.tgisinternal",
        "SELECT format('function %s', pg_get_functiondef(oid)) \
         FROM pg_proc WHERE pronamespace = 'public'::regnamespace AND prokind IN ('f', 'p')",
    ] {
        rows.extend(
            sqlx::query_scalar::<_, String>(query)
                .fetch_all(pool)
                .await?,
        );
    }
    rows.sort();
    Ok(rows)
}

/// The versions a complete ledger holds, read from the raw file names. It
/// deliberately avoids `MIGRATOR` and the merge functions, so a set missing
/// from the merge can't also go missing from the expectation.
pub fn expected_versions() -> BTreeSet<i64> {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut versions = BTreeSet::new();
    for dir in [
        "../cja/migrations",
        "../cja-passport/migrations",
        "migrations",
    ] {
        let path = crate_dir.join(dir);
        let found: Vec<i64> = std::fs::read_dir(&path)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()))
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| {
                Path::new(name).extension().is_some_and(|ext| ext == "sql")
                    && !name.ends_with(".down.sql")
            })
            .map(|name| name.split('_').next().unwrap().parse().unwrap())
            .collect();
        assert!(!found.is_empty(), "no migrations in {}", path.display());
        versions.extend(found);
    }
    versions
}
