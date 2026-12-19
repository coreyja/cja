//! Unauthenticated `GET /health` for external watchdogs (Fly checks, Eyes
//! HTTP monitors).
//!
//! The endpoint separates *process liveness* from *database readiness*: `200`
//! requires a bounded `SELECT 1` through the shared pool (with `postgres`);
//! `503` means the process is serving but not ready. Without `postgres` there
//! is no probe: the response is always `200` with `database_reachable: null`.
//!
//! A `200` promises only that this process answered and that `SELECT 1`
//! completed through the shared pool inside [`DATABASE_CHECK_TIMEOUT`]. It
//! makes no claim about background workers, external integrations, telemetry
//! freshness, or monitored apps. In particular, `/health` must not be used to
//! verify recovery from a worker-side outage: a job worker can be wedged for
//! hours while `/health` keeps answering `"ok"`.
//!
//! # Two failure domains
//!
//! **Post-start (covered).** Pool acquisition or the probe query fails or
//! times out after the server is listening: mid-life DB outage or failover,
//! pool exhaustion, a reconnect after sqlx retires a connection. The handler
//! answers `503` within [`DATABASE_CHECK_TIMEOUT`].
//!
//! **Boot-time (NOT covered).** Apps connect and migrate in
//! `AppState::from_env` before the server task is spawned, so during startup
//! there is no listener at all. This domain is a *no-response* condition, not
//! a status code — a watchdog **must carry its own request/connect timeout**;
//! this handler's timeout cannot bound a request that never reaches Axum.

use axum::{Json, Router, extract::State, routing::get};
use http::{
    StatusCode,
    header::{CACHE_CONTROL, HeaderName},
};

use crate::app_state::AppState;

/// Upper bound on the readiness probe, covering pool acquisition *and* query
/// execution. Public so tests can derive their own deadline from it.
pub const DATABASE_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The `/health` body. Identical shape for `200` and `503` — the status code
/// carries the verdict, and the body never carries error text, hostnames, or
/// connection details.
#[derive(Debug, serde::Serialize)]
pub struct HealthResponse {
    /// `"ok"` iff healthy.
    pub status: &'static str,
    /// From [`AppState::version`].
    pub version: String,
    /// From [`AppState::git_sha`].
    pub git_sha: String,
    /// `Some(bool)` with `postgres`; `null` without it (no database
    /// configured, nothing to probe).
    pub database_reachable: Option<bool>,
}

/// A `Router` fragment serving `GET`/`HEAD /health`. Merge it into the app
/// router *before* `.with_state(...)`:
///
/// ```rust,ignore
/// Router::new()
///     .route("/", get(index))
///     .merge(cja::server::health_router::<AppState>())
///     .with_state(app_state)
/// ```
pub fn health_router<AS: AppState>() -> Router<AS> {
    Router::new().route("/health", get(health::<AS>))
}

/// `GET`/`HEAD /health` (axum's `get` matches HEAD too).
async fn health<AS: AppState>(
    State(state): State<AS>,
) -> (
    StatusCode,
    [(HeaderName, &'static str); 1],
    Json<HealthResponse>,
) {
    // `healthy` is computed inside each cfg branch rather than derived from
    // the `Option` afterwards: without `postgres` the option is a literal
    // `None`, and `None.unwrap_or(true)` trips
    // `clippy::unnecessary_literal_unwrap` under `-D warnings`.
    #[cfg(feature = "postgres")]
    let (healthy, database_reachable) = {
        let ok = database_reachable(state.db()).await;
        (ok, Some(ok))
    };
    // No `postgres` feature: no database to probe, so nothing can be
    // unavailable; the field is null.
    #[cfg(not(feature = "postgres"))]
    let (healthy, database_reachable) = (true, None);

    (
        if healthy {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        [(CACHE_CONTROL, "no-store")],
        Json(HealthResponse {
            status: if healthy { "ok" } else { "unavailable" },
            version: state.version().to_owned(),
            git_sha: state.git_sha().to_owned(),
            database_reachable,
        }),
    )
}

/// Probe the shared pool with the cheapest query that exists.
///
/// `SELECT 1` touches no table, so it can't go stale relative to the schema.
/// Deliberately the runtime `query_scalar`, not a checked macro, for the same
/// reason. The timeout wraps the *whole* future, acquisition included: the
/// production pool uses sqlx's default 30s `acquire_timeout`, so timing only
/// the query would let a saturated or unreachable pool hang the request far
/// past our bound. The future is dropped (cancelled) on timeout rather than
/// spawned — a detached task would keep competing for the shared pool after
/// the 503 was already sent.
#[cfg(feature = "postgres")]
async fn database_reachable(db: &sqlx::PgPool) -> bool {
    let probe = sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(db);
    match tokio::time::timeout(DATABASE_CHECK_TIMEOUT, probe).await {
        Ok(Ok(1)) => true,
        Ok(Ok(unexpected)) => {
            tracing::warn!(
                result = unexpected,
                "health check probe returned an unexpected value"
            );
            false
        }
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "health check database probe failed");
            false
        }
        Err(_) => {
            tracing::warn!(
                timeout_secs = DATABASE_CHECK_TIMEOUT.as_secs(),
                "health check database probe timed out"
            );
            false
        }
    }
}
