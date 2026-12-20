//! End-to-end scaffold tests. The `#[ignore]`d test compiles freshly
//! generated/initialized projects; run it via the CI `scaffold-check` lane or
//! locally with `cargo test -p cja-cli --test scaffold -- --ignored --nocapture`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use assert_cmd::Command;
use assert_fs::prelude::*;

fn generate(project_parent: &Path, flags: &[&str]) -> PathBuf {
    Command::cargo_bin("cja")
        .unwrap()
        .arg("new")
        .arg("myapp")
        .args(flags)
        .current_dir(project_parent)
        .assert()
        .success();
    project_parent.join("myapp")
}

#[test]
fn generated_project_carries_no_cja_migration_files() {
    let dir = assert_fs::TempDir::new().unwrap();
    let project = generate(dir.path(), &[]);

    let mut names: Vec<String> = fs::read_dir(project.join("migrations"))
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
fn generated_boot_logs_errors_before_flushing_telemetry() {
    let dir = assert_fs::TempDir::new().unwrap();
    let project = generate(dir.path(), &[]);
    let source = fs::read_to_string(project.join("src/main.rs")).unwrap();
    assert!(source.contains("cja::run("));
    let (_, closure) = source
        .split_once("|mut supervisor|")
        .expect("boot goes through cja::run");
    let spawn = closure.find("supervisor.spawn_server(").unwrap();
    let run = closure.find("supervisor.run().await").unwrap();
    assert!(spawn < run);
    assert!(closure.contains("supervisor.spawn_jobs("));
    assert!(closure.contains("supervisor.spawn_cron("));
    assert!(!source.contains("is_feature_enabled"));
    assert!(!source.contains("telemetry_handle"));
    assert!(source.contains("cja::db::connect_and_migrate"));
    assert!(!source.contains("set_ignore_missing"));
}

/// Rewrite the generated `cja = ...` and `cja-build = ...` dependencies to
/// path deps on this checkout, so the compile runs against the code in this
/// PR. Fails unless exactly one line of each was replaced: if the manifest
/// format drifts, the test must not silently build against git main instead.
fn patch_cja_dep_to_checkout(manifest: &Path, cja_path: &Path) {
    let toml = fs::read_to_string(manifest).unwrap();
    let build_path = cja_path.parent().unwrap().join("cja-build");
    let mut patched = Vec::with_capacity(toml.lines().count());
    let (mut replaced, mut replaced_build) = (0, 0);
    for line in toml.lines() {
        if line.starts_with("cja = ") {
            replaced += 1;
            patched.push(format!(r#"cja = {{ path = "{}" }}"#, cja_path.display()));
        } else if line.starts_with("cja-build = ") {
            replaced_build += 1;
            patched.push(format!(
                r#"cja-build = {{ path = "{}", default-features = false }}"#,
                build_path.display()
            ));
        } else {
            patched.push(line.to_string());
        }
    }
    assert_eq!(
        replaced, 1,
        "expected exactly one `cja = ` dependency line to patch, found {replaced}; manifest:\n{toml}"
    );
    assert_eq!(
        replaced_build, 1,
        "expected exactly one `cja-build = ` dependency line to patch, found {replaced_build}; manifest:\n{toml}"
    );
    fs::write(manifest, patched.join("\n") + "\n").unwrap();
}

/// `cargo check` a generated/initialized project. The env is the point:
/// `DATABASE_URL` points at an unreachable host with `SQLX_OFFLINE` forced
/// off, so any compile-time `query!` macro anywhere in the dependency tree
/// would go live-mode and fail to connect. A generated app must compile
/// against a database that doesn't have (and here can't even be reached by)
/// cja's tables, because its boot path creates them at runtime — the exact
/// situation a user hits on `cja new myapp && export DATABASE_URL=... &&
/// cargo run` against a fresh database.
///
/// Returns `(success, stderr)` so the canary in `generated_projects_compile`
/// can reuse the same env and gate for its positive control.
fn scaffold_cargo(project: &Path) -> std::process::Command {
    let target = std::env::temp_dir().join("cja-cli-scaffold-check-target");
    let mut cmd = std::process::Command::new("cargo");
    cmd.env_remove("GIT_SHA")
        .env_remove("VERGEN_GIT_SHA")
        .current_dir(project)
        .env("CARGO_TARGET_DIR", &target)
        .env("CARGO_INCREMENTAL", "0")
        .env("CARGO_TERM_COLOR", "never")
        .env(
            "DATABASE_URL",
            "postgres://127.0.0.1:1/cja_scaffold_check_unreachable",
        )
        // Set explicitly, not removed: sqlx-macros falls back to
        // <manifest>/.env when the var is unset, so a developer's local .env
        // could otherwise flip this gate offline.
        .env("SQLX_OFFLINE", "false")
        .env_remove("SQLX_OFFLINE_DIR")
        // Dropped so the generated project's intermediates stay under this
        // test's own target dir rather than a shared build dir.
        .env_remove("CARGO_BUILD_BUILD_DIR");
    cmd
}
fn run_cargo_check(project: &Path) -> (bool, String) {
    let output = scaffold_cargo(project)
        .args(["check", "--message-format=short"])
        .output()
        .expect("failed to spawn cargo");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Stderr lines that indicate a warning in *generated* code. Warnings show
/// up three ways in short format: rustc diagnostics for the crate's own
/// files (`src/...`, `build.rs...` — relative paths; the cja path dep's are
/// absolute), and cargo's per-package summary line for the generated
/// package (``warning: `myapp` (bin "myapp") generated N warnings``) as a
/// backstop for warnings attributed to another path. build-host
/// `cargo:warning` notes (`warning: myapp@0.1.0: ...`) match none of these —
/// deliberately, they are build-host noise.
///
/// Kept as a named function because it is the warning gate: the canary in
/// `generated_projects_compile` proves it still catches a planted warning.
fn generated_code_warnings<'a>(stderr: &'a str, package: &str) -> Vec<&'a str> {
    let package_summary = format!("`{package}`");
    stderr
        .lines()
        .filter(|line| {
            (line.starts_with("src/") || line.starts_with("build.rs")) && line.contains("warning:")
                || (line.contains(package_summary.as_str())
                    && line.contains("generated")
                    && line.contains("warning"))
        })
        .collect()
}

fn cargo_check_generated(project: &Path, package: &str, what: &str) {
    let (success, stderr) = run_cargo_check(project);
    assert!(success, "cargo check failed for {what}:\n{stderr}");

    // A scaffold that compiles with warnings (unused import, unused variable
    // in some flag combination) is still broken for its user. Full stderr on
    // failure: the matched lines alone can hide why the gate misfired.
    let warnings = generated_code_warnings(&stderr, package);
    assert!(
        warnings.is_empty(),
        "generated code has warnings for {what}:\nfull stderr:\n{stderr}"
    );
}

#[test]
#[ignore = "compiles generated projects against this checkout (minutes cold); CI lane scaffold-check"]
fn generated_projects_compile() {
    let cja_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../cja");

    // Every `cja new` flag combination: the generated Cargo.toml is identical
    // across them, so after the first run each one only re-checks myapp.
    for mask in 0..8u8 {
        let flags: Vec<&str> = [(1u8, "--no-jobs"), (2, "--no-cron"), (4, "--no-sessions")]
            .into_iter()
            .filter(|(bit, _)| mask & bit != 0)
            .map(|(_, flag)| flag)
            .collect();
        let dir = assert_fs::TempDir::new().unwrap();
        let project = generate(dir.path(), &flags);

        patch_cja_dep_to_checkout(&project.join("Cargo.toml"), &cja_path);
        cargo_check_generated(&project, "myapp", &format!("cja new {flags:?}"));
    }

    for (name, script, expected) in [
        ("nosha-keep", "fn main() {}\n", "unknown"),
        (
            "vergen-keep",
            "fn main() { println!(\"cargo:rustc-env=VERGEN_GIT_SHA=vergen-scaffold-sha\"); }\n",
            "vergen-scaffold-sha",
        ),
        (
            "both-keep",
            "fn main() { println!(\"cargo:rustc-env=GIT_SHA=primary-sha\"); println!(\"cargo:rustc-env=VERGEN_GIT_SHA=secondary-sha\"); }\n",
            "primary-sha",
        ),
    ] {
        check_kept_script(&cja_path, name, script, expected);
    }
    // `cja init` into a minimal edition-2021 binary crate, so the init path's
    // generated code is compile-checked too. `init` shells out to real
    // `cargo add` invocations, so this needs network — fine in CI.
    let dir = assert_fs::TempDir::new().unwrap();
    dir.child("Cargo.toml")
        .write_str(
            r#"[package]
name = "myinitapp"
version = "0.1.0"
edition = "2021"

[dependencies]
"#,
        )
        .unwrap();
    dir.child("src").create_dir_all().unwrap();
    dir.child("src/main.rs").write_str("fn main() {}").unwrap();

    Command::cargo_bin("cja")
        .unwrap()
        .arg("init")
        .arg("--branch")
        .arg("main")
        .current_dir(dir.path())
        .timeout(Duration::from_mins(5))
        .assert()
        .success();

    assert_eq!(
        fs::read(dir.child("src/main.rs").path()).unwrap(),
        b"fn main() {}"
    );
    assert_init_target_layout(dir.path(), "myinitapp", "myinitapp-cja");
    let generated = fs::read_to_string(dir.child("src/bin/myinitapp-cja.rs").path()).unwrap();
    assert!(generated.contains("cja::build_info!().git_sha"));
    assert!(!generated.contains("VERGEN_GIT_SHA"));
    patch_cja_dep_to_checkout(dir.child("Cargo.toml").path(), &cja_path);
    cargo_check_generated(dir.path(), "myinitapp", "cja init");
    let build = scaffold_cargo(dir.path())
        .args(["build", "--bins"])
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    // Positive control for the warning gate (same test so CI's "1 passed"
    // grep holds): plant a warning in a default-generated project and assert
    // the filter lights up. Without this, a gate regression (rustc output
    // format change, path prefix change) would silently turn the gate into a
    // no-op that passes everything.
    let dir = assert_fs::TempDir::new().unwrap();
    let project = generate(dir.path(), &[]);
    patch_cja_dep_to_checkout(&project.join("Cargo.toml"), &cja_path);

    let main_rs = project.join("src/main.rs");
    let src = fs::read_to_string(&main_rs).unwrap();
    fs::write(
        &main_rs,
        format!("{src}\nfn canary() {{\n    let unused = 1;\n}}\n"),
    )
    .unwrap();

    let (success, stderr) = run_cargo_check(&project);
    assert!(success, "canary project must still compile:\n{stderr}");
    let warnings = generated_code_warnings(&stderr, "myapp");
    assert!(
        !warnings.is_empty(),
        "warning gate is blind: a planted unused variable in src/main.rs \
         produced no matching lines, so the gate no longer detects \
         generated-code warnings.\nfull stderr:\n{stderr}"
    );
}

fn cargo_metadata_bins(dir: &Path) -> Vec<(String, String)> {
    let output = std::process::Command::new("cargo")
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(dir)
        .env("CARGO_TERM_COLOR", "never")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let mut bins: Vec<_> = value["packages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|p| p["targets"].as_array().unwrap())
        .filter(|t| t["kind"].as_array().unwrap().iter().any(|k| k == "bin"))
        .map(|t| {
            (
                t["name"].as_str().unwrap().to_owned(),
                t["src_path"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    bins.sort();
    bins
}

fn assert_init_target_layout(project: &Path, package: &str, cja_bin: &str) {
    let bins = cargo_metadata_bins(project);
    for (name, path) in [
        (package, "src/main.rs".to_owned()),
        (cja_bin, format!("src/bin/{cja_bin}.rs")),
    ] {
        assert!(
            bins.iter().any(|(n, p)| n == name && p.ends_with(&path)),
            "missing {name} at {path}: {bins:?}"
        );
    }
}

fn check_kept_script(cja_path: &Path, name: &str, build_rs: &str, expected: &str) {
    let dir = assert_fs::TempDir::new().unwrap();
    let bin = format!("{name}-cja");
    dir.child("Cargo.toml").write_str(&format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\n")).unwrap();
    dir.child("src/main.rs").write_str("fn main() {}").unwrap();
    dir.child("build.rs").write_str(build_rs).unwrap();
    Command::cargo_bin("cja")
        .unwrap()
        .args(["init", "--branch", "main", "--bin-name", &bin])
        .current_dir(dir.path())
        .timeout(Duration::from_mins(5))
        .assert()
        .success();
    assert_eq!(
        fs::read(dir.child("src/main.rs").path()).unwrap(),
        b"fn main() {}"
    );
    assert_eq!(
        fs::read(dir.child("build.rs").path()).unwrap(),
        build_rs.as_bytes()
    );
    assert_init_target_layout(dir.path(), name, &bin);
    patch_cja_dep_to_checkout(dir.child("Cargo.toml").path(), cja_path);
    cargo_check_generated(dir.path(), name, "cja init with kept build script");
    let probe=r#"
#[cfg(test)]
mod scaffold_probe {
    #[tokio::test]
    async fn reported_sha() {
        let state = super::AppState {
            db: sqlx::PgPool::connect_lazy("postgres://127.0.0.1:1/cja_scaffold_check_unreachable").unwrap(),
            cookie_key: super::CookieKey::generate(),
        };
        assert_eq!(cja::app_state::AppState::git_sha(&state), EXPECTED_LITERAL);
        assert_eq!(cja::app_state::AppState::version(&state), "0.1.0");
    }
}
"#.replace("EXPECTED_LITERAL",&format!("{expected:?}"));
    fs::OpenOptions::new()
        .append(true)
        .open(dir.path().join(format!("src/bin/{bin}.rs")))
        .unwrap()
        .write_all(probe.as_bytes())
        .unwrap();
    let output = scaffold_cargo(dir.path())
        .args([
            "test",
            "--bin",
            &bin,
            "scaffold_probe::reported_sha",
            "--",
            "--exact",
            "--nocapture",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success()
            && stdout.contains("test scaffold_probe::reported_sha ... ok")
            && stdout.contains("test result: ok. 1 passed; 0 failed;"),
        "{name}: {stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    println!("{name} verified {expected}");
}
