//! Find the `cja` crate the app's `Cargo.lock` resolves.
//!
//! `cja migrate` and `cja sync-migrations` must use the migrations of the cja
//! revision the app is *locked* to, never the revision this CLI was built
//! from. Discovery runs `cargo metadata --locked` and walks the resolved
//! dependency graph from the selected app package(s).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde_json::Value;

/// The locked `cja` package an app resolves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockedCja {
    /// Directory containing cja's `Cargo.toml` (its `migrations/` and `src/`
    /// live here).
    pub dir: PathBuf,
    pub version: String,
    /// Cargo's `source` string (registry/git), `None` for a path dependency.
    pub source: Option<String>,
    /// Cargo's opaque package ID.
    pub package_id: String,
    /// Where the app's default `migrations/` directory lives: the selected
    /// package's directory, or the workspace root when every member is in
    /// scope.
    pub app_base: PathBuf,
}

#[derive(Debug)]
struct Candidate {
    package_id: String,
    manifest_path: String,
    version: String,
    source: Option<String>,
    members: Vec<String>,
}

/// Run `cargo metadata --locked` and resolve the locked cja.
///
/// # Errors
///
/// A missing or stale `Cargo.lock`, no cja dependency, or more than one
/// distinct cja package reachable from the selected roots.
pub fn locate_locked_cja(manifest_path: Option<&Path>) -> Result<LockedCja> {
    let mut cmd = Command::new("cargo");
    cmd.args(["metadata", "--locked", "--format-version=1"]);
    if let Some(path) = manifest_path {
        cmd.arg("--manifest-path").arg(path);
    }
    let output = cmd.output().context("Failed to run cargo metadata")?;
    if !output.status.success() {
        bail!(
            "`cargo metadata --locked` failed; cja uses the cja revision your Cargo.lock pins, so \
             the lockfile must exist and be up to date (run `cargo generate-lockfile` or \
             `cargo update`):\n{}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let metadata: Value =
        serde_json::from_slice(&output.stdout).context("Failed to parse cargo metadata")?;
    let cwd = std::env::current_dir().context("Could not read the current directory")?;
    resolve_locked_cja(&metadata, manifest_path, &cwd)
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Pure resolution over `cargo metadata` JSON (unit-tested with synthetic
/// metadata).
///
/// # Errors
///
/// See [`locate_locked_cja`].
pub fn resolve_locked_cja(
    metadata: &Value,
    manifest_path: Option<&Path>,
    cwd: &Path,
) -> Result<LockedCja> {
    let packages = metadata["packages"]
        .as_array()
        .context("Invalid cargo metadata: no packages")?;
    let by_id: BTreeMap<&str, &Value> = packages
        .iter()
        .filter_map(|p| Some((p["id"].as_str()?, p)))
        .collect();
    let members: Vec<&str> = metadata["workspace_members"]
        .as_array()
        .context("Invalid cargo metadata: no workspace_members")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let nodes = metadata["resolve"]["nodes"]
        .as_array()
        .context("Invalid cargo metadata: no resolve graph")?;
    let deps_of: BTreeMap<&str, Vec<&str>> = nodes
        .iter()
        .filter_map(|n| {
            let id = n["id"].as_str()?;
            let deps = n["deps"]
                .as_array()
                .map(|d| d.iter().filter_map(|d| d["pkg"].as_str()).collect())
                .unwrap_or_default();
            Some((id, deps))
        })
        .collect();
    let workspace_root = PathBuf::from(
        metadata["workspace_root"]
            .as_str()
            .context("Invalid cargo metadata: no workspace_root")?,
    );

    let manifest_dir_of = |id: &str| -> Option<PathBuf> {
        let manifest = by_id.get(id)?["manifest_path"].as_str()?;
        Path::new(manifest).parent().map(canonical)
    };

    // Root package set.
    let single_by_manifest = manifest_path.and_then(|mp| {
        let want = canonical(mp);
        members.iter().copied().find(|id| {
            by_id
                .get(id)
                .and_then(|p| p["manifest_path"].as_str())
                .is_some_and(|m| canonical(Path::new(m)) == want)
        })
    });
    let single = if manifest_path.is_some() {
        single_by_manifest
    } else {
        let cwd = canonical(cwd);
        members
            .iter()
            .copied()
            .find(|id| manifest_dir_of(id).is_some_and(|dir| dir == cwd))
    };
    let (roots, app_base): (Vec<&str>, PathBuf) = match single {
        Some(id) => {
            let base = by_id[id]["manifest_path"]
                .as_str()
                .and_then(|m| Path::new(m).parent())
                .map_or(workspace_root, Path::to_path_buf);
            (vec![id], base)
        }
        None => (members, workspace_root),
    };

    let only = reachable_cja(&roots, &by_id, &deps_of)?;
    let dir = Path::new(&only.manifest_path)
        .parent()
        .context("Could not determine cja crate directory")?
        .to_path_buf();
    Ok(LockedCja {
        dir,
        version: only.version,
        source: only.source,
        package_id: only.package_id,
        app_base,
    })
}

fn reachable_cja(
    roots: &[&str],
    by_id: &BTreeMap<&str, &Value>,
    deps_of: &BTreeMap<&str, Vec<&str>>,
) -> Result<Candidate> {
    // Dependency closure per root; collect cja nodes.
    let mut candidates: BTreeMap<String, Candidate> = BTreeMap::new();
    for &root in roots {
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        let mut queue: VecDeque<&str> = VecDeque::from([root]);
        while let Some(id) = queue.pop_front() {
            if !seen.insert(id) {
                continue;
            }
            if let Some(pkg) = by_id.get(id)
                && pkg["name"].as_str() == Some("cja")
            {
                let entry = candidates
                    .entry(id.to_owned())
                    .or_insert_with(|| Candidate {
                        package_id: id.to_owned(),
                        manifest_path: pkg["manifest_path"].as_str().unwrap_or_default().to_owned(),
                        version: pkg["version"].as_str().unwrap_or_default().to_owned(),
                        source: pkg["source"].as_str().map(str::to_owned),
                        members: Vec::new(),
                    });
                let member_name = by_id
                    .get(root)
                    .and_then(|p| p["name"].as_str())
                    .unwrap_or(root)
                    .to_owned();
                if !entry.members.contains(&member_name) {
                    entry.members.push(member_name);
                }
            }
            if let Some(deps) = deps_of.get(id) {
                queue.extend(deps.iter().copied());
            }
        }
    }

    let describe_roots = || {
        roots
            .iter()
            .map(|&id| by_id.get(id).and_then(|p| p["name"].as_str()).unwrap_or(id))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut found = candidates.into_values();
    let Some(only) = found.next() else {
        bail!(
            "no `cja` dependency found for {}. Please ensure cja is listed in Cargo.toml",
            describe_roots()
        );
    };
    let rest: Vec<Candidate> = found.collect();
    if !rest.is_empty() {
        let mut message = String::from(
            "more than one cja revision is reachable from this workspace; refusing to guess:\n",
        );
        for c in std::iter::once(&only).chain(&rest) {
            let _ = writeln!(
                message,
                "  - {} (version {}, source {}, manifest {}) used by {}",
                c.package_id,
                c.version,
                c.source.as_deref().unwrap_or("path"),
                c.manifest_path,
                c.members.join(", ")
            );
        }
        message.push_str(
            "Rerun with `--manifest-path <member>/Cargo.toml` or from the member's directory.",
        );
        bail!(message);
    }

    Ok(only)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn pkg(id: &str, name: &str, version: &str, dir: &str) -> Value {
        json!({
            "id": id, "name": name, "version": version, "source": null,
            "manifest_path": format!("{dir}/Cargo.toml"),
        })
    }

    fn metadata(packages: &[Value], members: &[&str], deps: &[(&str, &[&str])]) -> Value {
        json!({
            "packages": packages,
            "workspace_members": members,
            "workspace_root": "/ws",
            "resolve": { "nodes": deps.iter().map(|(id, d)| json!({
                "id": id,
                "deps": d.iter().map(|p| json!({"pkg": p})).collect::<Vec<_>>(),
            })).collect::<Vec<_>>() },
        })
    }

    #[test]
    fn single_cja_from_virtual_root_with_two_members_sharing_it() {
        let m = metadata(
            &[
                pkg("path+a", "a", "0.1.0", "/ws/a"),
                pkg("path+b", "b", "0.1.0", "/ws/b"),
                pkg("path+cja", "cja", "1.0.0", "/stub/cja"),
            ],
            &["path+a", "path+b"],
            &[
                ("path+a", &["path+cja"]),
                ("path+b", &["path+cja"]),
                ("path+cja", &[]),
            ],
        );
        let locked = resolve_locked_cja(&m, None, Path::new("/elsewhere")).unwrap();
        assert_eq!(locked.dir, PathBuf::from("/stub/cja"));
        assert_eq!(locked.package_id, "path+cja");
        assert_eq!(locked.app_base, PathBuf::from("/ws"));
        assert_eq!(locked.source, None);
    }

    #[test]
    fn two_distinct_path_packages_with_equal_versions_are_ambiguous() {
        let m = metadata(
            &[
                pkg("path+a", "a", "0.1.0", "/ws/a"),
                pkg("path+b", "b", "0.1.0", "/ws/b"),
                pkg("path+cja-one", "cja", "1.0.0", "/one/cja"),
                pkg("path+cja-two", "cja", "1.0.0", "/two/cja"),
            ],
            &["path+a", "path+b"],
            &[
                ("path+a", &["path+cja-one"]),
                ("path+b", &["path+cja-two"]),
                ("path+cja-one", &[]),
                ("path+cja-two", &[]),
            ],
        );
        let error = resolve_locked_cja(&m, None, Path::new("/elsewhere"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("path+cja-one"), "{error}");
        assert!(error.contains("path+cja-two"), "{error}");
        assert!(error.contains("/one/cja/Cargo.toml"), "{error}");
        assert!(error.contains("used by a"), "{error}");
        assert!(error.contains("used by b"), "{error}");
        assert!(error.contains("--manifest-path"), "{error}");
    }

    #[test]
    fn member_directory_selects_that_member_only() {
        let m = metadata(
            &[
                pkg("path+a", "a", "0.1.0", "/ws/a"),
                pkg("path+b", "b", "0.1.0", "/ws/b"),
                pkg("path+cja-one", "cja", "1.0.0", "/one/cja"),
                pkg("path+cja-two", "cja", "1.0.0", "/two/cja"),
            ],
            &["path+a", "path+b"],
            &[
                ("path+a", &["path+cja-one"]),
                ("path+b", &["path+cja-two"]),
                ("path+cja-one", &[]),
                ("path+cja-two", &[]),
            ],
        );
        let locked = resolve_locked_cja(&m, None, Path::new("/ws/b")).unwrap();
        assert_eq!(locked.package_id, "path+cja-two");
        assert_eq!(locked.app_base, PathBuf::from("/ws/b"));

        let locked =
            resolve_locked_cja(&m, Some(Path::new("/ws/a/Cargo.toml")), Path::new("/x")).unwrap();
        assert_eq!(locked.package_id, "path+cja-one");
        assert_eq!(locked.app_base, PathBuf::from("/ws/a"));
    }

    #[test]
    fn transitive_dependency_is_found_and_absence_is_an_error() {
        let m = metadata(
            &[
                pkg("path+a", "a", "0.1.0", "/ws/a"),
                pkg("path+mid", "mid", "0.1.0", "/ws/mid"),
                pkg("path+cja", "cja", "1.0.0", "/stub/cja"),
            ],
            &["path+a"],
            &[
                ("path+a", &["path+mid"]),
                ("path+mid", &["path+cja"]),
                ("path+cja", &[]),
            ],
        );
        assert_eq!(
            resolve_locked_cja(&m, None, Path::new("/ws/a"))
                .unwrap()
                .package_id,
            "path+cja"
        );

        let none = metadata(
            &[pkg("path+a", "a", "0.1.0", "/ws/a")],
            &["path+a"],
            &[("path+a", &[])],
        );
        let error = resolve_locked_cja(&none, None, Path::new("/ws/a"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("no `cja` dependency found"), "{error}");
    }
}
