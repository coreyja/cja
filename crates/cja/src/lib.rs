#![doc(html_favicon_url = "https://cja.app/docs/favicon.svg")]
//! # CJA — Cron, Jobs and Axum
//!
//! > **ALPHA**: CJA is under active development. APIs may change between releases.
//!
//! A Rust web framework that combines background job processing, cron scheduling,
//! and an HTTP server built on [Axum](https://docs.rs/axum).
//!
//! ## Overview
//!
//! CJA provides an HTTP server and, with the default features, two database-backed subsystems:
//!
//! - **`jobs`** — PostgreSQL-backed background job queue with automatic retries,
//!   exponential backoff, dead letter queue, and graceful shutdown
//! - **`cron`** — Scheduled task execution with both interval-based and cron expression
//!   scheduling, timezone support
//! - **[`server`]** — HTTP server on Axum with encrypted cookie management and
//!   zero-downtime reload via systemfd; database-backed sessions require `postgres`
//!
//! The subsystems share a single [`app_state::AppState`] and coordinate shutdown via
//! [`tokio_util::sync::CancellationToken`].
//!
//! ## Getting Started
//!
//! Add CJA to your project:
//!
//! ```bash
//! cargo add cja
//! ```
//!
//! ### 1. Implement `AppState`
//!
//! ```rust
//! # #[cfg(feature = "postgres")]
//! # mod postgres_example {
//! use cja::app_state::AppState;
//! use cja::server::cookies::CookieKey;
//!
//! #[derive(Clone)]
//! struct MyAppState {
//!     db: sqlx::PgPool,
//!     cookie_key: CookieKey,
//! }
//!
//! impl AppState for MyAppState {
//!     fn version(&self) -> &str { "1.0.0" }
//!     fn db(&self) -> &sqlx::PgPool { &self.db }
//!     fn cookie_key(&self) -> &CookieKey { &self.cookie_key }
//! }
//! # }
//! ```
//!
//! [`app_state::AppState`] is cloned per request — wrap expensive resources in `Arc`.
//! For an HTTP-only app, use `cja = { version = "...", default-features = false }`:
//!
//! ```rust
//! # #[cfg(not(feature = "postgres"))]
//! # mod stateless_example {
//! use cja::app_state::AppState;
//! use cja::server::cookies::CookieKey;
//!
//! #[derive(Clone)]
//! struct StatelessState { cookie_key: CookieKey }
//! impl AppState for StatelessState {
//!     fn version(&self) -> &str { "1.0.0" }
//!     fn cookie_key(&self) -> &CookieKey { &self.cookie_key }
//! }
//! # }
//! ```
//!
//! ### 2. Set Up the Database
//!
//! With the default `postgres` feature, set `DATABASE_URL` and connect and migrate on startup:
//!
//! ```rust,ignore
//! // Applies CJA's built-in migrations (jobs, crons, cron_pauses, sessions,
//! // dead_letter_jobs) and your app's own as one merged set, under a boot lock.
//! let pool = cja::db::connect_and_migrate(
//!     &std::env::var("DATABASE_URL")?,
//!     &sqlx::migrate!(),
//! )
//! .await?;
//! ```
//!
//! Add one contract test so schema drift fails your CI instead of your deploy:
//!
//! ```rust,ignore
//! #[sqlx::test(migrator = "crate::MIGRATOR")]
//! async fn schema_contract_passes(pool: sqlx::PgPool) {
//!     cja::db::check_schema(&pool).await.unwrap();
//! }
//! ```
//!
//! `cja migrate run` / `cja migrate status` (the `cja` CLI) apply or inspect the
//! same merged set from the command line, using the cja revision your
//! `Cargo.lock` pins.
//!
//! ### 3. Wire Up `main()`
//!
//! [`run`] initializes telemetry, creates the [`tasks::Supervisor`], and flushes
//! telemetry on every exit path, boot failures included. The `spawn_*` helpers
//! honor `SERVER_DISABLED`, `JOBS_DISABLED` and `CRON_DISABLED`.
//!
//! ```rust,ignore
//! use cja::setup::TracingConfig;
//!
//! fn main() -> cja::Result<()> {
//!     tokio::runtime::Builder::new_multi_thread()
//!         .enable_all()
//!         .build()?
//!         .block_on(cja::run(
//!             TracingConfig::new("my-app").version(env!("CARGO_PKG_VERSION")),
//!             |mut supervisor| async move {
//!                 let app_state = MyAppState { /* ... */ };
//!
//!                 // HTTP server: the builder runs only when the server is enabled
//!                 supervisor.spawn_server(|| Ok(routes(app_state.clone())))?;
//!
//!                 // Job worker: stops claiming jobs, drains the in-flight one,
//!                 // then releases its lock so another instance picks it up
//!                 supervisor.spawn_jobs(
//!                     app_state.clone(),
//!                     Jobs, // your job registry (see jobs module docs)
//!                     std::time::Duration::from_secs(60),
//!                     cja::jobs::DEFAULT_MAX_RETRIES,
//!                 );
//!
//!                 // Cron worker: the builder runs only when cron is enabled
//!                 supervisor.spawn_cron(|| Ok(cron::worker(app_state.clone())?))?;
//!
//!                 // Cancellable, log-and-continue periodic task
//!                 supervisor.spawn_periodic("prune", std::time::Duration::from_secs(300), || async {
//!                     Ok(())
//!                 });
//!
//!                 // Returns Ok after a signal, Err if a task died on its own
//!                 supervisor.run().await
//!             },
//!         ))
//! }
//! ```
//!
//! For platform-specific stdout, load the Eyes token before [`run`] and
//! configure its local filter on the stdout layer. This filter does not
//! restrict Eyes, `PostHog` OTLP, or product capture:
//!
//! ```rust,ignore
//! use tracing_subscriber::Layer as _;
//! let stdout = tracing_subscriber::fmt::layer()
//!     .json()
//!     .with_writer(std::io::stdout)
//!     .with_filter(tracing_subscriber::EnvFilter::new("info"));
//! let config = cja::setup::TracingConfig::new("my-app")
//!     .stdout_layer(stdout)
//!     .eyes_ids(org_id, app_id)
//!     .eyes_token(token);
//! ```
//!
//! See `crates/cja.app/` in the repository for a complete working example.
//! [`run`] holds the telemetry handle and flushes it after every application
//! exit path; code that calls `TracingConfig::init` itself must call
//! `shutdown().await` on every exit path, since an underscore binding
//! suppresses `must_use` but loses buffered Eyes and `PostHog` data. `PostHog`'s OTLP copy redacts sensitive query values
//! (`code`, `state`, token, password, secret, key, signature and OTP keys),
//! drops authorization/cookie headers, and passes job `self`, `value`, and
//! serde `error.detail` fields through as Eyes does. Eyes keeps raw fields.
//! `#[instrument(skip(self))]` on an app-owned `Job::run` span only avoids an extra
//! Debug-formatted copy of the payload on that span. A payload that must not leave
//! the process must not be stored in the job.
//! Explicit product events and boot manifests are app-owned payloads.
//! Returned `PostHog` construction errors skip that sink. A dependency panic
//! during construction aborts in a `panic = "abort"` build.
//!
//! ## Configuration
//!
//! | Variable | Required | Default | Description |
//! |----------|----------|---------|-------------|
//! | `DATABASE_URL` | With `postgres` | — | `PostgreSQL` connection string |
//! | `PORT` | No | `3000` | HTTP server port |
//! | `COOKIE_KEY` | No | Ephemeral, generated at boot | Base64-encoded cookie encryption key, at least 32 bytes decoded. Unset or blank generates a new key on each boot, in release builds too, and logs a warning. Set it if sessions need to survive restarts and deploys. |
//! | `SERVER_DISABLED` | No | `false` | Set to `"true"` to skip starting the HTTP server |
//! | `JOBS_DISABLED` | No | `false` | Set to `"true"` to skip starting the job worker |
//! | `CRON_DISABLED` | No | `false` | Set to `"true"` to skip starting the cron worker |
//! | `RUST_LOG` | No | `info` | Tracing filter directive. rig's content-bearing targets are always capped: `rig::completions`/`rig::streaming` at DEBUG, `rig_agent::agent::typed` at ERROR |
//! | `CJA_SHUTDOWN_JOB_DRAIN_SECS` | No | `1` | How long an in-flight job may run after a shutdown signal before it is dropped and unlocked. Invalid values warn and use the default |
//! | `CJA_SHUTDOWN_EXIT_GRACE_SECS` | No | `500ms when unset; whole seconds when set` | Extra time for tasks to exit after the job drain. Drain + grace + the telemetry flush (`TelemetryShutdownHandle::shutdown`, up to 3s when a sink is stalled) must fit the platform's kill window (Cloud Run 10s fixed, Fly 5s default). Invalid values warn and use the default |
//! | `JSON_LOGS` | No | — | If set, outputs JSON logs instead of tree format |
//! | `POSTHOG_PROJECT_TOKEN` | No | — | Enable OTLP logs/traces and explicit [`product_event!`] capture at boot |
//! | `POSTHOG_HOST` | No | `https://us.i.posthog.com` | OTLP and capture host |
//! | `POSTHOG_LOG_LEVEL` | No | info | Minimum level for BOTH `PostHog` log records and `PostHog` spans (one shared filter): `off` sends no traces either. Exporter crates (`opentelemetry*`, `hyper*`, `h2`, `reqwest`, `rustls`, `want`, `mio`, `posthog`) are always excluded, matched by target prefix |
//! | `POSTHOG_TRACES_SAMPLE_RATIO` | No | 1.0 | Root trace sampling probability |
//! | `EYES_ORG_ID` | No | — | Eyes tracing org ID (both `ORG_ID` and `APP_ID` required) |
//! | `EYES_APP_ID` | No | — | Eyes tracing app ID |
//! | `EYES_URL` | No | `https://eyes.coreyja.com` | Eyes server URL |
//!
//! ## Feature Flags
//!
//! ```toml
//! [features]
//! default = ["postgres", "cron", "jobs"]
//! postgres = ["dep:sqlx", "dep:jiff-sqlx"]
//! cron = ["jobs"]           # cron depends on jobs
//! jobs = ["postgres"]       # jobs depends on postgres
//! testing = ["serde_urlencoded"] # enables mock OAuth for tests
//! ```
//!
//! `postgres` exposes `db`, `server::session`, `testing::test_db`, `sqlx`, and
//! `jiff_sqlx`. `jobs` implies `postgres`; `cron` implies `jobs`.
//! `testing` enables only `testing::mock_oauth`.
//!
//! ## Re-exports
//!
//! CJA re-exports key dependencies so you don't need to add them directly:
//!
//! ```rust
//! use cja::uuid;
//! use cja::color_eyre;
//! use cja::maud;
//! use cja::jiff;
//! ```
//! With `postgres`, `cja::sqlx` and `cja::jiff_sqlx` are also re-exported.

pub mod assets;
pub mod observability;
#[cfg(feature = "jobs")]
pub mod posthog_manifest;
#[cfg(feature = "postgres")]
pub use sqlx;
pub use uuid;

#[cfg(feature = "cron")]
pub mod cron;
#[cfg(feature = "jobs")]
pub mod eyes_manifest;
#[cfg(feature = "jobs")]
pub mod jobs;
pub mod server;
pub mod testing;

/// The [`AppState`](app_state::AppState) trait every cja app implements.
pub mod app_state;
pub mod boot;
pub mod build_info;
pub mod setup;
pub use boot::{feature_enabled, run};

pub use color_eyre;
pub use color_eyre::Result;

pub use maud;

#[cfg(feature = "postgres")]
pub mod contract;
#[cfg(feature = "postgres")]
pub mod db;
/// Supervision of long-running tasks and graceful shutdown.
pub mod tasks;
#[doc(hidden)]
pub mod tls;

pub use jiff;
#[cfg(feature = "postgres")]
pub use jiff_sqlx;

mod product_event;
#[doc(hidden)]
pub mod __private {
    pub use crate::product_event::{bare, enabled, identity, submit};
    pub use serde_json;
    pub use tracing;
}
