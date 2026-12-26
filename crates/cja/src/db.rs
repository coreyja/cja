//! Database utilities and migration management.
//!
//! CJA ships with migrations for its core tables (`jobs`, `dead_letter_jobs`,
//! `crons`, `cron_pauses`, `sessions`). Apps with their own migrations use
//! [`connect_and_migrate`] (or [`migrate_all`] when they already own a pool);
//! framework-only apps can use [`run_migrations`]. See `docs/migrations.md` in
//! the repository for the adoption and rewrite guide.
//!
//! ```rust,ignore
//! let pool = cja::db::connect_and_migrate(&database_url, &sqlx::migrate!()).await?;
//! ```
//!
//! # The merged migrator
//!
//! `crates/cja/migrations/` is the only source of truth. [`combined_migrator`]
//! merges cja's embedded set with the app's into ONE `Migrator` with one
//! deterministic version ordering. [`combined_migrator_with`] adds the sets of
//! other framework crates, [`merge_migrators`] does the same for any explicit
//! list of sets, and [`migrate_all_with`] applies an already-merged one
//! (`cja migrate run` uses the last two with the cja revision the app's
//! lockfile pins). Apps that sign people in with cja-passport boot through
//! `cja_passport::connect_and_migrate`, which adds Passport's set. The rules:
//!
//! - Entries are grouped by version. Each set may contribute at most one
//!   forward migration (`Simple` / `ReversibleUp`) and at most one down
//!   migration (`ReversibleDown`) per version; two from one set is an error.
//! - A forward (or down) migration present in more than one set must have an
//!   equal checksum everywhere — identical vendored copies are deduplicated
//!   (the earliest set's entry wins; cja's comes first); differing copies are
//!   rejected before any database contact.
//! - A down migration without a forward at the same version in the merged
//!   result is rejected.
//! - `ignore_missing` is on, so unrelated rows in `_sqlx_migrations` (sibling
//!   crates such as `cja-llm`) are tolerated.
//! - Every set must use the default `_sqlx_migrations` table and no
//!   `create_schemas`.
//!
//! sqlx bump checklist: re-verify the doc-hidden `Migrator::table_name` and
//! `Migrator::create_schemas` reads, and the `Migrator::run_direct` behavior
//! (checksum checks in the apply loop, down files skipped, ledger keyed by
//! version) this design relies on.
//!
//! Because `ignore_missing` is on, `sqlx` would only notice a checksum drift in
//! an *applied* row after applying earlier pending migrations.
//! [`migrate_all`] therefore validates applied checksums first, so drift is
//! refused before any pending DDL runs.
//!
//! # The boot lock
//!
//! [`migrate_all`] takes the session advisory lock [`MIGRATION_LOCK_ID`] on one
//! pinned connection, runs the merged migrator on that SAME connection, then
//! unlocks and closes it explicitly. It polls `pg_try_advisory_lock` instead of
//! parking in the blocking `pg_advisory_lock`: a parked session holds an open
//! snapshot that a concurrent `CREATE INDEX CONCURRENTLY` (in a
//! `-- no-transaction` migration) waits on, which hangs or deadlocks both
//! boots. If you hand-roll this, pin one connection, never unlock through the
//! pool, poll rather than park, and always close the connection before
//! returning.
//!
//! Session advisory locks do not survive transaction-mode poolers
//! (`PgBouncer`, Neon pooled endpoints), so [`migrate_all_with`] (and
//! everything built on it) refuses them. It does so in two steps. Before
//! acquiring the migration connection, it rejects a pool whose host contains
//! `-pooler.` (Neon's pooled endpoint naming), which is deterministic;
//! [`connect_and_migrate`] applies the same check to the URL before it
//! connects at all. Right after taking the lock and before any DDL, it checks
//! in one statement that the answering backend is the one that took the lock
//! and that `pg_locks` shows it holding the lock. That second check is a
//! tripwire: a pooler that happens to reuse the same backend passes it, so it
//! catches drift only when drift occurs. Use the direct endpoint. There is no
//! opt-out.
//!
//! # Schema contract
//!
//! [`check_schema`] asks Postgres to prepare every statement cja runs against its
//! tables and compares parameter and result types; see the `contract` module and
//! `docs/migrations.md`. Call it from one `#[sqlx::test]` so drift fails CI.
//!
//! # Tests
//!
//! `#[sqlx::test]` only sees the combined set through a `&'static Migrator`; see
//! [`combined_migrator!`] and the `cja::testing` module docs.

use std::collections::BTreeMap;
use std::time::Duration;

use color_eyre::eyre::{WrapErr as _, bail, eyre};
use sqlx::migrate::{Migration, Migrator};
use sqlx::postgres::PgConnectOptions;

/// The ecosystem boot-migration advisory lock id. It matches the value cja.app,
/// arena and hookstream already use, so mixed-version fleets sharing one
/// database serialize (advisory locks are database-scoped). `cookies` and
/// `bookworm` predate it — see `docs/migrations.md`.
pub const MIGRATION_LOCK_ID: i64 = 0xDB_DB_DB_DB_DB_DB_DB;

/// The cja crate version this binary was compiled from (diagnostic only).
pub const CJA_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The exact bytes of the schema contract definition (`src/contract.rs`) this
/// binary was compiled with. `cja migrate status` compares them with the
/// locked cja checkout's file before trusting its contract check.
pub const CONTRACT_SOURCE: &[u8] = include_bytes!("contract.rs");

pub use crate::contract::{
    ContractError, ContractProblem, ContractStatement, Group, check_schema, check_schema_for,
};

const MIGRATION_LOCK_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// One named source of migrations taking part in a merge.
#[derive(Debug, Clone, Copy)]
pub struct MigrationSet<'a> {
    /// Used in conflict errors, e.g. `cja`, `cja-passport`, `app`.
    pub name: &'a str,
    pub migrator: &'a Migrator,
}

fn describe(m: &Migration) -> String {
    format!("{} ({:?})", m.description, m.migration_type)
}

/// Merge cja's embedded migrations with `app`'s into one migrator.
///
/// Pure and synchronous: conflicts are rejected before any database contact.
/// See the module docs for the merge contract. Apps that use cja-passport call
/// `cja_passport::combined_migrator` instead.
///
/// # Errors
///
/// Same as [`merge_migrators`].
pub fn combined_migrator(app: &Migrator) -> crate::Result<Migrator> {
    combined_migrator_with(&[], app)
}

/// Merge cja's embedded migrations, the sets of other framework crates and
/// `app`'s, in that order, into one migrator.
///
/// For crates that ship migrations next to cja's (cja-passport) and wrap this
/// with their own embedded set.
///
/// # Errors
///
/// Same as [`merge_migrators`].
pub fn combined_migrator_with(
    framework: &[MigrationSet<'_>],
    app: &Migrator,
) -> crate::Result<Migrator> {
    let cja = sqlx::migrate!("./migrations");
    let mut sets = vec![MigrationSet {
        name: "cja",
        migrator: &cja,
    }];
    sets.extend_from_slice(framework);
    sets.push(MigrationSet {
        name: "app",
        migrator: app,
    });
    merge_migrators(&sets)
}

/// Merge explicit migration sets, in order, into one migrator.
///
/// [`combined_migrator`] is this with cja's embedded set first. The
/// `cja migrate` CLI passes the sets it read from the app's locked checkouts;
/// tests may pass fixtures. See the module docs for the merge contract.
///
/// # Errors
///
/// Returns an error for a non-default tracking table, `create_schemas`, two
/// forward (or two down) migrations from one set at one version, differing
/// copies of the same version, or a down migration with no forward.
pub fn merge_migrators(sets: &[MigrationSet<'_>]) -> crate::Result<Migrator> {
    // Version -> the supplying set's name and its entry.
    let mut forward: BTreeMap<i64, (&str, &Migration)> = BTreeMap::new();
    let mut down: BTreeMap<i64, (&str, &Migration)> = BTreeMap::new();

    for MigrationSet { name, migrator } in sets {
        if migrator.table_name != "_sqlx_migrations" {
            bail!(
                "{name} migrator uses tracking table {:?}; cja requires `_sqlx_migrations`",
                migrator.table_name
            );
        }
        if !migrator.create_schemas.is_empty() {
            bail!(
                "{name} migrator sets create_schemas, which cja's combined migrator does not support"
            );
        }

        let mut seen_forward: BTreeMap<i64, &Migration> = BTreeMap::new();
        let mut seen_down: BTreeMap<i64, &Migration> = BTreeMap::new();
        for m in migrator.iter() {
            let version = m.version;
            let (direction, seen, merged) = if m.migration_type.is_down_migration() {
                ("down", &mut seen_down, &mut down)
            } else {
                ("forward", &mut seen_forward, &mut forward)
            };
            if let Some(existing) = seen.insert(version, m) {
                bail!(
                    "two {direction} migrations at version {version} from the {name} migration \
                     set: {} and {}",
                    describe(existing),
                    describe(m),
                );
            }
            match merged.get(&version) {
                Some((first, existing)) if existing.checksum != m.checksum => bail!(
                    "migration version {version} conflicts: {first} has {} but {name} has {} with \
                     different SQL",
                    describe(existing),
                    describe(m),
                ),
                Some(_) => {}
                None => {
                    merged.insert(version, (name, m));
                }
            }
        }
    }

    if let Some(version) = down.keys().find(|v| !forward.contains_key(v)) {
        bail!("unpaired down migration at version {version}: no forward migration at that version");
    }

    let merged = forward
        .into_values()
        .chain(down.into_values())
        .map(|(_, m)| m.clone())
        .collect();
    let mut migrator = Migrator::with_migrations(merged);
    migrator.set_ignore_missing(true);
    Ok(migrator)
}

/// Declare a `pub static MIGRATOR` merging the invoking crate's
/// `sqlx::migrate!()` with cja's, for `#[sqlx::test(migrator = "crate::MIGRATOR")]`.
///
/// `combined_migrator!(NAME)` picks another static name. Reserved for tests:
/// boot paths pass the raw `sqlx::migrate!()` to [`connect_and_migrate`] /
/// [`migrate_all`] so conflicts surface as `Err` rather than a panic in a
/// static. The macro must live in a lib target. Apps that use cja-passport
/// declare `cja_passport::combined_migrator!()` instead.
#[macro_export]
macro_rules! combined_migrator {
    ($name:ident) => {
        /// Combined cja + app migrations for `#[sqlx::test(migrator = …)]`.
        pub static $name: ::std::sync::LazyLock<::sqlx::migrate::Migrator> =
            ::std::sync::LazyLock::new(|| {
                $crate::db::combined_migrator(&::sqlx::migrate!())
                    .expect("cja::combined_migrator!: app migrations conflict with cja's")
            });
    };
    () => {
        $crate::combined_migrator!(MIGRATOR);
    };
}

/// Apply cja's migrations and `app_migrator`'s as one merged set, under the
/// boot advisory lock. See the module docs.
///
/// Pass the RAW app migrator (`&sqlx::migrate!()`), not a combined one.
///
/// # Errors
///
/// Fails on merge conflicts, applied-checksum drift, a migration error, or a
/// failure to release the lock or close the migration connection. Also
/// refuses a transaction-mode pooler (a Neon `-pooler.` host, or a lock that
/// is not held by the pinned backend right after acquisition). The connection
/// is closed and the unlock attempted on every path; if a pooler moved the
/// session to another backend, that unlock is best effort and the lock can
/// stay on the backend that took it until the pooler recycles it.
pub async fn migrate_all(db_pool: &sqlx::PgPool, app_migrator: &Migrator) -> crate::Result<()> {
    let migrator = combined_migrator(app_migrator)?;
    migrate_all_with(db_pool, &migrator).await
}

/// Apply an already-merged migrator (see [`merge_migrators`]) under the boot
/// advisory lock. [`migrate_all`] is `combined_migrator` + this; the
/// `cja migrate run` CLI uses it with the locked cja revision's set. The lock
/// discipline lives only here.
///
/// # Errors
///
/// Same as [`migrate_all`] minus merge conflicts.
pub async fn migrate_all_with(db_pool: &sqlx::PgPool, migrator: &Migrator) -> crate::Result<()> {
    refuse_known_pooler(&db_pool.connect_options())?;

    let mut conn = db_pool.acquire().await?;
    conn.close_on_drop();

    let mut polls = 0_u32;
    let lock_pid = loop {
        let (acquired, pid): (Option<bool>, i32) =
            sqlx::query_as("SELECT pg_try_advisory_lock($1), pg_backend_pid()")
                .bind(MIGRATION_LOCK_ID)
                .fetch_one(&mut *conn)
                .await?;
        if acquired == Some(true) {
            break pid;
        }
        polls += 1;
        tracing::debug!(lock_id = MIGRATION_LOCK_ID, "migration lock held elsewhere");
        tokio::time::sleep(MIGRATION_LOCK_POLL_INTERVAL).await;
    };
    if polls > 0 {
        tracing::info!(polls, "waited for another instance's migration lock");
    }

    let migration_result: crate::Result<()> = async {
        verify_lock_owner(&mut conn, lock_pid).await?;
        preflight_applied_checksums(&mut conn, migrator).await?;
        log_pending(&mut conn, migrator).await;
        run_merged(&mut conn, migrator).await?;
        Ok(())
    }
    .await;

    let unlock_result: crate::Result<()> = async {
        let unlocked: Option<bool> = sqlx::query_scalar("SELECT pg_advisory_unlock($1)")
            .bind(MIGRATION_LOCK_ID)
            .fetch_one(&mut *conn)
            .await?;
        if unlocked != Some(true) {
            return Err(eyre!(
                "pg_advisory_unlock did not release the boot migration lock"
            ));
        }
        Ok(())
    }
    .await;

    let close_result = conn.close().await;

    migration_result.wrap_err("combined cja+app migration run failed")?;
    unlock_result.wrap_err("failed to release the boot migration advisory lock")?;
    close_result.wrap_err("failed to close the migration connection")?;
    tracing::info!("Migration lock unlocked");
    Ok(())
}

/// Connect a pool (max 5 connections) and run [`migrate_all`] on it.
///
/// Refuses a Neon pooled (`-pooler.`) URL before connecting, and
/// transaction-mode poolers in general via [`migrate_all`]; pass a direct
/// endpoint.
///
/// # Errors
///
/// Fails if the URL is invalid or a known pooler, the connection cannot be
/// made, or [`migrate_all`] fails.
pub async fn connect_and_migrate(
    database_url: &str,
    app_migrator: &Migrator,
) -> crate::Result<sqlx::PgPool> {
    let options: PgConnectOptions = database_url.parse().wrap_err("invalid database URL")?;
    refuse_known_pooler(&options)?;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect_with(options)
        .await
        .wrap_err("failed to connect to the database")?;
    migrate_all(&pool, app_migrator).await?;
    Ok(pool)
}

/// True for Neon pooled endpoint hosts (`ep-…-pooler.<region>.aws.neon.tech`).
fn is_neon_pooler_host(host: &str) -> bool {
    host.to_ascii_lowercase().contains("-pooler.")
}

/// Refuses before any database contact when the pool targets a known
/// transaction-mode pooler host.
fn refuse_known_pooler(options: &PgConnectOptions) -> crate::Result<()> {
    let host = options.get_host();
    if is_neon_pooler_host(host) {
        bail!(
            "refusing to migrate through Neon's pooled endpoint {host:?}: session advisory locks \
             do not survive transaction-mode poolers; use the direct endpoint (the host without \
             `-pooler`) for migrations (see docs/migrations.md §6)"
        );
    }
    Ok(())
}

/// Confirms in one statement that the pinned connection's backend is the one
/// that took the boot lock and that `pg_locks` shows it holding the lock.
/// An int8 advisory key is stored as `classid` (high 32 bits) / `objid` (low
/// 32 bits) with `objsubid = 1`. The `pid` filter is load-bearing: `pg_locks`
/// is cluster-wide.
const LOCK_OWNER_PROBE: &str = "SELECT pg_backend_pid() AS pid, \
     EXISTS ( \
       SELECT 1 FROM pg_locks \
       WHERE locktype = 'advisory' AND granted AND objsubid = 1 \
         AND pid = pg_backend_pid() \
         AND ((classid::bigint << 32) | objid::bigint) = $1 \
     ) AS held";

/// Confirms the pinned connection still owns the boot lock, before any DDL.
async fn verify_lock_owner(conn: &mut sqlx::PgConnection, lock_pid: i32) -> crate::Result<()> {
    let (pid, held): (i32, bool) = sqlx::query_as(LOCK_OWNER_PROBE)
        .bind(MIGRATION_LOCK_ID)
        .fetch_one(&mut *conn)
        .await?;
    if pid != lock_pid || !held {
        bail!(
            "refusing to migrate: the boot migration lock was taken on backend {lock_pid} but the \
             next statement ran on backend {pid} (lock visible: {held}); this looks like a \
             transaction-mode pooler (PgBouncer, Neon pooled endpoint). Session advisory locks do \
             not survive those; use the direct endpoint for migrations (see docs/migrations.md §6)"
        );
    }
    Ok(())
}

/// Runs the merged migrator on the held connection. Uses sqlx's doc-hidden
/// `run_direct` (what `run` calls after acquiring) because `Migrator::run`'s
/// `Acquire` bound trips the "not general enough" HRTB error and makes
/// `migrate_all`'s future non-`Send`, so callers could not spawn it. Re-verify
/// on sqlx bumps.
async fn run_merged(
    conn: &mut sqlx::PgConnection,
    migrator: &Migrator,
) -> Result<(), sqlx::migrate::MigrateError> {
    migrator.run_direct(None, conn, false).await
}

/// Compare every applied row whose version is a known forward version against
/// the merged set, so drift is refused before any pending DDL runs.
async fn preflight_applied_checksums(
    conn: &mut sqlx::PgConnection,
    migrator: &Migrator,
) -> crate::Result<()> {
    let applied =
        match sqlx::query_as::<_, (i64, Vec<u8>)>("SELECT version, checksum FROM _sqlx_migrations")
            .fetch_all(&mut *conn)
            .await
        {
            Ok(rows) => rows,
            Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("42P01") => Vec::new(),
            Err(e) => return Err(e.into()),
        };
    for (version, checksum) in applied {
        let known = migrator
            .iter()
            .find(|m| m.version == version && !m.migration_type.is_down_migration());
        if let Some(m) = known
            && m.checksum.as_ref() != checksum.as_slice()
        {
            bail!(
                "applied migration {version} ({}) has a different checksum than the merged set; \
                 refusing to run any pending migrations (see docs/migrations.md)",
                m.description
            );
        }
    }
    Ok(())
}

/// Best-effort info log of what is about to run.
async fn log_pending(conn: &mut sqlx::PgConnection, migrator: &Migrator) {
    let applied: Vec<i64> = sqlx::query_scalar("SELECT version FROM _sqlx_migrations")
        .fetch_all(&mut *conn)
        .await
        .unwrap_or_default();
    for m in migrator
        .iter()
        .filter(|m| !m.migration_type.is_down_migration() && !applied.contains(&m.version))
    {
        tracing::info!(version = m.version, description = %m.description, "applying migration");
    }
}

/// Run CJA's built-in database migrations.
///
/// This applies all framework migrations (jobs, crons, `cron_pauses`,
/// sessions, `dead_letter_jobs`)
/// using `SQLx`'s built-in advisory locking for safe concurrent startup.
///
/// Tolerates foreign rows in `_sqlx_migrations` (your app's own migrations,
/// or those of sibling crates like `cja-llm`), so this composes with
/// other migrators over the same table — see the module-level docs
/// ("The merged migrator").
///
/// Two protections are traded away for that tolerance: rows recorded by a
/// NEWER cja are also ignored, so booting an older binary against a database
/// migrated by a newer cja is no longer refused at boot (the older binary
/// simply leaves the newer rows alone); and a deleted cja migration (a
/// version recorded in the database whose file was removed from
/// `crates/cja/migrations/`) is no longer detected. Checksum verification for
/// versions both sides know still applies, so an edited copy of a cja
/// migration still fails loudly.
pub async fn run_migrations(db_pool: &sqlx::PgPool) -> crate::Result<()> {
    let mut migrator = sqlx::migrate!("./migrations");
    migrator.set_ignore_missing(true);
    migrator.run(db_pool).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use sqlx::SqlSafeStr as _;
    use sqlx::migrate::{Migration, MigrationType, Migrator};

    use sqlx::postgres::PgConnectOptions;

    use super::{
        MIGRATION_LOCK_ID, MigrationSet, combined_migrator, combined_migrator_with,
        is_neon_pooler_host, merge_migrators, refuse_known_pooler, verify_lock_owner,
    };

    const ADD_JOBS: i64 = 20_231_210_151_519;
    const ADD_CRONS: i64 = 20_240_228_040_146;

    fn mig(version: i64, kind: MigrationType, sql: &'static str) -> Migration {
        Migration::new(version, "AppCopy".into(), kind, sql.into_sql_str(), false)
    }

    fn forwards(m: &Migrator, version: i64) -> Vec<&Migration> {
        m.iter()
            .filter(|x| x.version == version && !x.migration_type.is_down_migration())
            .collect()
    }

    #[test]
    fn identical_copies_are_deduped() {
        let cja = sqlx::migrate!("./migrations");
        let merged = combined_migrator(&sqlx::migrate!("./migrations")).unwrap();
        assert_eq!(merged.iter().count(), cja.iter().count());
        assert_eq!(merged.iter().count(), 13);
        let fwd: Vec<i64> = merged
            .iter()
            .filter(|m| !m.migration_type.is_down_migration())
            .map(|m| m.version)
            .collect();
        assert_eq!(fwd.len(), 10);
        assert!(fwd.windows(2).all(|w| w[0] < w[1]));
        assert!(merged.ignore_missing);
    }

    #[test]
    fn edited_copy_is_rejected() {
        let app = Migrator::with_migrations(vec![mig(
            ADD_JOBS,
            MigrationType::Simple,
            "CREATE TABLE not_jobs (id INT);",
        )]);
        let err = combined_migrator(&app).unwrap_err().to_string();
        assert!(err.contains(&ADD_JOBS.to_string()), "{err}");
    }

    #[test]
    fn simple_forward_over_cjas_reversible_up_dedupes_on_equal_sql() {
        let app = Migrator::with_migrations(vec![mig(
            ADD_CRONS,
            MigrationType::Simple,
            include_str!("../migrations/20240228040146_AddCrons.up.sql"),
        )]);
        let merged = combined_migrator(&app).unwrap();
        let fwd = forwards(&merged, ADD_CRONS);
        assert_eq!(fwd.len(), 1);
        assert_eq!(fwd[0].migration_type, MigrationType::ReversibleUp);
        assert_eq!(merged.iter().filter(|m| m.version == ADD_CRONS).count(), 2);
    }

    #[test]
    fn simple_forward_over_cjas_reversible_up_conflicts_on_unequal_sql() {
        let app = Migrator::with_migrations(vec![mig(
            ADD_CRONS,
            MigrationType::Simple,
            "CREATE TABLE other (id INT);",
        )]);
        let err = combined_migrator(&app).unwrap_err().to_string();
        assert!(err.contains("conflicts"), "{err}");
        assert!(err.contains(&ADD_CRONS.to_string()), "{err}");
    }

    #[test]
    fn reversible_down_conflicts_and_dedupes_separately() {
        let same = Migrator::with_migrations(vec![mig(
            ADD_CRONS,
            MigrationType::ReversibleDown,
            include_str!("../migrations/20240228040146_AddCrons.down.sql"),
        )]);
        let merged = combined_migrator(&same).unwrap();
        assert_eq!(merged.iter().filter(|m| m.version == ADD_CRONS).count(), 2);

        let different = Migrator::with_migrations(vec![mig(
            ADD_CRONS,
            MigrationType::ReversibleDown,
            "DROP TABLE nothing;",
        )]);
        assert!(combined_migrator(&different).is_err());
    }

    #[test]
    fn unpaired_down_is_rejected() {
        let app = Migrator::with_migrations(vec![mig(
            20_990_101_000_000,
            MigrationType::ReversibleDown,
            "DROP TABLE x;",
        )]);
        let err = combined_migrator(&app).unwrap_err().to_string();
        assert!(err.contains("unpaired"), "{err}");
    }

    #[test]
    fn same_side_duplicate_forwards_are_rejected() {
        let app = Migrator::with_migrations(vec![
            mig(20_990_101_000_000, MigrationType::Simple, "SELECT 1;"),
            mig(20_990_101_000_000, MigrationType::ReversibleUp, "SELECT 1;"),
        ]);
        let err = combined_migrator(&app).unwrap_err().to_string();
        assert!(err.contains("two forward migrations"), "{err}");
    }

    fn set<'a>(name: &'a str, migrator: &'a Migrator) -> MigrationSet<'a> {
        MigrationSet { name, migrator }
    }

    #[test]
    fn identical_version_in_three_sets_keeps_the_first_sets_entry() {
        let named = |description: &'static str| {
            Migrator::with_migrations(vec![Migration::new(
                7,
                description.into(),
                MigrationType::Simple,
                "SELECT 7;".into_sql_str(),
                false,
            )])
        };
        let (one, two, three) = (named("one"), named("two"), named("three"));
        let merged =
            merge_migrators(&[set("cja", &one), set("mid", &two), set("app", &three)]).unwrap();
        let descriptions: Vec<&str> = merged.iter().map(|m| m.description.as_ref()).collect();
        assert_eq!(descriptions, ["one"]);
    }

    #[test]
    fn conflict_between_later_sets_names_both_sets_and_the_version() {
        let mid = Migrator::with_migrations(vec![mig(77, MigrationType::Simple, "SELECT 1;")]);
        let app = Migrator::with_migrations(vec![mig(77, MigrationType::Simple, "SELECT 2;")]);
        let err = combined_migrator_with(&[set("mid-crate", &mid)], &app)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("migration version 77 conflicts: mid-crate has"),
            "{err}"
        );
        assert!(err.contains("but app has"), "{err}");
        assert!(!err.contains("cja has"), "{err}");
    }

    #[test]
    fn app_down_for_a_framework_forward_is_accepted() {
        let mid = Migrator::with_migrations(vec![mig(77, MigrationType::Simple, "SELECT 1;")]);
        let app =
            Migrator::with_migrations(vec![mig(77, MigrationType::ReversibleDown, "SELECT 2;")]);
        let merged = combined_migrator_with(&[set("mid-crate", &mid)], &app).unwrap();
        let kinds: Vec<MigrationType> = merged
            .iter()
            .filter(|m| m.version == 77)
            .map(|m| m.migration_type)
            .collect();
        assert_eq!(
            kinds,
            [MigrationType::Simple, MigrationType::ReversibleDown]
        );
    }

    #[test]
    fn duplicate_forward_in_a_middle_set_names_that_set() {
        let mid = Migrator::with_migrations(vec![
            mig(77, MigrationType::Simple, "SELECT 1;"),
            mig(77, MigrationType::ReversibleUp, "SELECT 1;"),
        ]);
        let app = Migrator::with_migrations(vec![]);
        let err = combined_migrator_with(&[set("mid-crate", &mid)], &app)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("two forward migrations at version 77 from the mid-crate migration set"),
            "{err}"
        );
    }

    #[test]
    fn app_versions_sort_into_one_ordering() {
        let app = Migrator::with_migrations(vec![
            mig(20_200_101_000_000, MigrationType::Simple, "SELECT 1;"),
            mig(20_260_801_000_000, MigrationType::Simple, "SELECT 2;"),
            mig(20_990_101_000_000, MigrationType::Simple, "SELECT 3;"),
        ]);
        let merged = combined_migrator(&app).unwrap();
        let versions: Vec<i64> = merged.iter().map(|m| m.version).collect();
        assert_eq!(versions.len(), 16);
        assert!(versions.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(versions[0], 20_200_101_000_000);
        assert_eq!(*versions.last().unwrap(), 20_990_101_000_000);
        let between = versions
            .iter()
            .position(|v| *v == 20_260_801_000_000)
            .unwrap();
        assert!(between > 0 && between < versions.len() - 1);
    }

    #[test]
    fn custom_tracking_table_is_rejected() {
        let mut app = Migrator::with_migrations(vec![]);
        app.dangerous_set_table_name("other");
        let err = combined_migrator(&app).unwrap_err().to_string();
        assert!(err.contains("tracking table"), "{err}");
    }

    #[test]
    fn create_schemas_is_rejected() {
        let mut app = Migrator::with_migrations(vec![]);
        app.create_schema("extra");
        assert!(combined_migrator(&app).is_err());
    }

    static COMBINED: LazyLock<Migrator> = LazyLock::new(|| {
        combined_migrator(&sqlx::migrate!("./tests/fixtures/app_migrations")).unwrap()
    });

    #[sqlx::test(migrator = "COMBINED")]
    async fn sqlx_test_harness_accepts_the_combined_migrator(pool: sqlx::PgPool) {
        for table in ["public.jobs", "public.scaffold_things"] {
            let found: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
                .bind(table)
                .fetch_one(&pool)
                .await
                .unwrap();
            assert!(found.is_some(), "{table} missing");
        }
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 11);
    }

    #[test]
    fn neon_pooler_hosts_are_detected() {
        for host in [
            "ep-cool-darkness-123456-pooler.us-east-2.aws.neon.tech",
            "EP-X-POOLER.C-2.US-EAST-1.AWS.NEON.TECH",
        ] {
            assert!(is_neon_pooler_host(host), "{host} should be a pooler");
        }
        for host in [
            "ep-cool-darkness-123456.us-east-2.aws.neon.tech",
            "localhost",
            "127.0.0.1",
            "db.example.com",
            "pooler.internal",
        ] {
            assert!(!is_neon_pooler_host(host), "{host} should be direct");
        }
    }

    #[test]
    fn refuse_known_pooler_names_the_fix() {
        let pooled: PgConnectOptions = "postgres://u:p@ep-x-pooler.us-east-2.aws.neon.tech/db"
            .parse()
            .unwrap();
        let err = format!("{:#}", refuse_known_pooler(&pooled).unwrap_err());
        assert!(err.contains("use the direct endpoint"), "{err}");
        assert!(err.contains("transaction-mode pooler"), "{err}");
        assert!(err.contains("ep-x-pooler.us-east-2.aws.neon.tech"), "{err}");

        let direct: PgConnectOptions = "postgres://u:p@ep-x.us-east-2.aws.neon.tech/db"
            .parse()
            .unwrap();
        assert!(refuse_known_pooler(&direct).is_ok());
    }

    #[sqlx::test(migrations = false)]
    async fn verify_lock_owner_detects_a_foreign_backend(pool: sqlx::PgPool) {
        let mut a = pool.acquire().await.unwrap();
        let (locked, pid_a): (Option<bool>, i32) =
            sqlx::query_as("SELECT pg_try_advisory_lock($1), pg_backend_pid()")
                .bind(MIGRATION_LOCK_ID)
                .fetch_one(&mut *a)
                .await
                .unwrap();
        assert_eq!(locked, Some(true));

        let mut b = pool.acquire().await.unwrap();
        let pid_b: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *b)
            .await
            .unwrap();
        assert_ne!(pid_a, pid_b);

        // Wrong backend, and that backend does not hold the lock.
        let err = format!("{:#}", verify_lock_owner(&mut b, pid_a).await.unwrap_err());
        assert!(err.contains("use the direct endpoint"), "{err}");
        assert!(err.contains("lock visible: false"), "{err}");
        // Right pid, but the lock is not held by it (a pid-only check would pass).
        let err = format!("{:#}", verify_lock_owner(&mut b, pid_b).await.unwrap_err());
        assert!(err.contains("use the direct endpoint"), "{err}");
        assert!(err.contains("lock visible: false"), "{err}");
        // The owner passes.
        verify_lock_owner(&mut a, pid_a).await.unwrap();
        // Lock held, but the recorded pid differs.
        let err = format!(
            "{:#}",
            verify_lock_owner(&mut a, pid_a + 1).await.unwrap_err()
        );
        assert!(err.contains("use the direct endpoint"), "{err}");
        assert!(err.contains("lock visible: true"), "{err}");

        let unlocked: Option<bool> = sqlx::query_scalar("SELECT pg_advisory_unlock($1)")
            .bind(MIGRATION_LOCK_ID)
            .fetch_one(&mut *a)
            .await
            .unwrap();
        assert_eq!(unlocked, Some(true));
        drop(b);
        drop(a);
    }
}
