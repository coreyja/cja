use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Redirect;
use axum::{Router, response::IntoResponse, routing::get};
use cja::server::routes::{RouterExt, TypedPath};
use tower_http::services::ServeDir;

use crate::AppState;
use crate::templates;

/// The landing page at `/`.
#[derive(TypedPath)]
#[typed_path("/")]
pub struct Landing;

/// The heartbeat status page at `/status`.
#[derive(TypedPath)]
#[typed_path("/status")]
pub struct Status;

pub fn router(app_state: AppState) -> Result<Router, cja::assets::AssetError> {
    let docs_path = std::env::var("DOCS_PATH").unwrap_or_else(|_| "./target/doc".to_string());

    let docs_service = ServeDir::new(docs_path).fallback(get(|| async {
        Redirect::temporary("/docs/cja/index.html")
    }));

    Ok(Router::new()
        .typed_get(landing)
        .typed_get(status)
        .nest_service("/docs", docs_service)
        .merge(cja::assets::router::<AppState>(&[
            &crate::site_assets::MANIFEST,
        ])?)
        .merge(crate::demo::router())
        .with_state(app_state))
}

async fn landing(_: Landing) -> impl IntoResponse {
    cja::product_event!(name: "page_view", user_id: None, message: "Page view", properties: { path = Landing::PATH });
    templates::landing_page()
}

async fn status(
    _: Status,
    State(app_state): State<AppState>,
) -> Result<impl IntoResponse, StatusCode> {
    let status = crate::heartbeat::status(
        &app_state.db,
        &app_state.heartbeat_schedule,
        cja::jiff::Timestamp::now(),
    )
    .await
    .map_err(|error| {
        tracing::error!(error = %format_args!("{error:#}"), "failed to load heartbeat status");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    Ok(templates::status_page(&status))
}
