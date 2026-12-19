//! Shared, verified cache for build-time native tools.

use sha2::{Digest as _, Sha256};
use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, Cursor, Read as _, Write as _},
    path::{Component, Path, PathBuf},
    process::Command,
    time::Duration,
};

const TSC_VERSION: &str = "7.0.2";
pub(crate) const TAILWIND_VERSION: &str = "4.3.3";
const TSC_MAX_DOWNLOAD: u64 = 64 * 1024 * 1024;
const TAILWIND_MAX_DOWNLOAD: u64 = 160 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Age at which an abandoned staging directory is treated as a leftover
/// from a crashed install and removed. A live install holds its staging
/// directory only for the unpack-and-rename (the download completes in
/// memory first), so an hour is far beyond any live install — including a
/// concurrent install of a *different* key, whose staging dir is not
/// covered by this key's lock.
const STALE_STAGE_AGE: Duration = Duration::from_hours(1);

#[derive(Clone, Copy, Debug)]
pub(crate) enum Tool {
    Tsc,
    Tailwind,
}

impl Tool {
    pub fn override_env(self) -> &'static str {
        match self {
            Self::Tsc => "TSC",
            Self::Tailwind => "TAILWIND_CLI",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ToolEnv {
    pub manifest_dir: PathBuf,
    pub tsc_override: Option<OsString>,
    pub tailwind_override: Option<OsString>,
    pub xdg_cache_home: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub path: Option<OsString>,
    pub offline: bool,
    pub host: String,
}

impl ToolEnv {
    pub fn capture(manifest_dir: &Path) -> Self {
        Self {
            manifest_dir: manifest_dir.to_path_buf(),
            tsc_override: env::var_os("TSC"),
            tailwind_override: env::var_os("TAILWIND_CLI"),
            xdg_cache_home: env::var_os("XDG_CACHE_HOME").map(PathBuf::from),
            home: env::var_os("HOME").map(PathBuf::from),
            path: env::var_os("PATH"),
            offline: env::var("CARGO_NET_OFFLINE").is_ok_and(|v| v == "true"),
            host: host_platform(),
        }
    }

    pub fn override_for(&self, tool: Tool) -> Option<&OsString> {
        match tool {
            Tool::Tsc => self.tsc_override.as_ref(),
            Tool::Tailwind => self.tailwind_override.as_ref(),
        }
    }

    pub fn uses_home_cache(&self, tool: Tool) -> bool {
        self.override_for(tool).is_none()
            && !self
                .xdg_cache_home
                .as_ref()
                .is_some_and(|p| p.is_absolute())
    }
}

fn host_platform() -> String {
    let os = if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        std::env::consts::OS
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    if cfg!(all(target_os = "linux", target_env = "musl")) {
        format!("{os}-{arch}-musl")
    } else {
        format!("{os}-{arch}")
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ToolSpec {
    pub name: &'static str,
    pub version: &'static str,
    pub platform: String,
    pub url: String,
    pub digest: &'static str,
    pub archive_executable: Option<&'static str>,
    pub tool: Tool,
    pub max_bytes: u64,
}

impl ToolSpec {
    pub fn tailwind(host: &str) -> Result<Self, String> {
        let (asset, digest) = match host {
            "linux-x64" => (
                "tailwindcss-linux-x64",
                "dc61b3ac6b8c9ca874c0cc4c57b2409791a64c5540404ca5f5367360babc313a",
            ),
            "linux-arm64" => (
                "tailwindcss-linux-arm64",
                "55fd0b241214eff3de1e8ee4f22796662f2d2e7a49bcfca7477cfd0bac398195",
            ),
            "linux-x64-musl" => (
                "tailwindcss-linux-x64-musl",
                "a04d34ceacc8f52cbe8920ad846cdeb61d3d0021dba32db0d1f77c9d9fad7a6c",
            ),
            "linux-arm64-musl" => (
                "tailwindcss-linux-arm64-musl",
                "71ea4be79c9de9827545682df3e040053fb535d37c71ed2cfdedf9385a0868e0",
            ),
            "darwin-x64" => (
                "tailwindcss-macos-x64",
                "7922e0953f2110c05976e3bf58f14e643d90427575e766b7d433f5f80cbee7e1",
            ),
            "darwin-arm64" => (
                "tailwindcss-macos-arm64",
                "cdf646702987a743464dff4d9c60fd4480d1c1e73dd819a9a67f1078815dce9d",
            ),
            _ => {
                return Err(format!(
                    "unsupported native tailwindcss build host: {host}; set TAILWIND_CLI to an installed executable"
                ));
            }
        };
        Ok(Self {
            name: "tailwindcss",
            version: TAILWIND_VERSION,
            platform: host.to_owned(),
            url: format!(
                "https://github.com/tailwindlabs/tailwindcss/releases/download/v{TAILWIND_VERSION}/{asset}"
            ),
            digest,
            archive_executable: None,
            tool: Tool::Tailwind,
            max_bytes: TAILWIND_MAX_DOWNLOAD,
        })
    }

    pub fn tsc(host: &str) -> Result<Self, String> {
        let archive_platform = host.strip_suffix("-musl").unwrap_or(host);
        let digest = match archive_platform {
            "linux-arm64" => "c83d931ac9dd7549cde6e71246aa9d6a9812843023df3e277fe3b5dcf41dd0ea",
            "linux-x64" => "7ecad6f67377e831856367ab062ef394f21506a611405bf8ac0ff039348637d3",
            "darwin-arm64" => "902e2fe1cf0799198ef902c6b8c310a450fef629a6baba41d45641ef75c04ebd",
            "darwin-x64" => "eba158cb54050f723d5ff781438f33de5640054440bb4f2bd170cfe9bc2eb551",
            _ => return Err(format!("unsupported native tsc build host: {host}")),
        };
        Ok(Self {
            name: "tsc",
            version: TSC_VERSION,
            platform: host.to_owned(),
            url: format!(
                "https://github.com/microsoft/typescript-go/releases/download/typescript/v{TSC_VERSION}/typescript-{archive_platform}.tgz"
            ),
            digest,
            archive_executable: Some("package/lib/tsc"),
            tool: Tool::Tsc,
            max_bytes: TSC_MAX_DOWNLOAD,
        })
    }

    fn key(&self) -> String {
        format!("{}-{}-{}", self.name, self.version, self.platform)
    }

    fn executable(&self, root: &Path) -> PathBuf {
        match self.archive_executable {
            Some(executable) => root.join(executable),
            None => root.to_path_buf(),
        }
    }
}

pub(crate) fn resolve_tsc(
    env: &ToolEnv,
    fetch: impl Fn(&ToolSpec) -> Result<Vec<u8>, String>,
) -> Result<PathBuf, String> {
    if let Some(value) = env.override_for(Tool::Tsc) {
        return resolve_override(value, env, Tool::Tsc.override_env());
    }
    let spec = ToolSpec::tsc(&env.host)?;
    resolve(&spec, env, fetch)
}

pub(crate) fn resolve_tailwind(
    env: &ToolEnv,
    fetch: impl Fn(&ToolSpec) -> Result<Vec<u8>, String>,
) -> Result<PathBuf, String> {
    if let Some(value) = env.override_for(Tool::Tailwind) {
        return resolve_override(value, env, Tool::Tailwind.override_env());
    }
    resolve(&ToolSpec::tailwind(&env.host)?, env, fetch)
}

pub(crate) fn resolve(
    spec: &ToolSpec,
    env: &ToolEnv,
    fetch: impl Fn(&ToolSpec) -> Result<Vec<u8>, String>,
) -> Result<PathBuf, String> {
    let tsc_override = env.override_for(spec.tool);
    if let Some(tsc_override) = tsc_override {
        return resolve_override(tsc_override, env, spec.tool.override_env());
    }
    let base = env
        .xdg_cache_home
        .as_ref()
        .filter(|path| path.is_absolute())
        .cloned()
        .or_else(|| env.home.as_ref().map(|p| p.join(".cache")))
        .ok_or_else(|| {
            format!(
                "no tool cache base: set XDG_CACHE_HOME or HOME, or set {}",
                spec.tool.override_env()
            )
        })?;
    let cache_parent = base.join("cja");
    fs::create_dir_all(&cache_parent)
        .map_err(|e| format!("create {}: {e}", cache_parent.display()))?;
    let root = cache_parent.join(spec.key());
    let lock_path = cache_parent.join(format!("{}.lock", spec.key()));
    let lock =
        fs::File::create(&lock_path).map_err(|e| format!("open {}: {e}", lock_path.display()))?;
    lock.lock()
        .map_err(|e| format!("lock {}: {e}", lock_path.display()))?;
    let result = resolve_locked(spec, env, &root, fetch);
    let _ = lock.unlock();
    result
}

#[allow(clippy::unnecessary_debug_formatting)] // Preserve invalid UTF-8 bytes in TSC errors.
fn resolve_override(
    value: &OsString,
    env: &ToolEnv,
    override_env: &str,
) -> Result<PathBuf, String> {
    let path = Path::new(value);
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else if path.components().count() > 1 {
        env.manifest_dir.join(path)
    } else {
        env.path
            .as_deref()
            .map(env::split_paths)
            .into_iter()
            .flatten()
            .map(|dir| dir.join(path))
            .find(|path| path.is_file())
            .ok_or_else(|| format!("{override_env} command {value:?} not found on captured PATH"))?
    };
    let candidate = candidate
        .canonicalize()
        .map_err(|e| format!("{override_env} override {}: {e}", candidate.display()))?;
    if !candidate.is_file() {
        return Err(format!(
            "{override_env} override is not a regular file: {}",
            candidate.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if fs::metadata(&candidate)
            .map_err(|e| {
                format!(
                    "inspect {override_env} override {}: {e}",
                    candidate.display()
                )
            })?
            .permissions()
            .mode()
            & 0o111
            == 0
        {
            return Err(format!(
                "{override_env} override is not executable: {}",
                candidate.display()
            ));
        }
    }
    Ok(candidate)
}

fn remove_dir_or_file(path: &Path) -> std::io::Result<()> {
    if path.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// Deletes leftovers from previous failed or crashed installs: this key's
/// `{key}.stale-*` entries (kept when an install fails so the previous
/// cache survives) and `.cja-tool-*` staging dirs abandoned by a crash.
/// Call only while holding the per-key `{key}.lock`.
///
/// This is housekeeping, never a precondition, and it cannot fail the
/// install: every step is best-effort. A parent that can't be listed —
/// write and search permission without read — still supports the whole
/// install (lock, staging, rename), so enumeration failures skip the reap
/// and the install proceeds; the next install retries it. Likewise a
/// leftover that can't be removed — an unreadable mixed-owner entry in a
/// writable parent, a staging dir another key's install owns — is
/// skipped.
fn reap_leftovers(spec: &ToolSpec, parent: &Path) {
    let stale_prefix = format!("{}.stale-", spec.key());
    // An unlistable parent is a skipped cleanup, never a failed install:
    // the lock, staging, and rename don't need read permission.
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let key_leftover = name.starts_with(&stale_prefix);
        let stage = name.starts_with(".cja-tool-");
        if !key_leftover && !stage {
            continue;
        }
        let path = entry.path();
        if key_leftover {
            // This key's own leftovers, under its lock. Best-effort like
            // staging dirs: an entry that can't be removed must not fail a
            // build that would otherwise succeed.
            let _ = remove_dir_or_file(&path);
            continue;
        }
        // Staging dirs: only crash leftovers — a live install holds its
        // staging dir only for the unpack-and-rename window, and the shared
        // parent is not covered by this key's lock. Too fresh, raced away,
        // or unreadable: skip.
        let old_enough = fs::metadata(&path)
            .and_then(|m| m.modified())
            .map(|m| m.elapsed().is_ok_and(|age| age >= STALE_STAGE_AGE));
        if matches!(old_enough, Ok(true)) {
            let _ = remove_dir_or_file(&path);
        }
    }
}

fn resolve_locked(
    spec: &ToolSpec,
    env: &ToolEnv,
    root: &Path,
    fetch: impl Fn(&ToolSpec) -> Result<Vec<u8>, String>,
) -> Result<PathBuf, String> {
    if valid_cache(spec, root)? {
        return Ok(spec.executable(root));
    }
    if env.offline {
        if root.exists() {
            return Err(format!(
                "{} {} has an invalid cache entry at {}; remove it and reinstall online, or set {}",
                spec.name,
                spec.version,
                root.display(),
                spec.tool.override_env()
            ));
        }
        return Err(format!(
            "{} {} unavailable offline at {}; install it in the cache or set {}",
            spec.name,
            spec.version,
            root.display(),
            spec.tool.override_env()
        ));
    }
    let parent = root.parent().ok_or_else(|| {
        format!(
            "{} cache entry {} for {} has no parent",
            spec.name,
            root.display(),
            spec.url
        )
    })?;
    reap_leftovers(spec, parent);
    let mut stale = None;
    if root.exists() {
        let path = parent.join(format!(
            "{}.stale-{}-{}",
            spec.key(),
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|e| format!(
                    "timestamp {} cache {} from {}: {e}",
                    spec.name,
                    root.display(),
                    spec.url
                ))?
                .as_nanos()
        ));
        fs::rename(root, &path).map_err(|e| {
            format!(
                "move corrupt cache {}: {e}; remove it and retry",
                root.display()
            )
        })?;
        stale = Some(path);
    }
    let result = install(spec, root, fetch);
    match result {
        Ok(()) => {
            if let Some(path) = stale {
                // Housekeeping after a successful install must not fail the
                // build; the next install's reap retries it.
                let _ = remove_dir_or_file(&path);
            }
            Ok(spec.executable(root))
        }
        Err(error) => Err(match stale {
            Some(path) => format!("{error}; previous cache preserved at {}", path.display()),
            None => error,
        }),
    }
}

fn valid_cache(spec: &ToolSpec, root: &Path) -> Result<bool, String> {
    if !root.exists() {
        return Ok(false);
    }
    match spec.archive_executable {
        Some(_) => {
            let marker = fs::read_to_string(root.join(".sha256")).ok();
            Ok(marker.as_deref().is_some_and(|m| m.trim() == spec.digest)
                && spec.executable(root).is_file()
                && root.join("package/lib/lib.d.ts").is_file())
        }
        None => valid_file_cache(spec, root),
    }
}

fn valid_file_cache(spec: &ToolSpec, root: &Path) -> Result<bool, String> {
    if !root.is_file() {
        return Ok(false);
    }
    let metadata = fs::metadata(root)
        .map_err(|e| format!("inspect {} cache {}: {e}", spec.name, root.display()))?;
    let modified = metadata
        .modified()
        .map_err(|e| format!("inspect {} cache mtime {}: {e}", spec.name, root.display()))?;
    let stamp = modified
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|elapsed| format!("{} {} {}", metadata.len(), elapsed.as_nanos(), spec.digest));
    let marker = root.with_file_name(format!("{}.verified", spec.key()));
    if stamp
        .as_ref()
        .is_some_and(|stamp| fs::read_to_string(&marker).is_ok_and(|value| value == *stamp))
    {
        return Ok(true);
    }
    let mut file = fs::File::open(root)
        .map_err(|e| format!("open {} cache {}: {e}", spec.name, root.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|e| format!("read {} cache {}: {e}", spec.name, root.display()))?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    let valid = hex::encode(hasher.finalize()) == spec.digest;
    if let (true, Some(stamp)) = (valid, stamp) {
        fs::write(&marker, stamp).map_err(|e| {
            format!(
                "write {} verified marker {}: {e}",
                spec.name,
                marker.display()
            )
        })?;
    }
    Ok(valid)
}

fn install(
    spec: &ToolSpec,
    root: &Path,
    fetch: impl Fn(&ToolSpec) -> Result<Vec<u8>, String>,
) -> Result<(), String> {
    let bytes = fetch(spec).map_err(|error| {
        format!(
            "{error}; set {} to an installed executable or populate the verified cache at {}",
            spec.tool.override_env(),
            root.display()
        )
    })?;
    let actual = hex::encode(Sha256::digest(&bytes));
    if actual != spec.digest {
        return Err(format!(
            "{} download from {} for cache {} SHA-256 mismatch: expected {}, got {actual}",
            spec.name,
            spec.url,
            root.display(),
            spec.digest
        ));
    }
    let parent = root.parent().ok_or_else(|| {
        format!(
            "{} cache entry {} for {} has no parent",
            spec.name,
            root.display(),
            spec.url
        )
    })?;
    let stage = tempfile::Builder::new()
        .prefix(".cja-tool-")
        .tempdir_in(parent)
        .map_err(|e| {
            format!(
                "stage {} download from {} in {}: {e}",
                spec.name,
                spec.url,
                parent.display()
            )
        })?;
    if let Some(executable) = spec.archive_executable {
        unpack_archive(spec, &bytes, stage.path(), executable)?;
        let staged = stage.keep();
        if let Err(e) = fs::rename(&staged, root) {
            fs::remove_dir_all(&staged).map_err(|cleanup| {
                format!(
                    "clean staged {} archive {} from {}: {cleanup}",
                    spec.name,
                    staged.display(),
                    spec.url
                )
            })?;
            if matches!(
                e.kind(),
                io::ErrorKind::AlreadyExists | io::ErrorKind::DirectoryNotEmpty
            ) {
                if valid_cache(spec, root)? {
                    return Ok(());
                }
                return Err(format!(
                    "concurrent cache install left invalid entry at {}; remove it and retry",
                    root.display()
                ));
            }
            return Err(format!("install {}: {e}", root.display()));
        }
    } else {
        install_single_file(spec, root, stage.path(), &bytes)?;
    }
    Ok(())
}

fn unpack_archive(
    spec: &ToolSpec,
    bytes: &[u8],
    stage: &Path,
    executable: &str,
) -> Result<(), String> {
    let decoder = flate2::read::GzDecoder::new(Cursor::new(bytes));
    let mut archive = tar::Archive::new(decoder);
    for entry in archive
        .entries()
        .map_err(|e| format!("read {} archive from {}: {e}", spec.name, spec.url))?
    {
        let mut entry = entry
            .map_err(|e| format!("read {} archive entry from {}: {e}", spec.name, spec.url))?;
        let path = entry
            .path()
            .map_err(|e| {
                format!(
                    "read {} archive entry path from {}: {e}",
                    spec.name, spec.url
                )
            })?
            .into_owned();
        if path.is_absolute()
            || path
                .components()
                .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err(format!(
                "unsafe {} tar path {} from {}",
                spec.name,
                path.display(),
                spec.url
            ));
        }
        let kind = entry.header().entry_type();
        if !kind.is_file() && !kind.is_dir() {
            return Err(format!(
                "unsafe {} tar entry {} from {}",
                spec.name,
                path.display(),
                spec.url
            ));
        }
        entry.unpack_in(stage).map_err(|e| {
            format!(
                "unpack {} archive entry {} from {} into {}: {e}",
                spec.name,
                path.display(),
                spec.url,
                stage.display()
            )
        })?;
    }
    if !stage.join(executable).is_file() || !stage.join("package/lib/lib.d.ts").is_file() {
        return Err(format!(
            "{} archive from {} lacks executable {} or declaration libraries in {}",
            spec.name,
            spec.url,
            executable,
            stage.display()
        ));
    }
    fs::write(stage.join(".sha256"), spec.digest).map_err(|e| {
        format!(
            "write {} digest marker {} from {}: {e}",
            spec.name,
            stage.join(".sha256").display(),
            spec.url
        )
    })?;
    Ok(())
}

fn install_single_file(
    spec: &ToolSpec,
    root: &Path,
    stage: &Path,
    bytes: &[u8],
) -> Result<(), String> {
    let staged = stage.join("binary");
    let mut file = fs::File::create(&staged).map_err(|e| {
        format!(
            "create {} download from {} at {}: {e}",
            spec.name,
            spec.url,
            staged.display()
        )
    })?;
    file.write_all(bytes).map_err(|e| {
        format!(
            "write {} download from {} at {}: {e}",
            spec.name,
            spec.url,
            staged.display()
        )
    })?;
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)).map_err(|e| {
            format!(
                "set permissions on {} download from {} at {}: {e}",
                spec.name,
                spec.url,
                staged.display()
            )
        })?;
    }
    fs::rename(&staged, root).map_err(|e| {
        format!(
            "install {} download from {} from {} to {}: {e}",
            spec.name,
            spec.url,
            staged.display(),
            root.display()
        )
    })?;
    Ok(())
}

pub(crate) fn fetch_https(spec: &ToolSpec) -> Result<Vec<u8>, String> {
    let url = &spec.url;
    if !url.starts_with("https://") {
        return Err(format!("tool download requires HTTPS: {url}"));
    }
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout_read(READ_TIMEOUT)
        // ureq 2.12.1's overall deadline replaces timeout_read on each read. A
        // progressing large binary must not fail after an arbitrary wall time.
        .build();
    let response = agent
        .get(url)
        .call()
        .map_err(|e| format!("download {url}: {e}"))?;
    if !response.get_url().starts_with("https://") {
        return Err(format!(
            "tool download redirected away from HTTPS: {}",
            response.get_url()
        ));
    }
    let content_length = response
        .header("Content-Length")
        .and_then(|s| s.parse().ok());
    read_capped(response.into_reader(), content_length, spec)
}

fn read_capped(
    reader: impl io::Read,
    content_length: Option<u64>,
    spec: &ToolSpec,
) -> Result<Vec<u8>, String> {
    if content_length.is_some_and(|n| n > spec.max_bytes) {
        return Err(format!(
            "{} download from {} exceeds {} bytes",
            spec.name, spec.url, spec.max_bytes
        ));
    }
    let mut bytes = Vec::new();
    reader
        .take(spec.max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| {
            format!(
                "read {} download from {} (limit {} bytes): {e}",
                spec.name, spec.url, spec.max_bytes
            )
        })?;
    if bytes.len() as u64 > spec.max_bytes {
        return Err(format!(
            "{} download from {} exceeds {} bytes",
            spec.name, spec.url, spec.max_bytes
        ));
    }
    Ok(bytes)
}

pub(crate) fn run_tsc(
    executable: &Path,
    frontend: &Path,
    config: &Path,
) -> Result<Vec<PathBuf>, String> {
    let output = Command::new(executable)
        .current_dir(frontend)
        .args(["--noEmit", "--listFiles", "--project"])
        .arg(config)
        .output()
        .map_err(|e| format!("run {}: {e}", executable.display()))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(format!("tsc failed ({}):\n{stdout}{stderr}", output.status));
    }
    let mut files = Vec::new();
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let path = Path::new(line);
        if !path.is_absolute() || !path.is_file() {
            return Err(format!(
                "tsc --listFiles contained a non-file line: {line:?}\n{stderr}"
            ));
        }
        files.push(path.to_path_buf());
    }
    if files.is_empty() {
        return Err(format!(
            "tsc --listFiles returned no readable files:\n{stdout}{stderr}"
        ));
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(root: &Path) -> ToolEnv {
        ToolEnv {
            manifest_dir: root.to_path_buf(),
            tsc_override: None,
            tailwind_override: None,
            xdg_cache_home: Some(root.join("cache")),
            home: None,
            path: None,
            offline: false,
            host: "linux-arm64".to_owned(),
        }
    }

    fn file_spec(bytes: &[u8]) -> ToolSpec {
        ToolSpec {
            name: "tailwindcss",
            version: "4.3.3",
            platform: "linux-arm64".to_owned(),
            url: "https://example.test/tool".to_owned(),
            digest: Box::leak(hex::encode(Sha256::digest(bytes)).into_boxed_str()),
            archive_executable: None,
            tool: Tool::Tailwind,
            max_bytes: 128 * 1024 * 1024,
        }
    }

    #[test]
    fn tailwind_platform_specs_and_unsupported_host() {
        for (host, asset, digest) in [
            (
                "linux-x64",
                "tailwindcss-linux-x64",
                "dc61b3ac6b8c9ca874c0cc4c57b2409791a64c5540404ca5f5367360babc313a",
            ),
            (
                "linux-arm64",
                "tailwindcss-linux-arm64",
                "55fd0b241214eff3de1e8ee4f22796662f2d2e7a49bcfca7477cfd0bac398195",
            ),
            (
                "linux-x64-musl",
                "tailwindcss-linux-x64-musl",
                "a04d34ceacc8f52cbe8920ad846cdeb61d3d0021dba32db0d1f77c9d9fad7a6c",
            ),
            (
                "linux-arm64-musl",
                "tailwindcss-linux-arm64-musl",
                "71ea4be79c9de9827545682df3e040053fb535d37c71ed2cfdedf9385a0868e0",
            ),
            (
                "darwin-x64",
                "tailwindcss-macos-x64",
                "7922e0953f2110c05976e3bf58f14e643d90427575e766b7d433f5f80cbee7e1",
            ),
            (
                "darwin-arm64",
                "tailwindcss-macos-arm64",
                "cdf646702987a743464dff4d9c60fd4480d1c1e73dd819a9a67f1078815dce9d",
            ),
        ] {
            let spec = ToolSpec::tailwind(host).unwrap();
            assert!(spec.url.ends_with(asset));
            assert_eq!(spec.digest, digest);
            assert_eq!(spec.key(), format!("tailwindcss-4.3.3-{host}"));
            assert_eq!(spec.max_bytes, TAILWIND_MAX_DOWNLOAD);
            assert!(spec.archive_executable.is_none());
        }
        let unsupported = ToolSpec::tailwind("windows-x64").unwrap_err();
        assert!(
            unsupported.contains("unsupported native tailwindcss build host")
                && unsupported.contains("set TAILWIND_CLI"),
            "{unsupported}"
        );
    }

    #[test]
    fn capped_download_rejects_headers_and_streams() {
        let mut spec = file_spec(b"1234");
        spec.max_bytes = 4;
        for (reader, length) in [(b"1234".as_slice(), Some(5)), (b"12345".as_slice(), None)] {
            let error = read_capped(reader, length, &spec).unwrap_err();
            assert!(
                error.contains("tailwindcss")
                    && error.contains(&spec.url)
                    && error.contains("4 bytes"),
                "{error}"
            );
        }
        assert_eq!(
            read_capped(b"1234".as_slice(), Some(4), &spec).unwrap(),
            b"1234"
        );
    }

    #[test]
    fn tailwind_override_and_cache_rehash() {
        let _guard = crate::assets::SPAWN.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fake-tailwind");
        fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut env = env(dir.path());
        env.host = "unsupported".to_owned();
        env.tailwind_override = Some(path.as_os_str().to_os_string());
        env.offline = true;
        assert_eq!(
            resolve_tailwind(&env, |_| panic!("download")).unwrap(),
            path
        );
        env.tailwind_override = None;
        env.host = "linux-arm64".to_owned();
        let spec = file_spec(b"good");
        let error = resolve(&spec, &env, |_| panic!("offline")).unwrap_err();
        assert!(error.contains("TAILWIND_CLI"));
        env.offline = false;
        let cached = resolve(&spec, &env, |_| Ok(b"good".to_vec())).unwrap();
        env.offline = true;
        assert_eq!(
            resolve(&spec, &env, |_| panic!("cache hit")).unwrap(),
            cached
        );
        fs::write(&cached, b"bad").unwrap();
        let error = resolve(&spec, &env, |_| panic!("offline")).unwrap_err();
        assert!(error.contains("invalid cache entry"));
    }

    fn tar_bytes(link: bool) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let encoder = flate2::write::GzEncoder::new(&mut bytes, flate2::Compression::default());
            let mut tar = tar::Builder::new(encoder);
            for (name, content) in [
                ("package/lib/tsc", b"fake tsc".as_slice()),
                ("package/lib/lib.d.ts", b"types".as_slice()),
            ] {
                let mut header = tar::Header::new_gnu();
                header.set_size(content.len() as u64);
                header.set_mode(0o755);
                header.set_cksum();
                tar.append_data(&mut header, name, content).unwrap();
            }
            if link {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_size(0);
                header.set_mode(0o777);
                header.set_cksum();
                tar.append_link(&mut header, "package/lib/escape", "../../outside")
                    .unwrap();
            }
            tar.finish().unwrap();
        }
        bytes
    }

    fn tar_spec(bytes: &[u8]) -> ToolSpec {
        ToolSpec {
            name: "tsc",
            version: "7.0.2",
            platform: "linux-arm64".to_owned(),
            url: "https://example.test/tsc.tgz".to_owned(),
            digest: Box::leak(hex::encode(Sha256::digest(bytes)).into_boxed_str()),
            archive_executable: Some("package/lib/tsc"),
            tool: Tool::Tsc,
            max_bytes: TSC_MAX_DOWNLOAD,
        }
    }

    #[test]
    fn override_precedes_cache_and_offline() {
        let _guard = crate::assets::SPAWN.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fake-tsc");
        fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut env = env(dir.path());
        env.tsc_override = Some("fake-tsc".into());
        env.path = Some(dir.path().as_os_str().to_os_string());
        env.offline = true;
        let spec = tar_spec(b"expected");
        assert_eq!(
            resolve(&spec, &env, |_| panic!("no download")).unwrap(),
            path
        );
        env.host = "unsupported-arch".to_owned();
        assert_eq!(resolve_tsc(&env, |_| panic!("no download")).unwrap(), path);
        env.tsc_override = Some("./fake-tsc".into());
        assert_eq!(
            resolve(&spec, &env, |_| panic!("no download")).unwrap(),
            path
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_override_is_not_ignored() {
        use std::os::unix::ffi::OsStringExt as _;
        let dir = tempfile::tempdir().unwrap();
        let mut env = env(dir.path());
        env.tsc_override = Some(OsString::from_vec(vec![b'm', b'i', 0xff]));
        let error = resolve_tsc(&env, |_| panic!("must not download")).unwrap_err();
        assert!(error.contains("TSC command"), "{error}");
    }

    #[test]
    fn tsc_override_does_not_replace_other_tools() {
        // `TSC` overrides tsc only; the shared resolver is also the Tailwind path (DEV-1654).
        // Nothing is executed here, so SPAWN is not needed.
        let dir = tempfile::tempdir().unwrap();
        let tsc = dir.path().join("fake-tsc");
        fs::write(&tsc, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&tsc, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut env = env(dir.path());
        env.tsc_override = Some(tsc.as_os_str().to_os_string());
        let spec = file_spec(b"tailwind");
        let resolved = resolve(&spec, &env, |_| Ok(b"tailwind".to_vec())).unwrap();
        assert_ne!(
            resolved,
            tsc.canonicalize().unwrap(),
            "TSC override leaked into {}",
            spec.name
        );
        assert_eq!(fs::read(&resolved).unwrap(), b"tailwind");
    }

    #[test]
    fn tailwind_override_is_independent_of_tsc_override() {
        let dir = tempfile::tempdir().unwrap();
        let tailwind = dir.path().join("fake-tailwind");
        fs::write(&tailwind, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&tailwind, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut env = env(dir.path());
        env.tsc_override = Some("/missing/tsc".into());
        env.tailwind_override = Some(tailwind.as_os_str().to_os_string());
        env.offline = true;
        assert_eq!(
            resolve(&file_spec(b"tailwind"), &env, |_| panic!("no download")).unwrap(),
            tailwind.canonicalize().unwrap()
        );
    }

    #[test]
    fn checksum_mismatch_and_offline_empty_cache_fail() {
        let dir = tempfile::tempdir().unwrap();
        let spec = file_spec(b"expected");
        let mut env = env(dir.path());
        let error = resolve(&spec, &env, |_| Ok(b"wrong".to_vec())).unwrap_err();
        assert!(error.contains("SHA-256 mismatch"), "{error}");
        env.offline = true;
        let error = resolve(&spec, &env, |_| panic!("no download")).unwrap_err();
        assert!(error.contains("set TAILWIND_CLI"), "{error}");
    }

    #[test]
    fn file_cache_marker_rehashes_after_mtime_change() {
        let dir = tempfile::tempdir().unwrap();
        let spec = file_spec(b"good");
        let env = env(dir.path());
        let path = resolve(&spec, &env, |_| Ok(b"good".to_vec())).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"good");
        assert!(valid_file_cache(&spec, &path).unwrap());
        assert!(
            path.with_file_name(format!("{}.verified", spec.key()))
                .is_file()
        );
        let original = fs::metadata(&path).unwrap().modified().unwrap();
        fs::write(&path, b"evil").unwrap();
        fs::File::open(&path)
            .unwrap()
            .set_modified(original + Duration::from_secs(2))
            .unwrap();
        let error = resolve(&spec, &env, |_| Ok(b"bad".to_vec())).unwrap_err();
        assert!(error.contains("SHA-256 mismatch"), "{error}");
    }

    #[test]
    fn file_cache_marker_trusts_original_mtime_and_size() {
        let dir = tempfile::tempdir().unwrap();
        let spec = file_spec(b"good");
        let path = resolve(&spec, &env(dir.path()), |_| Ok(b"good".to_vec())).unwrap();
        assert!(valid_file_cache(&spec, &path).unwrap());
        let original = fs::metadata(&path).unwrap().modified().unwrap();
        fs::write(&path, b"evil").unwrap();
        fs::File::open(&path)
            .unwrap()
            .set_modified(original)
            .unwrap();
        assert!(valid_file_cache(&spec, &path).unwrap());
    }

    #[test]
    fn file_cache_marker_write_failure_is_loud() {
        let dir = tempfile::tempdir().unwrap();
        let spec = file_spec(b"good");
        let path = resolve(&spec, &env(dir.path()), |_| Ok(b"good".to_vec())).unwrap();
        let marker = path.with_file_name(format!("{}.verified", spec.key()));
        fs::create_dir(&marker).unwrap();
        let error = valid_file_cache(&spec, &path).unwrap_err();
        assert!(
            error.contains("verified marker") && error.contains(&marker.display().to_string()),
            "{error}"
        );
    }

    #[test]
    fn missing_cache_base_is_actionable() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = env(dir.path());
        env.xdg_cache_home = None;
        env.home = None;
        let error = resolve(&file_spec(b"x"), &env, |_| panic!("no download")).unwrap_err();
        assert!(error.contains("XDG_CACHE_HOME or HOME"), "{error}");
    }

    #[test]
    fn relative_or_empty_xdg_cache_home_falls_back_to_home() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = env(dir.path());
        env.home = Some(dir.path().join("home"));
        for xdg in ["", "relative/cache"] {
            env.xdg_cache_home = Some(PathBuf::from(xdg));
            let path = resolve(&file_spec(b"binary"), &env, |_| Ok(b"binary".to_vec())).unwrap();
            assert!(
                path.starts_with(dir.path().join("home/.cache/cja")),
                "{}",
                path.display()
            );
        }
    }

    #[test]
    fn download_cap_is_per_tool_and_names_tool_and_url() {
        let mut spec = file_spec(b"oversized");
        spec.max_bytes = 2;
        let error = read_capped(b"oversized".as_slice(), None, &spec).unwrap_err();
        assert!(
            error.contains("tailwindcss") && error.contains("2 bytes") && error.contains(&spec.url),
            "{error}"
        );
    }

    #[test]
    fn online_download_failure_names_override_and_cache() {
        let dir = tempfile::tempdir().unwrap();
        let spec = ToolSpec::tsc("linux-arm64").unwrap();
        let error = resolve(&spec, &env(dir.path()), |_| {
            Err("network unavailable".to_owned())
        })
        .unwrap_err();
        assert!(error.contains("network unavailable"), "{error}");
        assert!(error.contains("set TSC"), "{error}");
        assert!(error.contains("tsc-7.0.2-linux-arm64"), "{error}");
    }

    #[test]
    fn markerless_directory_is_replaced_and_failure_preserves_it() {
        let dir = tempfile::tempdir().unwrap();
        let spec = ToolSpec::tsc("linux-arm64").unwrap();
        let env = env(dir.path());
        let root = dir.path().join("cache/cja").join(spec.key());
        fs::create_dir_all(root.join("package/lib")).unwrap();
        fs::write(root.join("package/lib/tsc"), b"old").unwrap();
        let error = resolve(&spec, &env, |_| Err("fetch failed".to_owned())).unwrap_err();
        assert!(error.contains("previous cache preserved at"), "{error}");
        assert!(!root.exists());
        assert!(
            dir.path()
                .join("cache/cja")
                .read_dir()
                .unwrap()
                .any(|entry| entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("tsc-7.0.2-linux-arm64.stale-"))
        );
    }

    #[test]
    fn offline_corrupt_cache_names_the_remedy() {
        let dir = tempfile::tempdir().unwrap();
        let spec = ToolSpec::tsc("linux-arm64").unwrap();
        let mut env = env(dir.path());
        env.offline = true;
        let root = dir.path().join("cache/cja").join(spec.key());
        fs::create_dir_all(&root).unwrap();
        let error = resolve(&spec, &env, |_| panic!("no download")).unwrap_err();
        assert!(error.contains("invalid cache entry"), "{error}");
        assert!(
            error.contains("remove it") && error.contains("TSC"),
            "{error}"
        );
    }

    #[test]
    fn markerless_and_wrong_marker_cache_are_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let archive = tar_bytes(false);
        let spec = tar_spec(&archive);
        let env = env(dir.path());
        let root = dir.path().join("cache/cja").join(spec.key());
        fs::create_dir_all(root.join("package/lib")).unwrap();
        fs::write(root.join("package/lib/tsc"), b"old").unwrap();
        let path = resolve(&spec, &env, |_| Ok(archive.clone())).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"fake tsc");
        assert_eq!(
            fs::read_to_string(root.join(".sha256")).unwrap(),
            spec.digest
        );
        fs::write(root.join(".sha256"), "wrong").unwrap();
        let path = resolve(&spec, &env, |_| Ok(archive.clone())).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"fake tsc");
        assert_eq!(
            fs::read_to_string(root.join(".sha256")).unwrap(),
            spec.digest
        );
        let hit = resolve(&spec, &env, |_| panic!("valid cache must not download")).unwrap();
        assert_eq!(hit, path);
    }

    #[test]
    fn install_reaps_stale_entries_and_old_staging_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let archive = tar_bytes(false);
        let spec = tar_spec(&archive);
        let env = env(dir.path());
        let cache = dir.path().join("cache/cja");
        let stale = cache.join(format!("{}.stale-4242-99", spec.key()));
        fs::create_dir_all(&stale).unwrap();
        let old_stage = cache.join(".cja-tool-abandoned");
        fs::create_dir_all(&old_stage).unwrap();
        fs::write(old_stage.join("package"), b"partial unpack").unwrap();
        // Backdate the staging dir past STALE_STAGE_AGE (1h). `set_modified`
        // works on a directory fd on Unix; creating the inner file first keeps
        // its mtime older than the dir's if the platform re-stamps.
        let past = std::time::SystemTime::now() - Duration::from_hours(2);
        fs::File::open(&old_stage)
            .unwrap()
            .set_modified(past)
            .unwrap();

        let path = resolve(&spec, &env, |_| Ok(archive.clone())).unwrap();

        assert!(path.is_file());
        assert!(!stale.exists(), "stale entry should be reaped");
        assert!(!old_stage.exists(), "old staging dir should be reaped");
    }

    #[test]
    fn fresh_staging_dirs_of_concurrent_installs_survive() {
        let dir = tempfile::tempdir().unwrap();
        let archive = tar_bytes(false);
        let spec = tar_spec(&archive);
        let env = env(dir.path());
        let cache = dir.path().join("cache/cja");
        let live_stage = cache.join(".cja-tool-live");
        fs::create_dir_all(&live_stage).unwrap();

        let path = resolve(&spec, &env, |_| Ok(archive.clone())).unwrap();

        assert!(path.is_file());
        assert!(
            live_stage.exists(),
            "a recent staging dir must not be reaped"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unremovable_stale_entries_do_not_fail_the_install() {
        // A `{key}.stale-*` entry holding a 0555 subdirectory cannot be
        // removed (unlinking inside it needs write permission). Housekeeping
        // must skip it, not fail a build that would otherwise succeed.
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let archive = tar_bytes(false);
        let spec = tar_spec(&archive);
        let env = env(dir.path());
        let cache = dir.path().join("cache/cja");
        let stale = cache.join(format!("{}.stale-4242-99", spec.key()));
        let sealed = stale.join("sealed");
        fs::create_dir_all(&sealed).unwrap();
        fs::write(sealed.join("kept"), b"leftover").unwrap();
        fs::set_permissions(&sealed, fs::Permissions::from_mode(0o555)).unwrap();

        let path = resolve(&spec, &env, |_| Ok(archive.clone())).unwrap();

        assert!(path.is_file(), "reaping must never fail the install");
        assert!(sealed.exists(), "the unremovable leftover is skipped, kept");

        // Restore so the tempdir's own cleanup can remove it.
        fs::set_permissions(&sealed, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unremovable_corrupt_entry_does_not_fail_a_successful_install() {
        // A corrupt `{key}` entry holding a 0555 subdirectory renames to
        // `{key}.stale-*` fine — rename needs parent write permission, not
        // permission inside the entry — and the install then succeeds.
        // Removing the just-replaced entry is housekeeping after a
        // successful install: it must be best-effort, never a failed
        // build. The leftover survives for the next install's reap.
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let archive = tar_bytes(false);
        let spec = tar_spec(&archive);
        let env = env(dir.path());
        let cache = dir.path().join("cache/cja");
        let root = cache.join(spec.key());
        let sealed = root.join("sealed");
        fs::create_dir_all(&sealed).unwrap();
        fs::write(sealed.join("kept"), b"corrupt").unwrap();
        fs::set_permissions(&sealed, fs::Permissions::from_mode(0o555)).unwrap();

        let path = resolve(&spec, &env, |_| Ok(archive.clone())).unwrap();

        assert!(
            path.is_file(),
            "a successful install must not fail on cleanup"
        );
        let stale_prefix = format!("{}.stale-", spec.key());
        let mut stale_siblings: Vec<_> = fs::read_dir(&cache)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(stale_prefix.as_str()))
            })
            .collect();
        assert_eq!(
            stale_siblings.len(),
            1,
            "the replaced entry must land in exactly one stale rename"
        );
        let stale_sealed = stale_siblings.remove(0).join("sealed");
        assert!(
            stale_sealed.exists(),
            "the permission must hold; otherwise this test passes vacuously \
             (and fails loudly as root)"
        );

        // Restore so the tempdir's own cleanup can remove it.
        fs::set_permissions(&stale_sealed, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_cache_parent_does_not_block_a_writable_install() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let spec = file_spec(b"binary");
        let env = env(dir.path());
        let cache = dir.path().join("cache/cja");
        fs::create_dir_all(&cache).unwrap();
        fs::set_permissions(&cache, fs::Permissions::from_mode(0o300)).unwrap();
        assert!(
            fs::read_dir(&cache).is_err(),
            "test needs an unreadable parent"
        );
        fs::write(cache.join("probe"), b"write permission works").unwrap();
        fs::remove_file(cache.join("probe")).unwrap();
        let stage = tempfile::Builder::new()
            .prefix(".cja-tool-")
            .tempdir_in(&cache)
            .expect("staging still works without list permission");
        fs::write(stage.path().join("binary"), b"binary").unwrap();
        fs::rename(stage.path().join("binary"), cache.join("probe")).unwrap();
        fs::remove_file(cache.join("probe")).unwrap();
        drop(stage);

        let result = resolve(&spec, &env, |_| Ok(b"binary".to_vec()));
        fs::set_permissions(&cache, fs::Permissions::from_mode(0o700)).unwrap();

        let path = result.expect("optional cleanup must not block a writable install");
        assert_eq!(fs::read(path).unwrap(), b"binary");
    }

    #[test]
    fn offline_resolve_never_reaps_stale_entries() {
        // The reap is deliberately after the offline early-returns: an
        // offline resolve must not mutate the cache, so leftovers survive
        // for the next online install to reap.
        let dir = tempfile::tempdir().unwrap();
        let spec = file_spec(b"binary");
        let mut env = env(dir.path());
        env.offline = true;
        let cache = dir.path().join("cache/cja");
        let stale = cache.join(format!("{}.stale-4242-99", spec.key()));
        fs::create_dir_all(&stale).unwrap();

        let error = resolve(&spec, &env, |_| panic!("offline")).unwrap_err();

        assert!(error.contains("unavailable offline"), "{error}");
        assert!(
            stale.exists(),
            "an offline resolve must not mutate the cache"
        );
    }

    #[test]
    fn malicious_archive_and_lost_rename_fail_safely() {
        let dir = tempfile::tempdir().unwrap();
        let archive = tar_bytes(true);
        let spec = tar_spec(&archive);
        let env = env(dir.path());
        let error = resolve(&spec, &env, |_| Ok(archive.clone())).unwrap_err();
        assert!(
            error.contains("unsafe tsc tar entry") && error.contains(&spec.url),
            "{error}"
        );
        let good = tar_bytes(false);
        let good_spec = tar_spec(&good);
        let root = dir.path().join("cache/cja").join(good_spec.key());
        let path = resolve(&good_spec, &env, |_| Ok(good.clone())).unwrap();
        assert!(path.is_file());
        // Bypass the ordinary cache-hit shortcut to exercise the rename loser.
        install(&good_spec, &root, |_| Ok(good.clone())).unwrap();
        assert_eq!(fs::read(path).unwrap(), b"fake tsc");
    }

    #[test]
    fn concurrent_resolve_installs_one_valid_entry() {
        let dir = tempfile::tempdir().unwrap();
        let archive = tar_bytes(false);
        let spec = tar_spec(&archive);
        let env = env(dir.path());
        std::thread::scope(|scope| {
            let first = scope.spawn(|| resolve(&spec, &env, |_| Ok(archive.clone())));
            let second = scope.spawn(|| resolve(&spec, &env, |_| Ok(archive.clone())));
            assert_eq!(
                first.join().unwrap().unwrap(),
                second.join().unwrap().unwrap()
            );
        });
    }

    #[test]
    fn tsc_stdout_and_stderr_are_both_preserved() {
        let _guard = crate::assets::SPAWN.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("tsc");
        fs::write(&script, "#!/bin/sh\necho 'src/main.ts(1,1): error TS2322'\necho 'secondary stderr' >&2\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let error = run_tsc(&script, dir.path(), dir.path()).unwrap_err();
        assert!(error.contains("TS2322"));
        assert!(error.contains("secondary stderr"));
    }

    #[test]
    #[ignore = "requires a native TypeScript 7 download"]
    fn real_tsc_valid_fixture() {
        let _guard = crate::assets::SPAWN.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let frontend = dir.path().join("frontend");
        fs::create_dir(&frontend).unwrap();
        fs::write(
            frontend.join("tsconfig.json"),
            r#"{"compilerOptions":{"noEmit":true,"strict":true,"allowImportingTsExtensions":true,"module":"ESNext","moduleResolution":"Bundler"},"include":["*.ts"]}"#,
        )
        .unwrap();
        fs::write(frontend.join("main.ts"), "import { answer } from './util.ts';\nconst result: number = answer;\nconsole.log(result);\n").unwrap();
        fs::write(
            frontend.join("util.ts"),
            "export const answer: number = 42;\n",
        )
        .unwrap();
        let env = ToolEnv::capture(dir.path());
        let spec = ToolSpec::tsc(&env.host).unwrap();
        let exe = resolve(&spec, &env, fetch_https).unwrap();
        let files = run_tsc(&exe, &frontend, &frontend.join("tsconfig.json")).unwrap();
        assert!(files.iter().any(|path| path.ends_with("main.ts")));
        assert!(files.iter().any(|path| path.ends_with("util.ts")));
    }

    #[test]
    #[ignore = "requires a native TypeScript 7 download"]
    fn real_tsc_type_error() {
        let _guard = crate::assets::SPAWN.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let frontend = dir.path().join("frontend");
        fs::create_dir(&frontend).unwrap();
        fs::write(
            frontend.join("tsconfig.json"),
            r#"{"compilerOptions":{"noEmit":true,"strict":true},"include":["*.ts"]}"#,
        )
        .unwrap();
        fs::write(
            frontend.join("main.ts"),
            "const answer: number = 'wrong';\n",
        )
        .unwrap();
        let env = ToolEnv::capture(dir.path());
        let spec = ToolSpec::tsc(&env.host).unwrap();
        let exe = resolve(&spec, &env, fetch_https).unwrap();
        let error = run_tsc(&exe, &frontend, &frontend.join("tsconfig.json")).unwrap_err();
        assert!(error.contains("TS2322"), "{error}");
        assert!(error.contains("main.ts(1,"), "{error}");
    }
}
