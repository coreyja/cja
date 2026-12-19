#![cfg(not(feature = "postgres"))]

use std::time::Duration;

use axum::Router;
use cja::{app_state::AppState, server::cookies::CookieKey};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct StatelessState {
    cookie_key: CookieKey,
}

impl AppState for StatelessState {
    fn version(&self) -> &'static str {
        "1.0.0"
    }

    fn cookie_key(&self) -> &CookieKey {
        &self.cookie_key
    }
}

#[tokio::test]
async fn stateless_app_serves_health_route() {
    let state = StatelessState {
        cookie_key: CookieKey::generate(),
    };
    let routes = Router::new()
        .merge(cja::server::health_router::<StatelessState>())
        .with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = CancellationToken::new();
    let server = tokio::spawn(cja::server::serve_until(
        listener,
        routes,
        shutdown.clone().cancelled_owned(),
    ));

    let response = reqwest::get(format!("http://{addr}/health")).await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(
        response.headers()[reqwest::header::CACHE_CONTROL],
        "no-store"
    );
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["version"], "1.0.0");
    assert_eq!(body["git_sha"], "unknown");
    // No `postgres` feature: no probe, field present but null.
    assert_eq!(
        body.get("database_reachable"),
        Some(&serde_json::Value::Null)
    );

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
