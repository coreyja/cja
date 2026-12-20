use super::sessions::{backdate_session, mint_session_cookie};
use axum::{
    Form, Router,
    body::{Body, to_bytes},
    extract::{FromRequestParts, OriginalUri, State},
    http::{Request, StatusCode, Uri},
    routing::{get, post},
};
use cja::server::{
    cookies::{CookieJar, CookieKey},
    csrf::{mint_csrf, verify_csrf},
    session::{CJASession, SESSION_COOKIE_NAME},
    user::{CurrentUser, OptionalUser, SessionUser, safe_return_to},
};
use sqlx::PgPool;
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tower::ServiceExt as _;
use uuid::Uuid;

#[derive(Clone)]
struct ProbeState {
    db: PgPool,
    key: CookieKey,
    effects: Arc<AtomicUsize>,
}
impl cja::app_state::AppState for ProbeState {
    fn version(&self) -> &'static str {
        "test"
    }
    fn db(&self) -> &PgPool {
        &self.db
    }
    fn cookie_key(&self) -> &CookieKey {
        &self.key
    }
}
#[derive(sqlx::FromRow)]
struct TestUser {
    user_id: Uuid,
    name: String,
}
#[async_trait::async_trait]
impl SessionUser for TestUser {
    const LOGIN_PATH: &'static str = "/test-login";
    async fn find_by_id(p: &PgPool, id: Uuid) -> cja::Result<Option<Self>> {
        Ok(
            sqlx::query_as("SELECT user_id,name FROM test_users WHERE user_id=$1")
                .bind(id)
                .fetch_optional(p)
                .await?,
        )
    }
}
async fn setup() -> (ProbeState, cja::testing::test_db::TestDatabaseGuard) {
    let (db, g) = crate::common::db::setup_test_db().await.unwrap();
    sqlx::query("CREATE TABLE test_users(user_id uuid PRIMARY KEY,name text)")
        .execute(&db)
        .await
        .unwrap();
    (
        ProbeState {
            db,
            key: CookieKey::generate(),
            effects: Arc::default(),
        },
        g,
    )
}
async fn seed_user(a: &ProbeState) -> Uuid {
    sqlx::query_scalar("INSERT INTO test_users VALUES(gen_random_uuid(),'Ada') RETURNING user_id")
        .fetch_one(&a.db)
        .await
        .unwrap()
}
async fn login_session(a: &ProbeState, user: Uuid) -> Uuid {
    sqlx::query_scalar("INSERT INTO sessions(user_id) VALUES($1) RETURNING session_id")
        .bind(user)
        .fetch_one(&a.db)
        .await
        .unwrap()
}
async fn private(CurrentUser(u): CurrentUser<TestUser>) -> String {
    assert!(!u.user_id.is_nil());
    u.name
}
async fn optional(OptionalUser(u): OptionalUser<TestUser>) -> String {
    u.map_or_else(|| "anonymous".into(), |u| u.name)
}
async fn form(
    State(a): State<ProbeState>,
    jar: CookieJar<ProbeState>,
    Form(fields): Form<HashMap<String, String>>,
) -> Result<&'static str, StatusCode> {
    let bad = StatusCode::FORBIDDEN;
    let id = jar
        .get(SESSION_COOKIE_NAME)
        .ok_or(bad)?
        .value()
        .parse()
        .map_err(|_| bad)?;
    let row = CJASession::load(&a.db, id).await.unwrap().ok_or(bad)?;
    if !verify_csrf(
        &a.key,
        row.session_id,
        row.user_id,
        fields.get("csrf").ok_or(bad)?,
    ) {
        return Err(bad);
    }
    a.effects.fetch_add(1, Ordering::SeqCst);
    Ok("ok")
}
async fn request(
    a: &ProbeState,
    path: &str,
    id: Option<Uuid>,
    body: Option<String>,
    html: bool,
) -> (u16, String) {
    let app = Router::new()
        .route("/private", get(private).post(private))
        .route("/optional", get(optional))
        .route("/form", post(form))
        .layer(tower_cookies::CookieManagerLayer::new())
        .with_state(a.clone());
    let mut req = if body.is_some() {
        Request::post(path)
    } else {
        Request::get(path)
    };
    if let Some(id) = id {
        req = req.header("cookie", mint_session_cookie(id, &a.key));
    }
    let r = app
        .oneshot(
            req.header(
                "accept",
                if html {
                    "text/html"
                } else {
                    "application/json"
                },
            )
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(body.unwrap_or_default()))
            .unwrap(),
        )
        .await
        .unwrap();
    assert!(!r.headers().contains_key("set-cookie"));
    let status = r.status().as_u16();
    let payload = if status == 303 {
        r.headers()["location"].to_str().unwrap().to_owned()
    } else {
        String::from_utf8(to_bytes(r.into_body(), 4096).await.unwrap().to_vec()).unwrap()
    };
    (status, payload)
}
#[tokio::test]
async fn current_user_redirects_browser_navigation_to_login() {
    let (a, _g) = setup().await;
    for id in [None, Some(Uuid::new_v4())] {
        assert_eq!(
            request(&a, "/private", id, None, true).await,
            (303, "/test-login?return_to=%2Fprivate".into())
        );
    }
    assert_eq!(
        request(&a, "/private?q=a&b=c", None, None, true).await,
        (
            303,
            "/test-login?return_to=%2Fprivate%3Fq%3Da%26b%3Dc".into()
        )
    );
    assert_eq!(
        request(&a, "/private", None, None, false).await,
        (401, String::new())
    );
    assert_eq!(
        request(&a, "/private", None, Some(String::new()), true).await,
        (401, String::new())
    );
}
#[tokio::test]
async fn return_to_is_only_appended_when_safe() {
    let (a, _g) = setup().await;
    for path in [
        "//evil.example/path",
        "/a#b",
        "/\\evil",
        "/\t",
        "https://example.org",
    ] {
        assert!(!safe_return_to(path));
    }
    assert!(safe_return_to(TestUser::LOGIN_PATH) && !TestUser::LOGIN_PATH.contains('?'));
    let (mut parts, ()) = Request::get("/safe")
        .header("accept", "text/html")
        .body(())
        .unwrap()
        .into_parts();
    parts.extensions.insert(tower_cookies::Cookies::default());
    parts
        .extensions
        .insert(OriginalUri(Uri::from_static("//evil.example/path")));
    let Err(r) = CurrentUser::<TestUser>::from_request_parts(&mut parts, &a).await else {
        panic!()
    };
    assert_eq!(r.status(), 303);
    assert_eq!(r.headers()["location"], "/test-login");
}
#[tokio::test]
async fn current_user_rejects_invalid_login_paths_without_redirecting() {
    struct QueryLogin;
    #[async_trait::async_trait]
    impl SessionUser for QueryLogin {
        const LOGIN_PATH: &'static str = "/login?next=/account";
        async fn find_by_id(_: &PgPool, _: Uuid) -> cja::Result<Option<Self>> {
            unreachable!("anonymous request")
        }
    }
    struct ProtocolRelativeLogin;
    #[async_trait::async_trait]
    impl SessionUser for ProtocolRelativeLogin {
        const LOGIN_PATH: &'static str = "//evil.example/login";
        async fn find_by_id(_: &PgPool, _: Uuid) -> cja::Result<Option<Self>> {
            unreachable!("anonymous request")
        }
    }

    async fn check<U: SessionUser>(state: &ProbeState) {
        let (mut parts, ()) = Request::get("/private")
            .header("accept", "text/html")
            .extension(tower_cookies::Cookies::default())
            .body(())
            .unwrap()
            .into_parts();
        let Err(response) = CurrentUser::<U>::from_request_parts(&mut parts, state).await else {
            panic!("anonymous request authenticated");
        };
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!response.headers().contains_key("location"));
    }

    let (state, _guard) = setup().await;
    check::<QueryLogin>(&state).await;
    check::<ProtocolRelativeLogin>(&state).await;
}
#[tokio::test]
async fn optional_user_is_anonymous_without_session_or_user() {
    let (a, _g) = setup().await;
    let id = login_session(&a, seed_user(&a).await).await;
    sqlx::query("DELETE FROM test_users")
        .execute(&a.db)
        .await
        .unwrap();
    for cookie in [
        None,
        Some(CJASession::create(&a.db).await.unwrap().session_id),
        Some(id),
    ] {
        assert_eq!(
            request(&a, "/optional", cookie, None, true).await,
            (200, "anonymous".into())
        );
    }
}
#[tokio::test]
async fn session_activity_is_refreshed_on_authenticated_load() {
    let (a, _g) = setup().await;
    let id = login_session(&a, seed_user(&a).await).await;
    for path in ["/private", "/optional"] {
        backdate_session(&a.db, id, "1 day").await;
        let load = || CJASession::load(&a.db, id);
        let mut prior = load().await.unwrap().unwrap().updated_at;
        for stale in [true, false] {
            assert_eq!(
                request(&a, path, Some(id), None, true).await,
                (200, "Ada".into())
            );
            let now = load().await.unwrap().unwrap().updated_at;
            if stale {
                assert!(now > prior);
            } else {
                assert_eq!(now, prior);
            }
            prior = now;
        }
    }
}
#[tokio::test]
async fn lookup_errors_are_500() {
    let (a, _g) = setup().await;
    let id = login_session(&a, seed_user(&a).await).await;
    for ddl in ["DROP TABLE test_users", "DROP TABLE sessions"] {
        sqlx::query(ddl).execute(&a.db).await.unwrap();
        for path in ["/private", "/optional"] {
            assert_eq!(request(&a, path, Some(id), None, true).await.0, 500);
        }
    }
}
#[tokio::test]
async fn csrf_form_accepts_valid_and_rejects_cross_session_token() {
    let (a, _g) = setup().await;
    let user = seed_user(&a).await;
    let id = login_session(&a, user).await;
    let other = login_session(&a, user).await;
    let submit = |session| {
        request(
            &a,
            "/form",
            Some(id),
            Some(format!("csrf={}", mint_csrf(&a.key, session, Some(user)))),
            false,
        )
    };
    assert_eq!(submit(id).await, (200, "ok".into()));
    assert_eq!(a.effects.load(Ordering::SeqCst), 1);
    assert_eq!(submit(other).await.0, 403);
    assert_eq!(a.effects.load(Ordering::SeqCst), 1);
    sqlx::query("UPDATE sessions SET user_id=$1 WHERE session_id=$2")
        .bind(seed_user(&a).await)
        .bind(id)
        .execute(&a.db)
        .await
        .unwrap();
    assert_eq!(submit(id).await.0, 403);
    assert_eq!(a.effects.load(Ordering::SeqCst), 1);
}
