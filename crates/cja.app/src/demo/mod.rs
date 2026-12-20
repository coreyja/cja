pub(crate) mod store;
#[cfg(test)]
mod tests;
use crate::{AppState, templates};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State, rejection::JsonRejection},
    http::{
        HeaderMap, StatusCode,
        header::{
            CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, COOKIE, ORIGIN, RETRY_AFTER,
            SET_COOKIE, X_CONTENT_TYPE_OPTIONS,
        },
    },
    response::{IntoResponse, Response},
};
use cja::server::{
    cookies::Cookie,
    routes::{RouterExt, TypedPath},
};
use cja::{
    color_eyre::{self, eyre::eyre},
    server::error::ApiError,
};
use cja_passkey::{Passkeys, PublicKeyCredential, RegisterPublicKeyCredential, ResidentPolicy};
use serde_json::json;
use store::BrowserSession;
use uuid::Uuid;

pub(crate) struct Demo {
    keys: Passkeys,
    origin: String,
}
impl Demo {
    pub fn from_env() -> cja::Result<Self> {
        let read = |name, default: &str| match std::env::var(name) {
            Err(std::env::VarError::NotPresent) => Ok(default.to_owned()),
            other => other,
        };
        Self::new(
            read("CJA_DEMO_LOCAL", "false")?.parse()?,
            &read("PORT", "3000")?,
        )
    }
    pub(crate) fn origin(&self) -> &str {
        &self.origin
    }
    pub(crate) fn new(local: bool, port: &str) -> cja::Result<Self> {
        let port = port.parse::<std::num::NonZeroU16>()?;
        let (rp, origin) = if local {
            (
                "localhost",
                if port.get() == 80 {
                    "http://localhost".into()
                } else {
                    format!("http://localhost:{port}")
                },
            )
        } else {
            ("cja.app", "https://cja.app".into())
        };
        Ok(Self {
            keys: Passkeys::new(
                rp,
                "CJA passkey demo",
                origin.parse()?,
                ResidentPolicy::Required,
            )?,
            origin,
        })
    }
    fn name(&self) -> &'static str {
        if self.origin.starts_with("https:") {
            "__Host-cja-demo"
        } else {
            "cja-demo-local"
        }
    }
    fn cookie(&self, id: Option<Uuid>) -> String {
        let value = id.map_or_else(|| "; Max-Age=0".into(), |i| i.to_string());
        let secure = if self.origin.starts_with("https:") {
            "; Secure"
        } else {
            ""
        };
        format!(
            "{}={value}; Path=/; HttpOnly; SameSite=Lax{secure}",
            self.name()
        )
    }
    fn id(&self, h: &HeaderMap) -> Option<Uuid> {
        let mut found = None;
        for line in h.get_all(COOKIE) {
            for pair in line.to_str().ok()?.split(';') {
                if let Some((name, _)) = pair.split_once('=')
                    && name.trim() == self.name()
                {
                    if found.is_some() {
                        return None;
                    }
                    found = Some(Cookie::parse(pair.trim()).ok()?.value().parse().ok()?);
                }
            }
        }
        found
    }
}
fn alias(id: Uuid) -> String {
    format!("CJA demo {}", &id.simple().to_string()[..12])
}

#[derive(Debug)]
enum Failure {
    Busy,
    SessionsFull,
    AccountFull,
    Stale,
    Forbidden,
    Bad,
    Large,
    Refused,
    Internal(color_eyre::Report),
}
impl From<sqlx::Error> for Failure {
    fn from(e: sqlx::Error) -> Self {
        Self::Internal(e.into())
    }
}
impl From<cja_passkey::Error> for Failure {
    fn from(e: cja_passkey::Error) -> Self {
        use cja_passkey::Error::{DuplicateCredential, InvalidName, Refused};
        match e {
            Refused | DuplicateCredential => Self::Refused,
            InvalidName => Self::Bad,
            _ => Self::Internal(e.into()),
        }
    }
}
impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let busy = matches!(self, Self::Busy);
        let (status, report) = match self {
            Self::Busy => (StatusCode::TOO_MANY_REQUESTS, eyre!("busy")),
            Self::AccountFull => (StatusCode::TOO_MANY_REQUESTS, eyre!("account_full")),
            Self::SessionsFull => (StatusCode::TOO_MANY_REQUESTS, eyre!("sessions_full")),
            Self::Stale => (StatusCode::UNAUTHORIZED, eyre!("stale")),
            Self::Forbidden => (StatusCode::FORBIDDEN, eyre!("forbidden")),
            Self::Bad => (StatusCode::BAD_REQUEST, eyre!("invalid")),
            Self::Large => (StatusCode::PAYLOAD_TOO_LARGE, eyre!("oversized")),
            Self::Refused => (StatusCode::CONFLICT, eyre!("refused")),
            Self::Internal(report) => (StatusCode::INTERNAL_SERVER_ERROR, report),
        };
        let mut r = ApiError::with_status(status, report).into_response();
        if status == StatusCode::TOO_MANY_REQUESTS {
            r.headers_mut().insert(
                RETRY_AFTER,
                if busy { "60" } else { "300" }.parse().unwrap(),
            );
        }
        r
    }
}

async fn page(_: Page, State(a): State<AppState>, h: HeaderMap) -> Response {
    let session = async {
        if let Some(id) = a.demo.id(&h)
            && let Some(s) = store::load(&a.db, id).await?
        {
            return Ok((s, false));
        }
        store::anonymous(&a.db).await.map(|s| (s, true))
    }
    .await;
    match session {
        Ok((s, new)) => {
            let mut r = templates::passkeys(s.csrf, s.user_id.map(alias)).into_response();
            if new {
                r.headers_mut().insert(
                    SET_COOKIE,
                    a.demo.cookie(Some(s.session_id)).parse().unwrap(),
                );
            }
            r
        }
        Err(e) => {
            let (status, delay) = match e {
                Failure::Busy => (StatusCode::TOO_MANY_REQUESTS, "60"),
                Failure::SessionsFull => (StatusCode::TOO_MANY_REQUESTS, "300"),
                _ => (StatusCode::SERVICE_UNAVAILABLE, "60"),
            };
            (
                status,
                [(RETRY_AFTER, delay)],
                templates::unavailable(delay),
            )
                .into_response()
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(try_from = "serde_json::Value")]
struct Empty;

impl TryFrom<serde_json::Value> for Empty {
    type Error = &'static str;
    fn try_from(value: serde_json::Value) -> Result<Self, Self::Error> {
        if value.as_object().is_some_and(serde_json::Map::is_empty) {
            Ok(Self)
        } else {
            Err("expected an empty object")
        }
    }
}
type Body<T> = Result<Json<T>, JsonRejection>;
async fn validate<T>(
    a: &AppState,
    h: HeaderMap,
    body: Body<T>,
    signed: bool,
) -> Result<(BrowserSession, T), Failure> {
    if h.get_all(ORIGIN).iter().count() != 1
        || h[ORIGIN] != a.demo.origin
        || h.get_all("x-demo-csrf").iter().count() != 1
    {
        return Err(Failure::Forbidden);
    }
    let Json(data) = body.map_err(|e| {
        if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
            Failure::Large
        } else {
            Failure::Bad
        }
    })?;
    let id = a.demo.id(&h).ok_or(Failure::Stale)?;
    let s = store::load(&a.db, id).await?.ok_or(Failure::Stale)?;
    if h["x-demo-csrf"] != s.csrf.to_string() {
        return Err(Failure::Forbidden);
    }
    if s.user_id.is_some() != signed {
        return Err(Failure::Stale);
    }
    Ok((s, data))
}
fn done(a: &AppState, id: Option<Uuid>) -> Response {
    ([(SET_COOKIE, a.demo.cookie(id))], Json(json!({}))).into_response()
}
#[derive(TypedPath)]
#[typed_path("/passkeys")]
pub(crate) struct Page;
#[derive(TypedPath)]
#[typed_path("/passkeys/client.mjs")]
pub(crate) struct Client;
#[derive(TypedPath)]
#[typed_path("/passkeys/demo.mjs")]
pub(crate) struct Module;
#[derive(TypedPath)]
#[typed_path("/passkeys/signup/start")]
pub(crate) struct SignupStart;
#[derive(TypedPath)]
#[typed_path("/passkeys/signup/finish")]
pub(crate) struct SignupFinish;
#[derive(TypedPath)]
#[typed_path("/passkeys/login/start")]
pub(crate) struct LoginStart;
#[derive(TypedPath)]
#[typed_path("/passkeys/login/finish")]
pub(crate) struct LoginFinish;
#[derive(TypedPath)]
#[typed_path("/passkeys/logout")]
pub(crate) struct Logout;
#[derive(TypedPath)]
#[typed_path("/passkeys/delete")]
pub(crate) struct Delete;
pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .typed_get(page)
        .typed_get(client)
        .typed_get(module)
        .typed_post(signup_start)
        .typed_post(signup_finish)
        .typed_post(login_start)
        .typed_post(login_finish)
        .typed_post(logout)
        .typed_post(delete)
        .layer(DefaultBodyLimit::max(65536))
        .layer(axum::middleware::map_response(
            |mut r: Response| async move {
                let h = r.headers_mut();
                h.insert(CACHE_CONTROL, "no-store".parse().unwrap());
                h.insert(X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
                h.insert(
                    CONTENT_SECURITY_POLICY,
                    "frame-ancestors 'none'".parse().unwrap(),
                );
                r
            },
        ))
}
async fn client(_: Client) -> impl IntoResponse {
    ([(CONTENT_TYPE, "text/javascript")], cja_passkey::CLIENT_JS)
}
async fn module(_: Module) -> impl IntoResponse {
    (
        [(CONTENT_TYPE, "text/javascript")],
        include_str!("../../frontend/demo.mjs"),
    )
}

async fn signup_start(
    _: SignupStart,
    State(a): State<AppState>,
    h: HeaderMap,
    b: Body<Empty>,
) -> Result<Response, Failure> {
    let (s, _) = validate(&a, h, b, false).await?;
    store::budget(&a.db, "signup", 20).await?;
    store::check_space(&a.db).await?;
    let id = Uuid::new_v4();
    let name = alias(id);
    Ok(Json(
        a.demo
            .keys
            .start_signup(
                &a.db,
                s.session_id,
                id,
                &name,
                &name,
                serde_json::Value::Null,
            )
            .await?,
    )
    .into_response())
}
async fn signup_finish(
    _: SignupFinish,
    State(a): State<AppState>,
    h: HeaderMap,
    b: Body<RegisterPublicKeyCredential>,
) -> Result<Response, Failure> {
    let (s, response) = validate(&a, h, b, false).await?;
    store::budget(&a.db, "finish", 100).await?;
    let (proof, _) = a
        .demo
        .keys
        .finish_signup(&a.db, s.session_id, response)
        .await?;
    Ok(done(&a, Some(store::commit_signup(&a.db, s, proof).await?)))
}
async fn login_start(
    _: LoginStart,
    State(a): State<AppState>,
    h: HeaderMap,
    b: Body<Empty>,
) -> Result<Response, Failure> {
    let (s, _) = validate(&a, h, b, false).await?;
    store::budget(&a.db, "login", 60).await?;
    Ok(Json(a.demo.keys.start_login(&a.db, s.session_id, false).await?).into_response())
}
async fn login_finish(
    _: LoginFinish,
    State(a): State<AppState>,
    h: HeaderMap,
    b: Body<PublicKeyCredential>,
) -> Result<Response, Failure> {
    let (s, response) = validate(&a, h, b, false).await?;
    store::budget(&a.db, "finish", 100).await?;
    let attempt = a
        .demo
        .keys
        .consume_login(&a.db, s.session_id, response)
        .await?;
    let mut tx = a.db.begin().await?;
    let auth = attempt.verify(&mut tx).await?;
    tx.commit().await?;
    Ok(done(&a, Some(store::login(&a.db, s, auth.user_id).await?)))
}
async fn logout(
    _: Logout,
    State(a): State<AppState>,
    h: HeaderMap,
    b: Body<Empty>,
) -> Result<Response, Failure> {
    let (s, _) = validate(&a, h, b, true).await?;
    store::end(&a.db, s, false).await?;
    Ok(done(&a, None))
}
async fn delete(
    _: Delete,
    State(a): State<AppState>,
    h: HeaderMap,
    b: Body<Empty>,
) -> Result<Response, Failure> {
    let (s, _) = validate(&a, h, b, true).await?;
    store::end(&a.db, s, true).await?;
    Ok(done(&a, None))
}
