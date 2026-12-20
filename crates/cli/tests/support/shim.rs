//! Cargo shim for init tests, included with `#[path]`.

use std::fs;
use std::path::Path;

/// A `cargo` shim for tests that need `cja init` to succeed without network:
/// `cargo add <name> --git <repo> --rev|--branch <ref> [--build]
/// [--no-default-features]` appends the matching dependency entry — writing
/// `default-features = false` only when `--no-default-features` was actually
/// supplied, never fabricated from `--build` — and logs
/// `name|git|kind|ref|build|nodefault`; other `cargo add` calls succeed
/// silently; everything else runs the real cargo. Returns the directory to
/// prepend to the child's `PATH` and the log path.
pub fn install_cargo_shim(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("shim-bin");
    fs::create_dir_all(&bin).unwrap();
    let log = dir.join("shim.log");
    let script = r#"#!/bin/sh
if [ "$1" = add ]; then
  shift
  name=""
  git=""; kind=""; ref=""; build=0; nodefault=0
  while [ $# -gt 0 ]; do
    case "$1" in
      --git) git="$2"; shift ;;
      --rev) kind=rev; ref="$2"; shift ;;
      --branch) kind=branch; ref="$2"; shift ;;
      --build) build=1 ;;
      --no-default-features) nodefault=1 ;;
      -*) ;;
      *) [ -z "$name" ] && name="$1" ;;
    esac
    shift
  done
  if [ -n "$git" ]; then
    table=dependencies
    [ "$build" = 1 ] && table=build-dependencies
    printf '\n[%s]\n%s = { git = "%s", %s = "%s"%s }\n' "$table" "$name" "$git" "$kind" "$ref" \
      "$([ "$nodefault" = 1 ] && printf ', default-features = false')" >> Cargo.toml
    printf '%s|%s|%s|%s|%s|%s\n' "$name" "$git" "$kind" "$ref" "$build" "$nodefault" >> "$CJA_SHIM_LOG"
  fi
  exit 0
fi
exec "$CJA_REAL_CARGO" "$@"
"#;
    let path = bin.join("cargo");
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    (bin, log)
}
