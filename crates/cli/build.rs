use std::{fs, path::Path};

use vergen::EmitBuilder;

/// Reads the exact Rust channel from the symlinked workspace toolchain file.
fn template_channel(path: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let raw =
        fs::read_to_string(path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let table: toml::Table = raw
        .parse()
        .map_err(|e| format!("failed to parse {}: {e}", path.display()))?;
    let channel = table
        .get("toolchain")
        .and_then(|t| t.get("channel"))
        .and_then(toml::Value::as_str)
        .ok_or_else(|| format!("{}: missing string field toolchain.channel", path.display()))?;
    let parts: Vec<&str> = channel.split('.').collect();
    let exact = parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
    if !exact {
        return Err(format!(
            "{}: toolchain.channel must be an exact major.minor.patch version, got {channel:?}",
            path.display()
        )
        .into());
    }
    Ok(channel.to_string())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    EmitBuilder::builder().all_build().all_git().emit()?;

    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR")?;
    let toolchain = Path::new(&manifest_dir).join("template-toolchain.toml");
    println!("cargo:rerun-if-changed={}", toolchain.display());
    if let Ok(target) = fs::canonicalize(&toolchain) {
        println!("cargo:rerun-if-changed={}", target.display());
    }
    let channel = template_channel(&toolchain)?;
    println!("cargo:rustc-env=CJA_TEMPLATE_RUST_CHANNEL={channel}");

    Ok(())
}
