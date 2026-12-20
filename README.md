# CJA — Cron, Jobs and Axum

For embedded static files, see the [asset guide](crates/cja/README.md#embedded-static-assets).

> **ALPHA** — APIs may change between releases. Use in production at your own risk.

A Rust web framework for full-stack development that combines background job processing, cron scheduling, and an HTTP server built on [Axum](https://github.com/tokio-rs/axum).

## Features

- **Background Jobs** — PostgreSQL-backed queue with automatic retries, exponential backoff, priority scheduling, dead letter queue, and graceful shutdown
- **Cron Scheduling** — Interval-based and cron expression scheduling with timezone support
  - Job crons commit exactly one enqueue per due interval or slot across schedulers sharing a database; callbacks are at-most-once after a committed claim. Job execution remains at-least-once. During rollout, an older scheduler overlapping an upgraded one can double-fire.
- **HTTP Server** — Axum with encrypted cookies, database-backed sessions, and zero-downtime reload
- **Integrated Observability** — Structured tracing exported to Eyes
- **Type Safety** — Pedantic Clippy lints, no unsafe code, compile-time SQL checking via SQLx

## Quick Start

```bash
cargo add cja
```

```rust
use cja::app_state::AppState;
use cja::server::cookies::CookieKey;

#[derive(Clone)]
struct App {
    db: sqlx::PgPool,
    cookie_key: CookieKey,
}

impl AppState for App {
    fn version(&self) -> &str { env!("CARGO_PKG_VERSION") }
    fn db(&self) -> &sqlx::PgPool { &self.db }
    fn cookie_key(&self) -> &CookieKey { &self.cookie_key }
}
```

## Documentation

- **[User Guide](crates/cja/README.md)** — Getting started, configuration, usage examples (also renders on crates.io)
- **[Architecture](docs/architecture.md)** — System design, module tree, database schema, data flow
- **[Development](docs/development.md)** — Setup, testing, hot reload, migrations
- **[Migrations](docs/migrations.md)** — `connect_and_migrate`, the merged migrator, `cja migrate run|status`, the schema contract check, test setup, and adopting or rewriting vendored migration copies
- **[Reusable CI workflows](docs/ci.md)** — The fmt/clippy/test/sqlx/deploy workflows apps call, what `cja new` generates, adoption for existing repos, and the Fly deploy opt-in
- **[Conventions](docs/conventions.md)** — Error handling, tracing, clippy, naming, extensibility patterns

API docs via `cargo doc`:

```bash
cargo doc --open -p cja
```

## Example Application

The [`crates/cja.app/`](crates/cja.app/) crate is a complete working example demonstrating all features — jobs, cron, sessions, and the HTTP server.

```bash
export DATABASE_URL="postgres:///cja_dev"
cargo run -p cja-site
```

## Project Scaffolding

Generate a new CJA project with the CLI:

```bash
cargo install --git https://github.com/coreyja/cja cja-cli
cja new my-project
```

Supports `--no-jobs`, `--no-cron`, and `--no-sessions` flags.

`cja new` emits a complete deployable app, not just source: a cargo-chef `Dockerfile`, `fly.toml`, `.github/workflows/ci.yml` calling cja's reusable workflows, `[lints]` in `Cargo.toml`, a pinned `rust-toolchain.toml`, `sqlx.toml`, `deny.toml`, `.mise.toml`, `.gitignore` and `.dockerignore`. `cja init` adds the same files to an existing project without overwriting any that exist. See [docs/ci.md](docs/ci.md).

## Development

### Prerequisites

- Rust (edition 2024) — install via [rustup](https://rustup.rs/)
- PostgreSQL
- systemfd (optional, for zero-downtime hot reload)

### Setup

```bash
git clone https://github.com/coreyja/cja.git
cd cja
createdb cja_dev
export DATABASE_URL="postgres:///cja_dev"
cargo build
```

### Testing

```bash
cargo test
```

See `crates/cja/TESTING.md` for the full testing philosophy. Tests use real
PostgreSQL with isolated databases per test.

### Linting

Clippy is configured as pedantic (deny level). Unsafe code is forbidden workspace-wide.

```bash
cargo clippy --workspace --all-targets
cargo fmt --check
```

## Tech Stack

- Rust 2024 edition
- PostgreSQL + SQLx (compile-time checked queries)
- Axum (HTTP framework)
- Maud (HTML templating)
- color-eyre (error handling)
- Eyes (distributed tracing via `eyes-subscriber`)

### Eyes process identity

For process-aware telemetry, initialize tracing with
`cja::setup::TracingConfig::new("my_app").process(identity.clone()).init()` and
attach the same `ProcessIdentity` to the boot manifest and heartbeat config.
For an app with its own stdout format and a runtime Eyes secret, use the same
entry point (inside Tokio):

```rust,ignore
use tracing_subscriber::Layer as _;

let eyes_token = load_eyes_token().await?;
let stdout = tracing_subscriber::fmt::layer()
    .json()
    .with_writer(std::io::stdout)
    .with_filter(tracing_subscriber::EnvFilter::new("info"));
let telemetry = cja::setup::TracingConfig::new("my_app")
    .stdout_layer(stdout)
    .eyes_ids(org_id, app_id)
    .eyes_token(eyes_token)
    .init()?;
let result = run_app().await;
telemetry.shutdown().await?;
result
```

The local stdout filter affects only stdout. Keep INFO operational lines used
by platform metrics; a WARN-only filter is unsuitable for those metrics.
Explicit Eyes IDs and token override their respective env values. If omitted,
the existing env/default behavior applies. `POSTHOG_PROJECT_TOKEN` alone gates
PostHog OTLP and capture; no PostHog personal key belongs in the app runtime.
Call `TelemetryShutdownHandle::shutdown` to flush configured Eyes and PostHog sinks; it is
bounded at 3 seconds, which counts against the platform's kill window alongside
`CJA_SHUTDOWN_JOB_DRAIN_SECS` and `CJA_SHUTDOWN_EXIT_GRACE_SECS`. `POSTHOG_LOG_LEVEL`
(default `info`) gates both PostHog log records and PostHog spans, so `off` sends no
traces either. The PostHog exclusion list (`opentelemetry`, `hyper`, `h2`, `reqwest`,
`rustls`, ...) matches by target prefix, and Eyes drops `opentelemetry*` targets while
PostHog is enabled. The
`eyes_manifest` module re-exports the subscriber's manifest and process-lifecycle
types (`AppManifest`, `CronEntry`, `ProcessIdentity`, `ProcessHeartbeat` and friends).
It no longer re-exports the metric, threshold and dashboard builders: declare
metrics, dashboards and alerts with `cja::observability::declarations` and attach
them with `Declarations::attach_to_eyes_manifest`. These APIs require eyes-subscriber 0.8.
