use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Mutex,
};

static SPAWN: Mutex<()> = Mutex::new(());

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &dest);
        } else {
            fs::copy(entry.path(), dest).unwrap();
        }
    }
}

#[test]
#[ignore = "launches nested Cargo builds"]
fn warm_add_ambient_declaration() {
    let _guard = SPAWN.lock().unwrap();
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let temp = tempfile::tempdir().unwrap();
    let fixture = temp.path().join("app");
    copy_tree(&manifest.join("tests/fixtures/rerun-app"), &fixture);
    let cargo_toml = fixture.join("Cargo.toml");
    let text = fs::read_to_string(&cargo_toml)
        .unwrap()
        .replace("../../..", &manifest.display().to_string());
    fs::write(&cargo_toml, text).unwrap();
    fs::copy(
        manifest.join("../../Cargo.lock"),
        fixture.join("Cargo.lock"),
    )
    .unwrap();
    let marker = temp.path().join("runs");
    let cargo = env::var("CARGO").expect("Cargo sets CARGO for tests");
    let fake_tsc = manifest
        .join("tests/fixtures/bin/fake-tsc")
        .canonicalize()
        .unwrap();
    let build = || {
        let output = Command::new(&cargo)
            .args(["build", "--offline", "--manifest-path"])
            .arg(&cargo_toml)
            .env("TSC", &fake_tsc)
            .env("CJA_RERUN_MARKER", &marker)
            .env("CARGO_TARGET_DIR", temp.path().join("target"))
            .env("CARGO_BUILD_BUILD_DIR", temp.path().join("build"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    build();
    assert_eq!(fs::read_to_string(&marker).unwrap().lines().count(), 1);
    build();
    assert_eq!(
        fs::read_to_string(&marker).unwrap().lines().count(),
        1,
        "unchanged inputs must not rerun the build script"
    );
    fs::write(
        fixture.join("frontend/src/new-ambient.d.ts"),
        "declare const newAmbient: string;\n",
    )
    .unwrap();
    build();
    assert_eq!(fs::read_to_string(&marker).unwrap().lines().count(), 2);
    fs::write(
        fixture.join("types/new-external.d.ts"),
        "declare const externalAmbient: string;\n",
    )
    .unwrap();
    build();
    assert_eq!(fs::read_to_string(&marker).unwrap().lines().count(), 3);
}

#[test]
#[ignore = "launches nested Cargo builds"]
fn warm_tailwind_rust_source() {
    let _guard = SPAWN.lock().unwrap();
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let temp = tempfile::tempdir().unwrap();
    let fixture = temp.path().join("app");
    copy_tree(
        &manifest.join("tests/fixtures/tailwind-rerun-app"),
        &fixture,
    );
    let cargo_toml = fixture.join("Cargo.toml");
    fs::write(
        &cargo_toml,
        fs::read_to_string(&cargo_toml)
            .unwrap()
            .replace("../../..", &manifest.display().to_string()),
    )
    .unwrap();
    fs::copy(
        manifest.join("../../Cargo.lock"),
        fixture.join("Cargo.lock"),
    )
    .unwrap();
    let marker = temp.path().join("runs");
    let fake = manifest
        .join("tests/fixtures/bin/fake-tailwindcss")
        .canonicalize()
        .unwrap();
    let cargo = env::var("CARGO").unwrap();
    let build = || {
        let result = Command::new(&cargo)
            .args(["build", "--offline", "--manifest-path"])
            .arg(&cargo_toml)
            .env("TAILWIND_CLI", &fake)
            .env("CJA_RERUN_MARKER", &marker)
            .env("CARGO_TARGET_DIR", temp.path().join("target"))
            .env("CARGO_BUILD_BUILD_DIR", temp.path().join("build"))
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let manifest = temp.path().join("build/debug/build");
        let manifests = fs::read_dir(manifest)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path().join("out/cja_assets.rs"))
            .filter(|path| path.is_file())
            .collect::<Vec<_>>();
        assert_eq!(manifests.len(), 1);
        assert!(fs::read_to_string(&manifests[0]).unwrap().contains("app."));
    };
    build();
    let count = || fs::read_to_string(&marker).unwrap().lines().count();
    assert_eq!(count(), 1);
    build();
    assert_eq!(count(), 1, "no-change control");
    fs::write(
        fixture.join("src/main.rs"),
        "fn main() { let _class = \"md:flex\"; }\n",
    )
    .unwrap();
    build();
    assert_eq!(count(), 2, "Rust class edit must rerun");
    fs::write(
        fixture.join("frontend/extra.css"),
        ".fixture-extra { color: blue; }\n",
    )
    .unwrap();
    build();
    assert_eq!(count(), 3, "imported CSS edit must rerun");
    fs::write(fixture.join("outside.txt"), "unwatched").unwrap();
    build();
    assert_eq!(count(), 3, "outside edit must not rerun");
}

#[test]
#[ignore = "launches nested Cargo builds"]
fn git_sha_build_info() {
    let _guard = SPAWN.lock().unwrap();
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().canonicalize().unwrap();
    let fixture = parent.join("app");
    copy_tree(&manifest.join("tests/fixtures/gitsha-app"), &fixture);
    let cargo_toml = fixture.join("Cargo.toml");
    fs::write(
        &cargo_toml,
        fs::read_to_string(&cargo_toml)
            .unwrap()
            .replace("../../..", &manifest.display().to_string()),
    )
    .unwrap();
    fs::copy(
        manifest.join("../../Cargo.lock"),
        fixture.join("Cargo.lock"),
    )
    .unwrap();
    let marker = parent.join("runs");
    let cargo = env::var("CARGO").unwrap();
    let isolate = |cmd: &mut Command| {
        cmd.env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_CEILING_DIRECTORIES", &parent);
    };
    // Build with an optional `GIT_SHA`, run the binary, return what it printed.
    let build = |sha: Option<&str>| -> String {
        let mut cmd = Command::new(&cargo);
        cmd.args(["build", "--offline", "--manifest-path"])
            .arg(&cargo_toml)
            .env("CJA_GITSHA_MARKER", &marker)
            .env("CARGO_TARGET_DIR", parent.join("target"))
            .env("CARGO_BUILD_BUILD_DIR", parent.join("build"));
        isolate(&mut cmd);
        match sha {
            Some(sha) => cmd.env("GIT_SHA", sha),
            None => cmd.env_remove("GIT_SHA"),
        };
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let run = Command::new(parent.join("target/debug/cja-gitsha-fixture"))
            .output()
            .unwrap();
        assert!(run.status.success());
        String::from_utf8(run.stdout).unwrap().trim().to_owned()
    };
    let runs = || fs::read_to_string(&marker).unwrap().lines().count();
    let git = |args: &[&str]| -> String {
        let mut cmd = Command::new("git");
        cmd.args(args).current_dir(&fixture);
        isolate(&mut cmd);
        let output = cmd.output().expect("git is required for this test");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };

    // 1. Outside a git checkout, no env: "unknown".
    assert_eq!(build(None), "unknown");
    assert_eq!(runs(), 1);
    // 2. Env wins.
    assert_eq!(build(Some("alpha")), "alpha");
    assert_eq!(runs(), 2);
    // 3. Same env: no spurious rerun.
    assert_eq!(build(Some("alpha")), "alpha");
    assert_eq!(
        runs(),
        2,
        "unchanged GIT_SHA must not rerun the build script"
    );
    // 4. Changed env reruns.
    assert_eq!(build(Some("beta")), "beta");
    assert_eq!(runs(), 3);
    // 5. Inside a git checkout, no env: HEAD.
    git(&["init", "-q"]);
    git(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "-c",
        "commit.gpgSign=false",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "fixture",
    ]);
    let head = git(&["rev-parse", "HEAD"]);
    assert_ne!(head, "");
    assert_eq!(build(None), head);
    assert_eq!(runs(), 4);
    // 6. Env overrides HEAD.
    assert_eq!(build(Some("override")), "override");
    assert_eq!(runs(), 5);
}
