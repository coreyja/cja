use std::time::Duration;

use axum::{Router, body::Body};
use cja::{
    app_state::AppState,
    server::{cookies::CookieKey, health::DATABASE_CHECK_TIMEOUT, health_router},
};
use http::{
    Request, StatusCode,
    header::{CACHE_CONTROL, CONTENT_TYPE},
};
use tower::ServiceExt;

#[derive(Clone)]
struct ProbingState {
    db: sqlx::PgPool,
    cookie_key: CookieKey,
}

impl AppState for ProbingState {
    fn version(&self) -> &'static str {
        "9.9.9-test"
    }
    fn git_sha(&self) -> &'static str {
        "deadbeef"
    }
    fn db(&self) -> &sqlx::PgPool {
        &self.db
    }
    fn cookie_key(&self) -> &CookieKey {
        &self.cookie_key
    }
}

#[derive(Clone)]
struct DefaultShaState {
    db: sqlx::PgPool,
    cookie_key: CookieKey,
}

impl AppState for DefaultShaState {
    fn version(&self) -> &'static str {
        "9.9.9-test"
    }
    fn db(&self) -> &sqlx::PgPool {
        &self.db
    }
    fn cookie_key(&self) -> &CookieKey {
        &self.cookie_key
    }
}

fn probing(db: sqlx::PgPool) -> Router {
    health_router::<ProbingState>().with_state(ProbingState {
        db,
        cookie_key: CookieKey::generate(),
    })
}

async fn closed_pool() -> sqlx::PgPool {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://127.0.0.1:1/cja_health_test")
        .unwrap();
    pool.close().await;
    pool
}

async fn get_health(app: Router) -> (StatusCode, http::HeaderMap, serde_json::Value) {
    let response = app
        .oneshot(Request::get("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    (status, headers, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn health_returns_200_and_json_when_db_reachable() {
    let (db, _guard) = crate::common::db::setup_test_db().await.unwrap();
    let app = probing(db);

    let (status, headers, body) = get_health(app.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[CACHE_CONTROL], "no-store");
    assert!(
        headers[CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );
    assert_eq!(body["status"], "ok");
    assert_eq!(body["version"], "9.9.9-test");
    assert_eq!(body["git_sha"], "deadbeef");
    assert_eq!(body["database_reachable"], true);

    let head = app
        .oneshot(Request::head("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(head.status(), StatusCode::OK);
}

#[tokio::test]
async fn health_returns_503_when_db_unreachable() {
    let (status, headers, body) = get_health(probing(closed_pool().await)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers[CACHE_CONTROL], "no-store");
    assert_eq!(body["status"], "unavailable");
    assert_eq!(body["database_reachable"], false);
    assert_eq!(body["version"], "9.9.9-test");
    assert_eq!(body["git_sha"], "deadbeef");
}

#[tokio::test]
async fn health_bounds_pool_acquisition() {
    let (db, _guard) = crate::common::db::setup_test_db().await.unwrap();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(30))
        .connect_with((*db.connect_options()).clone())
        .await
        .unwrap();
    // Hold the only connection for the whole request.
    let held = pool.acquire().await.unwrap();

    let request = get_health(probing(pool.clone()));
    let (status, headers, body) =
        tokio::time::timeout(DATABASE_CHECK_TIMEOUT + Duration::from_secs(2), request)
            .await
            .expect("health must answer within the probe bound, not the 30s acquire timeout");
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers[CACHE_CONTROL], "no-store");
    assert_eq!(body["status"], "unavailable");
    assert_eq!(body["database_reachable"], false);

    drop(held);
    pool.close().await;
}

#[tokio::test]
async fn health_reports_the_default_git_sha_when_not_overridden() {
    let app = health_router::<DefaultShaState>().with_state(DefaultShaState {
        db: closed_pool().await,
        cookie_key: CookieKey::generate(),
    });
    let (_status, _headers, body) = get_health(app).await;
    assert_eq!(body["git_sha"], "unknown");
    assert_eq!(body["version"], "9.9.9-test");
}
