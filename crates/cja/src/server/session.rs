//! Login rotates the private cookie to prevent session fixation. Only creation time and
//! one-shot flash survive rotation. Pruning deletes both identity and flash with the row.
use axum::extract::FromRequestParts;
use http::StatusCode;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use crate::app_state::AppState;

use super::cookies::CookieJar;

/// Name of the framework session cookie.
///
/// The `__Host-` prefix means browsers only accept this cookie when it is set
/// over HTTPS with `Path=/` and no `Domain` attribute, so a sibling subdomain
/// cannot overwrite the victim's session cookie.
pub const SESSION_COOKIE_NAME: &str = "__Host-session_id";

/// Write the private session cookie for `session_id` into `jar`.
///
/// Private (encrypted with the app's [`AppState::cookie_key`]), `HttpOnly`,
/// `Secure`, `Path=/`, `SameSite=Lax`, `__Host-` prefixed, and session-scoped
/// (no `Max-Age`/`Expires`).
pub fn save_session_cookie<A: AppState>(jar: &CookieJar<A>, session_id: uuid::Uuid) {
    let cookie = tower_cookies::Cookie::build((SESSION_COOKIE_NAME, session_id.to_string()))
        .path("/")
        .http_only(true)
        .secure(true)
        .same_site(tower_cookies::cookie::SameSite::Lax)
        .expires(None);

    jar.add(cookie.into());
}

/// Clear the framework session cookie so the browser drops it. Same attributes
/// as [`save_session_cookie`] (a `__Host-` replacement cookie must repeat
/// `Path=/` + `Secure`), with `Expires` at the epoch.
///
/// Pairs with deleting the session row server-side (see cja-passport's
/// `POST /auth/logout`): an expired `Set-Cookie` works deterministically even
/// when the request carried no cookie, where `CookieJar::remove` needs the
/// matching original.
pub fn clear_session_cookie<A: AppState>(jar: &CookieJar<A>) {
    let cookie = tower_cookies::Cookie::build((SESSION_COOKIE_NAME, ""))
        .path("/")
        .http_only(true)
        .secure(true)
        .same_site(tower_cookies::cookie::SameSite::Lax)
        .expires(tower_cookies::cookie::time::OffsetDateTime::UNIX_EPOCH);

    jar.add(cookie.into());
}

/// Minimum time between `updated_at` refreshes performed by the `Session`
/// extractor. Keeps [`prune`]'s idle clock accurate without a write per request.
pub const ACTIVITY_REFRESH_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_hours(1);

/// Delete sessions whose `updated_at` is older than `idle`. Returns rows deleted.
///
/// Schedule from a cron (the scaffold registers a daily 4am `prune-sessions`
/// example). `updated_at` advances at most once per
/// [`ACTIVITY_REFRESH_MIN_INTERVAL`], so a session can look up to one interval
/// older than its last request. `idle` must be at least twice the interval;
/// this function refuses smaller values.
/// Deleting a row cascades consumer rows that reference `sessions(session_id)`
/// with `ON DELETE CASCADE` (see the cja-passport README framework contract);
/// a pruned user simply appears anonymous on their next request.
///
/// To stop a scheduled prune, use the `CRON_DISABLED` env var or remove the
/// registration.
pub async fn prune(pool: &sqlx::PgPool, idle: std::time::Duration) -> crate::Result<u64> {
    if idle < ACTIVITY_REFRESH_MIN_INTERVAL * 2 {
        return Err(color_eyre::eyre::eyre!(
            "prune idle ({idle:?}) must be at least twice ACTIVITY_REFRESH_MIN_INTERVAL \
             ({:?}): updated_at is refreshed at most once per interval, so a \
             smaller idle would delete sessions in active use",
            ACTIVITY_REFRESH_MIN_INTERVAL
        ));
    }
    let result = sqlx::query(crate::contract::SESSIONS_PRUNE)
        .bind(idle.as_secs_f64())
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

/// Core session data that all sessions must contain.
///
/// This struct represents the minimal session information stored in the database.
/// Custom session implementations should include this as a field and add any
/// additional data needed by the application.
///
/// # Example
///
/// ```rust
/// use cja::server::session::CJASession;
///
/// #[derive(Debug, Clone)]
/// struct MySession {
///     // Required: include the core session data
///     inner: CJASession,
///     
///     // Add custom fields for your application
///     theme: String,
///     last_page_visited: Option<String>,
/// }
/// ```
#[derive(Debug, Clone, Deserialize, Serialize, sqlx::FromRow)]
pub struct CJASession {
    /// Unique identifier for this session
    pub session_id: uuid::Uuid,
    /// The logged-in user, or `None` for an anonymous session. Set by
    /// [`login`] and cleared by [`logout`].
    pub user_id: Option<uuid::Uuid>,
    /// Timestamp of last activity. Bumped by the `update_sessions_updated_at`
    /// DB trigger on every UPDATE; the `Session` extractor refreshes it at
    /// most once per [`ACTIVITY_REFRESH_MIN_INTERVAL`] while the session is
    /// in use, so it doubles as the idle clock for [`prune`].
    #[sqlx(try_from = "jiff_sqlx::Timestamp")]
    pub updated_at: jiff::Timestamp,
    /// Timestamp when the session was first created
    #[sqlx(try_from = "jiff_sqlx::Timestamp")]
    pub created_at: jiff::Timestamp,
}

// #[async_trait::async_trait]
// impl<AppState: AS> FromRequestParts<AppState> for Session {
//     type Rejection = Redirect;

//     async fn from_request_parts(
//         parts: &mut http::request::Parts,
//         state: &AppState,
//     ) -> Result<Self, Self::Rejection> {
//         let cookies = CookieJar::from_request_parts(parts, state)
//             .await
//             .map_err(|_| Redirect::temporary("/login"))?;

//         let SessionCookie(session_id) = SessionCookie::from_request_parts(parts, state)
//             .await
//             .map_err(|_| Redirect::temporary("/login"))?;

//         let session_cookie = cookies.get("session_id");
//         let session = if let Some(session_cookie) = session_cookie {
//             let session_id = session_cookie.value().to_string();
//             let Ok(session_id) = uuid::Uuid::parse_str(&session_id) else {
//                 tracing::error!("Failed to parse session id: {session_id}");

//                 Err(Redirect::temporary("/login"))?
//             };

//             sqlx::query_as!(
//                 Session,
//                 r"
//         SELECT session_id, updated_at, created_at
//         FROM Sessions
//         WHERE session_id = $1
//         ",
//                 session_id
//             )
//             .fetch_one(state.db())
//             .await
//             .map_err(|e| {
//                 tracing::error!("Failed to fetch session: {e}");

//                 Redirect::temporary("/login")
//             })?
//         } else {
//             Session::create(state, &cookies)
//                 .await
//                 .map_err(|_| Redirect::temporary("/login"))?
//         };

//         Ok(session)
//     }
// }

// impl Session {
//     pub async fn create<AppState: AS>(
//         app_state: &AppState,
//         jar: &CookieJar<AppState>,
//     ) -> color_eyre::Result<Self> {
//         let session = sqlx::query_as!(
//             Session,
//             r"
//         INSERT INTO Sessions DEFAULT VALUES
//         RETURNING session_id, updated_at, created_at
//         ",
//         )
//         .fetch_one(app_state.db())
//         .await?;

//         let session_cookie =
//             tower_cookies::Cookie::build(("session_id", session.session_id.to_string()))
//                 .path("/")
//                 .http_only(true)
//                 .secure(true)
//                 .expires(None);
//         jar.add(session_cookie.into());

//         Ok(session)
//     }
// }

/// A trait for implementing custom session types that integrate with the framework's session management.
///
/// Sessions are automatically created when needed and persisted across requests using secure cookies.
/// Your session type must include the `CJASession` as an inner field and can add any additional
/// fields needed by your application.
///
/// # Example
///
/// ```rust,no_run
/// use cja::server::session::{AppSession, CJASession};
/// use serde::{Serialize, Deserialize};
///
/// #[derive(Debug, Clone)]
/// struct UserSession {
///     inner: CJASession,
///     theme: String,
///     preferences: serde_json::Value,
/// }
///
/// #[async_trait::async_trait]
/// impl AppSession for UserSession {
///     async fn from_db(pool: &sqlx::PgPool, session_id: uuid::Uuid) -> cja::Result<Option<Self>> {
///         // Query your session data including any custom fields
///         // In a real app, you'd have extended the sessions table with these columns
///         let row = sqlx::query_as::<_, CJASession>(
///             "SELECT session_id, user_id, created_at, updated_at FROM sessions WHERE session_id = $1"
///         )
///         .bind(session_id)
///         .fetch_optional(pool)
///         .await?;
///
///         // `Ok(None)` means "no such session" — the extractor will create one.
///         // A missing row MUST be `Ok(None)`, never an `Err`.
///         // For this example, we're just using default values for custom fields
///         // In a real app, you'd query your extended session data here
///         Ok(row.map(|inner| Self {
///             inner,
///             theme: String::new(),
///             preferences: serde_json::json!({}),
///         }))
///     }
///
///     async fn create(pool: &sqlx::PgPool) -> cja::Result<Self> {
///         let row = sqlx::query_as::<_, CJASession>(
///             "INSERT INTO sessions DEFAULT VALUES RETURNING session_id, user_id, created_at, updated_at"
///         )
///         .fetch_one(pool)
///         .await?;
///         
///         Ok(Self {
///             inner: row,
///             theme: String::new(),
///             preferences: serde_json::json!({}),
///         })
///     }
///     
///     fn from_inner(inner: CJASession) -> Self {
///         Self {
///             inner,
///             theme: String::new(),
///             preferences: serde_json::json!({}),
///         }
///     }
///     
///     fn inner(&self) -> &CJASession {
///         &self.inner
///     }
/// }
/// ```
///
/// # Using Sessions in Handlers
///
/// ```rust
/// use axum::response::IntoResponse;
/// use cja::server::session::Session;
/// # use cja::server::session::{AppSession, CJASession};
/// #
/// # #[derive(Debug, Clone)]
/// # struct UserSession { inner: CJASession, theme: String }
/// #
/// # #[async_trait::async_trait]
/// # impl AppSession for UserSession {
/// #     async fn from_db(_: &sqlx::PgPool, _: uuid::Uuid) -> cja::Result<Option<Self>> { todo!() }
/// #     async fn create(_: &sqlx::PgPool) -> cja::Result<Self> { todo!() }
/// #     fn from_inner(inner: CJASession) -> Self { Self { inner, theme: String::new() } }
/// #     fn inner(&self) -> &CJASession { &self.inner }
/// # }
///
/// async fn handler(
///     Session(session): Session<UserSession>
/// ) -> impl IntoResponse {
///     format!("Session ID: {}, User: {:?}",
///             session.session_id(),
///             session.inner.user_id)
/// }
/// ```
#[async_trait::async_trait]
pub trait AppSession: Sized {
    /// Load a session from the database by its ID.
    ///
    /// This method should fetch the session record and any associated data
    /// from your sessions table. Return `Ok(None)` when no row exists for
    /// `session_id` (the extractor then creates a fresh session); return
    /// `Err` only for genuine failures (pool outage, decode error), which the
    /// extractor surfaces as a 500. A missing row must never be an `Err`.
    async fn from_db(pool: &sqlx::PgPool, session_id: uuid::Uuid) -> crate::Result<Option<Self>>;

    /// Create a new session in the database.
    ///
    /// This method should insert a new session record with default values
    /// and return the created session.
    async fn create(pool: &sqlx::PgPool) -> crate::Result<Self>;

    /// Create a session instance from the inner `CJASession`.
    ///
    /// This is used internally when reconstructing sessions. Custom fields
    /// should be initialized with default values.
    fn from_inner(inner: CJASession) -> Self;

    /// Get a reference to the inner `CJASession`.
    ///
    /// This provides access to the core session fields like ID and timestamps.
    fn inner(&self) -> &CJASession;

    /// The session's unique ID.
    fn session_id(&self) -> &uuid::Uuid {
        &self.inner().session_id
    }

    /// When the session was created.
    fn created_at(&self) -> &jiff::Timestamp {
        &self.inner().created_at
    }

    /// When the session row was last updated.
    fn updated_at(&self) -> &jiff::Timestamp {
        &self.inner().updated_at
    }
}

/// An Axum extractor that provides access to the current session.
///
/// This extractor automatically handles session creation and loading based on cookies.
/// If no session exists, a new one is created automatically.
///
/// # Cross-site guard
///
/// A non-safe request (anything but GET, HEAD, OPTIONS, TRACE, QUERY) that
/// the browser marks `Sec-Fetch-Site: cross-site` and that carries no usable
/// session cookie is rejected with `403 Forbidden`; no session row is created
/// and no cookie is written. Otherwise a cross-site form POST (the
/// `SameSite=Lax` cookie is not sent) would mint a fresh anonymous session
/// whose `Set-Cookie` replaces the victim's real cookie, forcing a sign-out.
///
/// The boundary is the private cookie lookup: a decryptable cookie is never
/// blocked (a decrypted non-UUID, a missing row, or a load error follow the
/// existing paths). `same-origin`, `same-site`, `none`, an absent or
/// unparseable header, and safe methods behave as before. Cross-site requests
/// that do carry a valid session cookie are served as before: this is a
/// forced-sign-out fix, not a CSRF mechanism.
///
/// # Example
///
/// ```rust
/// use axum::{Router, routing::get, response::IntoResponse};
/// use cja::server::session::Session;
/// # use cja::server::session::{AppSession, CJASession};
/// #
/// # #[derive(Debug, Clone)]
/// # struct UserSession {
/// #     inner: CJASession,
/// #     theme: String,
/// #     login_count: i32,
/// # }
/// #
/// # #[async_trait::async_trait]
/// # impl AppSession for UserSession {
/// #     async fn from_db(_: &sqlx::PgPool, _: uuid::Uuid) -> cja::Result<Option<Self>> { todo!() }
/// #     async fn create(_: &sqlx::PgPool) -> cja::Result<Self> { todo!() }
/// #     fn from_inner(inner: CJASession) -> Self {
/// #         Self { inner, theme: String::new(), login_count: 0 }
/// #     }
/// #     fn inner(&self) -> &CJASession { &self.inner }
/// # }
///
/// async fn profile_handler(
///     Session(session): Session<UserSession>
/// ) -> impl IntoResponse {
///     match session.inner.user_id {
///         Some(id) => format!("Welcome back, user {}! Login count: {}", id, session.login_count),
///         None => "Please log in".to_string(),
///     }
/// }
///
/// # #[derive(Clone)]
/// # struct MyAppState;
/// # impl cja::app_state::AppState for MyAppState {
/// #     fn version(&self) -> &str { "1.0.0" }
/// #     fn db(&self) -> &sqlx::PgPool { todo!() }
/// #     fn cookie_key(&self) -> &cja::server::cookies::CookieKey { todo!() }
/// # }
/// # fn app() -> Router {
/// let app = Router::new()
///     .route("/profile", get(profile_handler))
///     .with_state(MyAppState);
/// # app
/// # }
/// ```
#[derive(Clone)]
pub struct Session<A: AppSession>(pub A);

impl<A: AppState + Send + Sync, S: AppSession + Send + Sync> FromRequestParts<A> for Session<S> {
    type Rejection = StatusCode;

    async fn from_request_parts(
        parts: &mut http::request::Parts,
        state: &A,
    ) -> Result<Self, Self::Rejection> {
        async fn create_session<A: AppState, S: AppSession>(
            state: &A,
            cookies: &CookieJar<A>,
        ) -> Result<Session<S>, StatusCode> {
            let session = S::create(state.db())
                .await
                .map(Session)
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

            save_session_cookie(cookies, session.0.inner().session_id);

            Ok(session)
        }

        let cookies = CookieJar::from_request_parts(parts, state)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

        let session_cookie = cookies.get(SESSION_COOKIE_NAME);
        if !parts.method.is_safe() && is_cross_site(parts) && session_cookie.is_none() {
            tracing::debug!(
                method = %parts.method,
                "cross-site cookieless request rejected (no session mint)"
            );
            return Err(StatusCode::FORBIDDEN);
        }
        let Some(session_cookie) = session_cookie else {
            return create_session(state, &cookies).await;
        };

        let session_id = session_cookie.value().to_string();
        let Ok(session_id) = uuid::Uuid::parse_str(&session_id) else {
            return create_session(state, &cookies).await;
        };

        match S::from_db(state.db(), session_id).await {
            Ok(Some(session)) => {
                touch_if_stale(state.db(), session.inner()).await;
                Ok(Session(session))
            }
            Ok(None) => create_session::<A, S>(state, &cookies).await,
            Err(err) => {
                tracing::error!("failed to load session {session_id}: {err:#}");
                Err(StatusCode::INTERNAL_SERVER_ERROR)
            }
        }
    }
}

/// True only for an explicit `Sec-Fetch-Site: cross-site` header
/// (trimmed, ASCII case-insensitive). Absent or unparseable values are NOT
/// cross-site (non-browser clients are assumed not to carry this header).
fn is_cross_site(parts: &http::request::Parts) -> bool {
    parts
        .headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("cross-site"))
}

/// Refresh `updated_at` at most once per [`ACTIVITY_REFRESH_MIN_INTERVAL`]
/// so [`prune`] measures real activity. Best-effort: a failure is logged,
/// never fatal for the request (pinned by `failed_activity_refresh_...`).
pub(super) async fn touch_if_stale(pool: &sqlx::PgPool, session: &CJASession) {
    if session.updated_at + ACTIVITY_REFRESH_MIN_INTERVAL > jiff::Timestamp::now() {
        return;
    }
    let refreshed = sqlx::query(crate::contract::SESSIONS_TOUCH)
        .bind(session.session_id)
        .bind(ACTIVITY_REFRESH_MIN_INTERVAL.as_secs_f64())
        .execute(pool)
        .await;
    if let Err(err) = refreshed {
        tracing::warn!("session activity refresh failed (non-fatal): {err:#}");
    }
}

impl CJASession {
    /// Read an existing session without minting or refreshing it.
    pub async fn load(pool: &PgPool, session_id: Uuid) -> crate::Result<Option<Self>> {
        Ok(sqlx::query_as(crate::contract::SESSIONS_LOAD)
            .bind(session_id)
            .fetch_optional(pool)
            .await?)
    }
    /// Create an anonymous session.
    pub async fn create(pool: &PgPool) -> crate::Result<Self> {
        Ok(sqlx::query_as(crate::contract::SESSIONS_CREATE)
            .fetch_one(pool)
            .await?)
    }
}
#[async_trait::async_trait]
impl AppSession for CJASession {
    async fn from_db(pool: &PgPool, id: Uuid) -> crate::Result<Option<Self>> {
        Self::load(pool, id).await
    }
    async fn create(pool: &PgPool) -> crate::Result<Self> {
        Self::create(pool).await
    }
    fn from_inner(inner: Self) -> Self {
        inner
    }
    fn inner(&self) -> &Self {
        self
    }
}

/// A one-shot message stored on a session by [`set_flash`] and consumed by
/// [`take_flash`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flash {
    /// The message text.
    pub message: String,
    /// The flash type, usually one of the `FLASH_TYPE_*` constants. Empty
    /// when none was stored.
    pub kind: String,
}
/// Flash type for a successful action.
pub const FLASH_TYPE_SUCCESS: &str = "success";
/// Flash type for neutral information.
pub const FLASH_TYPE_INFO: &str = "info";
/// Flash type for a warning.
pub const FLASH_TYPE_WARNING: &str = "warning";
/// Flash type for an error.
pub const FLASH_TYPE_ERROR: &str = "error";

/// Replace the pending message on a live session.
pub async fn set_flash(
    pool: &PgPool,
    session_id: Uuid,
    flash_type: &str,
    message: impl Into<String>,
) -> crate::Result<()> {
    let result = sqlx::query(crate::contract::SESSIONS_SET_FLASH)
        .bind(session_id)
        .bind(message.into())
        .bind(flash_type)
        .execute(pool)
        .await?;
    if result.rows_affected() == 0 {
        return Err(sqlx::Error::RowNotFound.into());
    }
    Ok(())
}

/// Consume once across concurrent requests. An empty read leaves activity unchanged.
pub async fn take_flash(pool: &PgPool, session_id: Uuid) -> crate::Result<Option<Flash>> {
    let mut tx = pool.begin().await?;
    let row = sqlx::query_as::<_, (String, Option<String>)>(crate::contract::SESSIONS_LOCK_FLASH)
        .bind(session_id)
        .fetch_optional(&mut *tx)
        .await?;
    if row.is_some() {
        sqlx::query(crate::contract::SESSIONS_CLEAR_FLASH)
            .bind(session_id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(row.map(|(message, kind)| Flash {
        message,
        kind: kind.unwrap_or_default(),
    }))
}

/// The prior session was pruned or already consumed by another request.
#[derive(Debug)]
pub struct StaleSession;
impl std::fmt::Display for StaleSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("session no longer exists")
    }
}
impl std::error::Error for StaleSession {}

pub(super) fn cookie_id<A: AppState>(jar: &CookieJar<A>) -> Option<Uuid> {
    jar.get(SESSION_COOKIE_NAME)?.value().parse().ok()
}

/// Call only after independent CSRF and credential verification. An absent or
/// malformed cookie starts a fresh login. A parsed ID must be consumed once.
pub async fn login<A: AppState>(
    state: &A,
    jar: &CookieJar<A>,
    user_id: Uuid,
) -> crate::Result<CJASession> {
    if user_id.is_nil() {
        return Err(color_eyre::eyre::eyre!("nil user ID"));
    }
    let session = if let Some(id) = cookie_id(jar) {
        let mut tx = state.db().begin().await?;
        let prior = sqlx::query_as::<_, (jiff_sqlx::Timestamp, Option<String>, Option<String>)>(
            crate::contract::SESSIONS_ROTATE_TAKE,
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((created, message, kind)) = prior else {
            tx.rollback().await?;
            return Err(StaleSession.into());
        };
        let new = sqlx::query_as::<_, CJASession>(crate::contract::SESSIONS_ROTATE_INSERT)
            .bind(user_id)
            .bind(created)
            .bind(message)
            .bind(kind)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        new
    } else {
        sqlx::query_as(crate::contract::SESSIONS_LOGIN_FRESH)
            .bind(user_id)
            .fetch_one(state.db())
            .await?
    };
    save_session_cookie(jar, session.session_id);
    Ok(session)
}

/// Verify form CSRF against the live row first. Without a usable cookie
/// this leaves the browser untouched.
pub async fn logout<A: AppState>(state: &A, jar: &CookieJar<A>) -> crate::Result<()> {
    if let Some(id) = cookie_id(jar) {
        sqlx::query(crate::contract::SESSIONS_LOGOUT)
            .bind(id)
            .execute(state.db())
            .await?;
        clear_session_cookie(jar);
    }
    Ok(())
}
