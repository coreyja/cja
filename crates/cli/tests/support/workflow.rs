//! Shared assertions on generated Cargo manifests and `ci.yml`, included with
//! `#[path]` by the CLI integration targets.

use std::fs;
use std::path::Path;

/// The five reusable workflows the generated caller must use, by job.
pub const JOBS: [(&str, &str); 5] = [
    ("fmt", "rust-fmt.yml"),
    ("clippy", "rust-clippy.yml"),
    ("test", "rust-test-pg.yml"),
    ("sqlx-check", "rust-sqlx-check.yml"),
    ("deploy", "fly-deploy.yml"),
];

pub const DEPLOY_ENABLED_EXPR: &str = "${{ github.ref == 'refs/heads/main' && github.event_name == 'push' && vars.FLY_DEPLOY_ENABLED == 'true' }}";

/// Verify the generated manifest pins both cja dependencies to
/// `repo` + (`key` = `reference`) and that every reusable-workflow `uses:` in
/// `ci.yml` carries the same ref, owner `slug` and the expected file.
pub fn assert_wiring(project: &Path, repo: &str, slug: &str, key: &str, reference: &str) {
    let manifest: toml::Table = fs::read_to_string(project.join("Cargo.toml"))
        .unwrap()
        .parse()
        .unwrap();
    let other = if key == "rev" { "branch" } else { "rev" };
    for (table, dep) in [("dependencies", "cja"), ("build-dependencies", "cja-build")] {
        let entry = &manifest[table][dep];
        assert_eq!(entry["git"].as_str(), Some(repo), "{table}.{dep} git");
        assert_eq!(entry[key].as_str(), Some(reference), "{table}.{dep} {key}");
        assert!(
            entry.get(other).is_none(),
            "{table}.{dep} has stray {other}"
        );
    }
    assert_ci(project, slug, reference);
}

pub fn assert_ci(project: &Path, slug: &str, reference: &str) {
    let ci = fs::read_to_string(project.join(".github/workflows/ci.yml")).unwrap();
    let doc: serde_yaml::Value = serde_yaml::from_str(&ci).unwrap();
    for (job, file) in JOBS {
        assert_eq!(
            doc["jobs"][job]["uses"].as_str().unwrap(),
            format!("{slug}/.github/workflows/{file}@{reference}"),
            "job {job}"
        );
    }
    let branches = doc["on"]["push"]["branches"].as_sequence().unwrap();
    assert_eq!(branches.len(), 1);
    assert_eq!(branches[0].as_str(), Some("main"));
    assert_eq!(
        doc["jobs"]["deploy"]["with"]["enabled"].as_str(),
        Some(DEPLOY_ENABLED_EXPR)
    );
    assert!(doc["jobs"]["deploy"].get("if").is_none());
}

/// Production-like wiring check for a project generated with no SHA
/// override: the expected ref is not predictable (it is whatever the CLI
/// binary baked in), so derive it from the manifest's own `cja` pin, require
/// both dependency pins to agree, then hold the caller's five refs to it.
/// This is the check that must run *before* any test rewrites the manifest
/// to path dependencies — the rewrite destroys the pin evidence.
pub fn assert_production_wiring(project: &Path, repo: &str, slug: &str) {
    let manifest: toml::Table = fs::read_to_string(project.join("Cargo.toml"))
        .unwrap()
        .parse()
        .unwrap();
    let cja = manifest["dependencies"]["cja"].clone();
    let build = manifest["build-dependencies"]["cja-build"].clone();
    assert_eq!(cja["git"].as_str(), Some(repo), "dependencies.cja git");
    assert_eq!(
        build["git"].as_str(),
        Some(repo),
        "build-dependencies.cja-build git"
    );
    let key = if cja.get("rev").is_some() {
        "rev"
    } else {
        "branch"
    };
    let other = if key == "rev" { "branch" } else { "rev" };
    let reference = cja[key]
        .as_str()
        .unwrap_or_else(|| panic!("dependencies.cja carries no {key}"))
        .to_owned();
    for (entry, what) in [
        (cja, "dependencies.cja"),
        (build, "build-dependencies.cja-build"),
    ] {
        assert_eq!(
            entry[key].as_str(),
            Some(reference.as_str()),
            "{what} {key}"
        );
        assert!(entry.get(other).is_none(), "{what} carries a stray {other}");
    }
    assert_ci(project, slug, &reference);
}
