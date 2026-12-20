//! Shared `cargo metadata` helper, included with `#[path]` by test targets.

use std::path::Path;

/// `(name, src_path)` of every bin target in `dir`'s workspace, sorted.
pub fn cargo_metadata_bins(dir: &Path) -> Vec<(String, String)> {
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
