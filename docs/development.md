# Development

## Prerequisites

- **Rust** (edition 2024) — install via [rustup](https://rustup.rs/)
- **PostgreSQL** — any recent version
- **systemfd** (optional) — for zero-downtime hot reload during development

The example app's TypeScript builds without Node. `cja-build` downloads a
SHA-256-verified native TypeScript 7.0.2 executable on first use, then reuses
`$XDG_CACHE_HOME/cja` or `~/.cache/cja` across worktrees and `cargo clean`.
Set `TSC` to an executable path or command to override it. An offline cold
build fails with installation instructions; use a verified warm cache or set
`TSC` for `CARGO_NET_OFFLINE=true`. The source map is served as JSON beside
the hashed script. Tailwind inputs use `Tailwind::new("frontend/app.css", "app.css")`
in `build.rs`; the input path is relative to `CARGO_MANIFEST_DIR`. The root CSS
requires `@import "tailwindcss" source(none);` plus explicit relative directory
`@source` rules. Local quoted `./` and `../` `.css` imports are checked
recursively. All files and scan roots must stay inside the app directory.
Symlinks and JS config are rejected. Dangling symlinks (such as
Emacs lock files) are ignored.
The [allow-list grammar](../crates/cja/README.md#tailwind-css-inputs) requires
depth-zero root directives, ASCII outside strings/comments, and literal source
directories without globs. `@import` and `@source` must start statements outside
parentheses and have a space, tab or newline after their names. Only space,
tab, LF or CRLF is neutral before them; custom-property values cannot contain
at-rules and must balance `()`, `[]` and `{}`. Tailwind skips nested
`node_modules` when the explicit `@source` root is outside one. An explicit
root inside `node_modules` scans its nested directories too, so those
directories are checked for symlinks.
`cja-build` downloads and verifies the
standalone Tailwind v4.3.3 binary into the same shared cache, or uses
`TAILWIND_CLI` when set. Offline cold builds fail with installation guidance.
Cargo reruns the build script when CSS, imported CSS, or scanned Rust sources
change; every output is embedded, with no live reload or runtime disk mode.
Ordinary CSS can still be provided via `static_dir`.
Existing ancestor `.gitignore`, `.ignore`, and `.git/info/exclude` files are
watched. Tailwind may not use every Git exclude file in worktrees or submodules;
watching one can cause an extra rebuild. Creating a
new ancestor ignore file takes effect on the next Cargo rerun; creation alone
does not trigger one. In worktrees, the common Git directory's `info/exclude`
is watched; in submodules, the submodule Git directory's file is watched.
Docker builds omit `.git/info/exclude` because
`.dockerignore` removes `.git` from the build context.

## Setup

```bash
git clone https://github.com/coreyja/cja.git
cd cja
createdb cja_dev
export DATABASE_URL="postgres:///cja_dev"
cargo build
```

## Running the Example App

```bash
export DATABASE_URL="postgres:///cja_dev"
cargo run -p cja-site
```

The app starts the HTTP server on port 3000, a job worker, and a cron worker. Visit `http://localhost:3000` to see it running.

### Hot Reload

For automatic recompilation on file changes:

```bash
cargo install systemfd cargo-watch
systemfd --no-pid -s http::3000 -- cargo watch -x 'run -p cja-site'
```

This uses `systemfd` to pass the TCP listener across restarts, enabling zero-downtime reload.

## Testing

Tests use real PostgreSQL databases (no mocking). Each test creates an isolated database.

```bash
# Run all library and integration tests
cargo test --package cja --lib --test lib
```

**Important:** `cargo test --doc` works without a database — since the crons
read became a runtime query, cja has no non-test `sqlx::query!` macros, so
doctest crates compile offline. Use `--lib --test lib` for the DB-backed
suite.

### Lima VM / Unix Socket Setup

If your PostgreSQL uses Unix sockets (common on Linux/Lima VMs), use a URL such as:

```bash
DATABASE_URL="postgres:///cja_dev?host=/var/run/postgresql" cargo test --package cja --lib --test lib
```

The harness parses `DATABASE_URL` as `PgConnectOptions`, so the same URL works at
compile time and runtime. Test databases have unique names and parallel execution
is supported.

Each test database is named `<prefix><unix_seconds>_<uuid-simple>`. On the first
creation for each prefix in a process, the harness reaps disconnected databases
older than one hour. `CJA_TEST_DB_MAX_AGE_SECS` overrides that age. A retained idle
pool connection protects live tests across concurrent processes; normal guard drop
still cleans up immediately. Reaping is fail-open and is only a backstop when a
later test process starts.

Prefixes must be lowercase ASCII identifiers ending in `_`, and must leave 43
bytes within PostgreSQL's 63-byte identifier limit. All producers using a prefix
must converge on the timestamped format for global growth to remain bounded.

Legacy UUID-only `cja_test_*` and `cja_passkey_test_*` names have no safe encoded
age and are never automatically reaped. During rollout, list only exact legacy
patterns, verify they have no `pg_stat_activity` rows, and drop them manually.

See `crates/cja/TESTING.md` for the full testing philosophy and test infrastructure details.

## Linting

Clippy is configured as pedantic at the deny level. Unsafe code is forbidden workspace-wide.

```bash
cargo clippy --workspace --all-targets
cargo fmt --check
```

Allowed lints (from `Cargo.toml`):
- `missing_errors_doc`, `missing_panics_doc`
- `module_name_repetitions`
- `blocks_in_conditions`
- `must_use_candidate`
- `no_effect_underscore_binding`
- `items_after_statements`

## Build info

`GIT_SHA` precedence: the `GIT_SHA` env var (trimmed, non-empty), then
`git rev-parse HEAD` in the package dir, then `"unknown"`. Call
`cja_build::emit_build_info()` in `build.rs` (depend on `cja-build` with
`default-features = false` to skip the asset toolchain) and read the result
with `cja::build_info!()` in app code. Docker builds pass the SHA with
`--build-arg GIT_SHA=...` because `.dockerignore` excludes `.git`.
When `cja init` keeps an existing `build.rs` untouched, the generated app also falls back to `VERGEN_GIT_SHA` if that script emits only that SHA, while `cja::build_info!()` still uses `GIT_SHA` or `"unknown"`.

Local refresh semantics: cargo does not rerun the build script on ordinary
source changes, so a locally-detected SHA is frozen at first build until
`GIT_SHA` changes, `build.rs` is touched (`touch build.rs`), or (cja.app only)
an asset path watched by `AssetsBuilder` changes. Production gets the exact
SHA from the build arg. The served `git_sha` on `/health` is a
deploy-verification signal: deploys are silent, so poll it against the
expected merge SHA.

## Database Migrations

### Adding a New Framework Migration

```bash
cd crates/cja
sqlx migrate add MyMigrationName
```

`crates/cja/migrations/` is the source of truth (already where `sqlx migrate add`
created the file). Apps get it through `cja::db::connect_and_migrate` /
`migrate_all` (boot) and `cja::combined_migrator!` (for `#[sqlx::test]`), which
merge cja's set with the app's own; a new framework migration reaches them on
their next `cargo update`/deploy. `crates/cja.app/migrations/` holds only the
example app's own migrations. Apps that use cja-passport call its versions of
these entry points. See [the migrations guide](migrations.md).

The `cargo sqlx prepare` database must carry the merged schema. Use a fresh
disposable database and `cja migrate run` from the app directory (it applies
cja's migrations from the locked revision plus the app's own); `cja migrate
status` is the read-only check. `.github/workflows/sqlx-check.yml` still uses
`sqlx migrate run`, which remains valid but is the legacy path:

```bash
cargo run -p cja-cli -- migrate run --manifest-path crates/cja.app/Cargo.toml --source crates/cja.app/migrations
cargo run -p cja-cli -- migrate status --manifest-path crates/cja.app/Cargo.toml --source crates/cja.app/migrations
```

### Releasing the CLI

`cja-cli` depends on `cja` (`crates/cli/Cargo.toml`, with a `version` literal
that must equal `[workspace.package] version`). Bumping the workspace version
means bumping that literal too, and `cja` must be published before `cja-cli`.

See [Architecture: Migration Locations](architecture.md#migration-locations) for details.

### SQLx Offline Cache

When updating queries, regenerate the `.sqlx/` offline cache for CI:

```bash
DATABASE_URL="postgres:///cja_dev?host=/var/run/postgresql" cargo sqlx prepare --all --workspace -- --all-targets
```

The `--all-targets` flag is required to include test-only queries. Without it, `cargo sqlx prepare --check` fails in CI.
