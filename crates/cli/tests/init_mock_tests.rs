use assert_cmd::Command;
use assert_fs::prelude::*;
use predicates::prelude::*;

// These tests focus on testing init command behavior without actually running cargo add
// They verify the command line parsing and basic file creation logic

#[test]
fn test_init_requires_cargo_toml() {
    let temp = assert_fs::TempDir::new().unwrap();

    // No Cargo.toml in directory
    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.arg("init")
        .current_dir(&temp)
        .assert()
        .failure()
        .stderr(predicate::str::contains("No Cargo.toml found"));
}

#[test]
fn test_init_help_shows_all_options() {
    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["init", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Initialize CJA in an existing Rust project",
        ))
        .stdout(predicate::str::contains("--bin-name"))
        .stdout(predicate::str::contains("--no-cron"))
        .stdout(predicate::str::contains("--no-jobs"))
        .stdout(predicate::str::contains("--no-sessions"))
        .stdout(predicate::str::contains("--github"))
        .stdout(predicate::str::contains("--branch"));
}

#[test]
fn test_init_invalid_cargo_toml() {
    let temp = assert_fs::TempDir::new().unwrap();

    // Create invalid Cargo.toml
    temp.child("Cargo.toml")
        .write_str("invalid toml content")
        .unwrap();

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.arg("init")
        .current_dir(&temp)
        .assert()
        .failure()
        .stderr(predicate::str::contains("Failed to parse Cargo.toml"));
}

#[test]
fn test_init_missing_package_section() {
    let temp = assert_fs::TempDir::new().unwrap();

    // Create Cargo.toml without package section
    temp.child("Cargo.toml")
        .write_str(
            r#"[dependencies]
serde = "1.0"
"#,
        )
        .unwrap();

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.arg("init")
        .current_dir(&temp)
        .assert()
        .failure()
        .stderr(predicate::str::contains("Could not find package name"));
}

#[test]
fn test_init_with_github_flag_accepts_custom_repo() {
    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["init", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Git repository for the cja dependency",
        ));
}

#[test]
fn test_init_github_flag_has_default_value() {
    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["init", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "default: https://github.com/coreyja/cja",
        ));
}

#[test]
fn test_init_branch_help_documents_rev_default() {
    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["init", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "pin to the git revision this CLI was built from",
        ))
        .stdout(predicate::str::contains(
            "with --github, the fork must contain that commit",
        ))
        .stdout(predicate::str::contains("default: main").not());
}

#[test]
fn test_init_warnings_for_no_jobs_and_no_cron() {
    let temp = assert_fs::TempDir::new().unwrap();

    temp.child("Cargo.toml")
        .write_str(
            r#"[package]
name = "test"
version = "0.1.0"
edition = "2021"

[dependencies]
"#,
        )
        .unwrap();

    // Create src/main.rs so cargo add doesn't fail
    temp.child("src").create_dir_all().unwrap();
    temp.child("src/main.rs").write_str("fn main() {}").unwrap();

    // This test only checks if the warning would be shown, not the full init process
    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["init", "--branch", "main", "--no-jobs", "--no-cron"])
        .current_dir(&temp)
        .timeout(std::time::Duration::from_secs(5))
        .assert()
        .stderr(predicate::str::contains("--no-jobs implies --no-cron"));
}

#[test]
fn test_init_bails_when_cja_build_add_fails() {
    // A PATH shim replaces `cargo`: it fails ONLY the `cja-build` add and
    // succeeds for every other `cargo add`. Network-free.
    let shim_dir = assert_fs::TempDir::new().unwrap();
    let shim = shim_dir.child("cargo");
    shim.write_str(
        r#"#!/bin/sh
for arg in "$@"; do
  if [ "$arg" = "cja-build" ]; then
    echo "simulated cja-build add failure" >&2
    exit 1
  fi
done
exit 0
"#,
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(shim.path(), std::fs::Permissions::from_mode(0o755)).unwrap();

    fn fresh_project(temp: &assert_fs::TempDir) {
        temp.child("Cargo.toml")
            .write_str(
                r#"[package]
name = "shimproj"
version = "0.1.0"
edition = "2021"

[dependencies]
"#,
            )
            .unwrap();
        temp.child("src").create_dir_all().unwrap();
        temp.child("src/main.rs").write_str("fn main() {}").unwrap();
    }

    let rev_case = assert_fs::TempDir::new().unwrap();
    fresh_project(&rev_case);
    Command::cargo_bin("cja")
        .unwrap()
        .arg("init")
        .current_dir(&rev_case)
        .env("PATH", shim_dir.path())
        .env(
            "CJA_CLI_BUILD_SHA_OVERRIDE",
            "0123456789abcdef0123456789abcdef01234567",
        )
        .assert()
        .failure()
        .stderr(predicate::str::contains("simulated cja-build add failure"))
        .stderr(predicate::str::contains("cargo add cja-build failed"))
        .stderr(predicate::str::contains(
            "for rev 0123456789abcdef0123456789abcdef01234567",
        ));

    let branch_case = assert_fs::TempDir::new().unwrap();
    fresh_project(&branch_case);
    Command::cargo_bin("cja")
        .unwrap()
        .args(["init", "--branch", "main"])
        .current_dir(&branch_case)
        .env("PATH", shim_dir.path())
        .assert()
        .failure()
        .stderr(predicate::str::contains("cargo add cja-build failed"))
        .stderr(predicate::str::contains("cargo add failed for rev").not());
}
