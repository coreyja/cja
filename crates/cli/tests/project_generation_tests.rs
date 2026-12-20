use assert_cmd::Command;
use assert_fs::prelude::*;
use predicates::prelude::*;
use std::path::Path;

#[path = "support/workflow.rs"]
mod workflow;

const NO_SHA_WARNING: &str = "no usable git SHA";

/// The new scaffold contract: `migrations/` holds the app's own migrations
/// only. cja's framework migrations run at boot via `cja::db::run_migrations`,
/// so no cja `.sql` files are ever copied into a generated project. The
/// entry list must be exactly `[".gitkeep"]` — an empty dir would pass a
/// per-entry check vacuously.
fn assert_migrations_hold_only_gitkeep(migrations: &Path) {
    let mut names: Vec<String> = std::fs::read_dir(migrations)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![".gitkeep".to_string()],
        "migrations/ must contain exactly .gitkeep"
    );
}

#[test]
fn test_new_project_creates_directory() {
    let temp = assert_fs::TempDir::new().unwrap();
    let project_name = "test-project";

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["new", project_name])
        .current_dir(&temp)
        .assert()
        .success();

    temp.child(project_name).assert(predicate::path::is_dir());
}

#[test]
fn test_new_project_creates_cargo_toml() {
    let temp = assert_fs::TempDir::new().unwrap();
    let project_name = "test-project";

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["new", project_name])
        .current_dir(&temp)
        .assert()
        .success();

    temp.child(project_name)
        .child("Cargo.toml")
        .assert(predicate::path::exists());
}

#[test]
fn test_new_project_creates_src_directory() {
    let temp = assert_fs::TempDir::new().unwrap();
    let project_name = "test-project";

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["new", project_name])
        .current_dir(&temp)
        .assert()
        .success();

    temp.child(project_name)
        .child("src")
        .assert(predicate::path::is_dir());
}

#[test]
fn test_new_project_creates_main_rs() {
    let temp = assert_fs::TempDir::new().unwrap();
    let project_name = "test-project";

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["new", project_name])
        .current_dir(&temp)
        .assert()
        .success();

    temp.child(project_name)
        .child("src")
        .child("main.rs")
        .assert(predicate::path::exists());
}

#[test]
fn test_new_project_creates_migrations_directory() {
    let temp = assert_fs::TempDir::new().unwrap();
    let project_name = "test-project";

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["new", project_name])
        .current_dir(&temp)
        .assert()
        .success();

    temp.child(project_name)
        .child("migrations")
        .assert(predicate::path::is_dir());
}

#[test]
fn test_project_with_all_features() {
    let temp = assert_fs::TempDir::new().unwrap();
    let project_name = "full-project";

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["new", project_name])
        .current_dir(&temp)
        .assert()
        .success();

    // Check that main.rs contains job registry
    temp.child(project_name)
        .child("src")
        .child("main.rs")
        .assert(predicate::path::exists())
        .assert(predicate::str::contains("impl_job_registry!"));

    // Check that main.rs contains cron registry
    temp.child(project_name)
        .child("src")
        .child("main.rs")
        .assert(predicate::str::contains("CronRegistry"));

    // Check that main.rs contains session implementation
    temp.child(project_name)
        .child("src")
        .child("main.rs")
        .assert(predicate::str::contains("impl AppSession"));
}

#[test]
fn test_project_without_jobs() {
    let temp = assert_fs::TempDir::new().unwrap();
    let project_name = "no-jobs-project";

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["new", project_name, "--no-jobs"])
        .current_dir(&temp)
        .assert()
        .success();

    // Check that main.rs does NOT contain job registry
    temp.child(project_name)
        .child("src")
        .child("main.rs")
        .assert(predicate::path::exists())
        .assert(predicate::str::contains("impl_job_registry!").not());
}

#[test]
fn test_project_without_cron() {
    let temp = assert_fs::TempDir::new().unwrap();
    let project_name = "no-cron-project";

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["new", project_name, "--no-cron"])
        .current_dir(&temp)
        .assert()
        .success();

    // Check that main.rs does NOT contain cron registry
    temp.child(project_name)
        .child("src")
        .child("main.rs")
        .assert(predicate::path::exists())
        .assert(predicate::str::contains("CronRegistry").not());
}

#[test]
fn test_project_without_sessions() {
    let temp = assert_fs::TempDir::new().unwrap();
    let project_name = "no-sessions-project";

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["new", project_name, "--no-sessions"])
        .current_dir(&temp)
        .assert()
        .success();

    // Check that main.rs does NOT contain session implementation
    temp.child(project_name)
        .child("src")
        .child("main.rs")
        .assert(predicate::path::exists())
        .assert(predicate::str::contains("impl AppSession").not());
}

#[test]
fn test_project_fails_if_directory_exists() {
    let temp = assert_fs::TempDir::new().unwrap();
    let project_name = "existing-project";

    // Create directory first
    temp.child(project_name).create_dir_all().unwrap();

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["new", project_name])
        .current_dir(&temp)
        .assert()
        .failure()
        .stderr(predicate::str::contains("already exists"));
}

#[test]
fn test_cargo_toml_contains_project_name() {
    let temp = assert_fs::TempDir::new().unwrap();
    let project_name = "my-awesome-project";

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["new", project_name])
        .current_dir(&temp)
        .assert()
        .success();

    temp.child(project_name)
        .child("Cargo.toml")
        .assert(predicate::str::contains(format!(
            "name = \"{project_name}\""
        )));
}

#[test]
fn test_creates_proper_migration_files() {
    let temp = assert_fs::TempDir::new().unwrap();
    let project_name = "migration-test";

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["new", project_name])
        .current_dir(&temp)
        .assert()
        .success();

    // Framework migrations run at boot via cja::db::run_migrations — the
    // generated migrations/ dir holds only .gitkeep.
    assert_migrations_hold_only_gitkeep(temp.child(project_name).child("migrations").path());
}

#[test]
fn test_no_jobs_carries_no_cja_migration_files() {
    let temp = assert_fs::TempDir::new().unwrap();
    let project_name = "no-job-migrations";

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["new", project_name, "--no-jobs"])
        .current_dir(&temp)
        .assert()
        .success();

    assert_migrations_hold_only_gitkeep(temp.child(project_name).child("migrations").path());
}

#[test]
fn test_no_cron_carries_no_cja_migration_files() {
    let temp = assert_fs::TempDir::new().unwrap();
    let project_name = "no-cron-migrations";

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["new", project_name, "--no-cron"])
        .current_dir(&temp)
        .assert()
        .success();

    assert_migrations_hold_only_gitkeep(temp.child(project_name).child("migrations").path());
}

#[test]
fn test_no_sessions_carries_no_cja_migration_files() {
    let temp = assert_fs::TempDir::new().unwrap();
    let project_name = "no-session-migrations";

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["new", project_name, "--no-sessions"])
        .current_dir(&temp)
        .assert()
        .success();

    assert_migrations_hold_only_gitkeep(temp.child(project_name).child("migrations").path());
}

#[test]
#[ignore = "Requires local crate installation"]
fn test_init_in_existing_project() {
    let temp = assert_fs::TempDir::new().unwrap();

    // Create a basic Cargo.toml
    temp.child("Cargo.toml")
        .write_str(
            r#"[package]
name = "test-existing-project"
version = "0.1.0"
edition = "2021"

[dependencies]
"#,
        )
        .unwrap();

    // Create src directory
    temp.child("src").create_dir_all().unwrap();
    temp.child("src/main.rs").write_str("fn main() {}").unwrap();

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["init", "--branch", "main"])
        .timeout(std::time::Duration::from_mins(5))
        .current_dir(&temp)
        .assert()
        .success()
        .stdout(predicate::str::contains("Successfully initialized CJA"));

    // Check that src/bin directory was created
    temp.child("src/bin").assert(predicate::path::is_dir());

    // Check that binary file was created with default name
    temp.child("src/bin/test-existing-project-cja.rs")
        .assert(predicate::path::exists());

    // Check that migrations directory was created
    temp.child("migrations").assert(predicate::path::is_dir());
}

#[test]
#[ignore = "Requires local crate installation"]
fn test_init_with_custom_bin_name() {
    let temp = assert_fs::TempDir::new().unwrap();

    // Create a basic Cargo.toml
    temp.child("Cargo.toml")
        .write_str(
            r#"[package]
name = "test-project"
version = "0.1.0"
edition = "2021"

[dependencies]
"#,
        )
        .unwrap();

    // Create src directory
    temp.child("src").create_dir_all().unwrap();
    temp.child("src/main.rs").write_str("fn main() {}").unwrap();

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["init", "--bin-name", "custom-server"])
        .current_dir(&temp)
        .assert()
        .success();

    // Check that binary file was created with custom name
    temp.child("src/bin/custom-server.rs")
        .assert(predicate::path::exists());
}

#[test]
#[ignore = "Requires local crate installation"]
fn test_init_fails_if_binary_exists() {
    let temp = assert_fs::TempDir::new().unwrap();

    // Create a basic Cargo.toml
    temp.child("Cargo.toml")
        .write_str(
            r#"[package]
name = "test-project"
version = "0.1.0"
edition = "2021"

[dependencies]
"#,
        )
        .unwrap();

    // Create src/bin directory and existing binary
    temp.child("src/bin").create_dir_all().unwrap();
    temp.child("src/bin/test-project.rs")
        .write_str("fn main() {}")
        .unwrap();

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.arg("init")
        .current_dir(&temp)
        .assert()
        .failure()
        .stderr(predicate::str::contains("Binary file"));
}

const FIXTURE_SHA: &str = "acc382c234cbb5e9f8125e065b8fb9f23c6ad6cd";
const DEFAULT_REPO: &str = "https://github.com/coreyja/cja";

fn new_project(
    parent: &Path,
    name: &str,
    override_sha: &str,
    args: &[&str],
) -> assert_cmd::assert::Assert {
    Command::cargo_bin("cja")
        .unwrap()
        .args(["new", name])
        .args(args)
        .env("CJA_CLI_BUILD_SHA_OVERRIDE", override_sha)
        .current_dir(parent)
        .assert()
        .success()
}

fn warning_count(assert: &assert_cmd::assert::Assert) -> usize {
    String::from_utf8_lossy(&assert.get_output().stderr)
        .matches(NO_SHA_WARNING)
        .count()
}

#[test]
fn test_new_project_generates_deploy_artifacts() {
    let temp = assert_fs::TempDir::new().unwrap();

    // (a) default: both pins and all five refs are the full build revision.
    let out = new_project(temp.path(), "deployable", FIXTURE_SHA, &[]);
    assert_eq!(warning_count(&out), 0);
    let project = temp.path().join("deployable");
    workflow::assert_wiring(&project, DEFAULT_REPO, "coreyja/cja", "rev", FIXTURE_SHA);
    for file in [
        "Dockerfile",
        "fly.toml",
        "deny.toml",
        "rust-toolchain.toml",
        "sqlx.toml",
        ".mise.toml",
        ".gitignore",
        ".dockerignore",
        ".github/workflows/ci.yml",
    ] {
        assert!(project.join(file).is_file(), "{file} missing");
    }
    let read = |f: &str| std::fs::read_to_string(project.join(f)).unwrap();
    assert!(read("Cargo.toml").contains("[lints.clippy]"));
    let dockerfile = read("Dockerfile");
    assert!(dockerfile.contains("cargo chef cook"));
    assert!(dockerfile.contains("--bin deployable"));
    let ci = read(".github/workflows/ci.yml");
    assert!(ci.contains(&format!(
        "coreyja/cja/.github/workflows/rust-test-pg.yml@{FIXTURE_SHA}"
    )));
    assert!(ci.contains("db-name: deployable_test"));
    assert!(read("sqlx.toml").contains("'TIMESTAMPTZ[]'"));
    assert!(read(".mise.toml").contains("deployable_dev"));
    assert!(read(".dockerignore").lines().any(|l| l == ".git"));
    let stdout = String::from_utf8_lossy(&out.get_output().stdout).into_owned();
    assert!(stdout.contains("calls cja's reusable workflows"));
    assert!(stdout.contains("FLY_DEPLOY_ENABLED=true"));
    assert!(!stdout.contains("For manual CI adoption"));

    // (b) explicit branch (with a slash) beats the override.
    let out = new_project(
        temp.path(),
        "branched",
        FIXTURE_SHA,
        &["--branch", "feature/ci"],
    );
    assert_eq!(warning_count(&out), 0);
    workflow::assert_wiring(
        &temp.path().join("branched"),
        DEFAULT_REPO,
        "coreyja/cja",
        "branch",
        "feature/ci",
    );

    // (c) no usable SHA: main fallback, warned exactly once.
    let out = new_project(temp.path(), "fallback", "unknown", &[]);
    assert_eq!(warning_count(&out), 1);
    workflow::assert_wiring(
        &temp.path().join("fallback"),
        DEFAULT_REPO,
        "coreyja/cja",
        "branch",
        "main",
    );

    // (d) production-like, no override: whatever SHA the CLI binary baked in
    // (a pushed commit in CI) pins both deps and all five refs consistently.
    let plain = assert_cmd::Command::cargo_bin("cja")
        .unwrap()
        .args(["new", "production"])
        .env_remove("CJA_CLI_BUILD_SHA_OVERRIDE")
        .current_dir(temp.path())
        .assert()
        .success();
    let plain_stdout = String::from_utf8_lossy(&plain.get_output().stdout).into_owned();
    assert!(plain_stdout.contains("calls cja's reusable workflows"));
    assert!(!plain_stdout.contains("For manual CI adoption"));
    workflow::assert_production_wiring(
        &temp.path().join("production"),
        DEFAULT_REPO,
        "coreyja/cja",
    );

    // Fork with a trailing .git: Cargo keeps it, the workflow slug drops it.
    let fork = "https://github.com/someone/cja-fork.git";
    new_project(temp.path(), "forked", FIXTURE_SHA, &["--github", fork]);
    workflow::assert_wiring(
        &temp.path().join("forked"),
        fork,
        "someone/cja-fork",
        "rev",
        FIXTURE_SHA,
    );
}

#[test]
fn test_new_project_minimal_scales_to_zero() {
    let temp = assert_fs::TempDir::new().unwrap();
    let service = |name: &str| -> toml::Value {
        let raw = std::fs::read_to_string(temp.path().join(name).join("fly.toml")).unwrap();
        raw.parse::<toml::Table>().unwrap()["http_service"].clone()
    };
    new_project(
        temp.path(),
        "tiny",
        FIXTURE_SHA,
        &["--no-jobs", "--no-cron"],
    );
    let tiny = service("tiny");
    assert_eq!(tiny["auto_stop_machines"].as_str(), Some("stop"));
    assert_eq!(tiny["min_machines_running"].as_integer(), Some(0));

    new_project(temp.path(), "full", FIXTURE_SHA, &[]);
    let full = service("full");
    assert_eq!(full["auto_stop_machines"].as_str(), Some("off"));
    assert_eq!(full["min_machines_running"].as_integer(), Some(1));
}

#[test]
fn test_new_project_unsupported_github_url_skips_ci() {
    let temp = assert_fs::TempDir::new().unwrap();
    let out = new_project(
        temp.path(),
        "sshapp",
        FIXTURE_SHA,
        &["--github", "git@github.com:coreyja/cja.git"],
    );
    let project = temp.path().join("sshapp");
    assert!(!project.join(".github/workflows/ci.yml").exists());
    assert!(project.join("Dockerfile").is_file());
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(stderr.contains("must be an https://github.com/ URL"));
    let stdout = String::from_utf8_lossy(&out.get_output().stdout).into_owned();
    assert!(stdout.contains("For manual CI adoption see coreyja/cja docs/ci.md"));
    // No caller claim and no Fly setup instructions either — only the
    // manual-adoption pointer belongs on the skipped-caller path.
    for absent in [
        "calls cja's reusable workflows",
        "fly launch --no-deploy",
        "flyctl secrets set",
        "FLY_DEPLOY_ENABLED",
        "COOKIE_KEY",
    ] {
        assert!(
            !stdout.contains(absent),
            "stdout must not mention {absent:?}"
        );
    }
}

#[test]
fn branch_text_is_never_a_template_placeholder() {
    let temp = assert_fs::TempDir::new().unwrap();
    let branch = "feature/@DB@";
    new_project(temp.path(), "app", FIXTURE_SHA, &["--branch", branch]);
    workflow::assert_wiring(
        &temp.path().join("app"),
        DEFAULT_REPO,
        "coreyja/cja",
        "branch",
        branch,
    );
}
