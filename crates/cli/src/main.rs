//! # CJA CLI
//!
//! A command-line interface for scaffolding new [CJA](https://github.com/coreyja/cja) projects.
//!
//! CJA CLI generates fully functional web applications built on the CJA framework,
//! with configurable features including background jobs, cron scheduling, and session management.
//!
//! ## Features
//!
//! - **Full-Stack Project Generation**: Creates complete CJA applications with HTTP server, database integration, and optional background processing
//! - **Feature Flags**: Opt-out of specific features (`--no-jobs`, `--no-cron`, `--no-sessions`) for minimal deployments
//! - **Smart Defaults**: All features enabled by default, with intelligent dependency handling
//! - **Database Migrations**: `cja::db::connect_and_migrate` merges cja's and the app's migrations and runs them under the boot lock; no migration files are copied (apps that keep their own copies use `cja sync-migrations`); `cja migrate run|status` applies or inspects the same merged set from the command line, using the cja revision the app's `Cargo.lock` pins, plus cja-passport's migrations when the app enables its `migrations` feature
//! - **Production Ready**: Generated projects include proper error handling, logging, and configuration
//!
//! ## Quick Start
//!
//! ```bash
//! # Create a full-featured CJA project
//! cja new my-web-app
//!
//! # Create a minimal HTTP server (no background processing)
//! cja new my-api --no-jobs --no-cron --no-sessions
//!
//! # Create a project with jobs but no cron scheduling
//! cja new my-worker --no-cron
//! ```
//!
//! ## Generated Project Structure
//!
//! ```text
//! my-project/
//! ├── Cargo.toml          # Project dependencies, metadata and `[lints]`
//! ├── rust-toolchain.toml # Toolchain pinned to the channel cja itself builds with
//! ├── sqlx.toml           # Type overrides for `query!` (jiff date/time wrappers)
//! ├── deny.toml           # `cargo deny check bans` policy
//! ├── Dockerfile          # cargo-chef build, `GIT_SHA` build arg
//! ├── fly.toml            # Fly.io config (always-on when jobs/cron are enabled)
//! ├── .mise.toml          # Local `DATABASE_URL`
//! ├── .gitignore
//! ├── .dockerignore
//! ├── .github/workflows/ci.yml  # Calls cja's reusable CI workflows (see docs/ci.md)
//! ├── src/
//! │   └── main.rs         # Application entry point with conditional features
//! └── migrations/         # Your app's own migrations — cja's are merged in and run at boot via `cja::db::connect_and_migrate`
//! ```
//!
//! ## Feature Dependencies
//!
//! - **Cron requires Jobs**: The `--no-jobs` flag automatically disables cron scheduling
//! - **Independent Sessions**: Session support is independent of jobs and cron
//! - **HTTP Server**: Always included (core CJA functionality)
//!
//! ## Examples
//!
//! ### Create a Full-Featured Application
//! ```bash
//! cja new ecommerce-site
//! cd ecommerce-site
//! cargo run
//! ```
//!
//! The generated application includes:
//! - HTTP server with Axum
//! - `PostgreSQL` database with migrations
//! - Background job processing
//! - Cron scheduling system
//! - Session management
//! - HTML templating with Maud
//! - Structured logging and error handling
//!
//! ### Create a Microservice
//! ```bash
//! cja new user-service --no-sessions --no-cron --no-jobs
//! ```
//!
//! Creates a lightweight HTTP API server without background processing.
//!
//! ### Create a Background Worker
//! ```bash
//! cja new data-processor --no-sessions
//! ```
//!
//! Creates an application optimized for background job processing with cron scheduling.

use anyhow::{Context, Result};
use clap::{Arg, Command};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;

mod locked;
mod migrate;

/// The git SHA this CLI was built from (vergen).
const BUILD_SHA: &str = env!("VERGEN_GIT_SHA");

/// The build SHA, unless the test-only `CJA_CLI_BUILD_SHA_OVERRIDE` env var
/// replaces it. Not a supported interface.
fn effective_build_sha() -> String {
    std::env::var("CJA_CLI_BUILD_SHA_OVERRIDE").unwrap_or_else(|_| BUILD_SHA.to_string())
}

/// A git SHA is usable only if it is exactly 40 ASCII hex chars. This
/// rejects vergen's idempotent placeholder (`VERGEN_IDEMPOTENT_OUTPUT`),
/// empty/missing values, and junk.
fn is_usable_git_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit())
}

/// How the generated cja dependency is pinned.
#[derive(Clone, Copy)]
enum DepPin<'a> {
    /// Explicit `--branch <name>`.
    Branch(&'a str),
    /// No explicit branch: pin both cja and cja-build to the CLI's build SHA.
    Rev(&'a str),
    /// No explicit branch and the CLI build has no usable SHA: unpinned fallback.
    MainFallback,
}

fn resolve_dep_pin<'a>(branch: Option<&'a str>, build_sha: &'a str) -> DepPin<'a> {
    match branch {
        Some(b) => DepPin::Branch(b),
        None if is_usable_git_sha(build_sha) => DepPin::Rev(build_sha),
        None => DepPin::MainFallback,
    }
}

/// The `branch = "..."` / `rev = "..."` clause of a generated dependency.
fn pin_clause(pin: &DepPin<'_>) -> String {
    match pin {
        DepPin::Branch(b) => format!(r#"branch = "{b}""#),
        DepPin::Rev(sha) => format!(r#"rev = "{sha}""#),
        DepPin::MainFallback => r#"branch = "main""#.to_string(),
    }
}

/// Extra hint when a rev-pinned `cargo add` fails: the rev may simply not
/// be fetchable (unpushed local commit, stale worktree SHA, fork without it).
fn rev_failure_hint(pin: &DepPin<'_>) -> String {
    match pin {
        DepPin::Rev(sha) => format!(
            "\ncargo add failed for rev {sha}; if this CLI was built from an unpushed \
             commit, pass --branch <name> or rebuild from a pushed commit."
        ),
        _ => String::new(),
    }
}

/// Main entry point for the CJA CLI application.
///
/// Sets up command-line argument parsing and routes to the appropriate subcommand handler.
/// Currently supports the `new` subcommand for project generation.
///
/// # Returns
///
/// - `Ok(())` on successful command execution
/// - `Err(anyhow::Error)` if command parsing fails or project creation encounters an error
///
/// # Examples
///
/// The CLI supports several usage patterns:
///
/// ```bash
/// # Basic project creation
/// cja new my-project
///
/// # Project with feature flags
/// cja new my-project --no-sessions --no-cron
///
/// # Help and version information
/// cja --help
/// cja --version
/// ```
#[allow(clippy::too_many_lines)]
fn build_cli() -> Command {
    const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("VERGEN_GIT_SHA"), ")");

    Command::new("cja")
        .version(VERSION)
        .about("CJA CLI for project scaffolding")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(
            Command::new("new")
                .about("Create a new CJA project")
                .arg(
                    Arg::new("name")
                        .help("The name of the project to create")
                        .required(true)
                        .index(1),
                )
                .arg(
                    Arg::new("no-cron")
                        .long("no-cron")
                        .help("Create project without cron support")
                        .action(clap::ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("no-jobs")
                        .long("no-jobs")
                        .help("Create project without jobs support")
                        .action(clap::ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("no-sessions")
                        .long("no-sessions")
                        .help("Create project without sessions support")
                        .action(clap::ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("github")
                        .long("github")
                        .help("Git repository for the cja dependency (default: https://github.com/coreyja/cja)")
                        .value_name("REPO")
                        .num_args(0..=1)
                        .default_missing_value("https://github.com/coreyja/cja"),
                )
                .arg(
                    Arg::new("branch")
                        .long("branch")
                        .help("Git branch to pin the cja dependency to. Default: pin to the git revision this CLI was built from (rev); falls back to branch main if the build has no git SHA; with --github, the fork must contain that commit")
                        .value_name("BRANCH"),
                ),
        )
        .subcommand(
            Command::new("init")
                .about("Initialize CJA in an existing Rust project")
                .arg(
                    Arg::new("bin-name")
                        .long("bin-name")
                        .help("Name of the binary to create (defaults to the project name, or <name>-cja when the project already builds the package binary)")
                        .value_name("NAME"),
                )
                .arg(
                    Arg::new("no-cron")
                        .long("no-cron")
                        .help("Create project without cron support")
                        .action(clap::ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("no-jobs")
                        .long("no-jobs")
                        .help("Create project without jobs support")
                        .action(clap::ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("no-sessions")
                        .long("no-sessions")
                        .help("Create project without sessions support")
                        .action(clap::ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("github")
                        .long("github")
                        .help("Git repository for the cja dependency (default: https://github.com/coreyja/cja)")
                        .value_name("REPO")
                        .num_args(0..=1)
                        .default_missing_value("https://github.com/coreyja/cja"),
                )
                .arg(
                    Arg::new("branch")
                        .long("branch")
                        .help("Git branch to pin the cja dependency to. Default: pin to the git revision this CLI was built from (rev); falls back to branch main if the build has no git SHA; with --github, the fork must contain that commit")
                        .value_name("BRANCH"),
                ),
        )
        .subcommand(
            Command::new("sync-migrations")
                .about("Copy cja's migration files into ./migrations (for apps that keep their own copies; apps generated by `cja new` use cja::db::connect_and_migrate instead)")
                .arg(
                    Arg::new("dry-run")
                        .long("dry-run")
                        .help("Show what would be copied without actually copying")
                        .action(clap::ArgAction::SetTrue),
                )
                .arg(manifest_path_arg()),
        )
        .subcommand(
            Command::new("migrate")
                .about("Run or inspect the merged cja + app migrations (dev/CI surface)")
                .subcommand_required(true)
                .arg_required_else_help(true)
                .subcommand(
                    migrate_args(Command::new("run")).about(
                        "Apply cja's migrations (from the app's locked cja revision), those of \
                         cja-passport if the app's own dependency enables its `migrations` \
                         feature, and the app's own as one merged set. Points at a direct Postgres \
                         endpoint (`DATABASE_URL` or `--database-url`).",
                    ),
                )
                .subcommand(
                    migrate_args(Command::new("status")).about(
                        "Read-only report: pending/applied/drifted/dirty migrations and the \
                         schema contract (verified, failed, or a nonzero unverified result). \
                         Never writes.",
                    ),
                ),
        )
}

fn manifest_path_arg() -> Arg {
    Arg::new("manifest-path")
        .long("manifest-path")
        .value_name("CARGO_TOML")
        .value_parser(clap::value_parser!(PathBuf))
        .help("Select the app package whose locked cja to use (needed when a workspace resolves more than one cja)")
}

fn migrate_args(command: Command) -> Command {
    command
        .arg(
            Arg::new("database-url")
                .long("database-url")
                .value_name("URL")
                .help("Database to use (default: the DATABASE_URL environment variable)"),
        )
        .arg(
            Arg::new("source")
                .long("source")
                .value_name("DIR")
                .value_parser(clap::value_parser!(PathBuf))
                .help("Override the app's migrations directory relative to the current directory. Defaults to sqlx.toml's migrate.migrations-dir or migrations/ under the selected package or virtual root."),
        )
        .arg(manifest_path_arg())
}

fn main() -> Result<()> {
    let matches = build_cli().get_matches();

    match matches.subcommand() {
        Some(("new", sub_matches)) => {
            let project_name = sub_matches.get_one::<String>("name").unwrap();
            let no_cron = sub_matches.get_flag("no-cron");
            let no_jobs = sub_matches.get_flag("no-jobs");
            let no_sessions = sub_matches.get_flag("no-sessions");
            let github_repo = sub_matches.get_one::<String>("github");
            let branch = sub_matches.get_one::<String>("branch").map(String::as_str);
            let build_sha = effective_build_sha();
            let pin = resolve_dep_pin(branch, &build_sha);
            if matches!(pin, DepPin::MainFallback) {
                eprintln!(
                    "Warning: this CLI build has no usable git SHA; the generated cja dependency is unpinned (branch = \"main\"). Pass --branch or rebuild from a git checkout."
                );
            }

            // Warn if both --no-jobs and --no-cron are specified
            if no_jobs && no_cron {
                eprintln!(
                    "Warning: --no-jobs implies --no-cron since cron requires the jobs system"
                );
            }

            create_project(
                project_name,
                no_cron,
                no_jobs,
                no_sessions,
                github_repo,
                pin,
            )?;
        }
        Some(("init", sub_matches)) => {
            let bin_name = sub_matches.get_one::<String>("bin-name");
            let no_cron = sub_matches.get_flag("no-cron");
            let no_jobs = sub_matches.get_flag("no-jobs");
            let no_sessions = sub_matches.get_flag("no-sessions");
            let github_repo = sub_matches.get_one::<String>("github");
            let branch = sub_matches.get_one::<String>("branch").map(String::as_str);
            let build_sha = effective_build_sha();
            let pin = resolve_dep_pin(branch, &build_sha);
            if matches!(pin, DepPin::MainFallback) {
                eprintln!(
                    "Warning: this CLI build has no usable git SHA; the generated cja dependency is unpinned (branch = \"main\"). Pass --branch or rebuild from a git checkout."
                );
            }

            // Warn if both --no-jobs and --no-cron are specified
            if no_jobs && no_cron {
                eprintln!(
                    "Warning: --no-jobs implies --no-cron since cron requires the jobs system"
                );
            }

            init_project(bin_name, no_cron, no_jobs, no_sessions, github_repo, pin)?;
        }
        Some(("sync-migrations", sub_matches)) => {
            let dry_run = sub_matches.get_flag("dry-run");
            let manifest_path = sub_matches.get_one::<PathBuf>("manifest-path");
            sync_migrations(dry_run, manifest_path.map(PathBuf::as_path))?;
        }
        Some(("migrate", sub_matches)) => {
            let (mode, sub) = match sub_matches.subcommand() {
                Some(("run", sub)) => (migrate::Mode::Run, sub),
                Some(("status", sub)) => (migrate::Mode::Status, sub),
                _ => unreachable!("Subcommand required"),
            };
            let args = migrate::Args {
                database_url: sub.get_one::<String>("database-url").cloned(),
                source: sub.get_one::<PathBuf>("source").cloned(),
                manifest_path: sub.get_one::<PathBuf>("manifest-path").cloned(),
            };
            std::process::exit(migrate::execute(mode, &args));
        }
        _ => unreachable!("Subcommand required"),
    }

    Ok(())
}

/// Syncs migration files from the installed CJA crate to the current project.
///
/// This function uses `cargo metadata` to locate the installed CJA crate,
/// finds its migrations directory, and copies all migration files to the
/// current project's migrations directory.
///
/// # Arguments
///
/// * `dry_run` - If true, shows what would be copied without actually copying
/// * `manifest_path` - Optional app `Cargo.toml` selecting which locked cja to use
///
/// # Returns
///
/// - `Ok(())` on successful sync
/// - `Err(anyhow::Error)` if sync fails
///
/// # Errors
///
/// This function will return an error if:
/// - Not in a Cargo project directory
/// - CJA crate is not found in dependencies
/// - CJA crate's migrations directory doesn't exist
/// - Unable to create migrations directory
/// - File copying fails
fn sync_migrations(dry_run: bool, manifest_path: Option<&Path>) -> Result<()> {
    // Check if we're in a Cargo project
    let cargo_toml_path = manifest_path.unwrap_or_else(|| Path::new("Cargo.toml"));
    if !cargo_toml_path.exists() {
        anyhow::bail!("No Cargo.toml found. Please run this command in a Rust project directory.");
    }

    // Find the app's LOCKED cja (same discovery as `cja migrate`) before
    // touching the filesystem, so a stale lockfile changes nothing.
    let locked = locked::locate_locked_cja(manifest_path)?;
    let cja_dir = locked.dir.as_path();

    // Create migrations directory if it doesn't exist
    let migrations_dir = Path::new("migrations");
    if !migrations_dir.exists() && !dry_run {
        fs::create_dir(migrations_dir).context("Failed to create migrations directory")?;
        println!("Created migrations directory");
    }

    let cja_migrations_dir = cja_dir.join("migrations");

    if !cja_migrations_dir.exists() {
        anyhow::bail!(
            "CJA migrations directory not found at: {}",
            cja_migrations_dir.display()
        );
    }

    // Read all migration files from the cja crate
    let entries = fs::read_dir(&cja_migrations_dir).with_context(|| {
        format!(
            "Failed to read CJA migrations directory: {}",
            cja_migrations_dir.display()
        )
    })?;

    let mut copied_count = 0;
    let mut skipped_count = 0;

    for entry in entries {
        let entry = entry.context("Failed to read directory entry")?;
        let path = entry.path();

        // Skip if not a file
        if !path.is_file() {
            continue;
        }

        let file_name = path
            .file_name()
            .context("Could not get file name")?
            .to_str()
            .context("File name is not valid UTF-8")?;

        // Only copy .sql files
        if !std::path::Path::new(file_name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("sql"))
        {
            continue;
        }

        let dest_path = migrations_dir.join(file_name);

        if dest_path.exists() {
            println!("  ⏭️  Skipping {file_name} (already exists)");
            skipped_count += 1;
            continue;
        }

        if dry_run {
            println!("  📋 Would copy: {file_name}");
        } else {
            fs::copy(&path, &dest_path).with_context(|| format!("Failed to copy {file_name}"))?;
            println!("  ✅ Copied: {file_name}");
        }
        copied_count += 1;
    }

    println!("\n🎉 Migration sync complete!");
    if dry_run {
        println!("   Would copy: {copied_count} file(s)");
    } else {
        println!("   Copied: {copied_count} file(s)");
    }
    println!("   Skipped: {skipped_count} file(s) (already exist)");

    if dry_run {
        println!("\nRun without --dry-run to actually copy the files.");
    }

    Ok(())
}

/// Creates a new CJA project with the specified configuration.
///
/// This function orchestrates the complete project creation process, including:
/// - Directory structure creation
/// - Template file generation
/// - Feature-based conditional logic
///
/// The generated app boots through `cja::db::connect_and_migrate`, which
/// merges cja's migrations with the app's and runs them under the boot lock
/// (its `migrations/` dir starts empty, reserved for the app's own
/// migrations), and depends on cja from git — `github_repo` customizes the
/// repository and `pin` how it is pinned (default: the CLI's build SHA).
///
/// # Arguments
///
/// * `project_name` - The name of the project to create (used as directory name and in Cargo.toml)
/// * `no_cron` - If true, excludes cron scheduling functionality
/// * `no_jobs` - If true, excludes background job processing functionality (implies `no_cron`)
/// * `no_sessions` - If true, excludes session management functionality
/// * `github_repo` - Optional git repository URL for the cja dependency
/// * `pin` - How the cja git dependency is pinned (explicit branch, the CLI build SHA, or `main` fallback)
///
/// # Returns
///
/// - `Ok(())` on successful project creation
/// - `Err(anyhow::Error)` if any step fails (directory creation, file writing, etc.)
///
/// # Errors
///
/// This function will return an error in the following cases:
/// - A directory with the same name already exists
/// - Insufficient permissions to create directories or files
/// - Template generation fails
///
/// # Feature Dependencies
///
/// - If `no_jobs` is true, cron functionality is automatically disabled since cron depends on jobs
/// - A warning is displayed if both `no_jobs` and `no_cron` are explicitly specified
///
/// # Examples
///
/// ```rust,no_run
/// use anyhow::Result;
///
/// // Create a full-featured project
/// create_project("my-app", false, false, false, None, DepPin::MainFallback)?;
///
/// // Create a minimal API server
/// create_project("my-api", true, true, true, None, DepPin::MainFallback)?;
///
/// // Create a project with jobs but no cron from a custom branch
/// create_project("my-worker", true, false, false, None, DepPin::Branch("develop"))?;
/// # Ok::<(), anyhow::Error>(())
/// ```
fn create_project(
    project_name: &str,
    no_cron: bool,
    no_jobs: bool,
    no_sessions: bool,
    github_repo: Option<&String>,
    pin: DepPin<'_>,
) -> Result<()> {
    let project_path = Path::new(project_name);

    // Check if directory already exists
    if project_path.exists() {
        anyhow::bail!("Directory '{project_name}' already exists");
    }

    // Create project directory structure
    fs::create_dir(project_path)
        .with_context(|| format!("Failed to create project directory '{project_name}'"))?;

    fs::create_dir(project_path.join("src")).context("Failed to create src directory")?;

    fs::create_dir(project_path.join("migrations"))
        .context("Failed to create migrations directory")?;
    fs::write(project_path.join("migrations").join(".gitkeep"), "")
        .context("Failed to write migrations/.gitkeep")?;

    // The workflow ref mirrors the Cargo pin; project it before `pin` moves.
    let source_ref = workflow_ref(&pin);

    // Create Cargo.toml
    let cargo_toml_content = generate_cargo_toml(
        project_name,
        github_repo,
        &pin,
        no_cron,
        no_jobs,
        no_sessions,
    );
    fs::write(project_path.join("Cargo.toml"), cargo_toml_content)
        .context("Failed to write Cargo.toml")?;

    // Create main.rs
    let main_rs_content =
        generate_main_rs(no_cron, no_jobs, no_sessions, BuildScriptMode::Generated);
    fs::write(project_path.join("src").join("main.rs"), main_rs_content)
        .context("Failed to write main.rs")?;

    // Create build.rs
    let build_rs_content = generate_build_rs();
    fs::write(project_path.join("build.rs"), build_rs_content)
        .context("Failed to write build.rs")?;

    fs::write(project_path.join("sqlx.toml"), SQLX_TOML).context("Failed to write sqlx.toml")?;

    // Cron requires jobs, so jobs alone decide whether the app must stay up.
    let always_on = !no_jobs;
    let slug = github_slug(github_repo);
    fs::create_dir_all(project_path.join(".github/workflows"))
        .context("Failed to create .github/workflows directory")?;
    fs::write(
        project_path.join("rust-toolchain.toml"),
        generate_rust_toolchain_toml(),
    )
    .context("Failed to write rust-toolchain.toml")?;
    fs::write(
        project_path.join("Dockerfile"),
        generate_dockerfile(project_name),
    )
    .context("Failed to write Dockerfile")?;
    fs::write(
        project_path.join("fly.toml"),
        generate_fly_toml(project_name, always_on),
    )
    .context("Failed to write fly.toml")?;
    fs::write(project_path.join("deny.toml"), DENY_TOML).context("Failed to write deny.toml")?;
    fs::write(
        project_path.join(".mise.toml"),
        generate_mise_toml(&format!("{project_name}_dev")),
    )
    .context("Failed to write .mise.toml")?;
    fs::write(project_path.join(".gitignore"), GITIGNORE).context("Failed to write .gitignore")?;
    fs::write(project_path.join(".dockerignore"), DOCKERIGNORE)
        .context("Failed to write .dockerignore")?;
    let ci_written = if let Some(slug) = &slug {
        fs::write(
            project_path.join(".github/workflows/ci.yml"),
            generate_ci_yml(slug, source_ref, &format!("{project_name}_test")),
        )
        .context("Failed to write .github/workflows/ci.yml")?;
        true
    } else {
        eprintln!("{UNSUPPORTED_CI_URL_WARNING}");
        false
    };

    println!("Created new CJA project '{project_name}'");
    println!("\nTo run it:");
    println!("  cd {project_name}");
    println!("  export DATABASE_URL=postgres:///...   # any PostgreSQL database");
    println!("  cargo run");
    println!(
        "\ncja and your app share the `_sqlx_migrations` table; if you use the \
         sqlx CLI on this database, pass `--ignore-missing`."
    );
    print_next_steps(ci_written);

    Ok(())
}

/// Initializes CJA in an existing Rust project.
///
/// This function adds CJA to an existing Cargo project, creating the necessary
/// files and structure while preserving the existing project configuration.
/// The generated boot path boots through `cja::db::connect_and_migrate`,
/// which merges cja's migrations with the app's and runs them under the boot
/// lock (the `migrations/` dir starts empty, reserved for the app's own
/// migrations), and adds cja as a git dependency — `github_repo` customizes
/// the repository and `pin` how it is pinned (default: the CLI's build SHA).
///
/// # Arguments
///
/// * `bin_name` - Optional binary name (defaults to the package name, or `<package>-cja` when `src/main.rs` or an existing `[[bin]]` owns that name)
/// * `no_cron` - If true, excludes cron scheduling functionality
/// * `no_jobs` - If true, excludes background job processing functionality (implies `no_cron`)
/// * `no_sessions` - If true, excludes session management functionality
/// * `github_repo` - Optional git repository URL for the cja dependency
/// * `pin` - How the cja git dependency is pinned (explicit branch, the CLI build SHA, or `main` fallback)
///
/// # Returns
///
/// - `Ok(())` on successful initialization
/// - `Err(anyhow::Error)` if initialization fails
///
/// # Errors
///
/// This function will return an error if:
/// - Not in a Cargo project directory
/// - Unable to read or parse Cargo.toml
/// - Unable to create necessary directories or files
/// - The requested or derived binary name is already taken
fn init_project(
    bin_name: Option<&String>,
    no_cron: bool,
    no_jobs: bool,
    no_sessions: bool,
    github_repo: Option<&String>,
    pin: DepPin<'_>,
) -> Result<()> {
    // Check if we're in a Cargo project
    let cargo_toml_path = Path::new("Cargo.toml");
    if !cargo_toml_path.exists() {
        anyhow::bail!("No Cargo.toml found. Please run this command in a Rust project directory.");
    }

    // Read and parse Cargo.toml to get project name
    let cargo_toml_content =
        fs::read_to_string(cargo_toml_path).context("Failed to read Cargo.toml")?;

    let toml_value: toml::Table = cargo_toml_content
        .parse()
        .context("Failed to parse Cargo.toml")?;

    let package_name = toml_value
        .get("package")
        .and_then(|p| p.get("name"))
        .and_then(|n| n.as_str())
        .ok_or_else(|| anyhow::anyhow!("Could not find package name in Cargo.toml"))?;

    let provided_bin_name = bin_name;
    let mut bin_name = provided_bin_name
        .cloned()
        .unwrap_or_else(|| package_name.to_owned());
    // A same-name explicit target silently replaces Cargo's inferred main.
    let has_main = Path::new("src/main.rs")
        .try_exists()
        .context("Failed to check whether src/main.rs exists")?;
    let declares_bin = |name: &str| {
        toml_value
            .get("bin")
            .and_then(|b| b.as_array())
            .is_some_and(|bins| {
                bins.iter()
                    .any(|bin| bin.get("name").and_then(|n| n.as_str()) == Some(name))
            })
    };
    if provided_bin_name.is_none() && (has_main || declares_bin(package_name)) {
        bin_name = format!("{package_name}-cja");
        println!(
            "Note: this project already builds a binary named '{package_name}' (from src/main.rs or an existing [[bin]] entry); creating the CJA binary as '{bin_name}' (pass --bin-name to choose another name)."
        );
    }

    if declares_bin(&bin_name) {
        anyhow::bail!("A binary named '{bin_name}' already exists in Cargo.toml");
    }

    if provided_bin_name.is_some() && bin_name == package_name && has_main {
        anyhow::bail!(
            "cannot create a binary named '{bin_name}': src/main.rs already builds the package's '{package_name}' binary, and an explicit [[bin]] with that name would replace it — your binary would stop being built. Pass --bin-name with a different name"
        );
    }

    let bin_dir = Path::new("src").join("bin");
    let entry = bin_dir.join(&bin_name).join("main.rs");
    if entry
        .try_exists()
        .with_context(|| format!("Failed to check whether {} exists", entry.display()))?
    {
        anyhow::bail!(
            "Binary target '{bin_name}' already exists at '{}'. Pass --bin-name with a different name",
            entry.display()
        );
    }
    let bin_file_path = bin_dir.join(format!("{bin_name}.rs"));
    if bin_file_path
        .try_exists()
        .with_context(|| format!("Failed to check whether {} exists", bin_file_path.display()))?
    {
        anyhow::bail!("Binary file '{}' already exists", bin_file_path.display());
    }
    fs::create_dir_all(&bin_dir).context("Failed to create src/bin directory")?;

    ensure_migrations_dir()?;

    // The workflow ref mirrors the Cargo pin.
    let source_ref = workflow_ref(&pin);

    // Add dependencies
    add_dependencies(github_repo, &pin)?;

    // Update Cargo.toml with [[bin]] section
    update_cargo_toml_bin(&bin_name)?;

    // Create the binary file
    let build_rs_path = Path::new("build.rs");
    let mode = if build_rs_path
        .try_exists()
        .context("Failed to check whether build.rs exists")?
    {
        BuildScriptMode::Kept
    } else {
        BuildScriptMode::Generated
    };
    let main_content = generate_main_rs(no_cron, no_jobs, no_sessions, mode);
    fs::write(&bin_file_path, main_content)
        .with_context(|| format!("Failed to write {}", bin_file_path.display()))?;

    // Create build.rs if it doesn't exist
    if !build_rs_path.exists() {
        let build_rs_content = generate_build_rs();
        fs::write(build_rs_path, build_rs_content).context("Failed to write build.rs")?;
    }

    let sqlx_toml_path = Path::new("sqlx.toml");
    if !sqlx_toml_path.exists() {
        fs::write(sqlx_toml_path, SQLX_TOML).context("Failed to write sqlx.toml")?;
    }

    let (created, ci_written) =
        write_init_artifacts(package_name, &bin_name, no_jobs, github_repo, source_ref)?;

    append_lints_if_absent()?;

    println!("Successfully initialized CJA in your project!");
    println!("Binary created at: {}", bin_file_path.display());
    if !created.is_empty() {
        println!("Also created: {}", created.join(", "));
    }
    println!("\nTo run your CJA application:");
    println!("  cargo run --bin {bin_name}");
    print_next_steps(ci_written);

    Ok(())
}

/// Creates `migrations/` if missing; warns when an existing one holds `.sql` files.
fn ensure_migrations_dir() -> Result<()> {
    // Create migrations directory if it doesn't exist
    let migrations_dir = Path::new("migrations");
    if migrations_dir.exists() {
        // A pre-existing migrations dir is kept as-is (init never edits the
        // app's own migrations), but warn about the sharing hazard.
        let has_sql_files = fs::read_dir(migrations_dir)
            .context("Failed to read migrations directory")?
            .filter_map(Result::ok)
            .any(|entry| entry.path().extension().is_some_and(|ext| ext == "sql"));
        if has_sql_files {
            eprintln!(
                "Warning: migrations/ already holds .sql files. Once the CJA binary first \
                 boots, cja's rows are in `_sqlx_migrations` and any OTHER migrator on this \
                 database fails with `VersionMissing`: the project's existing binary running \
                 plain `sqlx::migrate!().run()`, or `sqlx migrate run` without \
                 `--ignore-missing`. Those migrators need `set_ignore_missing(true)` or \
                 `--ignore-missing` (in Rust, `cja::db::migrate_all` does this for you)."
            );
        }
    } else {
        fs::create_dir(migrations_dir).context("Failed to create migrations directory")?;
        fs::write(migrations_dir.join(".gitkeep"), "")
            .context("Failed to write migrations/.gitkeep")?;
    }

    Ok(())
}

/// Writes the deploy artifacts `cja init` adds. Never overwrites an existing
/// file. Returns the files created and whether a ci.yml caller was written.
fn write_init_artifacts(
    package_name: &str,
    bin_name: &str,
    no_jobs: bool,
    github_repo: Option<&String>,
    source_ref: &str,
) -> Result<(Vec<&'static str>, bool)> {
    let mut created: Vec<&str> = Vec::new();
    for (path, contents, what) in [
        (
            "rust-toolchain.toml",
            generate_rust_toolchain_toml(),
            "rust-toolchain.toml",
        ),
        ("Dockerfile", generate_dockerfile(bin_name), "Dockerfile"),
        (
            "fly.toml",
            generate_fly_toml(package_name, !no_jobs),
            "fly.toml",
        ),
        ("deny.toml", DENY_TOML.to_string(), "deny.toml"),
        (
            ".mise.toml",
            generate_mise_toml(&format!("{package_name}_dev")),
            ".mise.toml",
        ),
        (".gitignore", GITIGNORE.to_string(), ".gitignore"),
        (".dockerignore", DOCKERIGNORE.to_string(), ".dockerignore"),
    ] {
        if write_if_absent(Path::new(path), &contents, what)? {
            created.push(what);
        }
    }

    let ci_written = if let Some(slug) = github_slug(github_repo) {
        let workflows_dir = Path::new(".github/workflows");
        fs::create_dir_all(workflows_dir).context("Failed to create .github/workflows")?;
        let wrote = write_if_absent(
            &workflows_dir.join("ci.yml"),
            &generate_ci_yml(&slug, source_ref, &format!("{package_name}_test")),
            "ci.yml",
        )?;
        if wrote {
            created.push(".github/workflows/ci.yml");
        }
        wrote
    } else {
        eprintln!("{UNSUPPORTED_CI_URL_WARNING}");
        false
    };

    Ok((created, ci_written))
}

const UNSUPPORTED_CI_URL_WARNING: &str = "Warning: --github must be an https://github.com/ URL for reusable \
     CI workflows; .github/workflows/ci.yml was not generated.";

/// Shared tail of the `new`/`init` output about CI and deploys.
fn print_next_steps(ci_written: bool) {
    println!("\nNext steps:");
    println!("  git init && git add . && git commit -m \"initial commit\"");
    println!("  # .mise.toml sets DATABASE_URL for mise users; others export it");
    if ci_written {
        println!(
            "  # CI: .github/workflows/ci.yml calls cja's reusable workflows (coreyja/cja docs/ci.md)"
        );
        println!("  # Deploy is off. First configure the app with fly launch --no-deploy.");
        // DATABASE_URL is required at boot (setup_db_pool wrap_err's without
        // it), so the Fly app secret must exist before the first push-to-main
        // deploy, or the machine crash-loops on a "healthy" deploy.
        println!("  #   flyctl secrets set DATABASE_URL=... (app boot requires it!)");
        println!(
            "  # Set a stable Fly COOKIE_KEY for sessions and map the GitHub secret FLY_API_TOKEN."
        );
        println!(
            "  # Then set repository variable FLY_DEPLOY_ENABLED=true for future pushes to main."
        );
    } else {
        println!("  # For manual CI adoption see coreyja/cja docs/ci.md.");
    }
}

/// Writes `contents` to `path` unless it already exists. Returns whether the
/// file was written.
fn write_if_absent(path: &Path, contents: &str, what: &str) -> Result<bool> {
    if path.exists() {
        println!("  ⏭️  Skipping {what} (already exists)");
        return Ok(false);
    }
    fs::write(path, contents).with_context(|| format!("Failed to write {what}"))?;
    Ok(true)
}

/// Appends the cja lint tables to `Cargo.toml` unless it already has `[lints]`.
fn append_lints_if_absent() -> Result<()> {
    let path = Path::new("Cargo.toml");
    let content = fs::read_to_string(path).context("Failed to read Cargo.toml")?;
    let table: toml::Table = content
        .parse()
        .context("Failed to parse Cargo.toml for lints")?;
    if table.contains_key("lints") {
        println!("  ⏭️  Skipping [lints] (already in Cargo.toml)");
        return Ok(());
    }
    let mut updated = content;
    if !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push('\n');
    updated.push_str(LINTS_TOML);
    fs::write(path, updated).context("Failed to append [lints] to Cargo.toml")?;
    Ok(())
}

// Helper function to add dependencies to a Cargo project
fn add_dependencies(github_repo: Option<&String>, pin: &DepPin<'_>) -> Result<()> {
    // Add CJA dependency using cargo add. There is no usable crates.io
    // release (the one 2024 publish cannot compile the templates), so the
    // dependency is always a git one; --branch overrides the default repo's
    // branch without --github.
    println!("Adding CJA dependency...");
    let repo = github_repo.map_or("https://github.com/coreyja/cja", String::as_str);
    let mut cargo_add_cmd = ProcessCommand::new("cargo");
    cargo_add_cmd.arg("add");
    cargo_add_cmd.arg("cja");
    cargo_add_cmd.arg("--git").arg(repo);
    let (pin_flag, pin_value, pin_description) = match pin {
        DepPin::Branch(b) => ("--branch", (*b).to_string(), format!("branch: {b}")),
        DepPin::Rev(sha) => ("--rev", (*sha).to_string(), format!("rev: {sha}")),
        DepPin::MainFallback => (
            "--branch",
            "main".to_string(),
            "branch: main (unpinned)".to_string(),
        ),
    };
    cargo_add_cmd.arg(pin_flag).arg(&pin_value);
    println!("Using git repository: {repo} ({pin_description})");

    let output = cargo_add_cmd
        .output()
        .context("Failed to execute cargo add command")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("cargo add failed: {stderr}{}", rev_failure_hint(pin));
    }

    // Add other required dependencies
    println!("Adding additional dependencies...");
    let deps = vec![
        ("axum", Some("0.8"), vec![]),
        ("tokio", Some("1"), vec!["full"]),
        (
            "sqlx",
            Some("0.9"),
            vec![
                "runtime-tokio",
                "tls-rustls",
                "postgres",
                "uuid",
                "json",
                "migrate",
                "sqlx-toml",
            ],
        ),
        ("serde", Some("1.0"), vec!["derive"]),
        ("tracing", Some("0.1"), vec![]),
        ("uuid", Some("1"), vec!["v4", "serde"]),
        ("maud", Some("0.27"), vec!["axum"]),
        ("async-trait", Some("0.1"), vec![]),
    ];

    for (dep, version, features) in deps {
        let mut cmd = ProcessCommand::new("cargo");
        cmd.arg("add");

        // Use name@version syntax
        if let Some(v) = version {
            cmd.arg(format!("{dep}@{v}"));
        } else {
            cmd.arg(dep);
        }

        if !features.is_empty() {
            cmd.arg("-F").arg(features.join(","));
        }

        let output = cmd
            .output()
            .with_context(|| format!("Failed to add dependency: {dep}"))?;

        if !output.status.success() {
            eprintln!(
                "Warning: Failed to add {}: {}",
                dep,
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    // Add cja-build as a build dependency (git SHA build info only)
    println!("Adding cja-build build dependency...");
    let mut build_cmd = ProcessCommand::new("cargo");
    build_cmd
        .arg("add")
        .arg("--build")
        .arg("cja-build")
        .arg("--git")
        .arg(repo)
        .arg(pin_flag)
        .arg(&pin_value)
        .arg("--no-default-features");

    let output = build_cmd
        .output()
        .context("Failed to add cja-build build dependency")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "cargo add cja-build failed: {stderr}{}",
            rev_failure_hint(pin)
        );
    }

    Ok(())
}

/// Helper function to update Cargo.toml with [[bin]] section
fn update_cargo_toml_bin(bin_name: &str) -> Result<()> {
    let cargo_toml_path = Path::new("Cargo.toml");
    let cargo_toml_content =
        fs::read_to_string(cargo_toml_path).context("Failed to read Cargo.toml")?;

    // Parse the Cargo.toml to check for existing [[bin]] sections
    let toml_check: toml::Table = cargo_toml_content
        .parse()
        .context("Failed to parse updated Cargo.toml")?;

    let mut bin_exists = false;
    if let Some(bins) = toml_check.get("bin").and_then(|b| b.as_array()) {
        for bin in bins {
            if let Some(name) = bin.get("name").and_then(|n| n.as_str())
                && name == bin_name
            {
                bin_exists = true;
                break;
            }
        }
    }

    // Add [[bin]] section if it doesn't exist
    if !bin_exists {
        let mut updated_cargo_toml = cargo_toml_content;
        use std::fmt::Write;
        write!(
            updated_cargo_toml,
            r#"

[[bin]]
name = "{bin_name}"
path = "src/bin/{bin_name}.rs"
"#
        )
        .unwrap();

        fs::write(cargo_toml_path, updated_cargo_toml).context("Failed to update Cargo.toml")?;
    }

    Ok(())
}

/// Generates the `Cargo.toml` content for a new CJA project.
///
/// Creates a complete `Cargo.toml` file with all necessary dependencies for a CJA application.
/// The generated configuration includes:
/// - Project metadata (name, version, edition 2024)
/// - Core CJA framework dependency (git, branch-based)
/// - HTTP server dependencies (Axum 0.8, Tokio)
/// - Database dependencies (`SQLx` with `PostgreSQL` support and `migrate`)
/// - Utility dependencies (serde, tracing, uuid)
/// - HTML templating (Maud 0.27)
///
/// # Arguments
///
/// * `project_name` - The name to use in the `[package]` section
/// * `github_repo` - Optional GitHub repository URL (defaults to <https://github.com/coreyja/cja>)
/// * `pin` - How the cja dependencies are pinned (branch, rev, or `main` fallback)
/// * `no_cron` - If true, excludes cron feature
/// * `no_jobs` - If true, excludes jobs feature
/// * `no_sessions` - If true, excludes sessions feature
///
/// # Returns
///
/// A complete `Cargo.toml` file content as a `String`
///
/// # Examples
///
/// ```rust
/// let sha = "0123456789abcdef0123456789abcdef01234567";
/// let toml_content = generate_cargo_toml("my-awesome-app", None, &DepPin::Rev(sha), false, false, false);
/// assert!(toml_content.contains("name = \"my-awesome-app\""));
/// assert!(toml_content.contains(&format!("cja = {{ git = \"https://github.com/coreyja/cja\", rev = \"{sha}\" }}")));
///
/// let branch = generate_cargo_toml("my-awesome-app", None, &DepPin::Branch("develop"), false, false, false);
/// assert!(branch.contains("cja = { git = \"https://github.com/coreyja/cja\", branch = \"develop\" }"));
/// ```
fn generate_cargo_toml(
    project_name: &str,
    github_repo: Option<&String>,
    pin: &DepPin<'_>,
    _no_cron: bool,
    _no_jobs: bool,
    _no_sessions: bool,
) -> String {
    // Build CJA dependency line
    let repo = github_repo.map_or("https://github.com/coreyja/cja", String::as_str);
    let pin = pin_clause(pin);
    let cja_dep = format!(r#"cja = {{ git = "{repo}", {pin} }}"#);

    format!(
        r#"[package]
name = "{project_name}"
version = "0.1.0"
edition = "2024"

[dependencies]
{cja_dep}
axum = "0.8"
tokio = {{ version = "1", features = ["full"] }}
sqlx = {{ version = "0.9", features = ["runtime-tokio", "tls-rustls", "postgres", "uuid", "json", "migrate", "sqlx-toml"] }}
serde = {{ version = "1.0", features = ["derive"] }}
tracing = "0.1"
uuid = {{ version = "1", features = ["v4", "serde"] }}
maud = {{ version = "0.27", features = ["axum"] }}
async-trait = "0.1"

[build-dependencies]
cja-build = {{ git = "{repo}", {pin}, default-features = false }}

{LINTS_TOML}"#
    )
}

/// `sqlx.toml` for generated apps: `query!`/`query_as!` decode Postgres
/// date/time columns (and `TIMESTAMPTZ[]`/`DATE[]` arrays) as cja's jiff-sqlx
/// wrappers, which convert into jiff types with `.into()`.
const SQLX_TOML: &str = r#"[macros.type-overrides]
'TIMESTAMPTZ' = "cja::jiff_sqlx::Timestamp"
'TIMESTAMP' = "cja::jiff_sqlx::DateTime"
'DATE' = "cja::jiff_sqlx::Date"
'TIME' = "cja::jiff_sqlx::Time"
'TIMESTAMPTZ[]' = "Vec<cja::jiff_sqlx::Timestamp>"
'DATE[]' = "Vec<cja::jiff_sqlx::Date>"
"#;

/// Lint tables appended to generated manifests; the same policy cja's own
/// workspace enforces.
const LINTS_TOML: &str = r#"[lints.clippy]
pedantic = { level = "deny", priority = -1 }
missing_errors_doc = "allow"
missing_panics_doc = "allow"
module_name_repetitions = "allow"
blocks_in_conditions = "allow"
must_use_candidate = "allow"
no_effect_underscore_binding = "allow"
items_after_statements = "allow"

[lints.rust]
unsafe_code = "forbid"
"#;

/// Rust channel pinned in the generated rust-toolchain.toml and the
/// cargo-chef Dockerfile base image. Read from the workspace's own
/// rust-toolchain.toml by build.rs, and pinned by
/// `templates_pin_the_workspace_toolchain`.
const TEMPLATE_RUST_CHANNEL: &str = env!("CJA_TEMPLATE_RUST_CHANNEL");

/// cargo-chef version baked into the generated Dockerfile's base image tag.
const TEMPLATE_CARGO_CHEF: &str = "0.1.78";

const DENY_TOML: &str = r#"[bans]
deny = [
  # EOL TLS stacks: rustls < 0.23 and rustls-webpki < 0.103.16 never get the
  # distrusted-intermediate SPKI checks (rustls/webpki#546). Keep them out of
  # every app built on cja.
  { name = "rustls", version = "<0.23" },
  { name = "rustls-webpki", version = "<0.103.16" },
]

[sources.allow-org]
# 1 or more github.com organizations to allow git sources for
github = ["coreyja", "coreyja-studio"]
"#;

const GITIGNORE: &str = "/target\n.env\n";

const DOCKERIGNORE: &str = ".git\ntarget\n.env\n";

fn generate_rust_toolchain_toml() -> String {
    format!(
        "[toolchain]\nchannel = \"{TEMPLATE_RUST_CHANNEL}\"\ncomponents = [\"rustfmt\", \"clippy\"]\n"
    )
}

/// Four-stage cargo-chef Dockerfile. The `-bookworm` builder suffix matching
/// the `debian:bookworm-slim` runtime is load-bearing: a newer-glibc builder
/// produces binaries that crash-loop with `GLIBC_2.3x not found`.
fn generate_dockerfile(bin: &str) -> String {
    format!(
        r#"FROM lukemathwalker/cargo-chef:{TEMPLATE_CARGO_CHEF}-rust-{TEMPLATE_RUST_CHANNEL}-bookworm AS chef
WORKDIR /app

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /app/recipe.json recipe.json
# Dependency layer: cached unless Cargo.toml / Cargo.lock change.
RUN cargo chef cook --release --recipe-path recipe.json
COPY . .
# Declared after `cook` so a new commit doesn't invalidate the
# dependency layer, and passed by CI (`flyctl deploy --build-arg
# GIT_SHA=...`). .dockerignore excludes .git, so the empty default
# means "unknown" rather than a stale in-image SHA.
ARG GIT_SHA=
ENV GIT_SHA=${{GIT_SHA}} SQLX_OFFLINE=true
RUN cargo build --release --bin {bin}

FROM debian:bookworm-slim AS runtime
RUN apt-get update && apt-get install -y ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/{bin} /usr/local/bin/{bin}
# Build-time glibc guard: builder and runtime are both bookworm, but a
# base-image drift or a new C dependency would otherwise only surface
# as a deploy crash-loop (`GLIBC_2.3x not found`) — a green build proves
# nothing. ldd reports missing symbols without executing the binary.
RUN ! ldd /usr/local/bin/{bin} 2>&1 | grep -F 'not found'
ENV PORT=8080
EXPOSE 8080
CMD ["{bin}"]
"#
    )
}

fn generate_fly_toml(app: &str, always_on: bool) -> String {
    let scaling = if always_on {
        r#"  # This app runs jobs and cron, so its machine must never sleep: a stopped
  # machine stops the cron scheduler and job worker. Always-on costs roughly
  # $2/mo on shared-cpu-1x. A server-only app can instead set
  # `auto_stop_machines = "stop"` and `min_machines_running = 0`.
  auto_stop_machines = "off"
  auto_start_machines = true
  min_machines_running = 1"#
    } else {
        r#"  # Server-only app: scale to zero when idle. Apps that run jobs or cron
  # must instead keep one machine always running.
  auto_stop_machines = "stop"
  auto_start_machines = true
  min_machines_running = 0"#
    };
    format!(
        r#"# `flyctl launch` replaces the app name with the one it creates; everything
# else is ready to deploy.
app = "{app}"
primary_region = "ewr"

[env]
  PORT = "8080"

[http_service]
  internal_port = 8080
  force_https = true
{scaling}

  [[http_service.checks]]
    grace_period = "10s"
    interval = "30s"
    method = "GET"
    path = "/health"
    timeout = "10s"

[[vm]]
  size = "shared-cpu-1x"
  memory = "512mb"
"#
    )
}

/// The ref the generated `uses:` lines point at, mirroring the Cargo pin.
fn workflow_ref<'a>(pin: &DepPin<'a>) -> &'a str {
    match pin {
        DepPin::Rev(sha) => sha,
        DepPin::Branch(name) => name,
        DepPin::MainFallback => "main",
    }
}

fn yaml_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Expand `@KEY@` placeholders in `template` in a single pass over the
/// *original* text. Values are copied verbatim and never rescanned, so a
/// value that itself contains placeholder-like text (an explicit branch
/// named `feature/@DB@`) cannot be rewritten by a later substitution —
/// which chained `str::replace` calls would do.
fn render_placeholders(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut pos = 0;
    while let Some(rel) = template[pos..].find('@') {
        let start = pos + rel;
        // Candidate placeholder: the text between this `@` and the next one.
        let candidate = template[start + 1..]
            .find('@')
            .map(|end| &template[start + 1..start + 1 + end]);
        if let Some(key) = candidate.filter(|key| values.iter().any(|(k, _)| k == key)) {
            let (_, value) = values.iter().find(|(k, _)| *k == key).unwrap();
            out.push_str(&template[pos..start]);
            // Verbatim copy: skip past the closing `@` without scanning the
            // value, so inserted text is never reinterpreted.
            out.push_str(value);
            pos = start + 1 + key.len() + 1;
        } else {
            out.push_str(&template[pos..=start]);
            pos = start + 1;
        }
    }
    out.push_str(&template[pos..]);
    out
}

fn generate_ci_yml(slug: &str, source_ref: &str, db_name: &str) -> String {
    let uses =
        |file: &str| yaml_single_quote(&format!("{slug}/.github/workflows/{file}@{source_ref}"));
    let template = r#"name: CI

on:
  push:
    branches:
      - main
  pull_request:

jobs:
  fmt:
    uses: @FMT@

  clippy:
    uses: @CLIPPY@

  test:
    uses: @TEST@
    with:
      db-name: @DB@

  sqlx-check:
    uses: @SQLX@
    with:
      db-name: @DB@

  cargo-deny:
    name: Cargo Deny
    runs-on: ubuntu-latest
    steps:
      - name: Checkout
        uses: actions/checkout@v4
      - name: Install cargo-binstall
        shell: bash
        run: |-
          curl -L --proto '=https' --tlsv1.2 -sSf --retry 5 --retry-all-errors --output "$RUNNER_TEMP/install-cargo-binstall.sh" https://raw.githubusercontent.com/cargo-bins/cargo-binstall/main/install-from-binstall-release.sh
          bash "$RUNNER_TEMP/install-cargo-binstall.sh"
      - name: Install cargo-deny
        # Pinned: an unpinned `cargo binstall <tool>` resolves "latest"
        # at build time and has broken CI/Docker builds the day a new
        # release shipped (sqlx-cli 0.9.0, trunk 0.22.0). 0.22.3 was
        # crates.io latest on 2026-12-20 — bump deliberately.
        run: cargo binstall --no-confirm cargo-deny@0.22.3
      - name: Run cargo deny
        run: cargo deny check bans

  # Unconditional call + `enabled` input. An `if:` on THIS job would
  # never materialize the inner "Deploy to Fly.io" job, so a ruleset
  # requiring that check leaves PRs BLOCKED with all-green checks
  # (mull #880); the inner `if: inputs.enabled` reports "skipped",
  # which rulesets accept (mull #1027, verified).
  deploy:
    needs: [fmt, clippy, test, sqlx-check, cargo-deny]
    uses: @DEPLOY@
    with:
      enabled: ${{ github.ref == 'refs/heads/main' && github.event_name == 'push' && vars.FLY_DEPLOY_ENABLED == 'true' }}
    # Explicit mapping, not `secrets: inherit`: inherit does not cross
    # owner accounts (coreyja/cja is a user account; coreyja-studio and
    # outside callers would get an empty token with no warning).
    secrets:
      FLY_API_TOKEN: ${{ secrets.FLY_API_TOKEN }}
"#;
    let (fmt, clippy, test, sqlx, deploy) = (
        uses("rust-fmt.yml"),
        uses("rust-clippy.yml"),
        uses("rust-test-pg.yml"),
        uses("rust-sqlx-check.yml"),
        uses("fly-deploy.yml"),
    );
    render_placeholders(
        template,
        &[
            ("FMT", fmt.as_str()),
            ("CLIPPY", clippy.as_str()),
            ("TEST", test.as_str()),
            ("SQLX", sqlx.as_str()),
            ("DEPLOY", deploy.as_str()),
            ("DB", db_name),
        ],
    )
}

fn generate_mise_toml(db_dev: &str) -> String {
    format!(
        "[env]\n# Local development database (unix socket; adjust for your setup).\nDATABASE_URL = \"postgres:///{db_dev}?host=/var/run/postgresql\"\n"
    )
}

/// `owner/repo` for the `uses:` lines in the generated ci.yml, derived from
/// the git dependency's repo. Only <https://github.com> (with an optional
/// trailing `.git`) is supported; other hosts return `None` and ci.yml is
/// skipped with a warning.
fn github_slug(github_repo: Option<&String>) -> Option<String> {
    let Some(repo) = github_repo else {
        return Some("coreyja/cja".to_string());
    };
    let rest = repo.strip_prefix("https://github.com/")?;
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let mut parts = rest.split('/');
    let (owner, name) = (parts.next()?, parts.next()?);
    if owner.is_empty() || name.is_empty() || parts.next().is_some() {
        return None;
    }
    Some(format!("{owner}/{name}"))
}

/// Generates the `build.rs` content for a new CJA project.
///
/// Creates a build script that bakes the git SHA into the compiled binary.
///
/// # Returns
///
/// The content of the build.rs file as a String.
///
/// # Generated Code
///
/// The build script:
/// - Calls `cja_build::emit_build_info()`, which resolves `GIT_SHA` from the
///   environment (Docker build arg), then git, then `"unknown"`
/// - The app reads the result with `cja::build_info!()`
fn generate_build_rs() -> String {
    r"fn main() {
    cja_build::emit_build_info();
}
"
    .to_string()
}

/// Generates the `main.rs` content for a new CJA project with conditional features.
///
/// This is the most complex template generation function, creating a complete Rust application
/// entry point that conditionally includes modules and functionality based on feature flags.
///
/// # Arguments
///
/// * `no_cron` - If true, excludes cron scheduling module and worker spawning
/// * `no_jobs` - If true, excludes background job module and worker spawning
/// * `no_sessions` - If true, excludes session management and uses simple route handlers
///
/// # Returns
///
/// A complete `main.rs` file content as a `String` with conditional compilation
///
/// # Generated Structure
///
/// The function generates these components:
///
/// ## Always Included
/// - Standard imports and `AppState` struct
/// - Database connection pooling via `cja::db::connect_and_migrate`, which
///   merges cja's and the app's migrations and runs them under the boot lock
/// - Tokio runtime setup and application lifecycle via `cja::tasks::Supervisor`
/// - HTTP server with basic routing
/// - Environment-based feature toggling
///
/// ## Conditionally Included
///
/// ### Sessions Module (`!no_sessions`)
/// - `SiteSession` struct implementing `AppSession` trait
/// - Database operations for session creation and retrieval
/// - Session-aware route handlers with HTML templating
/// - Session information display in web interface
///
/// ### Jobs Module (`!no_jobs`)
/// - Example `ExampleJob` implementation
/// - Job registry macro invocation
/// - Job worker supervised task
/// - Integration with CJA jobs system
///
/// ### Cron Module (`!no_cron`)
/// - Cron registry setup and configuration
/// - Cron worker supervised task
/// - Integration with jobs system (if available)
/// - Scheduled task execution
///
/// # Feature Interactions
///
/// - **Sessions**: Independent of other features
/// - **Jobs + Cron**: Cron integrates with jobs when both are enabled
/// - **Cron Only**: Cron can run without specific job types when jobs are disabled
///
/// # Generated Code Examples
///
/// With all features enabled:
/// ```rust,ignore
/// // Includes session imports
/// use cja::server::session::{AppSession, CJASession, Session};
///
/// // Session-aware route handler
/// async fn root(_: Home, Session(session): Session<SiteSession>) -> impl IntoResponse {
///     // HTML with session display
/// }
///
/// // Background modules
/// mod jobs { /* Job implementations */ }
/// mod cron { /* Cron scheduling */ }
/// ```
///
/// With minimal features:
/// ```rust,ignore
/// // Simple route handler
/// async fn root(_: Home) -> impl IntoResponse {
///     // Basic HTML response
/// }
/// // No background modules
/// ```
///
/// # Examples
///
/// ```rust
/// // Generate full-featured application
/// let full_app = generate_main_rs(false, false, false, BuildScriptMode::Generated);
/// assert!(full_app.contains("impl AppSession"));
/// assert!(full_app.contains("impl_job_registry!"));
/// assert!(full_app.contains("CronRegistry"));
///
/// // Generate minimal application
/// let minimal_app = generate_main_rs(true, true, true, BuildScriptMode::Generated);
/// assert!(!minimal_app.contains("Session"));
/// assert!(!minimal_app.contains("jobs::"));
/// assert!(!minimal_app.contains("cron::"));
/// ```
fn generate_imports(no_sessions: bool, no_jobs: bool) -> String {
    let mut imports = String::from(
        r"use axum::response::IntoResponse;
use cja::{
    color_eyre::eyre::Context as _,
    server::{
        cookies::CookieKey,
        routes::{RouterExt as _, TypedPath},
",
    );

    // Session imports only if sessions are enabled
    if !no_sessions {
        imports.push_str("        session::{AppSession, CJASession, Session},\n");
    }

    imports.push_str(
        r"    },
    setup::TracingConfig,
};
use maud::html;
use sqlx::PgPool;
",
    );

    // Only the jobs spawn uses Duration at the top level; the cron module
    // imports its own.
    if !no_jobs {
        imports.push_str("use std::time::Duration;\n");
    }

    imports
}

#[derive(Clone, Copy)]
enum BuildScriptMode {
    Generated,
    Kept,
}

fn generate_app_skeleton(no_jobs: bool, no_cron: bool, mode: BuildScriptMode) -> String {
    let (helper, expr) = match mode {
        BuildScriptMode::Generated => ("", "cja::build_info!().git_sha"),
        BuildScriptMode::Kept => (
            r#"/// Prefer a nonblank `GIT_SHA` from cja-build or Docker. A build script
/// preserved by `cja init` may emit only `VERGEN_GIT_SHA`.
fn resolve_git_sha() -> &'static str {
    [option_env!("GIT_SHA"), option_env!("VERGEN_GIT_SHA")]
        .into_iter()
        .flatten()
        .find(|sha| !sha.trim().is_empty())
        .unwrap_or("unknown")
}

"#,
            "resolve_git_sha()",
        ),
    };
    r#"
#[derive(Clone)]
struct AppState {
    db: sqlx::PgPool,
    cookie_key: CookieKey,
}

impl AppState {
    async fn from_env() -> cja::Result<Self> {
        let db = setup_db_pool().await?;
        let cookie_key = CookieKey::from_env_or_generate()?;

        Ok(Self { db, cookie_key })
    }
}

@@SHA_HELPER@@impl cja::app_state::AppState for AppState {
    fn version(&self) -> &'static str {
        cja::build_info!().version
    }

    fn git_sha(&self) -> &'static str {
        @@SHA_EXPR@@
    }

    fn db(&self) -> &sqlx::PgPool {
        &self.db
    }

    fn cookie_key(&self) -> &CookieKey {
        &self.cookie_key
    }
}

@@BOOT@@
#[tracing::instrument(err)]
pub async fn setup_db_pool() -> cja::Result<PgPool> {
    let database_url = std::env::var("DATABASE_URL").wrap_err("DATABASE_URL must be set")?;
    // cja's framework tables plus this app's own migrations/, applied as ONE
    // merged migrator under cja's boot advisory lock (cja::db docs).
    //
    // NOTE: `sqlx::migrate!()`'s embed goes stale on incremental rebuild
    // (cargo doesn't rerun-if-changed the migrations dir) — if a newly added
    // migration isn't picked up, `cargo clean -p <app>` or touch main.rs.
    cja::db::connect_and_migrate(&database_url, &sqlx::migrate!()).await
}

/// The landing page at `/`.
#[derive(TypedPath)]
#[typed_path("/")]
struct Home;

fn routes(app_state: AppState) -> axum::Router {
    axum::Router::new()
        .typed_get(root)
        .merge(cja::server::health_router::<AppState>())
        .with_state(app_state)
}
"#
    .replace("@@SHA_HELPER@@", helper)
    .replace("@@SHA_EXPR@@", expr)
    .replace("@@BOOT@@", &generate_boot_block(no_jobs, no_cron))
}

fn generate_session_handler(no_sessions: bool) -> &'static str {
    if no_sessions {
        // Simple root handler without sessions
        r#"
async fn root(_: Home) -> impl IntoResponse {
    html! {
        html {
            head {
                title { "CJA Site" }
            }
            body {
                h1 { "Hello, World!" }
            }
        }
    }
}
"#
    } else {
        r#"
struct SiteSession {
    inner: CJASession,
}

#[async_trait::async_trait]
impl AppSession for SiteSession {
    async fn from_db(pool: &sqlx::PgPool, session_id: uuid::Uuid) -> cja::Result<Option<Self>> {
        let inner = sqlx::query_as::<_, CJASession>(
            "SELECT session_id, user_id, created_at, updated_at FROM sessions WHERE session_id = $1",
        )
        .bind(session_id)
        .fetch_optional(pool)
        .await?;

        Ok(inner.map(|inner| Self { inner }))
    }

    async fn create(pool: &sqlx::PgPool) -> cja::Result<Self> {
        let inner = sqlx::query_as::<_, CJASession>(
            "INSERT INTO sessions DEFAULT VALUES RETURNING session_id, user_id, created_at, updated_at",
        )
        .fetch_one(pool)
        .await?;

        Ok(Self { inner })
    }

    fn from_inner(inner: CJASession) -> Self {
        Self { inner }
    }

    fn inner(&self) -> &CJASession {
        &self.inner
    }
}

async fn root(_: Home, Session(session): Session<SiteSession>) -> impl IntoResponse {
    html! {
        html {
            head {
                title { "CJA Site" }
            }
            body {
                h1 { "Hello, World!" }

                h4 { "Session" }
                p { "Session ID: " (session.session_id()) }
                p { "Created At: " (session.created_at()) }
                p { "Updated At: " (session.updated_at()) }
            }
        }
    }
}
"#
    }
}

/// The generated `main()`: `cja::run` owns telemetry init and flush, and the
/// `spawn_*` helpers honor `SERVER_DISABLED`/`JOBS_DISABLED`/`CRON_DISABLED`.
///
/// Ordering invariant: `spawn_server`, then `spawn_cron` (fallible builder),
/// then `spawn_jobs`, then `run()`, so a cron configuration error exits before
/// the jobs worker claims anything.
fn generate_boot_block(no_jobs: bool, no_cron: bool) -> String {
    let mut main = String::from(
        r#"fn main() -> cja::Result<()> {
    // Create and run the tokio runtime
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()?
        .block_on(cja::run(
            TracingConfig::new(env!("CARGO_CRATE_NAME")).version(env!("CARGO_PKG_VERSION")),
            |mut supervisor| async move {
                let app_state = AppState::from_env().await?;

                // Each spawn honors its `*_DISABLED` env var; the builder
                // closures only run when the role is enabled.
                supervisor.spawn_server(|| Ok(routes(app_state.clone())))?;
"#,
    );

    // Cron requires jobs, so --no-jobs omits this along with the cron module.
    // Emitted BEFORE spawn_jobs: cron::worker() is fallible, and a builder
    // error after the jobs worker spawns would drop the Supervisor without
    // draining claimed jobs (the #128 scaffold review). spawn_cron honors
    // CRON_DISABLED, so a disabled role never builds the registry.
    if !no_cron && !no_jobs {
        main.push_str(
            r"                // Fallible cron config is built before the jobs worker
                // starts claiming work: a builder error exits before
                // anything is claimed, instead of aborting claimed
                // jobs mid-run.
                supervisor.spawn_cron(|| cron::worker(app_state.clone()))?;
",
        );
    }

    if !no_jobs {
        main.push_str(
            r"                supervisor.spawn_jobs(
                    app_state.clone(),
                    jobs::Jobs,
                    Duration::from_mins(1),
                    cja::jobs::DEFAULT_MAX_RETRIES,
                );
",
        );
    }

    main.push_str(
        r"
                // Registers SIGTERM/SIGINT handling and owns the shutdown sequence.
                supervisor.run().await
            },
        ))
}
",
    );
    main
}

fn generate_jobs_module() -> &'static str {
    r#"
mod jobs {
    use cja::jobs::Job;
    use serde::{Deserialize, Serialize};

    /// Example job. With cron enabled, the cron module below enqueues it
    /// every minute.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct ExampleJob {
        pub message: String,
    }

    #[async_trait::async_trait]
    impl Job<crate::AppState> for ExampleJob {
        const NAME: &'static str = "ExampleJob";

        async fn run(&self, _app_state: crate::AppState) -> cja::Result<()> {
            tracing::info!("Running ExampleJob: {}", self.message);
            Ok(())
        }
    }

    // Expands to `pub struct Jobs;` implementing
    // cja::jobs::registry::JobRegistry<crate::AppState>.
    cja::impl_job_registry!(crate::AppState, ExampleJob);
}
"#
}

fn generate_cron_module(no_sessions: bool) -> String {
    let prune = if no_sessions {
        String::new()
    } else {
        r#"
        // Keep the sessions table bounded: delete sessions idle 30+ days,
        // daily at 4am. `prune` returns an eyre error, which cron callbacks
        // cannot return (they need a `std::error::Error`), so log it here.
        registry.register_with_cron(
            "prune-sessions",
            Some("Delete sessions idle for 30+ days"),
            "0 0 4 * * * *", // 7-field cja cron: sec min hour dom mon dow year
            |state, _| {
                Box::pin(async move {
                    // Field access, not state.db(): the AppState *trait*
                    // is not in scope in this module and the generated
                    // struct has no inherent db(). The private field is
                    // visible from this child module.
                    if let Err(err) =
                        cja::server::session::prune(&state.db, Duration::from_hours(30 * 24)).await
                    {
                        tracing::error!("prune-sessions failed: {err:#}");
                    }
                    Ok::<(), std::convert::Infallible>(())
                })
            },
        )?;

"#
        .to_string()
    };
    format!(
        r#"
mod cron {{
    use std::time::Duration;

    use cja::cron::{{CronRegistry, Worker}};

    use crate::AppState;

    fn build_registry() -> cja::Result<CronRegistry<AppState>> {{
        let mut registry = CronRegistry::new();

        // Enqueue the example job once a minute. Interval crons fire once at
        // boot (first tick has no last_run) — expected, not a misconfiguration.
        // See the cja::cron docs for cron-expression schedules
        // (register_job_with_cron) and plain callbacks (register / register_with_cron).
        registry.register_job(
            crate::jobs::ExampleJob {{
                message: "hello from cron".to_string(),
            }},
            Some("Example cron"),
            Duration::from_mins(1),
        );
{prune}        Ok(registry)
    }}

    pub fn worker(app_state: AppState) -> cja::Result<Worker<AppState>> {{
        Ok(Worker::new(app_state, build_registry()?))
    }}
}}
"#
    )
}

fn generate_main_rs(
    no_cron: bool,
    no_jobs: bool,
    no_sessions: bool,
    mode: BuildScriptMode,
) -> String {
    let mut content = String::new();

    // Add imports
    content.push_str(&generate_imports(no_sessions, no_jobs));

    // Add app skeleton (AppState, main via cja::run, setup_db_pool, routes)
    content.push_str(&generate_app_skeleton(no_jobs, no_cron, mode));

    // Add session handler
    content.push_str(generate_session_handler(no_sessions));

    // Add jobs module if jobs are enabled
    if !no_jobs {
        content.push_str(generate_jobs_module());
    }

    // Add cron module if cron is enabled
    if !no_cron && !no_jobs {
        content.push_str(&generate_cron_module(no_sessions));
    }

    content
}

#[cfg(test)]
mod tests {

    use super::{
        BuildScriptMode, DENY_TOML, DepPin, SQLX_TOML, TEMPLATE_RUST_CHANNEL, build_cli,
        generate_cargo_toml, generate_ci_yml, generate_dockerfile, generate_fly_toml,
        generate_main_rs, generate_rust_toolchain_toml, github_slug, is_usable_git_sha,
        render_placeholders, resolve_dep_pin, rev_failure_hint, workflow_ref,
    };

    #[test]
    fn kept_build_script_wiring() {
        let main_rs = generate_main_rs(false, false, false, BuildScriptMode::Kept);
        assert!(main_rs.contains("cja::build_info!().version"));
        assert!(!main_rs.contains("cja::build_info!().git_sha"));
        assert!(main_rs.contains("fn resolve_git_sha() -> &'static str"));
        let git = main_rs.find(r#"option_env!("GIT_SHA")"#).unwrap();
        let vergen = main_rs.find(r#"option_env!("VERGEN_GIT_SHA")"#).unwrap();
        assert!(git < vergen);
        assert!(main_rs.contains("resolve_git_sha()\n    }"));
        assert!(!main_rs.contains("@@SHA_"));
    }

    #[test]
    fn generated_boot_path_uses_cja_migrations() {
        for (no_cron, no_jobs, no_sessions) in [
            (false, false, false),
            (true, false, false),
            (true, true, false),
            (true, true, true),
        ] {
            let main_rs =
                generate_main_rs(no_cron, no_jobs, no_sessions, BuildScriptMode::Generated);
            assert!(
                main_rs.contains("cja::db::connect_and_migrate"),
                "{no_cron}/{no_jobs}/{no_sessions}"
            );
            assert!(!main_rs.contains("set_ignore_missing"));
            assert!(!main_rs.contains("PgPoolOptions"));
            assert!(!main_rs.contains("color_eyre::Result"));
            assert!(!main_rs.contains("pg_advisory_lock"));
            assert!(!main_rs.contains("sqlx::query!")); // runtime SQL only: compiles without a DB
            assert!(!main_rs.contains("tokio::spawn")); // everything goes through the Supervisor
            for gone in [
                "is_feature_enabled",
                "telemetry_handle",
                "run_application",
                "run_tasks",
            ] {
                assert!(
                    !main_rs.contains(gone),
                    "{gone} is replaced by cja::run: {no_cron}/{no_jobs}/{no_sessions}"
                );
            }
        }
    }

    #[test]
    fn generated_routes_use_typed_routes() {
        for (no_cron, no_jobs, no_sessions) in [
            (false, false, false),
            (true, false, false),
            (true, true, false),
            (true, true, true),
        ] {
            let main_rs =
                generate_main_rs(no_cron, no_jobs, no_sessions, BuildScriptMode::Generated);
            assert!(
                main_rs.contains("#[typed_path(\"/\")]"),
                "route declaration missing: {no_cron}/{no_jobs}/{no_sessions}"
            );
            assert!(
                main_rs.contains(".typed_get(root)"),
                "typed registration missing: {no_cron}/{no_jobs}/{no_sessions}"
            );
            assert!(
                main_rs.contains("routes::{RouterExt as _, TypedPath}"),
                "typed-route import missing: {no_cron}/{no_jobs}/{no_sessions}"
            );
            assert!(
                main_rs.contains("async fn root(_: Home"),
                "handler must take the path struct first: {no_cron}/{no_jobs}/{no_sessions}"
            );
        }
    }

    #[test]
    fn full_featured_wiring_matches_current_api() {
        let main_rs = generate_main_rs(false, false, false, BuildScriptMode::Generated);
        assert!(main_rs.contains("cja::run("));
        assert!(main_rs.contains(
            r#"TracingConfig::new(env!("CARGO_CRATE_NAME")).version(env!("CARGO_PKG_VERSION"))"#
        ));
        // Everything fallible after telemetry init lives inside the closure,
        // whose result `cja::run` holds across the flush.
        let (_, closure) = main_rs
            .split_once("|mut supervisor|")
            .expect("generated main.rs boots through cja::run");
        let spawn_server = closure.find("supervisor.spawn_server(").unwrap();
        let spawn_jobs = closure.find("supervisor.spawn_jobs(").unwrap();
        let spawn_cron = closure
            .find("supervisor.spawn_cron(|| cron::worker(app_state.clone()))?;")
            .unwrap();
        let run = closure.find("supervisor.run().await").unwrap();
        assert!(spawn_server < spawn_cron && spawn_cron < spawn_jobs && spawn_jobs < run);
        for gone in [
            "telemetry_handle",
            "application tasks failed",
            "is_feature_enabled",
        ] {
            assert!(!main_rs.contains(gone), "{gone}");
        }
        assert!(main_rs.contains("cja::build_info!().version"));
        assert!(main_rs.contains("cja::build_info!().git_sha"));
        assert!(!main_rs.contains("resolve_git_sha"));
        assert!(!main_rs.contains("VERGEN_GIT_SHA"));
        assert!(!main_rs.contains("@@SHA_"));
        assert!(main_rs.contains(".merge(cja::server::health_router::<AppState>())"));
        assert!(main_rs.contains("jobs::Jobs,"));
        assert!(main_rs.contains("cja::impl_job_registry!(crate::AppState, ExampleJob)"));
        assert!(main_rs.contains("impl Job<crate::AppState> for ExampleJob"));
        assert!(main_rs.contains("CronRegistry::new()"));
        assert!(main_rs.contains("fn build_registry() -> cja::Result<CronRegistry<AppState>>"));
        assert!(main_rs.contains("Ok(Worker::new(app_state, build_registry()?))"));
        assert!(main_rs.contains("\"prune-sessions\""));
        assert!(!main_rs.contains("TODO"));
    }

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    const REPO: &str = "https://github.com/coreyja/cja";

    #[test]
    fn cargo_toml_defaults_to_git_dependency() {
        let toml = generate_cargo_toml("myapp", None, &DepPin::Branch("main"), false, false, false);
        assert!(toml.contains(&format!(r#"cja = {{ git = "{REPO}", branch = "main" }}"#)));
        assert!(toml.contains(
            r#"sqlx = { version = "0.9", features = ["runtime-tokio", "tls-rustls", "postgres", "uuid", "json", "migrate", "sqlx-toml"] }"#
        ));

        // --branch without --github overrides the default repo's branch
        let custom =
            generate_cargo_toml("myapp", None, &DepPin::Branch("dev"), false, false, false);
        assert!(custom.contains(&format!(r#"cja = {{ git = "{REPO}", branch = "dev" }}"#)));
        assert!(toml.contains(&format!(
            r#"cja-build = {{ git = "{REPO}", branch = "main", default-features = false }}"#
        )));
        assert!(custom.contains(&format!(
            r#"cja-build = {{ git = "{REPO}", branch = "dev", default-features = false }}"#
        )));
    }

    #[test]
    fn cargo_toml_rev_pin_applies_to_cja_and_cja_build() {
        let toml = generate_cargo_toml("myapp", None, &DepPin::Rev(SHA), false, false, false);
        assert!(toml.contains(&format!(r#"cja = {{ git = "{REPO}", rev = "{SHA}" }}"#)));
        assert!(toml.contains(&format!(
            r#"cja-build = {{ git = "{REPO}", rev = "{SHA}", default-features = false }}"#
        )));
        assert!(!toml.contains("branch ="));
    }

    #[test]
    fn cargo_toml_main_fallback_uses_branch_main() {
        let toml = generate_cargo_toml("myapp", None, &DepPin::MainFallback, false, false, false);
        assert!(toml.contains(&format!(r#"cja = {{ git = "{REPO}", branch = "main" }}"#)));
        assert!(toml.contains(&format!(
            r#"cja-build = {{ git = "{REPO}", branch = "main", default-features = false }}"#
        )));
        assert!(!toml.contains("rev ="));
    }

    #[test]
    fn usable_git_sha_accepts_only_40_hex() {
        assert!(is_usable_git_sha(SHA));
        assert!(is_usable_git_sha(&SHA.to_uppercase()));
        for bad in [
            "VERGEN_IDEMPOTENT_OUTPUT",
            "unknown",
            "",
            &SHA[..39],
            &format!("{SHA}0"),
            "g123456789abcdef0123456789abcdef01234567",
            &format!(" {}", &SHA[..39]),
            &format!("{SHA} "),
        ] {
            assert!(!is_usable_git_sha(bad), "{bad:?}");
        }
    }

    #[test]
    fn resolve_dep_pin_cases() {
        assert!(matches!(
            resolve_dep_pin(Some("develop"), SHA),
            DepPin::Branch("develop")
        ));
        assert!(matches!(
            resolve_dep_pin(Some("develop"), "VERGEN_IDEMPOTENT_OUTPUT"),
            DepPin::Branch("develop")
        ));
        assert!(matches!(resolve_dep_pin(None, SHA), DepPin::Rev(s) if s == SHA));
        for bad in ["VERGEN_IDEMPOTENT_OUTPUT", "", "junk"] {
            assert!(matches!(resolve_dep_pin(None, bad), DepPin::MainFallback));
        }
    }

    #[test]
    fn rev_failure_hint_only_for_rev() {
        let hint = rev_failure_hint(&DepPin::Rev(SHA));
        assert!(hint.contains(&format!("cargo add failed for rev {SHA}")));
        assert!(hint.contains("--branch"));
        assert_eq!(rev_failure_hint(&DepPin::Branch("main")), "");
        assert_eq!(rev_failure_hint(&DepPin::MainFallback), "");
    }

    #[test]
    fn branch_arg_has_no_default() {
        for sub in ["new", "init"] {
            let args: Vec<&str> = if sub == "new" {
                vec!["cja", "new", "x"]
            } else {
                vec!["cja", "init"]
            };
            let m = build_cli().try_get_matches_from(args.clone()).unwrap();
            let (_, sm) = m.subcommand().unwrap();
            assert_eq!(sm.get_one::<String>("branch"), None, "{sub}");

            let mut with = args;
            with.extend(["--branch", "main"]);
            let m = build_cli().try_get_matches_from(with).unwrap();
            let (_, sm) = m.subcommand().unwrap();
            assert_eq!(
                sm.get_one::<String>("branch").map(String::as_str),
                Some("main"),
                "{sub}"
            );
        }
    }

    #[test]
    fn fallible_cron_builds_before_jobs_spawn() {
        for no_sessions in [false, true] {
            let main_rs = generate_main_rs(false, false, no_sessions, BuildScriptMode::Generated);
            let (_, closure) = main_rs.split_once("|mut supervisor|").unwrap();
            let cron = closure
                .find("supervisor.spawn_cron(")
                .expect("cron required");
            let jobs = closure
                .find("supervisor.spawn_jobs(")
                .expect("jobs required");
            assert!(cron < jobs);
        }
        for no_cron in [false, true] {
            for no_jobs in [false, true] {
                for no_sessions in [false, true] {
                    if !no_cron && !no_jobs {
                        continue;
                    }
                    let main_rs =
                        generate_main_rs(no_cron, no_jobs, no_sessions, BuildScriptMode::Generated);
                    assert!(!main_rs.contains("supervisor.spawn_cron("));
                    assert_eq!(main_rs.contains("supervisor.spawn_jobs("), !no_jobs);
                }
            }
        }
    }

    #[test]
    fn templates_pin_the_workspace_toolchain() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../rust-toolchain.toml");
        let raw = std::fs::read_to_string(path).unwrap();
        let table: toml::Table = raw.parse().unwrap();
        let channel = table["toolchain"]["channel"].as_str().unwrap();
        assert_eq!(channel, TEMPLATE_RUST_CHANNEL);
        assert!(generate_rust_toolchain_toml().contains(&format!("channel = \"{channel}\"")));
        assert!(generate_dockerfile("myapp").contains(&format!("rust-{channel}-bookworm")));
    }

    #[test]
    fn github_slug_derivation() {
        let s = |v: &str| Some(v.to_string());
        assert_eq!(github_slug(None), s("coreyja/cja"));
        assert_eq!(
            github_slug(Some(&"https://github.com/coreyja/cja".to_string())),
            s("coreyja/cja")
        );
        assert_eq!(
            github_slug(Some(&"https://github.com/coreyja/cja.git".to_string())),
            s("coreyja/cja")
        );
        assert_eq!(
            github_slug(Some(&"git@github.com:coreyja/cja.git".to_string())),
            None
        );
        assert_eq!(
            github_slug(Some(&"https://gitlab.com/coreyja/cja".to_string())),
            None
        );
    }

    #[test]
    fn generated_ci_yml_calls_every_reusable_workflow() {
        let sha = "acc382c234cbb5e9f8125e065b8fb9f23c6ad6cd";
        for (pin, expected) in [
            (DepPin::Rev(sha), sha),
            (DepPin::Branch("feature/ci"), "feature/ci"),
            (DepPin::MainFallback, "main"),
        ] {
            let yml = generate_ci_yml("coreyja/cja", workflow_ref(&pin), "myapp_test");
            let doc: serde_yaml::Value = serde_yaml::from_str(&yml).unwrap();
            for (job, file) in [
                ("fmt", "rust-fmt.yml"),
                ("clippy", "rust-clippy.yml"),
                ("test", "rust-test-pg.yml"),
                ("sqlx-check", "rust-sqlx-check.yml"),
                ("deploy", "fly-deploy.yml"),
            ] {
                assert_eq!(
                    doc["jobs"][job]["uses"].as_str().unwrap(),
                    format!("coreyja/cja/.github/workflows/{file}@{expected}")
                );
            }
            assert_eq!(doc["on"]["push"]["branches"][0].as_str(), Some("main"),);
            assert!(yml.contains("db-name: myapp_test"));
            assert!(yml.contains("cargo deny check bans"));
            assert!(yml.contains("FLY_API_TOKEN: ${{ secrets.FLY_API_TOKEN }}"));
            assert!(doc["jobs"]["deploy"]["secrets"].is_mapping());
            assert!(yml.contains(
                "enabled: ${{ github.ref == 'refs/heads/main' && github.event_name == 'push' && vars.FLY_DEPLOY_ENABLED == 'true' }}"
            ));
            assert!(doc["jobs"]["deploy"].get("if").is_none());
        }
    }

    #[test]
    fn render_placeholders_expands_once_and_passes_literals_through() {
        // Inserted values are never rescanned: a value containing
        // placeholder-like text survives verbatim (the scaffold test
        // `branch_text_is_never_a_template_placeholder` pins this end-to-end
        // for generate_ci_yml).
        let out = render_placeholders("a: @A@ b: @B@\n", &[("A", "x@B@y"), ("B", "real")]);
        assert_eq!(out, "a: x@B@y b: real\n");
        // Non-placeholder `@` text (cargo-deny@0.22.3) passes through untouched.
        let out = render_placeholders("run: cargo binstall cargo-deny@0.22.3", &[]);
        assert_eq!(out, "run: cargo binstall cargo-deny@0.22.3");
        // Repeated placeholders all expand.
        assert_eq!(render_placeholders("@X@ @X@", &[("X", "v")]), "v v");
        // A bare `@` with no matching placeholder is literal.
        assert_eq!(render_placeholders("a@b", &[("X", "v")]), "a@b");
    }

    #[test]
    fn workflow_ref_quotes_embedded_apostrophes() {
        let yml = generate_ci_yml("coreyja/cja", "it's", "db");
        let doc: serde_yaml::Value = serde_yaml::from_str(&yml).unwrap();
        assert_eq!(
            doc["jobs"]["fmt"]["uses"].as_str().unwrap(),
            "coreyja/cja/.github/workflows/rust-fmt.yml@it's"
        );
    }

    #[test]
    fn fly_toml_scales_to_zero_only_without_jobs_and_cron() {
        let svc = |t: &str| {
            let table: toml::Table = t.parse().unwrap();
            table["http_service"].clone()
        };
        let on = generate_fly_toml("myapp", true);
        assert!(on.contains("auto_stop_machines = \"off\""));
        assert!(on.contains("min_machines_running = 1"));
        assert_eq!(svc(&on)["auto_stop_machines"].as_str(), Some("off"));
        assert_eq!(svc(&on)["min_machines_running"].as_integer(), Some(1));
        let off = generate_fly_toml("myapp", false);
        assert!(off.contains("auto_stop_machines = \"stop\""));
        assert!(off.contains("min_machines_running = 0"));
        assert_eq!(svc(&off)["auto_stop_machines"].as_str(), Some("stop"));
        assert_eq!(svc(&off)["min_machines_running"].as_integer(), Some(0));
        for t in [on, off] {
            assert!(t.contains("app = \"myapp\""));
            assert!(t.contains("path = \"/health\""));
        }
    }

    #[test]
    fn generated_sqlx_toml_carries_array_overrides() {
        assert!(SQLX_TOML.contains("'TIMESTAMPTZ[]' = \"Vec<cja::jiff_sqlx::Timestamp>\""));
        assert!(SQLX_TOML.contains("'DATE[]' = \"Vec<cja::jiff_sqlx::Date>\""));
        SQLX_TOML.parse::<toml::Table>().unwrap();
        DENY_TOML.parse::<toml::Table>().unwrap();
    }

    #[test]
    fn cargo_toml_carries_workspace_lints() {
        let toml = generate_cargo_toml("myapp", None, &DepPin::Branch("main"), false, false, false);
        assert!(toml.contains("pedantic = { level = \"deny\", priority = -1 }"));
        assert!(toml.contains("unsafe_code = \"forbid\""));
        let table: toml::Table = toml.parse().unwrap();
        assert!(table["lints"]["clippy"].is_table());
    }
}
