//! HTTP server built on Axum with cookies and zero-downtime reload.
//!
//! # Errors
//!
//! [`error::ServerError`] (HTML) and [`error::ApiError`] (JSON `{"error": "..."}`)
//! are eyre-backed handler errors: bare `?` gives a 500, and
//! [`error::ResultExt`] adds `.with_status(..)` / `.with_redirect(..)`. 5xx
//! bodies never include error text (the full cause chain is logged instead);
//! 4xx bodies carry the error's first line. Read the dev-mode detail flag once
//! at boot with [`error::error_detail_from_env()`] and thread it via `.detail(..)`.
//!
//! # Routes
//!
//! Build routes using standard Axum patterns and pass them to [`run_server`]:
//!
//! ```rust,ignore
//! fn routes(app_state: MyAppState) -> axum::Router {
//!     axum::Router::new()
//!         .route("/", axum::routing::get(index))
//!         .route("/api/health", axum::routing::get(health))
//!         .with_state(app_state)
//! }
//! ```
//!
//! # Typed routes
//!
//! For routes whose links you also build in code, declare them as typed
//! paths: one struct registers the handler (`RouterExt::typed_get` from
//! `cja::server::routes`) and builds its URL (`PostShow { id }.to_string()`),
//! so a rename breaks the build instead of shipping a 404:
//!
//! ```rust,ignore
//! use cja::server::routes::{RouterExt, TypedPath};
//!
//! #[derive(TypedPath, serde::Deserialize)]
//! #[typed_path("/posts/{id}")]
//! struct PostShow {
//!     id: i64,
//! }
//!
//! async fn show(p: PostShow) -> String {
//!     p.id.to_string()
//! }
//!
//! fn routes() -> axum::Router {
//!     axum::Router::new().typed_get(show)
//! }
//! ```
//!
//! See `cja::server::routes` for query parameters, mixing with plain
//! `.route()` calls, and per-host routers.
//!
//! # Health
//!
//! Merge [`health_router`] into your router (before `.with_state(...)`) to
//! serve `GET /health`: `200` with JSON `status`, `version`, `git_sha` and
//! `database_reachable`, or `503` when the bounded database probe fails.
//! Version and SHA come from `AppState::version` and `AppState::git_sha`
//! (feed the latter from `cja::build_info!()`). See [`health`] for the full
//! contract.
//!
//! # Sessions (`postgres` feature)
//!
//! With `postgres`, implement `session::AppSession` for your session type, then use
//! `session::Session<T>` as an Axum extractor:
//!
//! ```rust,ignore
//! async fn index(Session(session): Session<MySession>) -> impl IntoResponse {
//!     html! {
//!         p { "Session: " (session.inner().session_id) }
//!     }
//! }
//! ```
//!
//! Sessions are automatically created on first access and persisted via encrypted cookies.
//! Use `Session<T>` for rows, `user::CurrentUser` or `user::OptionalUser` for authentication,
//! `session::login`, logout and flash for transitions, and csrf for form tokens.
//!
//! # Multiple Hosts
//!
//! To serve a different router for some hosts, build an [`App`] and pass it
//! where a router would go. cja dispatches by host before route matching and
//! applies its middleware to each router, so request spans keep their route:
//!
//! ```rust,ignore
//! let app = cja::server::App::new(site_routes)
//!     .host(["engine.example.com"], engine_routes);
//! cja::server::run_server_until(app, shutdown).await?;
//! ```
//!
//! # Zero-Downtime Reload
//!
//! ```bash
//! systemfd --no-pid -s http::3000 -- cargo watch -x 'run -p my-app'
//! ```
//!
//! CJA checks for the `LISTEN_FDS` environment variable set by `systemfd` and reuses
//! the existing socket when present, allowing restarts without dropping connections.

use axum::{extract::Request, response::Response};
use color_eyre::eyre::WrapErr;
use listenfd::ListenFd;
use std::{convert::Infallible, error::Error, future::Future, net::SocketAddr};
use tokio::net::TcpListener;
use tower_cookies::CookieManagerLayer;
use tower_service::Service;

/// Private cookie handling: the app's [`CookieKey`](cookies::CookieKey) and the
/// [`CookieJar`](cookies::CookieJar) extractor.
pub mod cookies {
    mod cookie_key;
    pub use cookie_key::{CookieKey, CookieKeyError};

    mod cookie_jar;
    pub use cookie_jar::CookieJar;

    pub use tower_cookies::Cookie;

    pub use tower_cookies::cookie::SameSite;
}

mod app;
pub use app::App;

pub mod error;

/// Experimental page-building types.
pub mod page;

pub mod routes;

pub mod health;
pub use health::health_router;

pub mod csrf;
#[cfg(feature = "postgres")]
pub mod session;
#[cfg(feature = "postgres")]
pub mod user;

/// Request tracing middleware and per-request user attribution.
pub mod trace;

/// Run `routes` with cja's middleware (request tracing and cookies) until the
/// server fails.
///
/// Listens on the systemfd-provided socket when present, otherwise on
/// `0.0.0.0:$PORT` (default `3000`). For graceful shutdown use
/// [`run_server_until`].
pub async fn run_server<AS: Clone + Sync + Send + 'static, S, E>(
    routes: axum::Router<AS>,
) -> color_eyre::Result<()>
where
    for<'a> axum::Router<AS>: tower_service::Service<
            axum::serve::IncomingStream<'a, tokio::net::TcpListener>,
            Error = Infallible,
            Response = S,
        > + Send
        + Clone,
    S: Service<Request, Response = Response, Error = Infallible> + Clone + Send + 'static,
    S::Future: Send,
    axum::serve::Serve<tokio::net::TcpListener, axum::Router<AS>, S>:
        IntoFuture<Output = Result<(), E>>,
    E: Error + Send + Sync + 'static,
{
    let app = prepare_routes(routes);
    let listener = bind_listener().await?;
    axum::serve(listener, app)
        .await
        .wrap_err("Failed to run server")
}

/// Run the standard cja HTTP server until `shutdown` resolves, then stop
/// accepting connections and finish in-flight requests. Preserves `PORT`,
/// systemfd listeners, request tracing and cookie middleware.
///
/// `app` is a router, or an [`App`] with routers for specific hosts.
///
/// The caller should bound the drain if a request can run indefinitely.
pub async fn run_server_until(
    app: impl Into<App>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> color_eyre::Result<()> {
    serve_until(bind_listener().await?, app, shutdown).await
}

/// Serve an already-bound listener with cja middleware and graceful shutdown.
/// This is useful when the application owns its bind address or port.
pub async fn serve_until(
    listener: TcpListener,
    app: impl Into<App>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> color_eyre::Result<()> {
    axum::serve(listener, app.into().into_router())
        .with_graceful_shutdown(shutdown)
        .await
        .wrap_err("Failed to run server")
}

fn prepare_routes<AS: Clone + Send + Sync + 'static>(routes: axum::Router<AS>) -> axum::Router<AS> {
    let tracer = trace::Tracer;
    let trace_layer = tower_http::trace::TraceLayer::new_for_http()
        .make_span_with(tracer)
        .on_response(tracer);

    // The tuple applies its first layer outermost: `RequestUserLayer` must
    // wrap the trace layer so `Tracer::on_response` reads the user slot
    // when it emits `finished processing request`. Cookies stay outermost.
    routes
        .layer((trace::RequestUserLayer, trace_layer))
        .layer(CookieManagerLayer::new())
}

async fn bind_listener() -> color_eyre::Result<TcpListener> {
    let port = std::env::var("PORT").unwrap_or_else(|_| "3000".to_string());
    let port: u16 = port.parse()?;
    let addr = SocketAddr::from(([0, 0, 0, 0], port));

    // Check if we're being run under systemfd (LISTEN_FDS will be set)
    let listener = if let Some(fd_listener) = ListenFd::from_env().take_tcp_listener(0)? {
        // If systemfd is being used, we'll get a listener from fd
        let socket_addr = fd_listener.local_addr()?;

        tracing::info!("Zero-downtime reloading enabled");
        tracing::info!(
            "Using listener passed from systemfd on address {}",
            socket_addr
        );

        // Convert the std TcpListener to a tokio one
        TcpListener::from_std(fd_listener)?
    } else {
        // Otherwise, create our own listener
        tracing::info!("Starting server on port {}", port);
        TcpListener::bind(&addr)
            .await
            .wrap_err("Failed to open port")?
    };

    let addr = listener.local_addr()?;
    tracing::info!("Listening on {}", addr);

    Ok(listener)
}
