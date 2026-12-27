//! `cja migrate run|status` against scratch databases and fixture workspaces.
//!
//! Fixtures are offline-buildable: a stub package named `cja` (path
//! dependency, no deps) stands in for the app's locked cja, plus fixture app
//! packages with a `Cargo.lock` from `cargo generate-lockfile --offline`.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use cja::db::MIGRATION_LOCK_ID;
use cja::sqlx::{ConnectOptions as _, PgPool};
use tempfile::TempDir;

type Ledger = Vec<(i64, String, Vec<u8>, bool)>;

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn cja_crate_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../cja")
}

/// A stub `cja` package with the given version and migration files.
fn stub(root: &Path, dir: &str, version: &str, migrations: &[(&str, &str)]) -> PathBuf {
    let path = root.join(dir);
    write(
        &path.join("Cargo.toml"),
        &format!("[package]\nname = \"cja\"\nversion = \"{version}\"\nedition = \"2021\"\n"),
    );
    write(&path.join("src/lib.rs"), "");
    fs::create_dir_all(path.join("migrations")).unwrap();
    for (name, sql) in migrations {
        write(&path.join("migrations").join(name), sql);
    }
    path
}

/// A stub byte-identical to the real cja where it matters: its migrations and
/// contract source, at the linked version.
fn full_stub(root: &Path, dir: &str) -> PathBuf {
    full_stub_at_version(root, dir, cja::db::CJA_VERSION)
}

fn full_stub_at_version(root: &Path, dir: &str, version: &str) -> PathBuf {
    let path = stub(root, dir, version, &[]);
    for entry in fs::read_dir(cja_crate_dir().join("migrations")).unwrap() {
        let entry = entry.unwrap();
        fs::copy(
            entry.path(),
            path.join("migrations").join(entry.file_name()),
        )
        .unwrap();
    }
    fs::copy(
        cja_crate_dir().join("src/contract.rs"),
        path.join("src/contract.rs"),
    )
    .unwrap();
    path
}

fn app_package(dir: &Path, name: &str, stub_rel: &str) {
    write(
        &dir.join("Cargo.toml"),
        &format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\ncja = {{ path = \"{stub_rel}\" }}\n"
        ),
    );
    write(&dir.join("src/lib.rs"), "");
}

fn lock(dir: &Path) {
    let status = std::process::Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(status.success());
}

/// One app package at `<root>/app` using `<root>/cja-stub`, locked.
fn single_app(root: &Path, stub_dir: &Path) -> PathBuf {
    assert_eq!(stub_dir, root.join("cja-stub"));
    let app = root.join("app");
    app_package(&app, "fixture-app", "../cja-stub");
    lock(&app);
    app
}

async fn scratch() -> (PgPool, cja::testing::test_db::TestDatabaseGuard, String) {
    let (pool, guard) = cja::testing::test_db::create_test_database("cja_cli_")
        .await
        .unwrap();
    let url = pool.connect_options().to_url_lossy().to_string();
    (pool, guard, url)
}

fn cli_command(dir: &Path, url: &str, args: &[&str]) -> assert_cmd::Command {
    let mut command = assert_cmd::Command::cargo_bin("cja").unwrap();
    command.current_dir(dir).env("DATABASE_URL", url).args(args);
    command
}

fn cli(dir: &Path, url: &str, args: &[&str]) -> Output {
    cli_command(dir, url, args).output().unwrap()
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn all(o: &Output) -> String {
    format!("{}\n{}", out(o), err(o))
}

fn assert_contract(output: &Output, expected: &str) {
    let text = out(output);
    let verdicts: Vec<_> = text
        .lines()
        .filter_map(|line| line.trim().strip_prefix("schema contract: "))
        .map(|line| {
            if line.starts_with("unverified: ") {
                "unverified"
            } else {
                line
            }
        })
        .collect();
    assert_eq!(verdicts, [expected], "{text}");
    assert!(!err(output).contains("schema contract:"), "{}", all(output));
}

async fn ledger(pool: &PgPool) -> Ledger {
    let exists: Option<String> =
        cja::sqlx::query_scalar("SELECT to_regclass('public._sqlx_migrations')::text")
            .fetch_one(pool)
            .await
            .unwrap();
    if exists.is_none() {
        return Vec::new();
    }
    cja::sqlx::query_as(
        "SELECT version, description, checksum, success FROM _sqlx_migrations ORDER BY version",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn table_exists(pool: &PgPool, name: &str) -> bool {
    let found: Option<String> = cja::sqlx::query_scalar("SELECT to_regclass($1)::text")
        .bind(format!("public.{name}"))
        .fetch_one(pool)
        .await
        .unwrap();
    found.is_some()
}

#[tokio::test(flavor = "multi_thread")]
async fn run_uses_the_locked_cja_migrations_not_the_clis_own() {
    let (pool, _guard, url) = scratch().await;
    let tmp = TempDir::new().unwrap();
    let stub_dir = stub(
        tmp.path(),
        "cja-stub",
        "9.9.1",
        &[(
            "20269999000000_FixtureLocked.sql",
            "CREATE TABLE fixture_locked (id int);",
        )],
    );
    let app = single_app(tmp.path(), &stub_dir);

    let output = cli(&app, &url, &["migrate", "run"]);
    assert!(output.status.success(), "{}", all(&output));
    assert!(out(&output).contains("version: 9.9.1"), "{}", out(&output));
    assert!(table_exists(&pool, "fixture_locked").await);
    assert!(
        !table_exists(&pool, "jobs").await,
        "the CLI's own cja set must not apply"
    );
    let versions: Vec<i64> = ledger(&pool).await.iter().map(|r| r.0).collect();
    assert_eq!(versions, vec![20_269_999_000_000]);
}

#[tokio::test(flavor = "multi_thread")]
async fn workspace_with_one_shared_cja_runs_from_the_virtual_root() {
    let tmp = TempDir::new().unwrap();
    stub(
        tmp.path(),
        "cja-stub",
        "9.9.1",
        &[(
            "20269999000000_FixtureLocked.sql",
            "CREATE TABLE fixture_locked (id int);",
        )],
    );
    let ws = tmp.path().join("ws");
    write(
        &ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n",
    );
    app_package(&ws.join("a"), "member-a", "../../cja-stub");
    app_package(&ws.join("b"), "member-b", "../../cja-stub");
    lock(&ws);

    write(
        &ws.join("migrations/20271108000001_Root.sql"),
        "CREATE TABLE root_marker (id int);",
    );
    write(
        &ws.join("a/migrations/20271108000002_Member.sql"),
        "CREATE TABLE member_marker (id int);",
    );
    write(
        &ws.join("override/20271108000003_Override.sql"),
        "CREATE TABLE override_marker (id int);",
    );

    let cases: &[(&[&str], &str)] = &[
        (&["migrate", "run"], "root_marker"),
        (
            &["migrate", "run", "--manifest-path", "a/Cargo.toml"],
            "member_marker",
        ),
        (
            &[
                "migrate",
                "run",
                "--manifest-path",
                "a/Cargo.toml",
                "--source",
                "override",
            ],
            "override_marker",
        ),
    ];
    for &(args, expected) in cases {
        let (pool, _guard, url) = scratch().await;
        let output = cli(&ws, &url, args);
        assert!(output.status.success(), "{}", all(&output));
        assert!(table_exists(&pool, "fixture_locked").await);
        for marker in ["root_marker", "member_marker", "override_marker"] {
            assert_eq!(
                table_exists(&pool, marker).await,
                marker == expected,
                "{args:?} {marker}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn two_distinct_cja_revisions_are_ambiguous_until_a_member_is_selected() {
    let (pool, _guard, url) = scratch().await;
    let tmp = TempDir::new().unwrap();
    stub(
        tmp.path(),
        "cja-stub-a",
        "1.0.0",
        &[("20269999000001_FromA.sql", "CREATE TABLE from_a (id int);")],
    );
    stub(
        tmp.path(),
        "cja-stub-b",
        "2.0.0",
        &[("20269999000002_FromB.sql", "CREATE TABLE from_b (id int);")],
    );
    let ws = tmp.path().join("ws");
    write(
        &ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n",
    );
    app_package(&ws.join("a"), "member-a", "../../cja-stub-a");
    app_package(&ws.join("b"), "member-b", "../../cja-stub-b");
    lock(&ws);

    let output = cli(&ws, &url, &["migrate", "run"]);
    assert_eq!(output.status.code(), Some(2), "{}", all(&output));
    let text = err(&output);
    assert!(text.contains("more than one cja revision"), "{text}");
    assert!(text.contains("cja-stub-a"), "{text}");
    assert!(text.contains("cja-stub-b"), "{text}");
    assert!(text.contains("--manifest-path"), "{text}");
    assert_eq!(
        ledger(&pool).await,
        Ledger::new(),
        "nothing may run when ambiguous"
    );

    let sync = cli(&ws, &url, &["sync-migrations", "--dry-run"]);
    assert!(!sync.status.success());
    assert!(
        err(&sync).contains("more than one cja revision"),
        "{}",
        all(&sync)
    );

    let picked = cli(
        &ws,
        &url,
        &["migrate", "run", "--manifest-path", "a/Cargo.toml"],
    );
    assert!(picked.status.success(), "{}", all(&picked));
    assert!(table_exists(&pool, "from_a").await);
    assert!(!table_exists(&pool, "from_b").await);

    let from_member = cli(&ws.join("b"), &url, &["migrate", "run"]);
    assert!(from_member.status.success(), "{}", all(&from_member));
    assert!(table_exists(&pool, "from_b").await);
}

#[tokio::test(flavor = "multi_thread")]
async fn run_matches_what_a_boot_produces() {
    let (via_cli, _g1, url_cli) = scratch().await;
    let (via_boot, _g2, url_boot) = scratch().await;
    let tmp = TempDir::new().unwrap();
    let stub_dir = full_stub(tmp.path(), "cja-stub");
    let app = single_app(tmp.path(), &stub_dir);
    write(
        &app.join("migrations/20271108000001_AppOnly.sql"),
        "CREATE TABLE app_only (id int);",
    );

    let output = cli(&app, &url_cli, &["migrate", "run"]);
    assert!(output.status.success(), "{}", all(&output));
    assert!(!all(&output).contains("cja-passport"), "{}", all(&output));
    let app_set = cja::sqlx::migrate::Migrator::new(app.join("migrations"))
        .await
        .unwrap();
    let booted = cja::db::connect_and_migrate(&url_boot, &app_set)
        .await
        .unwrap();
    booted.close().await;

    let a = ledger(&via_cli).await;
    let b = ledger(&via_boot).await;
    assert_ne!(a, Ledger::new());
    assert_eq!(a, b);
    for table in [
        "jobs",
        "dead_letter_jobs",
        "crons",
        "cron_pauses",
        "sessions",
        "app_only",
    ] {
        assert!(table_exists(&via_cli, table).await, "{table}");
        assert!(table_exists(&via_boot, table).await, "{table}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn run_completes_a_partially_migrated_old_style_database() {
    let (pool, _guard, url) = scratch().await;
    let tmp = TempDir::new().unwrap();
    let stub_dir = full_stub(tmp.path(), "cja-stub");
    let app = single_app(tmp.path(), &stub_dir);

    let stale = cja::sqlx::migrate::Migrator::new(
        cja_crate_dir().join("tests/fixtures/stale_copy_migrations"),
    )
    .await
    .unwrap();
    stale.run(&pool).await.unwrap();
    let partial = ledger(&pool).await.len();
    assert!(partial > 0);

    let output = cli(&app, &url, &["migrate", "run"]);
    assert!(output.status.success(), "{}", all(&output));
    let full = ledger(&pool).await.len();
    assert!(full > partial);
    assert!(table_exists(&pool, "cron_pauses").await);

    let status = cli(&app, &url, &["migrate", "status"]);
    assert_eq!(status.status.code(), Some(0), "{}", all(&status));
    assert_contract(&status, "OK");
}

#[tokio::test(flavor = "multi_thread")]
async fn status_reports_pending_and_writes_nothing() {
    let (pool, _guard, url) = scratch().await;
    let tmp = TempDir::new().unwrap();
    let stub_dir = full_stub(tmp.path(), "cja-stub");
    let app = single_app(tmp.path(), &stub_dir);

    let output = cli(&app, &url, &["migrate", "status"]);
    assert_eq!(output.status.code(), Some(1), "{}", all(&output));
    let text = out(&output);
    assert!(text.contains("applied: 0"), "{text}");
    assert!(text.contains("AddJobsTable"), "{text}");
    assert_contract(&output, "FAILED");
    assert_eq!(ledger(&pool).await, Ledger::new());
    assert!(!table_exists(&pool, "jobs").await);
    let ledger_table: Option<String> =
        cja::sqlx::query_scalar("SELECT to_regclass('public._sqlx_migrations')::text")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(ledger_table.is_none(), "status must not create the ledger");
}

// Include installed_on and execution_time as well as the fields shared across
// independent boot and CLI runs. Even a rewrite of an existing row should show.
async fn status_snapshot(pool: &PgPool) -> (Vec<String>, Vec<String>) {
    let rows = cja::sqlx::query_scalar(
        "SELECT to_jsonb(m)::text FROM _sqlx_migrations m ORDER BY version",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let columns = cja::sqlx::query_scalar(
        "SELECT to_jsonb(c)::text FROM information_schema.columns c \
         WHERE table_schema = 'public' ORDER BY table_name, ordinal_position",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    (rows, columns)
}

#[tokio::test(flavor = "multi_thread")]
async fn status_is_read_only_while_another_session_holds_the_boot_lock() {
    let (pool, _guard, url) = scratch().await;
    let tmp = TempDir::new().unwrap();
    let stub_dir = full_stub(tmp.path(), "cja-stub");
    let app = single_app(tmp.path(), &stub_dir);
    let run = cli(&app, &url, &["migrate", "run"]);
    assert!(run.status.success(), "{}", all(&run));
    write(
        &app.join("migrations/20271108000001_AppPending.sql"),
        "CREATE TABLE app_pending (id int);",
    );
    let before = status_snapshot(&pool).await;

    let mut holder = pool.acquire().await.unwrap();
    holder.close_on_drop();
    let acquired: bool = cja::sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(MIGRATION_LOCK_ID)
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    assert!(acquired);

    // assert_cmd kills and waits for the child on timeout. Release the lock
    // on the original session before inspecting even a failed command.
    let result = cli_command(&app, &url, &["migrate", "status"])
        .timeout(Duration::from_secs(15))
        .output();
    let released: bool = cja::sqlx::query_scalar("SELECT pg_advisory_unlock($1)")
        .bind(MIGRATION_LOCK_ID)
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    holder.close().await.unwrap();
    assert!(released);

    let status = result.unwrap();
    assert_eq!(status.status.code(), Some(0), "{}", all(&status));
    assert_contract(&status, "OK");
    assert!(
        out(&status).contains("20271108000001 AppPending"),
        "{}",
        all(&status)
    );
    assert_eq!(status_snapshot(&pool).await, before);
}

#[tokio::test(flavor = "multi_thread")]
async fn checksum_drift_refuses_run_before_pending_ddl_and_status_reports_it() {
    let (pool, _guard, url) = scratch().await;
    let tmp = TempDir::new().unwrap();
    let stub_dir = full_stub(tmp.path(), "cja-stub");
    let app = single_app(tmp.path(), &stub_dir);
    assert!(cli(&app, &url, &["migrate", "run"]).status.success());

    cja::sqlx::query(
        "UPDATE _sqlx_migrations SET checksum = decode('00', 'hex') WHERE version = 20231210151519",
    )
    .execute(&pool)
    .await
    .unwrap();
    write(
        &app.join("migrations/20271108000001_AppPending.sql"),
        "CREATE TABLE app_pending (id int);",
    );
    let before = ledger(&pool).await;

    let run = cli(&app, &url, &["migrate", "run"]);
    assert_eq!(run.status.code(), Some(1), "{}", all(&run));
    assert!(err(&run).contains("20231210151519"), "{}", err(&run));
    assert!(!table_exists(&pool, "app_pending").await);
    assert_eq!(ledger(&pool).await, before);

    let status = cli(&app, &url, &["migrate", "status"]);
    assert_eq!(status.status.code(), Some(1), "{}", all(&status));
    let text = out(&status);
    assert!(text.contains("checksum drift: 1"), "{text}");
    assert!(text.contains("pending: 1"), "{text}");
    assert_contract(&status, "OK");
    assert_eq!(ledger(&pool).await, before);
    assert!(!table_exists(&pool, "app_pending").await);
}

#[tokio::test(flavor = "multi_thread")]
async fn successful_sibling_rows_are_ignored_but_failed_rows_are_dirty() {
    let (pool, _guard, url) = scratch().await;
    let tmp = TempDir::new().unwrap();
    let stub_dir = full_stub(tmp.path(), "cja-stub");
    let app = single_app(tmp.path(), &stub_dir);
    assert!(cli(&app, &url, &["migrate", "run"]).status.success());

    cja::sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES (99990101000000, 'sibling', true, decode('00','hex'), -1)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let run = cli(&app, &url, &["migrate", "run"]);
    assert!(run.status.success(), "{}", all(&run));
    let status = cli(&app, &url, &["migrate", "status"]);
    assert_eq!(status.status.code(), Some(0), "{}", all(&status));
    assert_contract(&status, "OK");
    assert!(
        out(&status).contains("(sibling) rows ignored: 1"),
        "{}",
        out(&status)
    );

    cja::sqlx::query("UPDATE _sqlx_migrations SET success = false WHERE version = 99990101000000")
        .execute(&pool)
        .await
        .unwrap();
    write(
        &app.join("migrations/20271108000001_AppPending.sql"),
        "CREATE TABLE app_pending (id int);",
    );
    let before = ledger(&pool).await;

    let status = cli(&app, &url, &["migrate", "status"]);
    assert_eq!(status.status.code(), Some(1), "{}", all(&status));
    assert_contract(&status, "OK");
    assert!(out(&status).contains("99990101000000"), "{}", out(&status));
    assert!(
        out(&status).contains("dirty (failed) rows: 1"),
        "{}",
        out(&status)
    );
    let run = cli(&app, &url, &["migrate", "run"]);
    assert_eq!(run.status.code(), Some(1), "{}", all(&run));
    assert_eq!(ledger(&pool).await, before);
    assert!(!table_exists(&pool, "app_pending").await);
}

#[tokio::test(flavor = "multi_thread")]
async fn status_reports_every_contract_problem_with_the_statement_name() {
    let (pool, _guard, url) = scratch().await;
    let tmp = TempDir::new().unwrap();
    let stub_dir = full_stub(tmp.path(), "cja-stub");
    let app = single_app(tmp.path(), &stub_dir);
    assert!(cli(&app, &url, &["migrate", "run"]).status.success());
    let healthy = cli(&app, &url, &["migrate", "status"]);
    assert_eq!(healthy.status.code(), Some(0), "{}", all(&healthy));
    assert_contract(&healthy, "OK");

    cja::sqlx::query("ALTER TABLE jobs DROP COLUMN error_count")
        .execute(&pool)
        .await
        .unwrap();
    cja::sqlx::query("ALTER TABLE sessions DROP COLUMN updated_at")
        .execute(&pool)
        .await
        .unwrap();
    let status = cli(&app, &url, &["migrate", "status"]);
    assert_eq!(status.status.code(), Some(1), "{}", all(&status));
    let text = out(&status);
    assert_contract(&status, "FAILED");
    assert!(text.contains("jobs.claim"), "{text}");
    assert!(text.contains("sessions.prune"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn status_checks_identical_contract_bytes_across_versions_and_reports_missing_source() {
    let (pool, _guard, url) = scratch().await;
    let tmp = TempDir::new().unwrap();
    let version = "9.9.1";
    assert_ne!(version, cja::db::CJA_VERSION);
    let stub_dir = full_stub_at_version(tmp.path(), "cja-stub", version);
    let app = single_app(tmp.path(), &stub_dir);
    let run = cli(&app, &url, &["migrate", "run"]);
    assert!(run.status.success(), "{}", all(&run));
    let applied = ledger(&pool).await.len();
    assert!(applied > 0);
    write(
        &app.join("migrations/20271108000001_AppPending.sql"),
        "CREATE TABLE app_pending (id int);",
    );

    let check_status = |code, verdict: &str| {
        let status = cli(&app, &url, &["migrate", "status"]);
        assert_eq!(status.status.code(), Some(code), "{}", all(&status));
        assert_contract(&status, verdict);
        let text = out(&status);
        assert!(text.contains(&format!("version: {version} ")), "{text}");
        let applied_line = format!("applied: {applied}");
        assert!(
            text.lines().any(|line| line.trim() == applied_line),
            "{text}"
        );
        assert!(
            text.lines().any(|line| line.trim() == "pending: 1"),
            "{text}"
        );
        assert!(text.contains("20271108000001 AppPending"), "{text}");
    };
    check_status(0, "OK");
    fs::remove_file(stub_dir.join("src/contract.rs")).unwrap();
    check_status(1, "unverified");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_different_or_missing_contract_source_is_unverified_not_ok() {
    let (pool, _guard, url) = scratch().await;
    let tmp = TempDir::new().unwrap();
    let stub_dir = full_stub(tmp.path(), "cja-stub");
    let app = single_app(tmp.path(), &stub_dir);
    assert!(cli(&app, &url, &["migrate", "run"]).status.success());

    let contract = stub_dir.join("src/contract.rs");
    let original = fs::read_to_string(&contract).unwrap();
    fs::write(&contract, format!("{original}\n// a different revision\n")).unwrap();
    let status = cli(&app, &url, &["migrate", "status"]);
    assert_eq!(status.status.code(), Some(1), "{}", all(&status));
    let text = out(&status);
    assert_contract(&status, "unverified");
    assert!(
        text.lines().any(|line| line.trim() == "applied: 10"),
        "{text}"
    );

    // Break the schema: an unverified identity must not fall back to the
    // CLI's own contract and report a (possibly wrong) mismatch.
    cja::sqlx::query("ALTER TABLE jobs DROP COLUMN error_count")
        .execute(&pool)
        .await
        .unwrap();
    let status = cli(&app, &url, &["migrate", "status"]);
    assert_eq!(status.status.code(), Some(1), "{}", all(&status));
    assert_contract(&status, "unverified");
    assert!(!out(&status).contains("FAILED"), "{}", out(&status));

    fs::remove_file(&contract).unwrap();
    let status = cli(&app, &url, &["migrate", "status"]);
    assert_eq!(status.status.code(), Some(1), "{}", all(&status));
    assert_contract(&status, "unverified");

    // `run` is unaffected by contract identity.
    let run = cli(&app, &url, &["migrate", "run"]);
    assert!(run.status.success(), "{}", all(&run));
}

#[tokio::test(flavor = "multi_thread")]
async fn source_flag_selects_the_apps_migrations_and_bad_sources_fail_before_ddl() {
    let (pool, _guard, url) = scratch().await;
    let tmp = TempDir::new().unwrap();
    let stub_dir = full_stub(tmp.path(), "cja-stub");
    let app = single_app(tmp.path(), &stub_dir);
    write(
        &app.join("db/20271108000001_FromSource.sql"),
        "CREATE TABLE from_source (id int);",
    );
    write(
        &app.join("migrations/20271108000002_DefaultDir.sql"),
        "CREATE TABLE default_dir (id int);",
    );

    for bad in ["no-such-dir", "Cargo.toml"] {
        for sub in ["run", "status"] {
            let output = cli(&app, &url, &["migrate", sub, "--source", bad]);
            assert_eq!(
                output.status.code(),
                Some(2),
                "{sub} {bad}: {}",
                all(&output)
            );
            assert!(err(&output).contains(bad), "{}", err(&output));
        }
    }
    assert_eq!(
        ledger(&pool).await,
        Ledger::new(),
        "invalid sources must apply nothing"
    );

    let output = cli(&app, &url, &["migrate", "run", "--source", "db"]);
    assert!(output.status.success(), "{}", all(&output));
    assert!(table_exists(&pool, "from_source").await);
    assert!(!table_exists(&pool, "default_dir").await);

    let output = cli(&app, &url, &["migrate", "run"]);
    assert!(output.status.success(), "{}", all(&output));
    assert!(table_exists(&pool, "default_dir").await);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_absent_implicit_migrations_dir_means_cja_only() {
    let (pool, _guard, url) = scratch().await;
    let tmp = TempDir::new().unwrap();
    let stub_dir = full_stub(tmp.path(), "cja-stub");
    let app = single_app(tmp.path(), &stub_dir);
    assert!(!app.join("migrations").exists());
    let output = cli(&app, &url, &["migrate", "run"]);
    assert!(output.status.success(), "{}", all(&output));
    assert!(table_exists(&pool, "jobs").await);
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_lockfile_is_a_readable_configuration_error() {
    let (pool, _guard, url) = scratch().await;
    let tmp = TempDir::new().unwrap();
    let stub_dir = full_stub(tmp.path(), "cja-stub");
    let app = tmp.path().join("app");
    app_package(&app, "fixture-app", "../cja-stub");
    assert_eq!(stub_dir, tmp.path().join("cja-stub"));

    let output = cli(&app, &url, &["migrate", "run"]);
    assert_eq!(output.status.code(), Some(2), "{}", all(&output));
    assert!(err(&output).contains("Cargo.lock"), "{}", err(&output));
    assert_eq!(ledger(&pool).await, Ledger::new());

    let sync = cli(&app, &url, &["sync-migrations", "--dry-run"]);
    assert!(!sync.status.success());
    assert!(err(&sync).contains("Cargo.lock"), "{}", err(&sync));
    assert!(
        !app.join("migrations").exists(),
        "sync must change nothing on a stale lock"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn custom_ledger_is_refused_like_boot() {
    let (pool, _guard, url) = scratch().await;
    let tmp = TempDir::new().unwrap();
    let stub_dir = full_stub(tmp.path(), "cja-stub");
    let app = single_app(tmp.path(), &stub_dir);
    write(
        &app.join("sqlx.toml"),
        "[migrate]\ntable-name = 'app_history'\n",
    );
    for mode in ["status", "run"] {
        let output = cli(&app, &url, &["migrate", mode]);
        assert_eq!(output.status.code(), Some(2), "{}", all(&output));
        assert!(err(&output).contains("app_history"));
        assert!(!table_exists(&pool, "_sqlx_migrations").await);
        assert!(!table_exists(&pool, "jobs").await);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn configured_directory_is_required_and_relative_to_the_selected_package() {
    let (pool, _guard, url) = scratch().await;
    let tmp = TempDir::new().unwrap();
    let stub_dir = full_stub(tmp.path(), "cja-stub");
    let app = single_app(tmp.path(), &stub_dir);
    let invoke = |mode: &str| {
        cli(
            tmp.path(),
            &url,
            &["migrate", mode, "--manifest-path", "app/Cargo.toml"],
        )
    };
    let config = app.join("sqlx.toml");
    write(
        &config,
        "[migrate]\nmigrations-dir = './ddl'\ntable-name = '_sqlx_migrations'\ncreate-schemas = []\n",
    );
    for mode in ["status", "run"] {
        let output = invoke(mode);
        assert_eq!(output.status.code(), Some(2), "{}", all(&output));
        assert!(err(&output).contains("ddl"), "{}", all(&output));
        assert!(!table_exists(&pool, "_sqlx_migrations").await);
    }

    write(
        &app.join("ddl/20271108000001_Configured.sql"),
        "CREATE TABLE configured (id int);",
    );
    let status = invoke("status");
    assert_eq!(status.status.code(), Some(1), "{}", all(&status));
    assert_contract(&status, "FAILED");
    assert!(
        out(&status).contains("20271108000001 Configured"),
        "{}",
        all(&status)
    );
    assert!(!table_exists(&pool, "configured").await);
    let run = invoke("run");
    assert!(run.status.success(), "{}", all(&run));
    assert!(table_exists(&pool, "configured").await);
    assert!(table_exists(&pool, "jobs").await);
}

#[tokio::test(flavor = "multi_thread")]
async fn explicit_source_overrides_only_the_configured_directory() {
    let (pool, _guard, url) = scratch().await;
    let tmp = TempDir::new().unwrap();
    let stub_dir = full_stub(tmp.path(), "cja-stub");
    let app = single_app(tmp.path(), &stub_dir);
    write(
        &app.join("other/20271108000001_Other.sql"),
        "CREATE TABLE other_marker (id int);",
    );
    let config = app.join("sqlx.toml");
    for (key, value) in [
        ("create-schemas", "['app']"),
        ("table-name", "'app_history'"),
    ] {
        write(&config, &format!("[migrate]\n{key} = {value}\n"));
        for mode in ["status", "run"] {
            let output = cli(&app, &url, &["migrate", mode, "--source", "other"]);
            assert_eq!(output.status.code(), Some(2), "{}", all(&output));
            assert!(err(&output).contains(key), "{}", all(&output));
            assert!(!table_exists(&pool, "_sqlx_migrations").await);
            assert!(!table_exists(&pool, "other_marker").await);
        }
    }
    // SQLx's macro rejects bare names even when the directory exists.
    write(&config, "[migrate]\nmigrations-dir = 'other'\n");
    for mode in ["status", "run"] {
        let output = cli(&app, &url, &["migrate", mode]);
        assert_eq!(output.status.code(), Some(2), "{}", all(&output));
        assert!(err(&output).contains("--source"), "{}", all(&output));
        assert!(!table_exists(&pool, "_sqlx_migrations").await);
    }
    write(&config, "[migrate]\nmigrations-dir = './ddl'\n");
    let run = cli(&app, &url, &["migrate", "run", "--source", "other"]);
    assert!(run.status.success(), "{}", all(&run));
    assert!(table_exists(&pool, "other_marker").await);
}

#[tokio::test(flavor = "multi_thread")]
async fn sqlx_toml_ignored_chars_is_refused() {
    let (pool, _guard, url) = scratch().await;
    let tmp = TempDir::new().unwrap();
    let stub_dir = full_stub(tmp.path(), "cja-stub");
    let app = single_app(tmp.path(), &stub_dir);
    write(
        &app.join("sqlx.toml"),
        "[migrate]\nignored-chars = [\"\\r\"]\n",
    );

    let output = cli(&app, &url, &["migrate", "run"]);
    assert_eq!(output.status.code(), Some(2), "{}", all(&output));
    assert!(err(&output).contains("ignored-chars"), "{}", err(&output));
    assert_eq!(ledger(&pool).await, Ledger::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn status_reports_session_column_drift() {
    let (pool, _guard, url) = scratch().await;
    let tmp = TempDir::new().unwrap();
    let stub_dir = full_stub(tmp.path(), "cja-stub");
    let app = single_app(tmp.path(), &stub_dir);
    assert!(cli(&app, &url, &["migrate", "run"]).status.success());
    let healthy = cli(&app, &url, &["migrate", "status"]);
    assert_eq!(healthy.status.code(), Some(0), "{}", all(&healthy));
    assert_contract(&healthy, "OK");

    cja::sqlx::query("ALTER TABLE sessions DROP COLUMN user_id")
        .execute(&pool)
        .await
        .unwrap();
    cja::sqlx::query("ALTER TABLE sessions DROP COLUMN flash_message")
        .execute(&pool)
        .await
        .unwrap();
    let status = cli(&app, &url, &["migrate", "status"]);
    assert_eq!(status.status.code(), Some(1), "{}", all(&status));
    let text = out(&status);
    assert_contract(&status, "FAILED");
    assert!(text.contains("sessions.load"), "{text}");
    assert!(text.contains("sessions.lock_flash"), "{text}");
}

/// The line `cja migrate` prints for an app that has cja-passport in its graph
/// but doesn't opt in.
const NOT_INCLUDED: &str = "cja-passport: in the dependency graph, migrations not included";
/// Connecting here would fail with exit 1, so exit 2 proves nothing tried.
const UNREACHABLE: &str = "postgres://nobody@127.0.0.1:1/none";

fn passport_migrations_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../cja-passport/migrations")
}

fn copy_files(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
    }
}

/// A stub `cja-passport` with a `migrations` feature and no migration files,
/// depending on `<root>/cja-stub`.
fn empty_passport_stub(root: &Path, dir: &str, version: &str) -> PathBuf {
    let path = root.join(dir);
    write(
        &path.join("Cargo.toml"),
        &format!(
            "[package]\nname = \"cja-passport\"\nversion = \"{version}\"\nedition = \"2021\"\n\n\
             [features]\nmigrations = []\n\n[dependencies]\ncja = {{ path = \"../cja-stub\" }}\n"
        ),
    );
    write(&path.join("src/lib.rs"), "");
    fs::create_dir_all(path.join("migrations")).unwrap();
    path
}

/// The same with the real migration files, at `<root>/passport-stub`.
fn passport_stub(root: &Path) -> PathBuf {
    let path = empty_passport_stub(root, "passport-stub", "1.0.0");
    copy_files(&passport_migrations_dir(), &path.join("migrations"));
    path
}

/// A package whose manifest continues with `tail` after `[package]`.
fn package(dir: &Path, name: &str, tail: &str) {
    write(
        &dir.join("Cargo.toml"),
        &format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n{tail}\n"
        ),
    );
    write(&dir.join("src/lib.rs"), "");
}

/// `<root>/app` using both stubs, locked. `passport_keys` follows the path in
/// the cja-passport entry.
fn passport_app(root: &Path, passport_keys: &str) -> PathBuf {
    let app = root.join("app");
    package(
        &app,
        "fixture-app",
        &format!(
            "[dependencies]\ncja = {{ path = \"../cja-stub\" }}\n\
             cja-passport = {{ path = \"../passport-stub\"{passport_keys} }}"
        ),
    );
    lock(&app);
    app
}

const OPTED_IN: &str = ", features = [\"migrations\"]";

/// The forward versions in a raw migration directory, read from file names.
fn forward_versions(dir: &Path) -> BTreeSet<i64> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| !name.ends_with(".down.sql"))
        .map(|name| name.split_once('_').unwrap().0.parse().unwrap())
        .collect()
}

/// The versions `cja migrate status` lists under its `pending:` count.
fn pending_versions(output: &Output) -> BTreeSet<i64> {
    out(output)
        .lines()
        .skip_while(|line| !line.starts_with("  pending: "))
        .skip(1)
        .map_while(|line| line.strip_prefix("    "))
        .map(|line| line.split_once(' ').unwrap().0.parse().unwrap())
        .collect()
}

/// The output says exactly one thing about cja-passport: that its locked set
/// is included, or that it isn't.
#[track_caller]
fn assert_passport_included(output: &Output, included: bool) {
    let text = out(output);
    let counts = (
        text.matches("locked cja-passport: ").count(),
        text.matches(NOT_INCLUDED).count(),
    );
    let expected = if included { (1, 0) } else { (0, 1) };
    assert_eq!(counts, expected, "{}", all(output));
}

#[track_caller]
fn assert_line(output: &Output, expected: &str) {
    assert!(
        out(output).lines().any(|line| line.trim() == expected),
        "no line {expected:?} in\n{}",
        all(output)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn passport_app_matches_boot_and_the_test_migrator() {
    use cja_passport_app_fixture as fixture;

    let manifest =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../cja-passport-app-fixture/Cargo.toml");
    let manifest = manifest.to_str().unwrap();
    let elsewhere = TempDir::new().unwrap();
    let invoke = |url: &str, mode: &str| {
        cli(
            elsewhere.path(),
            url,
            &["migrate", mode, "--manifest-path", manifest],
        )
    };

    let (via_cli, _g1, url_cli) = scratch().await;
    let run = invoke(&url_cli, "run");
    assert!(run.status.success(), "{}", all(&run));
    assert_passport_included(&run, true);

    let (via_boot, _g2, url_boot) = scratch().await;
    fixture::connect(&url_boot).await.unwrap().close().await;
    let (via_tests, _g3, _) = scratch().await;
    fixture::MIGRATOR.run(&via_tests).await.unwrap();

    let schema = fixture::schema_snapshot(&via_cli).await.unwrap();
    let rows = ledger(&via_cli).await;
    assert!(table_exists(&via_cli, "fixture_notes").await);
    for other in [&via_boot, &via_tests] {
        assert_eq!(fixture::schema_snapshot(other).await.unwrap(), schema);
        assert_eq!(ledger(other).await, rows);
    }

    let before = status_snapshot(&via_cli).await;
    let status = invoke(&url_cli, "status");
    assert_eq!(status.status.code(), Some(0), "{}", all(&status));
    assert_passport_included(&status, true);
    let applied = fixture::expected_versions().len();
    assert_line(&status, &format!("applied: {applied}"));
    assert_line(&status, "pending: 0");
    assert_line(&status, "unrelated (sibling) rows ignored: 0");
    let again = invoke(&url_cli, "run");
    assert!(again.status.success(), "{}", all(&again));
    assert_eq!(status_snapshot(&via_cli).await, before);
}

#[tokio::test(flavor = "multi_thread")]
async fn status_lists_passport_as_pending_before_an_opted_in_run() {
    let (pool, _guard, url) = scratch().await;
    let tmp = TempDir::new().unwrap();
    let stub_dir = full_stub(tmp.path(), "cja-stub");
    let app = single_app(tmp.path(), &stub_dir);
    let run = cli(&app, &url, &["migrate", "run"]);
    assert!(run.status.success(), "{}", all(&run));
    cja::sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES (20990101000000, 'Unrelated', true, '\\x00', -1)",
    )
    .execute(&pool)
    .await
    .unwrap();

    // The same app, now opted in to Passport.
    passport_stub(tmp.path());
    let app = passport_app(tmp.path(), OPTED_IN);
    let before = status_snapshot(&pool).await;
    let status = cli(&app, &url, &["migrate", "status"]);
    assert_eq!(status.status.code(), Some(0), "{}", all(&status));
    assert_passport_included(&status, true);
    let applied = forward_versions(&stub_dir.join("migrations")).len();
    let passport = forward_versions(&passport_migrations_dir());
    assert!(!passport.is_empty());
    assert_line(&status, &format!("applied: {applied}"));
    assert_line(&status, &format!("pending: {}", passport.len()));
    assert_eq!(pending_versions(&status), passport, "{}", all(&status));
    assert_line(&status, "unrelated (sibling) rows ignored: 1");
    assert_eq!(status_snapshot(&pool).await, before);
}

#[tokio::test(flavor = "multi_thread")]
async fn passport_without_the_feature_is_not_applied() {
    let (pool, _guard, url) = scratch().await;
    let tmp = TempDir::new().unwrap();
    full_stub(tmp.path(), "cja-stub");
    passport_stub(tmp.path());
    let app = passport_app(tmp.path(), "");

    let run = cli(&app, &url, &["migrate", "run"]);
    assert!(run.status.success(), "{}", all(&run));
    assert!(table_exists(&pool, "jobs").await);
    assert!(!table_exists(&pool, "passport_users").await);
    assert_passport_included(&run, false);

    // A database another tool already migrated: Passport's rows are siblings.
    let passport = cja::sqlx::migrate::Migrator::new(passport_migrations_dir())
        .await
        .unwrap();
    for m in passport
        .iter()
        .filter(|m| !m.migration_type.is_down_migration())
    {
        cja::sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
             VALUES ($1, $2, true, $3, -1)",
        )
        .bind(m.version)
        .bind(m.description.as_ref())
        .bind(m.checksum.as_ref())
        .execute(&pool)
        .await
        .unwrap();
    }
    let status = cli(&app, &url, &["migrate", "status"]);
    assert_eq!(status.status.code(), Some(0), "{}", all(&status));
    let applied = forward_versions(&cja_crate_dir().join("migrations")).len();
    let siblings = forward_versions(&passport_migrations_dir()).len();
    assert_line(&status, &format!("applied: {applied}"));
    assert_line(
        &status,
        &format!("unrelated (sibling) rows ignored: {siblings}"),
    );
    assert_passport_included(&status, false);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_library_requesting_the_feature_does_not_opt_the_app_in() {
    let (pool, _guard, url) = scratch().await;
    let tmp = TempDir::new().unwrap();
    full_stub(tmp.path(), "cja-stub");
    passport_stub(tmp.path());
    package(
        &tmp.path().join("library"),
        "library",
        "[dependencies]\ncja-passport = { path = \"../passport-stub\", features = [\"migrations\"] }",
    );
    let app = tmp.path().join("app");
    package(
        &app,
        "fixture-app",
        "[dependencies]\ncja = { path = \"../cja-stub\" }\nlibrary = { path = \"../library\" }",
    );
    lock(&app);

    let run = cli(&app, &url, &["migrate", "run"]);
    assert!(run.status.success(), "{}", all(&run));
    assert!(table_exists(&pool, "jobs").await);
    assert!(!table_exists(&pool, "passport_users").await);
    assert_passport_included(&run, false);
}

#[tokio::test(flavor = "multi_thread")]
async fn vendored_copies_count_as_the_apps_own_when_opted_out() {
    let (pool, _guard, url) = scratch().await;
    let tmp = TempDir::new().unwrap();
    let stub_dir = full_stub(tmp.path(), "cja-stub");
    passport_stub(tmp.path());
    let app = passport_app(tmp.path(), "");
    copy_files(&passport_migrations_dir(), &app.join("migrations"));

    let run = cli(&app, &url, &["migrate", "run"]);
    assert!(run.status.success(), "{}", all(&run));
    assert!(table_exists(&pool, "passport_users").await);

    let status = cli(&app, &url, &["migrate", "status"]);
    assert_eq!(status.status.code(), Some(0), "{}", all(&status));
    let applied = forward_versions(&stub_dir.join("migrations")).len()
        + forward_versions(&app.join("migrations")).len();
    assert_line(&status, &format!("applied: {applied}"));
    assert_line(&status, "pending: 0");
    assert_line(&status, "unrelated (sibling) rows ignored: 0");
    assert_passport_included(&status, false);
}

#[tokio::test(flavor = "multi_thread")]
async fn mixed_workspace_policies_are_refused_until_a_member_is_selected() {
    let (pool, _guard, url) = scratch().await;
    let tmp = TempDir::new().unwrap();
    full_stub(tmp.path(), "cja-stub");
    passport_stub(tmp.path());
    let ws = tmp.path().join("ws");
    write(
        &ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n",
    );
    app_package(&ws.join("a"), "member-a", "../../cja-stub");
    package(
        &ws.join("b"),
        "member-b",
        "[dependencies]\ncja = { path = \"../../cja-stub\" }\n\
         cja-passport = { path = \"../../passport-stub\", features = [\"migrations\"] }",
    );
    lock(&ws);
    let docs = ws.join("docs");
    fs::create_dir_all(&docs).unwrap();

    for (dir, mode) in [(&ws, "run"), (&ws, "status"), (&docs, "run")] {
        let output = cli(dir, &url, &["migrate", mode]);
        assert_eq!(output.status.code(), Some(2), "{}", all(&output));
        let text = err(&output);
        for expected in ["member-a", "member-b", "--manifest-path"] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
    }
    assert_eq!(ledger(&pool).await, Ledger::new());
    let sync = cli(&ws, &url, &["sync-migrations", "--dry-run"]);
    assert!(sync.status.success(), "{}", all(&sync));

    let for_a = cli(
        &ws,
        &url,
        &["migrate", "run", "--manifest-path", "a/Cargo.toml"],
    );
    assert!(for_a.status.success(), "{}", all(&for_a));
    assert!(table_exists(&pool, "jobs").await);
    assert!(!table_exists(&pool, "passport_users").await);

    let (pool_b, _guard_b, url_b) = scratch().await;
    let for_b = cli(
        &ws,
        &url_b,
        &["migrate", "run", "--manifest-path", "b/Cargo.toml"],
    );
    assert!(for_b.status.success(), "{}", all(&for_b));
    assert!(table_exists(&pool_b, "passport_users").await);
}

#[test]
fn undeterminable_opt_ins_are_refused_before_connecting() {
    let cja = "[dependencies]\ncja = { path = \"../cja-stub\" }\n";
    let forwarded = format!(
        "{cja}cja-passport = {{ path = \"../passport-stub\" }}\n\n\
         [features]\ndefault = [\"cja-passport/migrations\"]"
    );
    let target_only = format!(
        "{cja}\n[target.'cfg(unix)'.dependencies]\n\
         cja-passport = {{ path = \"../passport-stub\", features = [\"migrations\"] }}"
    );
    for (manifest, reason) in [(forwarded, "`default` feature"), (target_only, "cfg(unix)")] {
        let tmp = TempDir::new().unwrap();
        full_stub(tmp.path(), "cja-stub");
        passport_stub(tmp.path());
        let app = tmp.path().join("app");
        package(&app, "fixture-app", &manifest);
        lock(&app);
        for mode in ["run", "status"] {
            let output = cli(&app, UNREACHABLE, &["migrate", mode]);
            assert_eq!(output.status.code(), Some(2), "{}", all(&output));
            let text = err(&output);
            assert!(text.contains(reason), "{text}");
            assert!(text.contains("Declare it directly"), "{text}");
        }
    }
}

#[test]
fn two_opted_in_passports_do_not_block_sync() {
    let tmp = TempDir::new().unwrap();
    full_stub(tmp.path(), "cja-stub");
    empty_passport_stub(tmp.path(), "passport-one", "1.0.0");
    empty_passport_stub(tmp.path(), "passport-two", "2.0.0");
    let app = tmp.path().join("app");
    package(
        &app,
        "fixture-app",
        "[dependencies]\ncja = { path = \"../cja-stub\" }\n\
         pp-one = { package = \"cja-passport\", path = \"../passport-one\", features = [\"migrations\"] }\n\
         pp-two = { package = \"cja-passport\", path = \"../passport-two\", features = [\"migrations\"] }",
    );
    lock(&app);

    let run = cli(&app, UNREACHABLE, &["migrate", "run"]);
    assert_eq!(run.status.code(), Some(2), "{}", all(&run));
    assert!(
        err(&run).contains("more than one cja-passport package"),
        "{}",
        err(&run)
    );
    let sync = cli(&app, UNREACHABLE, &["sync-migrations", "--dry-run"]);
    assert!(sync.status.success(), "{}", all(&sync));
}

#[tokio::test(flavor = "multi_thread")]
async fn passport_set_comes_from_the_locked_crate() {
    let (pool, _guard, url) = scratch().await;
    let tmp = TempDir::new().unwrap();
    full_stub(tmp.path(), "cja-stub");
    let passport = empty_passport_stub(tmp.path(), "passport-stub", "9.9.2");
    write(
        &passport.join("migrations/20269999000000_LockedPassport.sql"),
        "CREATE TABLE locked_passport (id int);",
    );
    let app = passport_app(tmp.path(), OPTED_IN);

    let run = cli(&app, &url, &["migrate", "run"]);
    assert!(run.status.success(), "{}", all(&run));
    assert_line(&run, "version: 9.9.2 (source: path)");
    assert!(table_exists(&pool, "locked_passport").await);
    assert!(
        !table_exists(&pool, "passport_users").await,
        "the CLI's own cja-passport set must not apply"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn vendored_passport_copies_dedupe_until_one_drifts() {
    let (pool, _guard, url) = scratch().await;
    let tmp = TempDir::new().unwrap();
    full_stub(tmp.path(), "cja-stub");
    passport_stub(tmp.path());
    let app = passport_app(tmp.path(), OPTED_IN);
    copy_files(&passport_migrations_dir(), &app.join("migrations"));
    let copy = app.join("migrations/20261119000001_CreatePassportUsersAndSessions.up.sql");
    let original = fs::read_to_string(&copy).unwrap();

    fs::write(&copy, format!("{original}-- edited\n")).unwrap();
    for database in [url.as_str(), UNREACHABLE] {
        for mode in ["run", "status"] {
            let output = cli(&app, database, &["migrate", mode]);
            assert_eq!(output.status.code(), Some(2), "{}", all(&output));
            let text = err(&output);
            assert!(
                text.contains("version 20261119000001 conflicts: cja-passport has"),
                "{text}"
            );
        }
    }
    assert_eq!(ledger(&pool).await, Ledger::new());

    fs::write(&copy, original).unwrap();
    let run = cli(&app, &url, &["migrate", "run"]);
    assert!(run.status.success(), "{}", all(&run));
    let expected = forward_versions(&cja_crate_dir().join("migrations")).len()
        + forward_versions(&passport_migrations_dir()).len();
    assert_eq!(ledger(&pool).await.len(), expected);
}

// sqlx-postgres 0.9.0 built `whoami` without `std`, so a URL without a user
// logged in as "anonymous". The check runs in a child process because PGUSER
// overrides the OS user and must be unset.
#[cfg(unix)]
#[test]
fn a_url_without_a_user_connects_as_the_os_user() {
    const PROBE: &str = "CJA_OS_USER_PROBE";
    const PASSED: &str = "user-less URL resolved to the OS user";
    if std::env::var_os(PROBE).is_some() {
        let options: cja::sqlx::postgres::PgConnectOptions =
            "postgres:///fixture?host=/var/run/postgresql"
                .parse()
                .unwrap();
        assert_eq!(options.get_database(), Some("fixture"));

        let id = std::process::Command::new("id")
            .arg("-un")
            .output()
            .unwrap();
        assert!(id.status.success(), "{}", all(&id));
        let stdout = String::from_utf8(id.stdout).unwrap();
        let os_user = stdout.trim();
        assert_ne!(os_user, "");
        assert_eq!(options.get_username(), os_user);
        println!("{PASSED}");
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_url_without_a_user_connects_as_the_os_user",
            "--nocapture",
        ])
        .env(PROBE, "1")
        .env_remove("PGUSER")
        .output()
        .unwrap();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains(PASSED),
        "{}",
        all(&output)
    );
}
