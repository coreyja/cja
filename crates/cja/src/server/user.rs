//! Browser authentication without creating sessions. `LOGIN_PATH` must be root-relative
//! with no query or fragment. Revalidate decoded return destinations with [`safe_return_to`].
//! ```
//! use cja::server::user::{SessionUser,CurrentUser,OptionalUser};
//! #[derive(sqlx::FromRow)]
//! struct AppUser { user_id: uuid::Uuid, name: String }
//! #[async_trait::async_trait]
//! impl SessionUser for AppUser {
//!     async fn find_by_id(db:&sqlx::PgPool,id:uuid::Uuid)->cja::Result<Option<Self>> {
//!         Ok(sqlx::query_as("SELECT user_id, name FROM app_users WHERE user_id = $1")
//!             .bind(id).fetch_optional(db).await?)
//!     }
//! }
//! async fn profile(CurrentUser(user): CurrentUser<AppUser>) -> String { user.name }
//! async fn home(OptionalUser(user): OptionalUser<AppUser>) -> Option<String> {
//!     user.map(|u| u.name)
//! }
//! ```
//! To add a prompt on an app's login GET, wrap the anonymous branch explicitly.
//! ```no_run
//! use cja::server::{session::{self,CJASession,Session},user::{OptionalUser,SessionUser}};
//! async fn prompt<U:SessionUser>(db:&sqlx::PgPool, OptionalUser(user):OptionalUser<U>,
//!     Session(row):Session<CJASession>)->cja::Result<Option<axum::response::Redirect>> {
//!     if user.is_some() {return Ok(None)}
//!     session::set_flash(db,row.session_id,session::FLASH_TYPE_INFO,"Please log in").await?;
//!     Ok(Some(axum::response::Redirect::to(U::LOGIN_PATH)))
//! }
//! ```
use super::{
    cookies::CookieJar,
    session::{self, CJASession},
    trace::{AUTH_TYPE_SESSION, record_request_user},
};
use crate::app_state::AppState;
use axum::{
    extract::{FromRequestParts, OriginalUri},
    http::{Method, StatusCode, header, request::Parts},
    response::{IntoResponse, Redirect, Response},
};

#[async_trait::async_trait]
pub trait SessionUser: Sized + Send + Sync {
    /// Return None for a deleted or unknown user.
    async fn find_by_id(pool: &sqlx::PgPool, user_id: uuid::Uuid) -> crate::Result<Option<Self>>;
    /// Root-relative path without query or fragment.
    const LOGIN_PATH: &'static str = "/login";
}
pub struct CurrentUser<U: SessionUser>(pub U);
pub struct OptionalUser<U: SessionUser>(pub Option<U>);

#[must_use]
pub fn safe_return_to(path: &str) -> bool {
    path.starts_with('/')
        && !path.starts_with("//")
        && !path.contains(['\\', '#'])
        && !path.bytes().any(|b| b.is_ascii_control())
}

fn failure(err: &color_eyre::Report) -> StatusCode {
    tracing::error!(?err, "session user lookup failed");
    StatusCode::INTERNAL_SERVER_ERROR
}
async fn load_user<A: AppState + Send + Sync, U: SessionUser>(
    parts: &mut Parts,
    state: &A,
) -> Result<Option<U>, StatusCode> {
    let jar = CookieJar::from_request_parts(parts, state)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let Some(id) = session::cookie_id(&jar) else {
        return Ok(None);
    };
    let Some(row) = CJASession::load(state.db(), id)
        .await
        .map_err(|e| failure(&e))?
    else {
        return Ok(None);
    };
    let Some(uid) = row.user_id else {
        return Ok(None);
    };
    let user = U::find_by_id(state.db(), uid)
        .await
        .map_err(|e| failure(&e))?;
    if user.is_some() {
        session::touch_if_stale(state.db(), &row).await;
        let _ = record_request_user(uid, AUTH_TYPE_SESSION);
    }
    Ok(user)
}
impl<A: AppState + Send + Sync, U: SessionUser> FromRequestParts<A> for OptionalUser<U> {
    type Rejection = Response;
    async fn from_request_parts(parts: &mut Parts, state: &A) -> Result<Self, Response> {
        Ok(Self(
            load_user(parts, state)
                .await
                .map_err(IntoResponse::into_response)?,
        ))
    }
}
impl<A: AppState + Send + Sync, U: SessionUser> FromRequestParts<A> for CurrentUser<U> {
    type Rejection = Response;
    async fn from_request_parts(parts: &mut Parts, state: &A) -> Result<Self, Response> {
        if let Some(user) = load_user(parts, state)
            .await
            .map_err(IntoResponse::into_response)?
        {
            return Ok(Self(user));
        }
        if parts.method != Method::GET
            || !parts
                .headers
                .get_all(header::ACCEPT)
                .iter()
                .any(|h| h.to_str().is_ok_and(|v| v.contains("text/html")))
        {
            return Err(StatusCode::UNAUTHORIZED.into_response());
        }
        if !safe_return_to(U::LOGIN_PATH) || U::LOGIN_PATH.contains('?') {
            return Err(failure(&color_eyre::eyre::eyre!("invalid LOGIN_PATH")).into_response());
        }
        let uri = parts
            .extensions
            .get::<OriginalUri>()
            .map_or(&parts.uri, |u| &u.0);
        let mut target = U::LOGIN_PATH.to_owned();
        if let Some(path) = uri.path_and_query().filter(|p| safe_return_to(p.as_str())) {
            target.push('?');
            target.push_str(
                &url::form_urlencoded::Serializer::new(String::new())
                    .append_pair("return_to", path.as_str())
                    .finish(),
            );
        }
        Err(Redirect::to(&target).into_response())
    }
}
