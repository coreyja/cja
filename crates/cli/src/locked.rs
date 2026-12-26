//! Find the `cja` crate the app's `Cargo.lock` resolves.
//!
//! `cja migrate` and `cja sync-migrations` must use the migrations of the cja
//! revision the app is *locked* to, never the revision this CLI was built
//! from. Discovery runs `cargo metadata --locked` and walks the resolved
//! dependency graph from the selected app package(s).
//!
//! `cja migrate` also resolves the other crates that ship migrations
//! ([`FRAMEWORK_CRATES`]). An app opts into those by listing the crate's
//! `migrations` feature on its own dependency entry. Cargo's resolved features
//! are unified across a build, so they can't show whether the app or some
//! library asked; only the app's declaration counts.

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

/// Crates other than cja that ship migrations an app can opt into.
const FRAMEWORK_CRATES: &[&str] = &["cja-passport"];
const MIGRATIONS_FEATURE: &str = "migrations";

const SELECT_A_MEMBER: &str =
    "Rerun with `--manifest-path <member>/Cargo.toml` or from the member's directory.";

/// A locked crate, other than cja, that ships migrations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockedFrameworkCrate {
    pub name: &'static str,
    /// Directory containing the crate's `Cargo.toml` and `migrations/`.
    pub dir: PathBuf,
    pub version: String,
    /// Cargo's `source` string (registry/git), `None` for a path dependency.
    pub source: Option<String>,
    /// Cargo's opaque package ID.
    pub package_id: String,
    /// The app enables the crate's `migrations` feature.
    pub included: bool,
}

#[derive(Debug)]
struct Candidate {
    package_id: String,
    manifest_path: String,
    version: String,
    source: Option<String>,
    members: Vec<String>,
}

impl Candidate {
    fn new(id: &str, pkg: &Value) -> Self {
        Self {
            package_id: id.to_owned(),
            manifest_path: pkg["manifest_path"].as_str().unwrap_or_default().to_owned(),
            version: pkg["version"].as_str().unwrap_or_default().to_owned(),
            source: pkg["source"].as_str().map(str::to_owned),
            members: Vec::new(),
        }
    }

    fn describe(&self) -> String {
        format!(
            "{} (version {}, source {}, manifest {}) used by {}",
            self.package_id,
            self.version,
            self.source.as_deref().unwrap_or("path"),
            self.manifest_path,
            self.members.join(", ")
        )
    }
}

/// The parts of `cargo metadata` JSON that resolution reads.
struct Graph<'a> {
    packages: BTreeMap<&'a str, &'a Value>,
    /// Each package's `resolve.nodes[].deps[]`.
    edges: BTreeMap<&'a str, Vec<&'a Value>>,
    members: Vec<&'a str>,
    workspace_root: PathBuf,
}

impl<'a> Graph<'a> {
    fn parse(metadata: &'a Value) -> Result<Self> {
        let packages = metadata["packages"]
            .as_array()
            .context("Invalid cargo metadata: no packages")?
            .iter()
            .filter_map(|p| Some((p["id"].as_str()?, p)))
            .collect();
        let members = metadata["workspace_members"]
            .as_array()
            .context("Invalid cargo metadata: no workspace_members")?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        let edges = metadata["resolve"]["nodes"]
            .as_array()
            .context("Invalid cargo metadata: no resolve graph")?
            .iter()
            .filter_map(|n| {
                let deps = n["deps"].as_array().map(|d| d.iter().collect());
                Some((n["id"].as_str()?, deps.unwrap_or_default()))
            })
            .collect();
        let workspace_root = PathBuf::from(
            metadata["workspace_root"]
                .as_str()
                .context("Invalid cargo metadata: no workspace_root")?,
        );
        Ok(Self {
            packages,
            edges,
            members,
            workspace_root,
        })
    }

    fn name(&self, id: &'a str) -> &'a str {
        self.packages
            .get(id)
            .and_then(|p| p["name"].as_str())
            .unwrap_or(id)
    }

    fn names(&self, ids: &[&'a str]) -> String {
        ids.iter()
            .map(|id| self.name(id))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn edges_of(&self, id: &str) -> &[&'a Value] {
        self.edges.get(id).map_or(&[], Vec::as_slice)
    }

    /// The selected app package(s) and the directory their default
    /// `migrations/` lives in.
    fn select_roots(&self, manifest_path: Option<&Path>, cwd: &Path) -> (Vec<&'a str>, PathBuf) {
        let manifest_of = |id: &str| -> Option<&'a Path> {
            self.packages.get(id)?["manifest_path"]
                .as_str()
                .map(Path::new)
        };
        let single = if let Some(path) = manifest_path {
            let want = canonical(path);
            self.members
                .iter()
                .copied()
                .find(|id| manifest_of(id).is_some_and(|m| canonical(m) == want))
        } else {
            let cwd = canonical(cwd);
            self.members.iter().copied().find(|id| {
                manifest_of(id)
                    .and_then(Path::parent)
                    .is_some_and(|dir| canonical(dir) == cwd)
            })
        };
        match single {
            Some(id) => {
                let base = manifest_of(id)
                    .and_then(Path::parent)
                    .unwrap_or(&self.workspace_root)
                    .to_path_buf();
                (vec![id], base)
            }
            None => (self.members.clone(), self.workspace_root.clone()),
        }
    }

    /// `root` and every package reachable from it over edges `follow` accepts.
    fn closure(&self, root: &'a str, follow: impl Fn(&Value) -> bool) -> BTreeSet<&'a str> {
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        let mut queue: VecDeque<&str> = VecDeque::from([root]);
        while let Some(id) = queue.pop_front() {
            if !seen.insert(id) {
                continue;
            }
            queue.extend(
                self.edges_of(id)
                    .iter()
                    .filter(|edge| follow(edge))
                    .filter_map(|edge| edge["pkg"].as_str()),
            );
        }
        seen
    }
}

/// Run `cargo metadata --locked` and resolve the locked cja, for
/// `sync-migrations`.
///
/// # Errors
///
/// A missing or stale `Cargo.lock`, no cja dependency, or more than one
/// distinct cja package reachable from the selected roots.
pub fn locate_locked_cja(manifest_path: Option<&Path>) -> Result<LockedCja> {
    let (metadata, cwd) = load_metadata(manifest_path)?;
    resolve_locked_cja(&metadata, manifest_path, &cwd)
}

/// Resolve the locked cja plus the framework crates and whether the app opted
/// into them, for `cja migrate`.
///
/// # Errors
///
/// See [`locate_locked_cja`] and [`resolve_framework`].
pub fn locate_for_migrate(
    manifest_path: Option<&Path>,
) -> Result<(LockedCja, Vec<LockedFrameworkCrate>)> {
    let (metadata, cwd) = load_metadata(manifest_path)?;
    let cja = resolve_locked_cja(&metadata, manifest_path, &cwd)?;
    let framework = resolve_framework(&metadata, manifest_path, &cwd)?;
    Ok((cja, framework))
}

/// `cargo metadata --locked` and the current directory.
fn load_metadata(manifest_path: Option<&Path>) -> Result<(Value, PathBuf)> {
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
    let metadata =
        serde_json::from_slice(&output.stdout).context("Failed to parse cargo metadata")?;
    let cwd = std::env::current_dir().context("Could not read the current directory")?;
    Ok((metadata, cwd))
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
    let graph = Graph::parse(metadata)?;
    let (roots, app_base) = graph.select_roots(manifest_path, cwd);
    let only = reachable_cja(&graph, &roots)?;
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

fn reachable_cja(graph: &Graph<'_>, roots: &[&str]) -> Result<Candidate> {
    // Dependency closure per root; collect cja nodes.
    let mut candidates: BTreeMap<&str, Candidate> = BTreeMap::new();
    for &root in roots {
        for id in graph.closure(root, |_| true) {
            if let Some(pkg) = graph.packages.get(id)
                && pkg["name"].as_str() == Some("cja")
            {
                candidates
                    .entry(id)
                    .or_insert_with(|| Candidate::new(id, pkg))
                    .members
                    .push(graph.name(root).to_owned());
            }
        }
    }

    let mut found = candidates.into_values();
    let Some(only) = found.next() else {
        bail!(
            "no `cja` dependency found for {}. Please ensure cja is listed in Cargo.toml",
            graph.names(roots)
        );
    };
    let rest: Vec<Candidate> = found.collect();
    if !rest.is_empty() {
        let mut message = String::from(
            "more than one cja revision is reachable from this workspace; refusing to guess:\n",
        );
        for c in std::iter::once(&only).chain(&rest) {
            let _ = writeln!(message, "  - {}", c.describe());
        }
        message.push_str(SELECT_A_MEMBER);
        bail!(message);
    }

    Ok(only)
}

/// Which framework crates the selected app opted into, and which are merely in
/// its dependency graph. Pure, like [`resolve_locked_cja`].
///
/// # Errors
///
/// A `migrations` feature that only some builds enable, two different opted-in
/// packages of one crate, or selected members that disagree.
pub fn resolve_framework(
    metadata: &Value,
    manifest_path: Option<&Path>,
    cwd: &Path,
) -> Result<Vec<LockedFrameworkCrate>> {
    let graph = Graph::parse(metadata)?;
    let (mut app_roots, _) = graph.select_roots(manifest_path, cwd);
    // Members that don't use cja have no say.
    app_roots.retain(|root| {
        graph
            .closure(root, |_| true)
            .iter()
            .any(|id| graph.name(id) == "cja")
    });

    let mut framework = Vec::new();
    for &name in FRAMEWORK_CRATES {
        if let Some(id) = opted_in_package(&graph, &app_roots, name)? {
            framework.push(locked_framework_crate(&graph, name, id, true)?);
            continue;
        }
        // Only feeds the "not included" line: a feature request found on this
        // walk is someone else's and never opts the app in.
        let present: BTreeSet<&str> = app_roots
            .iter()
            .flat_map(|&root| {
                let mut ids = graph.closure(root, is_normal_edge);
                ids.remove(root);
                ids
            })
            .filter(|id| graph.name(id) == name)
            .collect();
        for id in present {
            framework.push(locked_framework_crate(&graph, name, id, false)?);
        }
    }
    Ok(framework)
}

fn is_normal_edge(edge: &Value) -> bool {
    edge["dep_kinds"]
        .as_array()
        .is_some_and(|kinds| kinds.iter().any(|k| k["kind"].is_null()))
}

fn locked_framework_crate(
    graph: &Graph<'_>,
    name: &'static str,
    id: &str,
    included: bool,
) -> Result<LockedFrameworkCrate> {
    let pkg = graph
        .packages
        .get(id)
        .with_context(|| format!("Invalid cargo metadata: no package {id}"))?;
    let found = Candidate::new(id, pkg);
    let dir = Path::new(&found.manifest_path)
        .parent()
        .with_context(|| format!("Could not determine {name}'s crate directory"))?
        .to_path_buf();
    Ok(LockedFrameworkCrate {
        name,
        dir,
        version: found.version,
        source: found.source,
        package_id: found.package_id,
        included,
    })
}

/// The one `name` package the app roots opted into, `None` if none did.
fn opted_in_package<'a>(
    graph: &Graph<'a>,
    app_roots: &[&'a str],
    name: &str,
) -> Result<Option<&'a str>> {
    let mut packages: BTreeMap<&str, Candidate> = BTreeMap::new();
    let mut opted_in = Vec::new();
    let mut opted_out = Vec::new();
    let mut one_root_has_two = false;
    for &root in app_roots {
        let ids = root_opt_ins(graph, root, name)?;
        if ids.is_empty() {
            opted_out.push(root);
        } else {
            opted_in.push(root);
        }
        one_root_has_two |= ids.len() > 1;
        for id in ids {
            let pkg = graph
                .packages
                .get(id)
                .with_context(|| format!("Invalid cargo metadata: no package {id}"))?;
            packages
                .entry(id)
                .or_insert_with(|| Candidate::new(id, pkg))
                .members
                .push(graph.name(root).to_owned());
        }
    }

    if packages.len() > 1 {
        let mut message = format!(
            "more than one {name} package has `{MIGRATIONS_FEATURE}` enabled; refusing to guess:\n"
        );
        for c in packages.values() {
            let _ = writeln!(message, "  - {}", c.describe());
        }
        if one_root_has_two {
            let _ = write!(
                message,
                "One package enables it on two of them: keep `{MIGRATIONS_FEATURE}` on only one of \
                 its {name} dependencies."
            );
        } else {
            message.push_str(SELECT_A_MEMBER);
        }
        bail!(message);
    }
    if !opted_in.is_empty() && !opted_out.is_empty() {
        bail!(
            "the selected workspace members disagree about {name}'s migrations:\n  \
             - included (`{MIGRATIONS_FEATURE}` feature enabled) by {}\n  \
             - not included by {}\n{SELECT_A_MEMBER}",
            graph.names(&opted_in),
            graph.names(&opted_out),
        );
    }
    Ok(packages.into_keys().next())
}

/// The `name` packages `root`'s own manifest opts into.
///
/// Reads the declarations, not the graph: Cargo leaves an inactive optional
/// dependency out of `resolve` entirely.
fn root_opt_ins<'a>(graph: &Graph<'a>, root: &'a str, name: &str) -> Result<BTreeSet<&'a str>> {
    let member = graph.name(root);
    let Some(pkg) = graph.packages.get(root) else {
        return Ok(BTreeSet::new());
    };
    // Normal entries only; `name` is the real package name even when renamed.
    let entries: Vec<(&str, &Value)> = pkg["dependencies"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|dep| dep["name"].as_str() == Some(name) && dep["kind"].is_null())
        .map(|dep| (dep["rename"].as_str().unwrap_or(name), dep))
        .collect();
    let lists_feature = |dep: &Value| {
        dep["features"]
            .as_array()
            .is_some_and(|f| f.iter().any(|f| f.as_str() == Some(MIGRATIONS_FEATURE)))
    };
    let is_optional = |dep: &Value| dep["optional"].as_bool() == Some(true);

    let opted_in: BTreeSet<&str> = entries
        .iter()
        .filter(|(_, dep)| lists_feature(dep) && !is_optional(dep) && dep["target"].is_null())
        .map(|(alias, _)| *alias)
        .collect();
    let advice = format!(
        "`cja migrate` can't tell which build boots. Declare it directly: put `features = \
         [\"{MIGRATIONS_FEATURE}\"]` on an unconditional `[dependencies]` entry of `{member}`, or \
         remove it to opt out"
    );

    for (alias, dep) in &entries {
        if !lists_feature(dep) || opted_in.contains(alias) {
            continue;
        }
        let condition = match dep["target"].as_str() {
            Some(target) => format!("a `[target.'{target}'.dependencies]` entry"),
            None => "an optional entry".to_owned(),
        };
        bail!(
            "`{member}` enables {name}'s `{MIGRATIONS_FEATURE}` feature only on {condition} \
             (`{alias}`). {advice}"
        );
    }

    let features = pkg["features"].as_object();
    for (feature, values) in features.into_iter().flatten() {
        for value in values.as_array().into_iter().flatten() {
            let Some((dep, MIGRATIONS_FEATURE)) = value.as_str().and_then(|v| v.split_once('/'))
            else {
                continue;
            };
            let dep = dep.strip_suffix('?').unwrap_or(dep);
            if entries.iter().any(|(alias, _)| *alias == dep) && !opted_in.contains(dep) {
                bail!(
                    "`{member}` forwards {name}'s `{MIGRATIONS_FEATURE}` feature from its own \
                     `{feature}` feature (`{}`). {advice}",
                    value.as_str().unwrap_or_default()
                );
            }
        }
    }

    // The alias tells two renamed versions apart.
    opted_in
        .into_iter()
        .map(|alias| {
            let edge_name = alias.replace('-', "_");
            graph
                .edges_of(root)
                .iter()
                .filter(|edge| edge["name"].as_str() == Some(edge_name.as_str()))
                .filter(|edge| {
                    edge["dep_kinds"].as_array().is_some_and(|kinds| {
                        kinds
                            .iter()
                            .any(|k| k["kind"].is_null() && k["target"].is_null())
                    })
                })
                .filter_map(|edge| edge["pkg"].as_str())
                .find(|id| graph.name(id) == name)
                .with_context(|| {
                    format!(
                        "Invalid cargo metadata: `{member}` depends on {name} as `{alias}`, but the \
                         resolved graph has no such dependency"
                    )
                })
        })
        .collect()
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
    fn dep(name: &str, features: &[&str]) -> Value {
        json!({
            "name": name, "rename": null, "kind": null, "optional": false,
            "target": null, "features": features,
        })
    }

    /// `base` with some keys replaced.
    fn with(mut base: Value, overrides: &Value) -> Value {
        for (key, value) in overrides.as_object().unwrap() {
            base[key] = value.clone();
        }
        base
    }

    fn passport(features: &[&str]) -> Value {
        dep("cja-passport", features)
    }

    /// A package with manifest declarations and `[features]`.
    fn app(id: &str, name: &str, dependencies: &[Value], features: &Value) -> Value {
        with(
            pkg(id, name, "0.1.0", &format!("/ws/{name}")),
            &json!({"dependencies": dependencies, "features": features}),
        )
    }

    fn edge(name: &str, id: &str, kind: Option<&str>, target: Option<&str>) -> Value {
        json!({"name": name, "pkg": id, "dep_kinds": [{"kind": kind, "target": target}]})
    }

    fn normal(name: &str, id: &str) -> Value {
        edge(name, id, None, None)
    }

    /// Metadata whose edges carry names and `dep_kinds`. Adds a `cja`, and a
    /// `cja-passport` that depends on it.
    fn framework_metadata(
        packages: &[Value],
        members: &[&str],
        nodes: &[(&str, &[Value])],
    ) -> Value {
        let mut packages = packages.to_vec();
        packages.push(pkg("path+cja", "cja", "1.0.0", "/stub/cja"));
        packages.push(pkg("path+pp", "cja-passport", "1.0.0", "/stub/pp"));
        let mut nodes: Vec<Value> = nodes
            .iter()
            .map(|(id, deps)| json!({"id": id, "deps": deps}))
            .collect();
        nodes.push(json!({"id": "path+cja", "deps": []}));
        nodes.push(json!({"id": "path+pp", "deps": [normal("cja", "path+cja")]}));
        json!({
            "packages": packages, "workspace_members": members,
            "workspace_root": "/ws", "resolve": {"nodes": nodes},
        })
    }

    /// One app `a` with these passport entries, `[features]` and edges.
    fn one_app(dependencies: &[Value], features: &Value, edges: &[Value]) -> Value {
        framework_metadata(
            &[app("path+a", "a", dependencies, features)],
            &["path+a"],
            &[("path+a", edges)],
        )
    }

    fn direct_edges() -> Vec<Value> {
        vec![normal("cja", "path+cja"), normal("cja_passport", "path+pp")]
    }

    fn resolve(metadata: &Value) -> Result<Vec<LockedFrameworkCrate>> {
        resolve_framework(metadata, None, Path::new("/elsewhere"))
    }

    fn resolve_member(metadata: &Value, member: &str) -> Result<Vec<LockedFrameworkCrate>> {
        let manifest = format!("/ws/{member}/Cargo.toml");
        resolve_framework(metadata, Some(Path::new(&manifest)), Path::new("/x"))
    }

    /// `(package_id, included)` of every resolved framework crate.
    fn summary(found: &[LockedFrameworkCrate]) -> Vec<(&str, bool)> {
        found
            .iter()
            .map(|c| (c.package_id.as_str(), c.included))
            .collect()
    }

    fn refusal(metadata: &Value) -> String {
        resolve(metadata).unwrap_err().to_string()
    }

    #[test]
    fn direct_opt_in_is_included() {
        let m = one_app(&[passport(&["migrations"])], &json!({}), &direct_edges());
        assert_eq!(
            resolve(&m).unwrap(),
            [LockedFrameworkCrate {
                name: "cja-passport",
                dir: PathBuf::from("/stub/pp"),
                version: "1.0.0".to_owned(),
                source: None,
                package_id: "path+pp".to_owned(),
                included: true,
            }]
        );
    }

    #[test]
    fn passport_without_the_apps_own_opt_in_is_not_included() {
        let dev = with(passport(&["migrations"]), &json!({"kind": "dev"}));

        let plain = one_app(&[passport(&["tailnet"])], &json!({}), &direct_edges());
        assert_eq!(summary(&resolve(&plain).unwrap()), [("path+pp", false)]);

        // Normal without the feature, dev with it: one edge with both kinds.
        let both_kinds = json!({
            "name": "cja_passport", "pkg": "path+pp",
            "dep_kinds": [{"kind": null, "target": null}, {"kind": "dev", "target": null}],
        });
        let both = one_app(
            &[passport(&[]), dev.clone()],
            &json!({}),
            &[normal("cja", "path+cja"), both_kinds],
        );
        assert_eq!(summary(&resolve(&both).unwrap()), [("path+pp", false)]);

        // Only a dev-dependency: not part of the app's own build at all.
        let dev_only = one_app(
            &[dev],
            &json!({}),
            &[
                normal("cja", "path+cja"),
                edge("cja_passport", "path+pp", Some("dev"), None),
            ],
        );
        assert_eq!(resolve(&dev_only).unwrap(), []);
    }

    #[test]
    fn a_library_requesting_the_feature_does_not_opt_the_app_in() {
        for own_entry in [false, true] {
            let mut deps = vec![dep("lib", &[])];
            let mut edges = vec![normal("lib", "path+lib")];
            if own_entry {
                deps.push(passport(&[]));
                edges.push(normal("cja_passport", "path+pp"));
            }
            let m = framework_metadata(
                &[
                    app("path+a", "a", &deps, &json!({})),
                    app("path+lib", "lib", &[passport(&["migrations"])], &json!({})),
                ],
                &["path+a"],
                &[
                    ("path+a", &edges),
                    ("path+lib", &[normal("cja_passport", "path+pp")]),
                ],
            );
            assert_eq!(
                summary(&resolve(&m).unwrap()),
                [("path+pp", false)],
                "own_entry={own_entry}"
            );
        }
    }

    #[test]
    fn mixed_workspace_is_refused_until_a_member_is_selected() {
        let workspace = |a_features: &[&str]| {
            framework_metadata(
                &[
                    app("path+a", "member-a", &[passport(a_features)], &json!({})),
                    app(
                        "path+b",
                        "member-b",
                        &[passport(&["migrations"])],
                        &json!({}),
                    ),
                    app("path+c", "no-cja", &[], &json!({})),
                ],
                &["path+a", "path+b", "path+c"],
                &[
                    ("path+a", &direct_edges()),
                    ("path+b", &direct_edges()),
                    ("path+c", &[]),
                ],
            )
        };
        let mixed = workspace(&[]);
        assert_eq!(
            summary(&resolve_member(&mixed, "member-a").unwrap()),
            [("path+pp", false)]
        );
        assert_eq!(
            summary(&resolve_member(&mixed, "member-b").unwrap()),
            [("path+pp", true)]
        );
        for cwd in ["/ws", "/ws/not-a-package"] {
            let error = resolve_framework(&mixed, None, Path::new(cwd))
                .unwrap_err()
                .to_string();
            assert!(error.contains("enabled) by member-b\n"), "{error}");
            assert!(error.contains("not included by member-a\n"), "{error}");
            assert!(error.contains("--manifest-path"), "{error}");
            assert!(!error.contains("no-cja"), "{error}");
        }

        // Every cja-using member agrees; the one without cja has no say.
        let agreed = workspace(&["migrations"]);
        assert_eq!(summary(&resolve(&agreed).unwrap()), [("path+pp", true)]);
    }

    /// An app with cja-passport twice, as `pp-old` and `pp-new`.
    fn two_renamed(old: &[&str], new: &[&str]) -> Value {
        let renamed = |alias: &str, features| with(passport(features), &json!({"rename": alias}));
        framework_metadata(
            &[
                app(
                    "path+a",
                    "a",
                    &[renamed("pp-old", old), renamed("pp-new", new)],
                    &json!({}),
                ),
                pkg("path+pp2", "cja-passport", "2.0.0", "/stub/pp2"),
            ],
            &["path+a"],
            &[
                (
                    "path+a",
                    &[normal("pp_old", "path+pp"), normal("pp_new", "path+pp2")],
                ),
                ("path+pp2", &[normal("cja", "path+cja")]),
            ],
        )
    }

    #[test]
    fn the_alias_picks_between_two_renamed_versions() {
        for (metadata, id, dir) in [
            (two_renamed(&["migrations"], &[]), "path+pp", "/stub/pp"),
            (two_renamed(&[], &["migrations"]), "path+pp2", "/stub/pp2"),
        ] {
            let found = resolve(&metadata).unwrap();
            assert_eq!(summary(&found), [(id, true)]);
            assert_eq!(found[0].dir, PathBuf::from(dir));
        }
        assert_eq!(
            summary(&resolve(&two_renamed(&[], &[])).unwrap()),
            [("path+pp", false), ("path+pp2", false)]
        );
    }

    #[test]
    fn two_opted_in_packages_are_refused_but_cja_still_resolves() {
        let one_root = two_renamed(&["migrations"], &["migrations"]);
        let error = refusal(&one_root);
        assert!(error.contains("more than one cja-passport"), "{error}");
        assert!(error.contains("/stub/pp/Cargo.toml"), "{error}");
        assert!(error.contains("/stub/pp2/Cargo.toml"), "{error}");
        assert!(error.contains("only one of its"), "{error}");
        assert!(!error.contains("--manifest-path"), "{error}");
        assert_eq!(
            resolve_locked_cja(&one_root, None, Path::new("/elsewhere"))
                .unwrap()
                .package_id,
            "path+cja"
        );

        // Spread over two members, selecting one of them is the way out.
        let opted = [passport(&["migrations"])];
        let two_roots = framework_metadata(
            &[
                app("path+a", "a", &opted, &json!({})),
                app("path+b", "b", &opted, &json!({})),
                pkg("path+pp2", "cja-passport", "2.0.0", "/stub/pp2"),
            ],
            &["path+a", "path+b"],
            &[
                ("path+a", &[normal("cja_passport", "path+pp")]),
                ("path+b", &[normal("cja_passport", "path+pp2")]),
                ("path+pp2", &[normal("cja", "path+cja")]),
            ],
        );
        let error = refusal(&two_roots);
        assert!(error.contains("used by a"), "{error}");
        assert!(error.contains("used by b"), "{error}");
        assert!(error.contains("--manifest-path"), "{error}");
        assert!(!error.contains("only one of its"), "{error}");
        assert_eq!(
            summary(&resolve_member(&two_roots, "b").unwrap()),
            [("path+pp2", true)]
        );
    }

    #[test]
    fn conditional_entries_are_refused_unless_the_alias_also_opts_in() {
        let target = with(passport(&["migrations"]), &json!({"target": "cfg(unix)"}));
        let optional = with(passport(&["migrations"]), &json!({"optional": true}));
        let target_edge = edge("cja_passport", "path+pp", None, Some("cfg(unix)"));
        let cja = normal("cja", "path+cja");

        for (entry, edges, expected) in [
            (&target, vec![cja.clone(), target_edge], "cfg(unix)"),
            (&optional, direct_edges(), "an optional entry"),
            // An inactive optional dependency has no edge at all.
            (&optional, vec![cja], "an optional entry"),
        ] {
            let error = refusal(&one_app(std::slice::from_ref(entry), &json!({}), &edges));
            assert!(error.contains("`a` enables"), "{error}");
            assert!(error.contains(expected), "{error}");
            assert!(error.contains("Declare it directly"), "{error}");
        }

        let m = one_app(
            &[target, optional, passport(&["migrations"])],
            &json!({}),
            &direct_edges(),
        );
        assert_eq!(summary(&resolve(&m).unwrap()), [("path+pp", true)]);
    }

    #[test]
    fn forwarded_features_are_refused_unless_declared_directly() {
        let renamed = |features: &[&str]| with(passport(features), &json!({"rename": "my-pp"}));
        let renamed_edges = [normal("cja", "path+cja"), normal("my_pp", "path+pp")];
        for feature in ["default", "auth"] {
            for (forward, is_renamed) in [
                ("cja-passport/migrations", false),
                ("my-pp/migrations", true),
                ("my-pp?/migrations", true),
            ] {
                let build = |features: &[&str]| {
                    let mut own = serde_json::Map::new();
                    own.insert(feature.to_owned(), json!(["other", forward]));
                    own.insert("other".to_owned(), json!([]));
                    if is_renamed {
                        one_app(&[renamed(features)], &Value::Object(own), &renamed_edges)
                    } else {
                        one_app(&[passport(features)], &Value::Object(own), &direct_edges())
                    }
                };
                let error = refusal(&build(&[]));
                assert!(error.contains(&format!("`{feature}` feature")), "{error}");
                assert!(error.contains(&format!("(`{forward}`)")), "{error}");
                assert!(error.contains("Declare it directly"), "{error}");
                assert_eq!(
                    summary(&resolve(&build(&["migrations"])).unwrap()),
                    [("path+pp", true)],
                    "{feature} {forward}"
                );
            }
        }
        // Another dependency's feature of the same name is not a forward.
        let unrelated = one_app(
            &[passport(&[])],
            &json!({"db": ["other-crate/migrations", "cja-passport/tailnet"]}),
            &direct_edges(),
        );
        assert_eq!(summary(&resolve(&unrelated).unwrap()), [("path+pp", false)]);
    }

    #[test]
    fn an_opt_in_without_a_resolved_edge_is_an_error() {
        let m = one_app(
            &[passport(&["migrations"])],
            &json!({}),
            &[normal("cja", "path+cja")],
        );
        let error = refusal(&m);
        assert!(error.contains("no such dependency"), "{error}");
    }

    #[test]
    fn an_app_without_passport_has_no_framework_crates() {
        let m = one_app(&[], &json!({}), &[normal("cja", "path+cja")]);
        assert_eq!(resolve(&m).unwrap(), []);
    }
}
