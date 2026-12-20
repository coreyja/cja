use assert_cmd::Command;
use assert_fs::prelude::*;
use predicates::str;

#[test]
fn test_version_flag() {
    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.arg("--version")
        .assert()
        .success()
        .stdout(str::contains("cja"));
}

#[test]
fn test_version_short_flag() {
    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.arg("-V")
        .assert()
        .success()
        .stdout(str::contains("cja"));
}

#[test]
fn test_help_flag() {
    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.arg("--help")
        .assert()
        .success()
        .stdout(str::contains("CJA CLI for project scaffolding"));
}

#[test]
fn test_new_command_without_args() {
    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.arg("new")
        .assert()
        .failure()
        .stderr(str::contains("required"));
}

#[test]
fn test_new_command_with_project_name() {
    let temp = assert_fs::TempDir::new().unwrap();
    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["new", "test-project-1"])
        .current_dir(&temp)
        .assert()
        .success();
}

#[test]
fn test_new_command_with_no_cron_flag() {
    let temp = assert_fs::TempDir::new().unwrap();
    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["new", "test-project-2", "--no-cron"])
        .current_dir(&temp)
        .assert()
        .success();
}

#[test]
fn test_new_command_with_no_jobs_flag() {
    let temp = assert_fs::TempDir::new().unwrap();
    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["new", "test-project-3", "--no-jobs"])
        .current_dir(&temp)
        .assert()
        .success();
}

#[test]
fn test_new_command_with_no_sessions_flag() {
    let temp = assert_fs::TempDir::new().unwrap();
    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["new", "test-project-4", "--no-sessions"])
        .current_dir(&temp)
        .assert()
        .success();
}

#[test]
fn test_new_command_with_all_flags() {
    let temp = assert_fs::TempDir::new().unwrap();
    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args([
        "new",
        "test-project-5",
        "--no-cron",
        "--no-jobs",
        "--no-sessions",
    ])
    .current_dir(&temp)
    .assert()
    .success();
}

#[test]
fn test_new_command_with_both_no_jobs_and_no_cron_shows_warning() {
    let temp = assert_fs::TempDir::new().unwrap();
    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["new", "test-project-6", "--no-jobs", "--no-cron"])
        .current_dir(&temp)
        .assert()
        .success()
        .stderr(str::contains("--no-jobs implies --no-cron"));
}

#[test]
fn test_invalid_command() {
    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.arg("invalid")
        .assert()
        .failure()
        .stderr(str::contains("unrecognized"));
}

#[test]
fn test_init_command_not_in_cargo_project() {
    let temp_dir = assert_fs::TempDir::new().unwrap();
    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.current_dir(&temp_dir)
        .arg("init")
        .assert()
        .failure()
        .stderr(str::contains("No Cargo.toml found"));
}

#[test]
fn test_init_command_help() {
    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["init", "--help"])
        .assert()
        .success()
        .stdout(str::contains("Initialize CJA in an existing Rust project"))
        .stdout(str::contains("--github"))
        .stdout(str::contains("--branch"));
}

#[test]
fn test_init_command_github_flag_help() {
    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.args(["init", "--help"])
        .assert()
        .success()
        .stdout(str::contains("Git repository for the cja dependency"));
}

#[test]
fn test_new_command_branch_without_github() {
    // --branch no longer requires --github: it overrides the default repo's
    // branch. Verified via `cja new` (file generation only, no cargo/network).
    // The init `--branch` path is covered by `test_init_with_explicit_branch_main`
    // in init_command_tests.rs.
    let temp_dir = assert_fs::TempDir::new().unwrap();

    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.current_dir(&temp_dir)
        .args(["new", "branchy", "--branch", "develop"])
        .assert()
        .success();

    temp_dir
        .child("branchy/Cargo.toml")
        .assert(str::contains("branch = \"develop\""));
}

const VALID_SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const REPO: &str = "https://github.com/coreyja/cja";

/// Runs `cja new myapp <extra>` with the given build-SHA override (None =
/// variable removed) and returns (cja line, cja-build line, stderr).
fn generate(extra: &[&str], sha_override: Option<&str>) -> (String, String, String) {
    let temp_dir = assert_fs::TempDir::new().unwrap();
    let mut cmd = Command::cargo_bin("cja").unwrap();
    cmd.current_dir(&temp_dir)
        .args(["new", "myapp"])
        .args(extra)
        .env_remove("CJA_CLI_BUILD_SHA_OVERRIDE");
    if let Some(sha) = sha_override {
        cmd.env("CJA_CLI_BUILD_SHA_OVERRIDE", sha);
    }
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let toml = std::fs::read_to_string(temp_dir.child("myapp/Cargo.toml").path()).unwrap();
    let line = |prefix: &str| {
        toml.lines()
            .find(|l| l.starts_with(prefix))
            .unwrap_or_else(|| panic!("{prefix} missing"))
            .to_string()
    };
    (
        line("cja = "),
        line("cja-build = "),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn test_default_generation_pins_to_build_sha() {
    let out = Command::cargo_bin("cja")
        .unwrap()
        .arg("--version")
        .output()
        .unwrap();
    let version = String::from_utf8(out.stdout).unwrap();
    let sha = version
        .split('(')
        .nth(1)
        .and_then(|s| s.split(')').next())
        .unwrap()
        .trim()
        .to_string();
    assert!(
        sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit()),
        "build SHA is not usable: {version:?}"
    );

    let (cja, build, stderr) = generate(&[], None);
    for line in [&cja, &build] {
        assert!(line.contains(&format!(r#"rev = "{sha}""#)), "{line}");
        assert!(!line.contains("branch ="), "{line}");
    }
    assert!(!stderr.contains("unpinned"), "{stderr}");
}

#[test]
fn test_new_no_sha_falls_back_to_main_with_warning() {
    for junk in ["VERGEN_IDEMPOTENT_OUTPUT", ""] {
        let (cja, build, stderr) = generate(&[], Some(junk));
        for line in [&cja, &build] {
            assert!(line.contains(r#"branch = "main""#), "{line}");
            assert!(!line.contains("rev ="), "{line}");
        }
        assert!(stderr.contains("unpinned"), "{stderr}");
    }
}

#[test]
fn test_new_override_sha_is_pinned() {
    let (cja, build, stderr) = generate(&[], Some(VALID_SHA));
    assert!(cja.contains(&format!(r#"git = "{REPO}", rev = "{VALID_SHA}""#)));
    assert!(build.contains(&format!(r#"git = "{REPO}", rev = "{VALID_SHA}""#)));
    assert!(!stderr.contains("unpinned"), "{stderr}");
}

#[test]
fn test_new_explicit_branch_main_is_not_rev() {
    let (cja, build, stderr) = generate(&["--branch", "main"], Some(VALID_SHA));
    for line in [&cja, &build] {
        assert!(line.contains(r#"branch = "main""#), "{line}");
        assert!(!line.contains("rev ="), "{line}");
    }
    assert!(!stderr.contains("unpinned"), "{stderr}");
}

#[test]
fn test_new_github_fork_default_pins_rev() {
    let (cja, build, _) = generate(&["--github", "https://github.com/me/fork"], Some(VALID_SHA));
    for line in [&cja, &build] {
        assert!(
            line.contains(r#"git = "https://github.com/me/fork""#),
            "{line}"
        );
        assert!(line.contains(&format!(r#"rev = "{VALID_SHA}""#)), "{line}");
    }
}

#[test]
fn test_new_help_documents_rev_default() {
    Command::cargo_bin("cja")
        .unwrap()
        .args(["new", "--help"])
        .assert()
        .success()
        .stdout(str::contains(
            "pin to the git revision this CLI was built from",
        ))
        .stdout(str::contains(
            "with --github, the fork must contain that commit",
        ));
}
