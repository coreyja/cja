//! `cja migrate run|status`: the dev/CI surface for the merged migrator.
//!
//! Both commands merge the migrations of the cja revision the app is LOCKED
//! to (read from disk, never the CLI's own copy) with the app's own, through
//! the same `cja::db` functions an app's boot path uses. Crates such as
//! cja-passport join the merge when the app enables their `migrations` feature.

use std::collections::BTreeSet;
use std::future::Future;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use cja::db::{self, ContractError, MigrationSet};
use cja::sqlx::migrate::Migrator;
use cja::sqlx::postgres::PgPoolOptions;
use cja::sqlx::{self, PgPool};

use crate::locked::{LockedCja, LockedFrameworkCrate, locate_for_migrate};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Run,
    Status,
}

#[derive(Debug, Default, Clone)]
pub struct Args {
    pub database_url: Option<String>,
    pub source: Option<PathBuf>,
    pub manifest_path: Option<PathBuf>,
}

struct Prepared {
    locked: LockedCja,
    framework: Vec<LockedFrameworkCrate>,
    merged: Migrator,
    database_url: String,
}

/// Run the subcommand; returns the process exit code
/// (`run`: 0 ok, 1 execution failure, 2 configuration error;
/// `status`: 0 clean, 1 dirty/drift/contract failure/unverified, 2 configuration).
pub fn execute(mode: Mode, args: &Args) -> i32 {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("error: could not start the async runtime: {error}");
            return 2;
        }
    };
    runtime.block_on(async {
        let prepared = match prepare(args).await {
            Ok(prepared) => prepared,
            Err(error) => {
                eprintln!("error: {error:#}");
                return 2;
            }
        };
        print_provenance(&prepared.locked, &prepared.framework);
        let result = match mode {
            Mode::Run => run(&prepared).await,
            Mode::Status => status(&prepared).await,
        };
        match result {
            Ok(code) => code,
            Err(error) => {
                eprintln!("error: {error:#}");
                1
            }
        }
    })
}

fn print_provenance(locked: &LockedCja, framework: &[LockedFrameworkCrate]) {
    println!("locked cja: {}", locked.package_id);
    println!("  path: {}", locked.dir.display());
    println!(
        "  version: {} (source: {})",
        locked.version,
        locked.source.as_deref().unwrap_or("path")
    );
    println!("  this CLI links cja {}", db::CJA_VERSION);
    let mut not_included = BTreeSet::new();
    for krate in framework {
        let name = krate.name;
        if krate.included {
            println!("locked {name}: {}", krate.package_id);
            println!("  path: {}", krate.dir.display());
            println!(
                "  version: {} (source: {})",
                krate.version,
                krate.source.as_deref().unwrap_or("path")
            );
        } else if not_included.insert(name) {
            println!(
                "{name}: in the dependency graph, migrations not included (add the \"migrations\" \
                 feature to the app's own {name} dependency to include them)"
            );
        }
    }
}

async fn prepare(args: &Args) -> Result<Prepared> {
    let (locked, framework) = locate_for_migrate(args.manifest_path.as_deref())?;
    let source = app_source(&locked.app_base, args.source.as_deref())?;

    let cja_set = load_locked_set("cja", &locked.dir).await?;
    let mut framework_sets = Vec::new();
    for krate in framework.iter().filter(|krate| krate.included) {
        framework_sets.push((krate.name, load_locked_set(krate.name, &krate.dir).await?));
    }
    let app_set = load_app_set(source.as_deref(), &locked.app_base).await?;

    let set = |name, migrator| MigrationSet { name, migrator };
    let mut sets = vec![set("cja", &cja_set)];
    sets.extend(framework_sets.iter().map(|(name, m)| set(name, m)));
    sets.push(set("app", &app_set));
    let merged = db::merge_migrators(&sets)
        .map_err(|error| anyhow::anyhow!("{error:?}"))
        .context("could not merge the framework's migrations with the app's")?;

    let database_url = match args.database_url.clone() {
        Some(url) => url,
        None => std::env::var("DATABASE_URL")
            .context("no database: pass --database-url or set DATABASE_URL")?,
    };
    Ok(Prepared {
        locked,
        framework,
        merged,
        database_url,
    })
}

/// The migrations a locked crate ships, read from its checkout.
async fn load_locked_set(name: &str, crate_dir: &Path) -> Result<Migrator> {
    let dir = crate_dir.join("migrations");
    Migrator::new(dir.as_path())
        .await
        .with_context(|| format!("could not load {name}'s migrations from {}", dir.display()))
}

/// Both configured paths and `--source` must exist. Only the implicit
/// default `<app_base>/migrations` may be absent (hand-rolled apps).
async fn load_app_set(source: Option<&Path>, app_base: &Path) -> Result<Migrator> {
    let (path, explicit) = match source {
        Some(path) => (
            std::path::absolute(path)
                .with_context(|| format!("invalid --source {}", path.display()))?,
            true,
        ),
        None => (app_base.join("migrations"), false),
    };
    match std::fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound && !explicit => {
            return Ok(Migrator::with_migrations(Vec::new()));
        }
        Err(error) => bail!(
            "cannot read the migrations source {}: {error}",
            path.display()
        ),
    }
    let metadata = std::fs::metadata(&path)
        .with_context(|| format!("cannot read the migrations source {}", path.display()))?;
    if !metadata.is_dir() {
        bail!(
            "the migrations source {} is not a directory",
            path.display()
        );
    }
    Migrator::new(path.as_path()).await.with_context(|| {
        format!(
            "could not load the app's migrations from {}",
            path.display()
        )
    })
}

/// Unlike `sqlx::migrate!()`, the runtime loader ignores `sqlx.toml`. Check
/// boot's ledger and checksum constraints even when the caller overrides the path.
fn app_source(app_base: &Path, source: Option<&Path>) -> Result<Option<PathBuf>> {
    let source = source.map(Path::to_owned);
    let path = app_base.join("sqlx.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(source),
        Err(error) => bail!("cannot read {}: {error}", path.display()),
    };
    let table: toml::Table =
        toml::from_str(&text).with_context(|| format!("cannot parse {}", path.display()))?;
    let Some(migrate) = table.get("migrate") else {
        return Ok(source);
    };
    let migrate = migrate
        .as_table()
        .with_context(|| format!("{}: expected a [migrate] table", path.display()))?;
    if let Some(name) = migrate.get("table-name")
        && name.as_str() != Some("_sqlx_migrations")
    {
        bail!(
            "{} sets migrate.table-name to {name}, but cja requires `_sqlx_migrations`",
            path.display()
        );
    }
    if let Some(schemas) = migrate.get("create-schemas")
        && schemas.as_array().map(Vec::len) != Some(0)
    {
        bail!(
            "{}: cja does not support migrate.create-schemas = {schemas}",
            path.display()
        );
    }
    if migrate.contains_key("ignored-chars") {
        bail!(
            "{} sets `migrate.ignored-chars`, which `cja migrate` does not support (checksums \
             would differ from the app's boot path); use the app's boot path instead",
            path.display()
        );
    }
    if let Some(dir) = migrate.get("migrations-dir") {
        let dir = Path::new(
            dir.as_str()
                .context("migrate.migrations-dir must be a string")?,
        );
        if source.is_some() {
            return Ok(source);
        }
        // Match SQLx's macro path resolution against CARGO_MANIFEST_DIR.
        if dir.is_absolute()
            || dir
                .parent()
                .is_none_or(|parent| parent.as_os_str().is_empty())
        {
            bail!(
                "{}: migrate.migrations-dir `{}` must be package-relative (e.g. './ddl'). Pass --source to override it",
                path.display(),
                dir.display()
            );
        }
        return Ok(Some(app_base.join(dir)));
    }
    Ok(source)
}

async fn connect(url: &str) -> Result<PgPool> {
    // A direct endpoint, like boot: `migrate_all_with` refuses transaction-mode
    // poolers before taking the lock (this eager connect itself is not guarded,
    // and `status` shares it).
    PgPoolOptions::new()
        .max_connections(5)
        .connect(url)
        .await
        .context("failed to connect to the database")
}

async fn run(prepared: &Prepared) -> Result<i32> {
    tracing_subscriber::fmt()
        .with_target(false)
        .with_writer(std::io::stdout)
        .with_max_level(tracing_subscriber::filter::LevelFilter::INFO)
        .init();
    let pool = connect(&prepared.database_url).await?;
    db::migrate_all_with(&pool, &prepared.merged)
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    println!("migrations are up to date");
    Ok(0)
}

/// One ledger row: version, checksum, success.
type LedgerRow = (i64, Vec<u8>, bool);

#[derive(Debug, Default, PartialEq, Eq)]
struct LedgerReport {
    pending: Vec<(i64, String)>,
    applied: usize,
    drifted: Vec<(i64, String)>,
    dirty: Vec<i64>,
    siblings: usize,
}

/// Pure ledger analysis. Every failed row is dirty (sqlx refuses to run at all
/// with any), known versions are compared by checksum, and successful rows of
/// unknown versions are unrelated sibling rows.
fn analyze(merged: &Migrator, rows: &[LedgerRow]) -> LedgerReport {
    let mut report = LedgerReport::default();
    let forward = || {
        merged
            .iter()
            .filter(|m| !m.migration_type.is_down_migration())
    };
    for (version, checksum, success) in rows {
        if !success {
            report.dirty.push(*version);
        }
        match forward().find(|m| m.version == *version) {
            Some(m) if m.checksum.as_ref() != checksum.as_slice() => {
                report.drifted.push((*version, m.description.to_string()));
            }
            Some(_) if *success => report.applied += 1,
            None if *success => report.siblings += 1,
            _ => {}
        }
    }
    for m in forward() {
        if !rows.iter().any(|(version, _, _)| *version == m.version) {
            report.pending.push((m.version, m.description.to_string()));
        }
    }
    report
}

async fn read_ledger(pool: &PgPool) -> Result<Vec<LedgerRow>> {
    let mut conn = pool
        .acquire()
        .await
        .context("could not acquire a connection")?;
    match sqlx::query_as::<_, LedgerRow>(
        "SELECT version, checksum, success FROM _sqlx_migrations ORDER BY version",
    )
    .fetch_all(&mut *conn)
    .await
    {
        Ok(rows) => Ok(rows),
        Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("42P01") => Ok(Vec::new()),
        Err(error) => Err(error).context("could not read _sqlx_migrations"),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ContractReport {
    Ok,
    Failed(String),
    Unverified(String),
}

/// Decide whether the locked cja's contract is byte-identical to the one this
/// CLI links, and only then run `check`. Any other outcome never touches the
/// database with the CLI's own contract.
async fn contract_report<F, Fut>(
    locked_source: std::result::Result<Vec<u8>, String>,
    linked: &[u8],
    check: F,
) -> ContractReport
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = std::result::Result<(), ContractError>>,
{
    match locked_source {
        Err(reason) => ContractReport::Unverified(format!(
            "could not read the locked cja's contract source ({reason})"
        )),
        Ok(bytes) if bytes != linked => ContractReport::Unverified(
            "the locked cja's contract differs from the one this CLI was built with".to_owned(),
        ),
        Ok(_) => match check().await {
            Ok(()) => ContractReport::Ok,
            Err(error @ ContractError::Mismatch(_)) => ContractReport::Failed(error.to_string()),
            Err(ContractError::Unverified(error)) => {
                ContractReport::Unverified(format!("the check could not complete: {error}"))
            }
        },
    }
}

async fn status(prepared: &Prepared) -> Result<i32> {
    let pool = connect(&prepared.database_url).await?;
    let rows = read_ledger(&pool).await?;
    let report = analyze(&prepared.merged, &rows);

    println!("migrations:");
    println!("  applied: {}", report.applied);
    println!("  pending: {}", report.pending.len());
    for (version, description) in &report.pending {
        println!("    {version} {description}");
    }
    println!("  unrelated (sibling) rows ignored: {}", report.siblings);
    println!("  checksum drift: {}", report.drifted.len());
    for (version, description) in &report.drifted {
        println!("    {version} {description}: applied checksum differs from the merged set");
    }
    println!("  dirty (failed) rows: {}", report.dirty.len());
    for version in &report.dirty {
        println!("    {version}: recorded as failed; sqlx refuses to run until it is repaired");
    }

    let locked_source = std::fs::read(prepared.locked.dir.join("src/contract.rs"))
        .map_err(|error| error.to_string());
    let contract = contract_report(locked_source, db::CONTRACT_SOURCE, || {
        db::check_schema(&pool)
    })
    .await;
    pool.close().await;

    match &contract {
        ContractReport::Ok => println!("schema contract: OK"),
        ContractReport::Failed(problems) => {
            println!("schema contract: FAILED\n{problems}");
        }
        ContractReport::Unverified(reason) => {
            println!(
                "schema contract: unverified: {reason}. Run the app's own contract test \
                 (`cja::db::check_schema` in a `#[sqlx::test]`), which compiles against the \
                 locked cja."
            );
        }
    }

    let clean =
        report.drifted.is_empty() && report.dirty.is_empty() && contract == ContractReport::Ok;
    Ok(i32::from(!clean))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use cja::sqlx::SqlSafeStr as _;
    use cja::sqlx::migrate::{Migration, MigrationType};

    use super::*;

    fn merged() -> Migrator {
        let mig = |version, sql: &'static str| {
            Migration::new(
                version,
                "Fixture".into(),
                MigrationType::Simple,
                sql.into_sql_str(),
                false,
            )
        };
        Migrator::with_migrations(vec![
            mig(1, "SELECT 1"),
            mig(2, "SELECT 2"),
            mig(3, "SELECT 3"),
        ])
    }

    fn checksum_of(m: &Migrator, version: i64) -> Vec<u8> {
        m.iter()
            .find(|x| x.version == version)
            .unwrap()
            .checksum
            .to_vec()
    }

    #[test]
    fn analyze_separates_every_category_with_distinct_counts() {
        let m = merged();
        let rows = vec![
            (1, checksum_of(&m, 1), true),
            (2, vec![0], true),
            (99, vec![0], true),
            (98, vec![0], true),
            (97, vec![0], false),
        ];
        let report = analyze(&m, &rows);
        assert_eq!(report.applied, 1);
        assert_eq!(report.drifted, vec![(2, "Fixture".to_owned())]);
        assert_eq!(report.siblings, 2);
        assert_eq!(report.dirty, vec![97]);
        assert_eq!(report.pending, vec![(3, "Fixture".to_owned())]);
    }

    #[test]
    fn known_failed_version_also_reports_drift() {
        let report = analyze(&merged(), &[(1, vec![0], false)]);
        assert_eq!(report.dirty, vec![1]);
        assert_eq!(report.drifted, vec![(1, "Fixture".to_owned())]);
        assert_eq!(report.applied, 0);
        assert_eq!(report.siblings, 0);
        assert!(report.pending.iter().all(|(v, _)| *v != 1));
    }

    #[test]
    fn a_failed_row_of_a_known_version_is_dirty_not_pending() {
        let m = merged();
        let report = analyze(&m, &[(1, checksum_of(&m, 1), false)]);
        assert_eq!(report.dirty, vec![1]);
        assert!(report.pending.iter().all(|(v, _)| *v != 1));
        assert_eq!(report.applied, 0);
    }

    #[test]
    fn empty_ledger_has_every_forward_migration_pending() {
        let report = analyze(&merged(), &[]);
        assert_eq!(report.pending.len(), 3);
        assert_eq!(report.applied, 0);
    }

    #[tokio::test]
    async fn identical_contract_bytes_run_the_check_once() {
        let calls = AtomicUsize::new(0);
        let report = contract_report(Ok(b"same".to_vec()), b"same", || {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Ok(()) }
        })
        .await;
        assert_eq!(report, ContractReport::Ok);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn different_or_missing_contract_never_runs_the_check() {
        let calls = AtomicUsize::new(0);
        let count = || {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Ok(()) }
        };
        let different = contract_report(Ok(b"other".to_vec()), b"same", count).await;
        assert!(matches!(different, ContractReport::Unverified(_)));
        let missing = contract_report(Err("no such file".to_owned()), b"same", count).await;
        let ContractReport::Unverified(reason) = missing else {
            panic!("expected unverified");
        };
        assert!(reason.contains("no such file"));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn check_outcomes_map_to_report_variants() {
        let failed = contract_report(Ok(b"x".to_vec()), b"x", || async {
            Err(ContractError::Mismatch(vec![db::ContractProblem {
                statement: "jobs.claim",
                problem: "column error_count does not exist".to_owned(),
            }]))
        })
        .await;
        let ContractReport::Failed(text) = failed else {
            panic!("expected failed");
        };
        assert!(text.contains("jobs.claim"));

        let unverified = contract_report(Ok(b"x".to_vec()), b"x", || async {
            Err(ContractError::Unverified(sqlx::Error::PoolClosed))
        })
        .await;
        assert!(matches!(unverified, ContractReport::Unverified(_)));
    }
}
