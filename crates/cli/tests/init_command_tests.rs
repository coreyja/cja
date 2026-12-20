use assert_cmd::Command;
use assert_fs::prelude::*;
use predicates::prelude::*;
use std::fmt::Write;
use std::fs;
use std::path::Path;
use std::time::Duration;

#[path = "support/bins.rs"]
mod bins;
#[path = "support/shim.rs"]
mod shim;
#[path = "support/workflow.rs"]
mod workflow;

const NO_SHA_WARNING: &str = "no usable git SHA";
use bins::cargo_metadata_bins;

/// A known-pushed cja commit, used as the build-SHA override for rev pinning.
const PUSHED_SHA: &str = "acc382c234cbb5e9f8125e065b8fb9f23c6ad6cd";

/// How long a full `cja init` may take: the cja `cargo add` clones the git
/// repository (there is no usable crates.io release).
const INIT_TIMEOUT: Duration = Duration::from_mins(5);

/// The new scaffold contract: `migrations/` holds the app's own migrations
/// only. cja's framework migrations run at boot via `cja::db::connect_and_migrate`,
/// so no cja `.sql` files are ever copied into an initialized project. The
/// entry list must be exactly `[".gitkeep"]` — an empty dir would pass a
/// per-entry check vacuously.
fn assert_migrations_hold_only_gitkeep(migrations: &Path) {
    let mut names: Vec<String> = fs::read_dir(migrations)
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
fn test_init_command_in_valid_project() {
    let temp = assert_fs::TempDir::new().unwrap();

    // Create a basic Cargo project structure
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
    temp.child("src/main.rs")
        .write_str("fn main() { println!(\"Hello, world!\"); }")
        .unwrap();

    // Run init command
    let mut cmd = Command::cargo_bin("cja").unwrap();
    let result = cmd
        .arg("init")
        .env("CJA_CLI_BUILD_SHA_OVERRIDE", PUSHED_SHA)
        .current_dir(&temp)
        .timeout(INIT_TIMEOUT)
        .assert()
        .success();
    assert_layout(temp.path(), "src/main.rs", "src/bin/test-project-cja.rs");
    result
        .stdout(predicate::str::contains(
            "creating the CJA binary as 'test-project-cja'",
        ))
        .stdout(predicate::str::contains("Successfully initialized CJA"))
        .stdout(predicate::str::contains(
            "cargo run --bin test-project-cja\n",
        ))
        // Fresh init wrote the caller: the manual-adoption branch must not
        // print at the same time.
        .stdout(predicate::str::contains("For manual CI adoption").not())
        .stdout(predicate::str::contains("calls cja's reusable workflows"));

    // Verify directory structure
    temp.child("src/bin").assert(predicate::path::is_dir());
    temp.child("src/bin/test-project-cja.rs")
        .assert(predicate::path::exists());
    temp.child("migrations").assert(predicate::path::is_dir());
    temp.child("build.rs").assert(predicate::path::exists());

    // Framework migrations run at boot via cja::db::connect_and_migrate — the
    // generated migrations/ dir holds only .gitkeep.
    assert_migrations_hold_only_gitkeep(temp.child("migrations").path());

    // Verify Cargo.toml was updated with [[bin]] section
    let cargo_content = fs::read_to_string(temp.child("Cargo.toml").path()).unwrap();
    assert!(cargo_content.contains("[[bin]]"));
    assert!(cargo_content.contains("name = \"test-project-cja\""));
    assert!(cargo_content.contains("path = \"src/bin/test-project-cja.rs\""));

    // The default cja dependency is a git one on the canonical repo, pinned
    // to the CLI's build SHA (overridden above to a known-pushed commit) —
    // exactly the line `cargo add cja --git ... --rev <sha>` writes
    // (there is no usable crates.io release). The version cargo add
    // appends comes from the remote manifest over the network, so don't pin
    // it here — the first release-please bump would turn that red.
    let cja_line = cargo_content
        .lines()
        .find(|line| line.starts_with("cja = "))
        .expect("cja dependency line missing");
    assert!(
        cja_line.contains(r#"git = "https://github.com/coreyja/cja""#),
        "cja dependency is not a git dep on the canonical repo:\n{cja_line}"
    );
    assert!(
        cja_line.contains(&format!(r#"rev = "{PUSHED_SHA}""#)),
        "cja dependency is not pinned to the build SHA:\n{cja_line}"
    );
    assert!(!cja_line.contains("branch ="), "{cja_line}");
    let build_line = cargo_content
        .lines()
        .find(|line| line.starts_with("cja-build = "))
        .expect("cja-build dependency line missing");
    assert!(
        build_line.contains(&format!(r#"rev = "{PUSHED_SHA}""#)),
        "cja-build is not pinned to the build SHA:\n{build_line}"
    );

    // Deploy artifacts and a caller whose refs match the Cargo pins.
    workflow::assert_wiring(
        temp.path(),
        "https://github.com/coreyja/cja",
        "coreyja/cja",
        "rev",
        PUSHED_SHA,
    );
    for file in ARTIFACTS {
        temp.child(file).assert(predicate::path::is_file());
    }
    let dockerfile = fs::read_to_string(temp.child("Dockerfile").path()).unwrap();
    assert!(dockerfile.contains("cargo build --release --bin test-project-cja"));
    assert!(dockerfile.contains("CMD [\"test-project-cja\"]"));
    assert!(cargo_content.contains("[lints.clippy]"));
    assert_eq!(cargo_content.matches("[lints").count(), 2);
}

/// Files `cja init` creates in a project that has none of them.
const ARTIFACTS: [&str; 9] = [
    "Dockerfile",
    "fly.toml",
    "deny.toml",
    "rust-toolchain.toml",
    "sqlx.toml",
    ".mise.toml",
    ".gitignore",
    ".dockerignore",
    ".github/workflows/ci.yml",
];

fn assert_no_artifacts(dir: &Path) {
    for file in ARTIFACTS {
        assert!(!dir.join(file).exists(), "{file} must not exist");
    }
    assert!(!dir.join(".github").exists());
}

#[test]
fn test_init_with_explicit_branch_main() {
    let temp = assert_fs::TempDir::new().unwrap();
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
    temp.child("src").create_dir_all().unwrap();
    temp.child("src/main.rs").write_str("fn main() {}").unwrap();

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["init", "--branch", "main"])
        .env("CJA_CLI_BUILD_SHA_OVERRIDE", PUSHED_SHA)
        .current_dir(&temp)
        .timeout(INIT_TIMEOUT)
        .assert()
        .success()
        .stdout(predicate::str::contains("cargo run --bin test-project-cja"));
    assert!(temp.child("src/bin/test-project-cja.rs").exists());

    let cargo_content = fs::read_to_string(temp.child("Cargo.toml").path()).unwrap();
    for prefix in ["cja = ", "cja-build = "] {
        let line = cargo_content
            .lines()
            .find(|l| l.starts_with(prefix))
            .unwrap_or_else(|| panic!("{prefix} line missing"));
        assert!(line.contains(r#"branch = "main""#), "{line}");
        assert!(!line.contains("rev ="), "{line}");
    }
}

#[test]
fn test_init_unfetchable_rev_fails_with_hint() {
    let temp = assert_fs::TempDir::new().unwrap();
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
    temp.child("src").create_dir_all().unwrap();
    temp.child("src/main.rs").write_str("fn main() {}").unwrap();

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.arg("init")
        .env(
            "CJA_CLI_BUILD_SHA_OVERRIDE",
            "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
        )
        .current_dir(&temp)
        .timeout(INIT_TIMEOUT)
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "cargo add failed for rev deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
        ))
        .stderr(predicate::str::contains("--branch"));
}

#[test]
fn test_init_with_custom_bin_name() {
    let temp = assert_fs::TempDir::new().unwrap();

    temp.child("Cargo.toml")
        .write_str(
            r#"[package]
name = "my-package"
version = "0.1.0"
edition = "2021"
"#,
        )
        .unwrap();

    temp.child("src").create_dir_all().unwrap();
    temp.child("src/lib.rs")
        .write_str("pub fn hello() {}")
        .unwrap();

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["init", "--branch", "main", "--bin-name", "web-server"])
        .current_dir(&temp)
        .timeout(INIT_TIMEOUT)
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Binary created at: src/bin/web-server.rs",
        ))
        .stdout(predicate::str::contains("cargo run --bin web-server"));

    // Verify custom binary was created
    temp.child("src/bin/web-server.rs")
        .assert(predicate::path::exists());

    // Verify Cargo.toml has correct bin entry
    let cargo_content = fs::read_to_string(temp.child("Cargo.toml").path()).unwrap();
    assert!(cargo_content.contains("name = \"web-server\""));
    assert!(cargo_content.contains("path = \"src/bin/web-server.rs\""));
}

#[test]
fn test_init_with_no_jobs_flag() {
    let temp = assert_fs::TempDir::new().unwrap();

    temp.child("Cargo.toml")
        .write_str(
            r#"[package]
name = "test-project"
version = "0.1.0"
edition = "2021"
"#,
        )
        .unwrap();

    temp.child("src").create_dir_all().unwrap();
    temp.child("src/main.rs").write_str("fn main() {}").unwrap();

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["init", "--branch", "main", "--no-jobs"])
        .current_dir(&temp)
        .timeout(INIT_TIMEOUT)
        .assert()
        .success();

    // Framework migrations run at boot via cja::db::connect_and_migrate — no cja
    // .sql files, with or without jobs.
    assert_migrations_hold_only_gitkeep(temp.child("migrations").path());

    // Verify binary doesn't contain jobs code
    let binary_content =
        fs::read_to_string(temp.child("src/bin/test-project-cja.rs").path()).unwrap();
    assert!(!binary_content.contains("mod jobs"));
    assert!(!binary_content.contains("impl_job_registry!"));
}

#[test]
fn test_init_with_no_cron_flag() {
    let temp = assert_fs::TempDir::new().unwrap();

    temp.child("Cargo.toml")
        .write_str(
            r#"[package]
name = "test-project"
version = "0.1.0"
edition = "2021"
"#,
        )
        .unwrap();

    temp.child("src").create_dir_all().unwrap();
    temp.child("src/main.rs").write_str("fn main() {}").unwrap();

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["init", "--branch", "main", "--no-cron"])
        .current_dir(&temp)
        .timeout(INIT_TIMEOUT)
        .assert()
        .success();

    // Framework migrations run at boot via cja::db::connect_and_migrate — no cja
    // .sql files, with or without cron.
    assert_migrations_hold_only_gitkeep(temp.child("migrations").path());

    // Verify binary doesn't contain cron code
    let binary_content =
        fs::read_to_string(temp.child("src/bin/test-project-cja.rs").path()).unwrap();
    assert!(!binary_content.contains("mod cron"));
    assert!(!binary_content.contains("CronRegistry"));
}

#[test]
fn test_init_with_no_sessions_flag() {
    let temp = assert_fs::TempDir::new().unwrap();

    temp.child("Cargo.toml")
        .write_str(
            r#"[package]
name = "test-project"
version = "0.1.0"
edition = "2021"
"#,
        )
        .unwrap();

    temp.child("src").create_dir_all().unwrap();
    temp.child("src/main.rs").write_str("fn main() {}").unwrap();

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["init", "--branch", "main", "--no-sessions"])
        .current_dir(&temp)
        .timeout(INIT_TIMEOUT)
        .assert()
        .success();

    // Framework migrations run at boot via cja::db::connect_and_migrate — no cja
    // .sql files, with or without sessions.
    assert_migrations_hold_only_gitkeep(temp.child("migrations").path());

    // Verify binary doesn't contain session code
    let binary_content =
        fs::read_to_string(temp.child("src/bin/test-project-cja.rs").path()).unwrap();
    assert!(!binary_content.contains("impl AppSession"));
    assert!(!binary_content.contains("struct SiteSession"));
}

#[test]
fn test_init_with_all_no_flags() {
    let temp = assert_fs::TempDir::new().unwrap();

    temp.child("Cargo.toml")
        .write_str(
            r#"[package]
name = "test-project"
version = "0.1.0"
edition = "2021"
"#,
        )
        .unwrap();

    temp.child("src").create_dir_all().unwrap();
    temp.child("src/main.rs").write_str("fn main() {}").unwrap();

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args([
        "init",
        "--branch",
        "main",
        "--no-jobs",
        "--no-cron",
        "--no-sessions",
    ])
    .current_dir(&temp)
    .timeout(INIT_TIMEOUT)
    .assert()
    .success()
    .stderr(predicate::str::contains("--no-jobs implies --no-cron"));

    // Verify migrations dir holds only .gitkeep
    let migrations_dir = temp.child("migrations");
    migrations_dir.assert(predicate::path::is_dir());
    assert_migrations_hold_only_gitkeep(migrations_dir.path());
}

#[test]
fn test_init_fails_if_binary_already_exists() {
    let temp = assert_fs::TempDir::new().unwrap();

    temp.child("Cargo.toml")
        .write_str(
            r#"[package]
name = "test-project"
version = "0.1.0"
edition = "2021"
"#,
        )
        .unwrap();

    // Create existing binary
    temp.child("src/bin").create_dir_all().unwrap();
    temp.child("src/bin/test-project.rs")
        .write_str("fn main() {}")
        .unwrap();

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["init", "--branch", "main"])
        .current_dir(&temp)
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Binary file 'src/bin/test-project.rs' already exists",
        ));
}

#[test]
fn test_init_creates_build_rs_if_missing() {
    let temp = assert_fs::TempDir::new().unwrap();

    temp.child("Cargo.toml")
        .write_str(
            r#"[package]
name = "test-project"
version = "0.1.0"
edition = "2021"
"#,
        )
        .unwrap();

    temp.child("src").create_dir_all().unwrap();
    temp.child("src/main.rs").write_str("fn main() {}").unwrap();

    // Ensure build.rs doesn't exist
    temp.child("build.rs")
        .assert(predicate::path::exists().not());

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["init", "--branch", "main"])
        .current_dir(&temp)
        .timeout(INIT_TIMEOUT)
        .assert()
        .success();

    // Verify build.rs was created
    temp.child("build.rs").assert(predicate::path::exists());

    // Verify build.rs content
    let build_content = fs::read_to_string(temp.child("build.rs").path()).unwrap();
    assert!(build_content.contains("cja_build::emit_build_info()"));
}

#[test]
fn test_init_preserves_existing_build_rs() {
    let temp = assert_fs::TempDir::new().unwrap();

    temp.child("Cargo.toml")
        .write_str(
            r#"[package]
name = "test-project"
version = "0.1.0"
edition = "2021"
"#,
        )
        .unwrap();

    temp.child("src").create_dir_all().unwrap();
    temp.child("src/main.rs").write_str("fn main() {}").unwrap();

    // Create existing build.rs with custom content
    let custom_build_content = "// Custom build script\nfn main() { println!(\"Custom build\"); }";
    temp.child("build.rs")
        .write_str(custom_build_content)
        .unwrap();

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["init", "--branch", "main"])
        .current_dir(&temp)
        .timeout(INIT_TIMEOUT)
        .assert()
        .success();

    // Verify build.rs still has original content
    let build_content = fs::read_to_string(temp.child("build.rs").path()).unwrap();
    assert_eq!(build_content, custom_build_content);
}

#[test]
fn test_init_workspace_member() {
    let temp = assert_fs::TempDir::new().unwrap();

    // Create a workspace root
    temp.child("Cargo.toml")
        .write_str(
            r#"[workspace]
members = ["my-app"]
"#,
        )
        .unwrap();

    // Create member project
    temp.child("my-app").create_dir_all().unwrap();
    temp.child("my-app/Cargo.toml")
        .write_str(
            r#"[package]
name = "my-app"
version = "0.1.0"
edition = "2021"
"#,
        )
        .unwrap();

    temp.child("my-app/src").create_dir_all().unwrap();
    temp.child("my-app/src/main.rs")
        .write_str("fn main() {}")
        .unwrap();

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["init", "--branch", "main"])
        .current_dir(temp.child("my-app").path())
        .timeout(INIT_TIMEOUT)
        .assert()
        .success();

    // Verify files were created in the member directory
    temp.child("my-app/src/bin/my-app-cja.rs")
        .assert(predicate::path::exists());
    temp.child("my-app/migrations")
        .assert(predicate::path::is_dir());
}

#[test]
fn test_init_handles_missing_package_name_gracefully() {
    let temp = assert_fs::TempDir::new().unwrap();

    // Create invalid Cargo.toml without package section
    temp.child("Cargo.toml")
        .write_str(
            r#"[dependencies]
serde = "1.0"
"#,
        )
        .unwrap();

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["init", "--branch", "main"])
        .current_dir(&temp)
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Could not find package name in Cargo.toml",
        ));
}

#[test]
fn test_init_creates_migrations_dir_if_missing() {
    let temp = assert_fs::TempDir::new().unwrap();

    temp.child("Cargo.toml")
        .write_str(
            r#"[package]
name = "test-project"
version = "0.1.0"
edition = "2021"
"#,
        )
        .unwrap();

    temp.child("src").create_dir_all().unwrap();
    temp.child("src/main.rs").write_str("fn main() {}").unwrap();

    // Ensure migrations directory doesn't exist
    temp.child("migrations")
        .assert(predicate::path::exists().not());

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["init", "--branch", "main"])
        .current_dir(&temp)
        .timeout(INIT_TIMEOUT)
        .assert()
        .success();

    // Verify migrations directory was created
    temp.child("migrations").assert(predicate::path::is_dir());
}

#[test]
fn test_init_preserves_existing_migrations_dir() {
    let temp = assert_fs::TempDir::new().unwrap();

    temp.child("Cargo.toml")
        .write_str(
            r#"[package]
name = "test-project"
version = "0.1.0"
edition = "2021"
"#,
        )
        .unwrap();

    temp.child("src").create_dir_all().unwrap();
    temp.child("src/main.rs").write_str("fn main() {}").unwrap();

    // Create existing migrations directory with a file
    temp.child("migrations").create_dir_all().unwrap();
    temp.child("migrations/existing.sql")
        .write_str("-- Existing migration")
        .unwrap();

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["init", "--branch", "main"])
        .current_dir(&temp)
        .timeout(INIT_TIMEOUT)
        .assert()
        .success()
        // A pre-existing migrations dir with .sql files gets the shared-
        // _sqlx_migrations warning on stderr.
        .stderr(predicate::str::contains("VersionMissing"))
        .stderr(predicate::str::contains("--ignore-missing"));

    // Verify existing migration is preserved
    temp.child("migrations/existing.sql")
        .assert(predicate::path::exists());

    // And no cja migration copies are added (framework migrations run at
    // boot via cja::db::connect_and_migrate)
    let entries = fs::read_dir(temp.child("migrations").path()).unwrap();
    let names: Vec<String> = entries
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, vec!["existing.sql".to_string()]);
}

/// Negative counterpart of `test_init_preserves_existing_migrations_dir`:
/// the shared-`_sqlx_migrations` warning only fires when migrations/
/// already holds `.sql` files. A missing migrations dir (the fresh-project
/// case) and a `.gitkeep`-only dir (what `cja new`/`cja init` leave behind)
/// must both print no `VersionMissing` warning — otherwise every clean
/// scaffold would cry wolf.
#[test]
fn test_init_fresh_migrations_dir_prints_no_version_missing_warning() {
    for existing_dir in [false, true] {
        let temp = assert_fs::TempDir::new().unwrap();

        temp.child("Cargo.toml")
            .write_str(
                r#"[package]
name = "test-project"
version = "0.1.0"
edition = "2021"
"#,
            )
            .unwrap();

        temp.child("src").create_dir_all().unwrap();
        temp.child("src/main.rs").write_str("fn main() {}").unwrap();

        if existing_dir {
            temp.child("migrations").create_dir_all().unwrap();
            temp.child("migrations/.gitkeep").write_str("").unwrap();
        }

        let mut cmd = Command::cargo_bin("cja").unwrap();
        cmd.args(["init", "--branch", "main"])
            .current_dir(&temp)
            .timeout(INIT_TIMEOUT)
            .assert()
            .success()
            // No shared-_sqlx_migrations warning for a clean migrations dir
            // (its text is the only place init says "VersionMissing").
            .stderr(predicate::str::contains("VersionMissing").not());

        assert_migrations_hold_only_gitkeep(temp.child("migrations").path());
    }
}

#[test]
fn test_init_updates_cargo_toml_correctly() {
    let temp = assert_fs::TempDir::new().unwrap();

    temp.child("Cargo.toml")
        .write_str(
            r#"[package]
name = "test-project"
version = "0.1.0"
edition = "2021"

[dependencies]
serde = "1.0"

[dev-dependencies]
test-case = "3.0"
"#,
        )
        .unwrap();

    temp.child("src").create_dir_all().unwrap();
    temp.child("src/main.rs").write_str("fn main() {}").unwrap();

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["init", "--branch", "main"])
        .current_dir(&temp)
        .timeout(INIT_TIMEOUT)
        .assert()
        .success();

    // Read updated Cargo.toml
    let cargo_content = fs::read_to_string(temp.child("Cargo.toml").path()).unwrap();

    // Verify original content is preserved (cargo may reformat dependencies)
    assert!(cargo_content.contains("[dependencies]"));
    assert!(cargo_content.contains("serde")); // Cargo may reformat this
    assert!(cargo_content.contains("[dev-dependencies]"));
    assert!(cargo_content.contains("test-case"));

    // Verify new bin section is added
    assert!(cargo_content.contains("[[bin]]"));
    assert!(cargo_content.contains("name = \"test-project-cja\""));
    assert!(cargo_content.contains("path = \"src/bin/test-project-cja.rs\""));
}

#[test]
fn test_init_skips_duplicate_bin_entry() {
    let temp = assert_fs::TempDir::new().unwrap();

    temp.child("Cargo.toml")
        .write_str(
            r#"[package]
name = "test-project"
version = "0.1.0"
edition = "2021"

[[bin]]
name = "test-project"
path = "src/bin/old-binary.rs"
"#,
        )
        .unwrap();

    temp.child("src").create_dir_all().unwrap();
    temp.child("src/main.rs").write_str("fn main() {}").unwrap();

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["init", "--branch", "main", "--bin-name", "test-project"])
        .current_dir(&temp)
        .timeout(INIT_TIMEOUT)
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "A binary named 'test-project' already exists in Cargo.toml",
        ));
}

fn assert_layout(dir: &Path, original: &str, generated: &str) {
    let bins = cargo_metadata_bins(dir);
    for (name, path) in [("test-project", original), ("test-project-cja", generated)] {
        assert!(
            bins.iter().any(|(n, p)| n == name && p.ends_with(path)),
            "missing {name} at {path}: {bins:?}"
        );
    }
}

fn fixture(path: &str, declared: bool) -> assert_fs::TempDir {
    let dir = assert_fs::TempDir::new().unwrap();
    let mut manifest = String::from(
        "[package]\nname = \"test-project\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    if declared {
        write!(
            manifest,
            "[[bin]]\nname = \"test-project\"\npath = \"{path}\"\n"
        )
        .unwrap();
    }
    dir.child("Cargo.toml").write_str(&manifest).unwrap();
    dir.child(path).write_str("fn main() {}").unwrap();
    dir
}

fn init(dir: &Path) -> Command {
    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["init", "--branch", "main"])
        .current_dir(dir)
        .timeout(INIT_TIMEOUT);
    cmd
}

#[test]
fn test_init_refuses_bin_name_owned_by_src_main_rs() {
    let dir = fixture("src/main.rs", false);
    init(dir.path())
        .args(["--bin-name", "test-project"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("src/main.rs"))
        .stderr(predicate::str::contains(
            "Pass --bin-name with a different name",
        ));
    assert!(!dir.child("src/bin").exists());
    assert_no_artifacts(dir.path());
}

fn check_declared(path: &str) {
    let dir = fixture(path, true);
    assert_eq!(dir.child("src/main.rs").exists(), path == "src/main.rs");
    init(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "creating the CJA binary as 'test-project-cja'",
        ));
    assert_eq!(fs::read(dir.child(path).path()).unwrap(), b"fn main() {}");
    assert!(dir.child("src/bin/test-project-cja.rs").exists());
    let manifest = fs::read_to_string(dir.child("Cargo.toml").path()).unwrap();
    for name in ["test-project", "test-project-cja"] {
        assert!(manifest.contains(&format!("name = \"{name}\"")));
    }
    assert_layout(dir.path(), path, "src/bin/test-project-cja.rs");
}

#[test]
fn test_init_derives_cja_name_when_manifest_declares_package_bin() {
    check_declared("src/main.rs");
}
#[test]
fn test_init_derives_cja_name_for_declared_bin_without_main() {
    check_declared("src/old.rs");
}

#[test]
fn test_init_refuses_directory_bin_collision() {
    let entry = "src/bin/test-project-cja/main.rs";
    for explicit in [false, true] {
        let dir = fixture("src/main.rs", false);
        dir.child(entry)
            .write_str("fn main() { println!(\"original\"); }")
            .unwrap();
        let snapshot =
            || ["Cargo.toml", "src/main.rs", entry].map(|p| fs::read(dir.child(p).path()).unwrap());
        let before = snapshot();
        let bins = cargo_metadata_bins(dir.path());
        assert_layout(dir.path(), "src/main.rs", entry);
        let mut cmd = init(dir.path());
        if explicit {
            cmd.args(["--bin-name", "test-project-cja"]);
        }
        cmd.assert()
            .failure()
            .stderr(predicate::str::contains(entry))
            .stderr(predicate::str::contains("--bin-name with a different name"));
        assert_eq!(snapshot(), before);
        assert_eq!(cargo_metadata_bins(dir.path()), bins);
        for path in ["src/bin/test-project-cja.rs", "migrations", "build.rs"] {
            assert!(!dir.child(path).exists());
        }
        assert_no_artifacts(dir.path());
    }
}

const REPO: &str = "https://github.com/coreyja/cja";
const FIXTURE_SHA: &str = "acc382c234cbb5e9f8125e065b8fb9f23c6ad6cd";

/// Package-only fixture (no dependency tables, so the cargo shim can append).
fn plain_fixture() -> assert_fs::TempDir {
    let dir = assert_fs::TempDir::new().unwrap();
    dir.child("Cargo.toml")
        .write_str("[package]\nname = \"test-project\"\nversion = \"0.1.0\"\nedition = \"2021\"\n")
        .unwrap();
    dir.child("src/main.rs").write_str("fn main() {}").unwrap();
    dir
}

struct ShimRun {
    assert: assert_cmd::assert::Assert,
    log: Vec<String>,
}

/// Run `cja init` with a cargo shim: no network, and the real `cargo add`
/// arguments are captured. `build_sha` `Some(v)` sets the test-only override
/// env var; `None` leaves the CLI's baked build SHA in place (the
/// production-like pin path).
#[cfg(unix)]
fn shim_init(dir: &Path, build_sha: Option<&str>, args: &[&str]) -> ShimRun {
    let (shim_bin, log) = shim::install_cargo_shim(dir);
    let path = format!(
        "{}:{}",
        shim_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.arg("init")
        .args(args)
        .env("PATH", path)
        .env("CJA_SHIM_LOG", &log)
        .env(
            "CJA_REAL_CARGO",
            std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()),
        );
    if let Some(sha) = build_sha {
        cmd.env("CJA_CLI_BUILD_SHA_OVERRIDE", sha);
    }
    let assert = cmd
        .current_dir(dir)
        .timeout(INIT_TIMEOUT)
        .assert()
        .success();
    let log = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    ShimRun { assert, log }
}

fn warnings(run: &ShimRun) -> usize {
    String::from_utf8_lossy(&run.assert.get_output().stderr)
        .matches(NO_SHA_WARNING)
        .count()
}

/// The exact list on the `Also created: a, b, ...` stdout line — parsed, not
/// substring-matched, so a wrongly-listed (or missing) artifact fails wherever
/// it sits in the line.
fn created_list(stdout: &str) -> Vec<String> {
    let line = stdout
        .lines()
        .find(|l| l.starts_with("Also created: "))
        .expect("no 'Also created' line on stdout");
    line.strip_prefix("Also created: ")
        .unwrap()
        .split(", ")
        .map(str::to_owned)
        .collect()
}

/// Next-step prose that only belongs to the generated-caller case: when
/// ci.yml was skipped or preserved, the caller claim AND every Fly setup
/// line must be absent, while the manual adoption pointer is the only CI
/// advice printed.
fn assert_no_generated_ci_instructions(stdout: &str) {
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
    assert!(
        stdout.contains("For manual CI adoption see coreyja/cja docs/ci.md"),
        "manual adoption pointer missing"
    );
}

#[cfg(unix)]
#[test]
fn test_init_workflow_refs_match_pins_without_network() {
    // (a) override rev
    let dir = plain_fixture();
    let run = shim_init(dir.path(), Some(FIXTURE_SHA), &[]);
    assert_eq!(warnings(&run), 0);
    // build=1 and nodefault=1 for cja-build only: the log records the
    // flags the CLI actually passed, so a dropped --no-default-features (or
    // one invented for the plain cja dependency) is a test failure.
    assert_eq!(
        run.log,
        vec![
            format!("cja|{REPO}|rev|{FIXTURE_SHA}|0|0"),
            format!("cja-build|{REPO}|rev|{FIXTURE_SHA}|1|1"),
        ]
    );
    workflow::assert_wiring(dir.path(), REPO, "coreyja/cja", "rev", FIXTURE_SHA);
    let manifest: toml::Table = fs::read_to_string(dir.child("Cargo.toml").path())
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        manifest["build-dependencies"]["cja-build"]["default-features"].as_bool(),
        Some(false),
        "cja-build must be added with --no-default-features"
    );
    assert!(
        manifest["dependencies"]["cja"]
            .get("default-features")
            .is_none(),
        "the plain cja dependency must not carry default-features"
    );
    let ci = fs::read_to_string(dir.child(".github/workflows/ci.yml").path()).unwrap();
    assert!(ci.contains("db-name: test-project_test"));

    // (b) explicit branch with a slash beats the override
    let dir = plain_fixture();
    let run = shim_init(dir.path(), Some(FIXTURE_SHA), &["--branch", "feature/ci"]);
    assert_eq!(warnings(&run), 0);
    workflow::assert_wiring(dir.path(), REPO, "coreyja/cja", "branch", "feature/ci");

    // (c) unusable SHA: warned once, main
    let dir = plain_fixture();
    let run = shim_init(dir.path(), Some("unknown"), &[]);
    assert_eq!(warnings(&run), 1);
    workflow::assert_wiring(dir.path(), REPO, "coreyja/cja", "branch", "main");

    // fork with trailing .git
    let dir = plain_fixture();
    let fork = "https://github.com/someone/cja-fork.git";
    shim_init(dir.path(), Some(FIXTURE_SHA), &["--github", fork]);
    workflow::assert_wiring(dir.path(), fork, "someone/cja-fork", "rev", FIXTURE_SHA);

    // (d) production-like, no override: the CLI's baked build SHA (a pushed
    // commit in CI) pins both dependencies, and the caller's five refs must
    // agree with whatever it is — checked via the unmodified manifest.
    let dir = plain_fixture();
    let run = shim_init(dir.path(), None, &[]);
    workflow::assert_production_wiring(dir.path(), REPO, "coreyja/cja");
    // Both dependency adds ran, with the same kind as the manifest records.
    assert_eq!(run.log.len(), 2);
    let manifest: toml::Table = fs::read_to_string(dir.child("Cargo.toml").path())
        .unwrap()
        .parse()
        .unwrap();
    let kind = if manifest["dependencies"]["cja"].get("rev").is_some() {
        "rev"
    } else {
        "branch"
    };
    for line in &run.log {
        assert!(
            line.contains(&format!("|{kind}|")),
            "log {line} vs manifest {kind}"
        );
    }
}

#[cfg(unix)]
#[test]
fn test_init_unsupported_github_url_skips_ci() {
    let dir = plain_fixture();
    let run = shim_init(
        dir.path(),
        Some(FIXTURE_SHA),
        &["--github", "git@github.com:coreyja/cja.git"],
    );
    assert!(!dir.child(".github/workflows/ci.yml").exists());
    dir.child("Dockerfile").assert(predicate::path::is_file());
    let out = run.assert.get_output();
    assert!(String::from_utf8_lossy(&out.stderr).contains("must be an https://github.com/ URL"));
    // Only manual-adoption advice: no caller claim, no Fly setup lines.
    assert_no_generated_ci_instructions(&String::from_utf8_lossy(&out.stdout));
    // Everything except ci.yml was still created.
    assert_eq!(
        created_list(&String::from_utf8_lossy(&out.stdout)),
        [
            "rust-toolchain.toml",
            "Dockerfile",
            "fly.toml",
            "deny.toml",
            ".mise.toml",
            ".gitignore",
            ".dockerignore",
        ]
        .map(str::to_owned)
    );
}

#[cfg(unix)]
#[test]
fn test_init_targets_resolved_binary_in_artifacts() {
    for (args, bin, derived) in [
        (vec![], "test-project-cja", true),
        (vec!["--bin-name", "web"], "web", false),
    ] {
        let dir = plain_fixture();
        let run = shim_init(dir.path(), Some(FIXTURE_SHA), &args);
        let original = fs::read(dir.child("src/main.rs").path()).unwrap();
        assert_eq!(original, b"fn main() {}");
        let stdout = String::from_utf8_lossy(&run.assert.get_output().stdout).into_owned();
        assert_eq!(stdout.contains("creating the CJA binary as"), derived);
        let docker = fs::read_to_string(dir.child("Dockerfile").path()).unwrap();
        assert!(docker.contains(&format!("cargo build --release --bin {bin}\n")));
        assert!(docker.contains(&format!(
            "COPY --from=builder /app/target/release/{bin} /usr/local/bin/{bin}\n"
        )));
        assert!(docker.contains(&format!("RUN ! ldd /usr/local/bin/{bin} ")));
        assert!(docker.contains(&format!("CMD [\"{bin}\"]")));
        let manifest = fs::read_to_string(dir.child("Cargo.toml").path()).unwrap();
        assert!(manifest.contains(&format!("name = \"{bin}\"")));
        assert!(manifest.contains(&format!("path = \"src/bin/{bin}.rs\"")));
        dir.child(format!("src/bin/{bin}.rs"))
            .assert(predicate::path::is_file());
        // fly app and DB names follow the package, not the binary.
        let fly = fs::read_to_string(dir.child("fly.toml").path()).unwrap();
        assert!(fly.contains("app = \"test-project\""));
    }
}

#[cfg(unix)]
#[test]
fn test_init_does_not_overwrite_existing_artifacts() {
    // Fresh project first: the caller claim and opt-in instructions are
    // printed, the manual-adoption advice is absent, and the created list is
    // the full artifact set in creation order.
    let fresh = plain_fixture();
    let run = shim_init(fresh.path(), Some(FIXTURE_SHA), &[]);
    let stdout = String::from_utf8_lossy(&run.assert.get_output().stdout).into_owned();
    assert!(stdout.contains("calls cja's reusable workflows"));
    assert!(stdout.contains("FLY_DEPLOY_ENABLED=true"));
    assert!(!stdout.contains("For manual CI adoption"));
    assert_eq!(
        created_list(&stdout),
        [
            "rust-toolchain.toml",
            "Dockerfile",
            "fly.toml",
            "deny.toml",
            ".mise.toml",
            ".gitignore",
            ".dockerignore",
            ".github/workflows/ci.yml",
        ]
        .map(str::to_owned)
    );

    let dir = plain_fixture();
    dir.child("fly.toml").write_str("# sentinel fly\n").unwrap();
    dir.child(".github/workflows/ci.yml")
        .write_str("# sentinel ci\n")
        .unwrap();
    let run = shim_init(dir.path(), Some(FIXTURE_SHA), &[]);
    assert_eq!(
        fs::read_to_string(dir.child("fly.toml").path()).unwrap(),
        "# sentinel fly\n"
    );
    assert_eq!(
        fs::read_to_string(dir.child(".github/workflows/ci.yml").path()).unwrap(),
        "# sentinel ci\n"
    );
    dir.child("Dockerfile").assert(predicate::path::is_file());
    let stdout = String::from_utf8_lossy(&run.assert.get_output().stdout).into_owned();
    // The preserved files are exactly the two missing from the created list —
    // compared as the parsed list, not as the first entry, so a preserved
    // file re-listed anywhere in the line fails.
    assert_eq!(
        created_list(&stdout),
        [
            "rust-toolchain.toml",
            "Dockerfile",
            "deny.toml",
            ".mise.toml",
            ".gitignore",
            ".dockerignore",
        ]
        .map(str::to_owned)
    );
    assert_no_generated_ci_instructions(&stdout);
}

#[cfg(unix)]
#[test]
fn test_init_generates_deploy_artifacts_once() {
    let dir = plain_fixture();
    shim_init(dir.path(), Some(FIXTURE_SHA), &[]);
    for file in ARTIFACTS {
        dir.child(file).assert(predicate::path::is_file());
    }
    let manifest = fs::read_to_string(dir.child("Cargo.toml").path()).unwrap();
    assert_eq!(manifest.matches("[lints.clippy]").count(), 1);
    assert_eq!(manifest.matches("[lints.rust]").count(), 1);
}

#[cfg(unix)]
#[test]
fn test_init_does_not_duplicate_lints() {
    let dir = assert_fs::TempDir::new().unwrap();
    dir.child("Cargo.toml")
        .write_str("[package]\nname = \"test-project\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lints]\nworkspace = false\n")
        .unwrap();
    dir.child("src/main.rs").write_str("fn main() {}").unwrap();
    let run = shim_init(dir.path(), Some(FIXTURE_SHA), &[]);
    let manifest = fs::read_to_string(dir.child("Cargo.toml").path()).unwrap();
    assert_eq!(manifest.matches("[lints").count(), 1);
    assert!(!manifest.contains("[lints.clippy]"));
    assert!(String::from_utf8_lossy(&run.assert.get_output().stdout).contains("Skipping [lints]"));
}
