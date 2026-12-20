//! Browser login example. Ada (11111111-1111-1111-1111-111111111111) stands
//! in for an application user store. The shared demo password only gates this example.
use crate::AppState;
use axum::{
    Form, Router,
    extract::{FromRequestParts, State},
    http::{
        HeaderMap, StatusCode,
        header::{CACHE_CONTROL, ORIGIN},
        request::Parts,
    },
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use cja::server::{
    cookies::CookieJar,
    csrf::{mint_csrf, verify_csrf},
    error::ServerError,
    session::{self, CJASession, SESSION_COOKIE_NAME, Session},
    user::{CurrentUser, OptionalUser, SessionUser},
};
use maud::html;
use uuid::Uuid;

const DEMO_USER_ID: Uuid = Uuid::from_bytes([0x11; 16]);
const LOGIN: &str = "/example/login";
const ACCOUNT: &str = "/example/account";

#[derive(sqlx::FromRow)]
struct AppUser {
    user_id: Uuid,
    name: String,
}
#[async_trait::async_trait]
impl SessionUser for AppUser {
    const LOGIN_PATH: &'static str = LOGIN;
    async fn find_by_id(pool: &sqlx::PgPool, id: Uuid) -> cja::Result<Option<Self>> {
        Ok(
            sqlx::query_as("SELECT user_id, name FROM example_users WHERE user_id = $1")
                .bind(id)
                .fetch_optional(pool)
                .await?,
        )
    }
}

pub(crate) fn password(origin: &str, configured: Option<String>) -> Option<String> {
    configured.filter(|v| !v.trim().is_empty()).or_else(|| {
        origin
            .starts_with("http://localhost")
            .then(|| "local-ada-only".into())
    })
}
struct Enabled;
impl FromRequestParts<AppState> for Enabled {
    type Rejection = (StatusCode, &'static str);
    fn from_request_parts(
        _: &mut Parts,
        state: &AppState,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        std::future::ready(
            state
                .example_password
                .as_ref()
                .map(|_| Self)
                .ok_or((StatusCode::SERVICE_UNAVAILABLE, "Example login disabled")),
        )
    }
}
pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route(LOGIN, get(login_page).post(login))
        .route(ACCOUNT, get(account))
        .route("/example/logout", post(logout))
}

async fn login_page(
    _: Enabled,
    State(a): State<AppState>,
    OptionalUser(user): OptionalUser<AppUser>,
    request: axum::extract::Request,
) -> Result<Response, StatusCode> {
    if user.is_some() {
        return Ok(Redirect::to(ACCOUNT).into_response());
    }
    let (mut parts, _) = request.into_parts();
    let Session(row) = Session::<CJASession>::from_request_parts(&mut parts, &a).await?;
    let csrf = mint_csrf(&a.cookie_key, row.session_id, row.user_id);
    Ok((
        [(CACHE_CONTROL, "no-store")],
        html! {
        h1{"Example login"}
        form method="post" action=(LOGIN){
        label{"Name" input name="name" required;}
        label{"Password" input name="password" type="password" required;}
        input type="hidden" name="csrf" value=(csrf);
        button{"Sign in"}
        }
        },
    )
        .into_response())
}

#[derive(serde::Deserialize)]
struct Credentials {
    name: Option<String>,
    password: Option<String>,
    csrf: Option<String>,
}
fn cookie_id(jar: &CookieJar<AppState>) -> Option<Uuid> {
    jar.get(SESSION_COOKIE_NAME)?.value().parse().ok()
}
fn rejected() -> Response {
    (
        StatusCode::FORBIDDEN,
        html! {a href=(LOGIN){"Try signing in again"}},
    )
        .into_response()
}

async fn login(
    _: Enabled,
    State(a): State<AppState>,
    headers: HeaderMap,
    jar: CookieJar<AppState>,
    Form(form): Form<Credentials>,
) -> Result<Response, ServerError> {
    if headers.get_all(ORIGIN).iter().count() != 1 || headers[ORIGIN] != a.demo.origin() {
        return Ok(rejected());
    }
    let Some(id) = cookie_id(&jar) else {
        return Ok(rejected());
    };
    let Some(row) = CJASession::load(&a.db, id).await? else {
        return Ok(rejected());
    };
    if !verify_csrf(
        &a.cookie_key,
        id,
        row.user_id,
        form.csrf.as_deref().unwrap_or_default(),
    ) {
        return Ok(rejected());
    }
    let user = AppUser::find_by_id(&a.db, DEMO_USER_ID)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    if form.name.as_ref() != Some(&user.name) || form.password != a.example_password {
        return Ok(rejected());
    }
    let new = match session::login(&a, &jar, DEMO_USER_ID).await {
        Ok(row) => row,
        Err(e) if e.downcast_ref::<session::StaleSession>().is_some() => return Ok(rejected()),
        Err(e) => return Err(e.into()),
    };
    session::set_flash(
        &a.db,
        new.session_id,
        session::FLASH_TYPE_SUCCESS,
        format!("Signed in as {}", user.name),
    )
    .await?;
    Ok(Redirect::to(ACCOUNT).into_response())
}

async fn account(
    State(a): State<AppState>,
    CurrentUser(user): CurrentUser<AppUser>,
    jar: CookieJar<AppState>,
) -> Result<Response, ServerError> {
    let id = cookie_id(&jar).ok_or(sqlx::Error::RowNotFound)?;
    let flash = session::take_flash(&a.db, id).await?;
    let csrf = mint_csrf(&a.cookie_key, id, Some(user.user_id));
    Ok((
        [(CACHE_CONTROL, "no-store")],
        html! {
        h1{"Hello, "(user.name)}
        @if let Some(f)=flash{p role="status"{(f.message)}}
        form method="post" action="/example/logout"{
        input type="hidden" name="csrf" value=(csrf);
        button{"Sign out"}
        }
        },
    )
        .into_response())
}
#[derive(serde::Deserialize)]
struct Logout {
    csrf: Option<String>,
}
async fn logout(
    State(a): State<AppState>,
    jar: CookieJar<AppState>,
    Form(form): Form<Logout>,
) -> Result<Response, ServerError> {
    let redirect = Redirect::to(LOGIN).into_response();
    let Some(id) = cookie_id(&jar) else {
        return Ok(redirect);
    };
    let Some(row) = CJASession::load(&a.db, id).await? else {
        return Ok(redirect);
    };
    if !verify_csrf(
        &a.cookie_key,
        id,
        row.user_id,
        form.csrf.as_deref().unwrap_or_default(),
    ) {
        return Ok(rejected());
    }
    session::logout(&a, &jar).await?;
    Ok(redirect)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use cja::server::cookies::CookieKey;
    use scraper::{ElementRef, Html, Selector};
    use sqlx::PgPool;
    use tower::ServiceExt as _;
    const LOCAL: &str = "http://localhost:3000";
    const GOOD: &str = "name=Ada&password=fixture-password";

    #[test]
    fn settings() {
        for value in [None, Some("  ".to_owned())] {
            assert_eq!(password("https://cja.app", value.clone()), None);
            assert_eq!(password(LOCAL, value).as_deref(), Some("local-ada-only"));
        }
        for origin in [LOCAL, "https://cja.app"] {
            assert_eq!(
                password(origin, Some(" override ".into())).as_deref(),
                Some(" override ")
            );
        }
    }
    struct Site {
        app: Router,
        key: CookieKey,
    }
    struct Page {
        status: u16,
        headers: HeaderMap,
        body: String,
    }
    struct PostForm {
        action: String,
        body: String,
    }
    fn one<'a>(parent: ElementRef<'a>, selector: &str) -> ElementRef<'a> {
        let query = Selector::parse(selector).unwrap();
        let mut matches = parent.select(&query);
        let element = matches
            .next()
            .unwrap_or_else(|| panic!("missing {selector}"));
        assert!(matches.next().is_none(), "duplicate {selector}");
        element
    }
    impl Page {
        fn redirect(&self, path: &str) {
            assert_eq!(self.status, 303);
            assert_eq!(self.headers["location"], path);
        }
        fn unchanged(&self, status: u16) {
            assert_eq!(self.status, status);
            assert!(!self.headers.contains_key("set-cookie"));
        }
        fn post_form(&self, expected_action: &str) -> PostForm {
            let document = Html::parse_fragment(&self.body);
            let form = one(document.root_element(), "form");
            assert_eq!(form.attr("method"), Some("post"));
            let action = form.attr("action").expect("missing form action");
            assert_eq!(action, expected_action);

            let input = |name: &str, kind: &str| {
                let field = one(form, &format!("input[name={name}]"));
                assert_eq!(field.attr("type").unwrap_or("text"), kind, "{name}");
                assert!(field.attr("disabled").is_none(), "{name} is disabled");
                field
            };
            let token = input("csrf", "hidden")
                .attr("value")
                .expect("missing CSRF token");
            let body = if action == "/example/login" {
                input("name", "text");
                input("password", "password");
                format!("{GOOD}&csrf={token}")
            } else {
                format!("csrf={token}")
            };
            PostForm {
                action: action.to_owned(),
                body,
            }
        }
    }
    async fn rows(p: &PgPool) -> Vec<String> {
        sqlx::query_scalar("SELECT row_to_json(s)::text FROM sessions s ORDER BY session_id")
            .fetch_all(p)
            .await
            .unwrap()
    }
    impl Site {
        async fn new(p: &PgPool, enabled: bool) -> Self {
            cja::db::migrate_all(p, &sqlx::migrate!()).await.unwrap();
            let key = CookieKey::generate();
            let app = crate::routes::router(AppState {
                db: p.clone(),
                cookie_key: key.clone(),
                demo: crate::demo::Demo::new(true, "3000").unwrap().into(),
                example_password: enabled.then(|| "fixture-password".into()),
                heartbeat_schedule: crate::heartbeat::schedule(
                    &crate::heartbeat::cron_registry().unwrap(),
                ),
                error_detail: false,
            })
            .unwrap()
            .layer(tower_cookies::CookieManagerLayer::new());
            Self { app, key }
        }
        async fn send(
            &self,
            path: &str,
            cookie: &str,
            form: Option<&str>,
            origins: &[&str],
        ) -> Page {
            let mut req = if form.is_some() {
                Request::post(path)
            } else {
                Request::get(path)
            };
            for origin in origins {
                req = req.header(ORIGIN, *origin);
            }
            if !cookie.is_empty() {
                req = req.header("cookie", cookie);
            }
            let r = self
                .app
                .clone()
                .oneshot(
                    req.header("accept", "text/html")
                        .header("content-type", "application/x-www-form-urlencoded")
                        .body(Body::from(form.unwrap_or_default().to_owned()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let (parts, body) = r.into_parts();
            Page {
                status: parts.status.as_u16(),
                headers: parts.headers,
                body: String::from_utf8(to_bytes(body, 65536).await.unwrap().to_vec()).unwrap(),
            }
        }
        fn issued(&self, r: &Page) -> (String, Uuid) {
            let value = r.headers["set-cookie"].to_str().unwrap();
            let mut jar = tower_cookies::cookie::CookieJar::new();
            jar.add_original(tower_cookies::Cookie::parse(value.to_owned()).unwrap());
            let id = jar
                .private(&self.key)
                .get(SESSION_COOKIE_NAME)
                .unwrap()
                .value()
                .parse()
                .unwrap();
            (value.split(';').next().unwrap().into(), id)
        }
        async fn start(&self, old: &str) -> (String, Uuid, PostForm) {
            let r = self.send(LOGIN, old, None, &[]).await;
            assert_eq!(r.status, 200);
            assert_eq!(r.headers[CACHE_CONTROL], "no-store");
            let (c, id) = self.issued(&r);
            (c, id, r.post_form("/example/login"))
        }
        async fn sign_in(&self, p: &PgPool, old: &str) -> (String, Uuid) {
            let (c, id, form) = self.start(old).await;
            assert_eq!(
                CJASession::load(p, id).await.unwrap().unwrap().user_id,
                None
            );
            let r = self
                .send(&form.action, &c, Some(&form.body), &[LOCAL])
                .await;
            r.redirect(ACCOUNT);
            let (next, new) = self.issued(&r);
            assert_ne!(id, new);
            assert!(CJASession::load(p, id).await.unwrap().is_none());
            assert_eq!(
                CJASession::load(p, new).await.unwrap().unwrap().user_id,
                Some(DEMO_USER_ID)
            );
            (next, new)
        }
    }
    #[sqlx::test(migrations = false)]
    async fn login_rejects_untrusted_forms(p: PgPool) {
        let s = Site::new(&p, true).await;
        let (c, _, PostForm { action, body: form }) = s.start("").await;
        let (_, _, other) = s.start("").await;
        let before = rows(&p).await;
        for (cookie, data, origins) in [
            (c.as_str(), form.clone(), vec![]),
            (&c, form.clone(), vec!["https://foreign.example"]),
            (&c, form.clone(), vec![LOCAL, LOCAL]),
            ("", form.clone(), vec![LOCAL]),
            ("__Host-session_id=broken", form.clone(), vec![LOCAL]),
            (&c, GOOD.into(), vec![LOCAL]),
            (&c, format!("{GOOD}&csrf=wrong"), vec![LOCAL]),
            (&c, other.body, vec![LOCAL]),
            (&c, form.replace("Ada", "Bob"), vec![LOCAL]),
            (&c, form.replace("fixture-password", "wrong"), vec![LOCAL]),
        ] {
            let r = s.send(&action, cookie, Some(&data), &origins).await;
            r.unchanged(403);
            assert!(r.body.contains("href=\"/example/login\""));
            assert_eq!(rows(&p).await, before);
        }
    }
    #[sqlx::test(migrations = false)]
    async fn pruned_login_recovers_on_get(p: PgPool) {
        let s = Site::new(&p, true).await;
        let (c, old, form) = s.start("").await;
        sqlx::query("DELETE FROM sessions")
            .execute(&p)
            .await
            .unwrap();
        let r = s.send(&form.action, &c, Some(&form.body), &[LOCAL]).await;
        r.unchanged(403);
        assert!(r.body.contains("href=\"/example/login\""));
        assert_eq!(rows(&p).await, Vec::<String>::new());
        let (_, id) = s.sign_in(&p, &c).await;
        assert_ne!(id, old);
    }
    #[sqlx::test(migrations = false)]
    async fn login_disabled_without_configuration(p: PgPool) {
        let s = Site::new(&p, false).await;
        for form in [None, Some(GOOD)] {
            let r = s.send(LOGIN, "", form, &[LOCAL]).await;
            r.unchanged(503);
            assert!(r.body.contains("disabled"));
            assert_eq!(rows(&p).await, Vec::<String>::new());
        }
    }
    #[sqlx::test(migrations = false)]
    async fn login_database_error_is_500(p: PgPool) {
        let s = Site::new(&p, true).await;
        let (c, _, form) = s.start("").await;
        let before = rows(&p).await;
        sqlx::query("ALTER TABLE sessions ADD CHECK(user_id IS NULL)")
            .execute(&p)
            .await
            .unwrap();
        s.send(&form.action, &c, Some(&form.body), &[LOCAL])
            .await
            .unchanged(500);
        assert_eq!(rows(&p).await, before);
    }
    #[sqlx::test(migrations = false)]
    async fn account_page_redirects_anonymous_to_login(p: PgPool) {
        let s = Site::new(&p, true).await;
        let r = s.send(ACCOUNT, "", None, &[]).await;
        r.redirect("/example/login?return_to=%2Fexample%2Faccount");
        r.unchanged(303);
        assert_eq!(rows(&p).await, Vec::<String>::new());
    }
    #[sqlx::test(migrations = false)]
    async fn login_flow_and_flash_consumption(p: PgPool) {
        let s = Site::new(&p, true).await;
        let (c, _) = s.sign_in(&p, "").await;
        s.send(LOGIN, &c, None, &[]).await.redirect(ACCOUNT);
        for first in [true, false] {
            let r = s.send(ACCOUNT, &c, None, &[]).await;
            assert_eq!(r.status, 200);
            assert!(r.body.contains("Hello, Ada"));
            assert_eq!(r.body.contains("Signed in as Ada"), first);
            assert_eq!(r.body.contains("role=\"status\""), first);
        }
    }
    #[sqlx::test(migrations = false)]
    async fn logout_is_csrf_checked_and_deletes_row(p: PgPool) {
        let s = Site::new(&p, true).await;
        let (c, id) = s.sign_in(&p, "").await;
        let page = s.send(ACCOUNT, &c, None, &[]).await;
        assert_eq!(page.status, 200);
        let form = page.post_form("/example/logout");
        let before = rows(&p).await;
        let bad = mint_csrf(&s.key, Uuid::new_v4(), Some(DEMO_USER_ID));
        s.send(&form.action, &c, Some(&format!("csrf={bad}")), &[])
            .await
            .unchanged(403);
        assert_eq!(before, rows(&p).await);
        let r = s.send(&form.action, &c, Some(&form.body), &[]).await;
        r.redirect(LOGIN);
        assert!(
            r.headers["set-cookie"]
                .to_str()
                .unwrap()
                .contains("Expires=Thu, 01 Jan 1970")
        );
        assert!(CJASession::load(&p, id).await.unwrap().is_none());
    }
    #[sqlx::test(migrations = false)]
    async fn logout_with_pruned_session_writes_nothing(p: PgPool) {
        let s = Site::new(&p, true).await;
        let (c, id) = s.sign_in(&p, "").await;
        let page = s.send(ACCOUNT, &c, None, &[]).await;
        assert_eq!(page.status, 200);
        let form = page.post_form("/example/logout");

        let (_, other_id) = s.sign_in(&p, "").await;
        assert_ne!(id, other_id);
        let deleted = sqlx::query("DELETE FROM sessions WHERE session_id = $1")
            .bind(id)
            .execute(&p)
            .await
            .unwrap();
        assert_eq!(deleted.rows_affected(), 1);
        let before = rows(&p).await;
        assert_eq!(before.len(), 1);

        let r = s.send(&form.action, &c, Some(&form.body), &[]).await;
        r.redirect(LOGIN);
        r.unchanged(303);
        assert_eq!(rows(&p).await, before);
    }
    #[sqlx::test(migrations = false)]
    async fn logout_without_cookie_writes_nothing(p: PgPool) {
        let s = Site::new(&p, true).await;
        s.start("").await;
        let before = rows(&p).await;
        let r = s.send("/example/logout", "", Some(""), &[]).await;
        r.redirect(LOGIN);
        r.unchanged(303);
        assert_eq!(rows(&p).await, before);
    }
}
