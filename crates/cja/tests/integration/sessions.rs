use cja::server::session::{
    ACTIVITY_REFRESH_MIN_INTERVAL, AppSession, CJASession, SESSION_COOKIE_NAME, Session,
};
use sqlx::{PgPool, Row};
use uuid::Uuid;

/// Mint a private `__Host-session_id` cookie exactly as the server writes
/// it, mirroring cja-passport tests' `make_session_cookie`.
pub(super) fn mint_session_cookie(
    session_id: Uuid,
    key: &cja::server::cookies::CookieKey,
) -> String {
    let key = key.0.clone();
    let mut jar = tower_cookies::cookie::CookieJar::new();
    jar.private_mut(&key)
        .add(tower_cookies::cookie::Cookie::new(
            SESSION_COOKIE_NAME,
            session_id.to_string(),
        ));
    jar.get(SESSION_COOKIE_NAME).unwrap().to_string()
}

/// Minimal `AppState` for probe routers: pool + generated cookie key.
#[derive(Clone)]
struct CookieProbeState {
    db: sqlx::PgPool,
    cookie_key: cja::server::cookies::CookieKey,
}
impl cja::app_state::AppState for CookieProbeState {
    fn version(&self) -> &'static str {
        "test"
    }
    fn db(&self) -> &sqlx::PgPool {
        &self.db
    }
    fn cookie_key(&self) -> &cja::server::cookies::CookieKey {
        &self.cookie_key
    }
}

async fn probe(Session(_session): Session<TestSession>) -> &'static str {
    "ok"
}

fn probe_router(state: CookieProbeState) -> axum::Router {
    axum::Router::new()
        .route("/probe", axum::routing::get(probe))
        .layer(tower_cookies::CookieManagerLayer::new())
        .with_state(state)
}

#[derive(Clone, Debug)]
struct TestSession {
    inner: CJASession,
    #[allow(dead_code)]
    user_id: Option<i32>,
}

#[async_trait::async_trait]
impl AppSession for TestSession {
    async fn from_db(pool: &PgPool, session_id: Uuid) -> cja::Result<Option<Self>> {
        let row = sqlx::query(
            "SELECT session_id, user_id, created_at, updated_at FROM sessions WHERE session_id = $1",
        )
        .bind(session_id)
        .fetch_optional(pool)
        .await?;

        Ok(row.map(|row| Self {
            inner: CJASession {
                session_id: row.get("session_id"),
                user_id: row.get("user_id"),
                created_at: row.get::<jiff_sqlx::Timestamp, _>("created_at").to_jiff(),
                updated_at: row.get::<jiff_sqlx::Timestamp, _>("updated_at").to_jiff(),
            },
            user_id: None,
        }))
    }

    async fn create(pool: &PgPool) -> cja::Result<Self> {
        let row = sqlx::query(
            "INSERT INTO sessions DEFAULT VALUES RETURNING session_id, user_id, created_at, updated_at",
        )
        .fetch_one(pool)
        .await?;

        Ok(Self {
            inner: CJASession {
                session_id: row.get("session_id"),
                user_id: row.get("user_id"),
                created_at: row.get::<jiff_sqlx::Timestamp, _>("created_at").to_jiff(),
                updated_at: row.get::<jiff_sqlx::Timestamp, _>("updated_at").to_jiff(),
            },
            user_id: None,
        })
    }

    fn from_inner(inner: CJASession) -> Self {
        Self {
            inner,
            user_id: None,
        }
    }

    fn inner(&self) -> &CJASession {
        &self.inner
    }
}

#[tokio::test]
async fn test_session_creation() {
    let (pool, _guard) = crate::common::db::setup_test_db().await.unwrap();

    let session = TestSession::create(&pool).await.unwrap();
    assert_ne!(session.inner.session_id, Uuid::nil());

    // Verify session was persisted
    let loaded = TestSession::from_db(&pool, session.inner.session_id)
        .await
        .unwrap()
        .expect("session row exists");
    assert_eq!(loaded.inner.session_id, session.inner.session_id);
}

#[tokio::test]
async fn test_session_lifecycle() {
    let (pool, _guard) = crate::common::db::setup_test_db().await.unwrap();

    // Create session
    let session = TestSession::create(&pool).await.unwrap();
    let session_id = session.inner.session_id;

    // Load it back
    let loaded = TestSession::from_db(&pool, session_id)
        .await
        .unwrap()
        .expect("session row exists");
    assert_eq!(loaded.inner.session_id, session_id);
    assert_eq!(loaded.inner.created_at, session.inner.created_at);

    // Update timestamp
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    sqlx::query("UPDATE sessions SET updated_at = NOW() WHERE session_id = $1")
        .bind(session_id)
        .execute(&pool)
        .await
        .unwrap();

    // Load again and verify update
    let updated = TestSession::from_db(&pool, session_id)
        .await
        .unwrap()
        .expect("session row exists");
    assert!(updated.inner.updated_at > loaded.inner.updated_at);
}

#[tokio::test]
async fn test_session_not_found() {
    let (pool, _guard) = crate::common::db::setup_test_db().await.unwrap();

    let random_id = Uuid::new_v4();
    let result = TestSession::from_db(&pool, random_id).await;

    // A missing row is `Ok(None)`, never an `Err`: the extractor creates a
    // fresh session on `None` and 500s only on genuine load failures.
    assert!(result.unwrap().is_none());
}

#[tokio::test]
async fn test_concurrent_session_creation() {
    let (pool, _guard) = crate::common::db::setup_test_db().await.unwrap();

    let mut handles = vec![];

    for _ in 0..10 {
        let pool_clone = pool.clone();
        let handle = tokio::spawn(async move { TestSession::create(&pool_clone).await });
        handles.push(handle);
    }

    let mut session_ids = std::collections::HashSet::new();
    for handle in handles {
        let session = handle.await.unwrap().unwrap();
        session_ids.insert(session.inner.session_id);
    }

    // All sessions should have unique IDs
    assert_eq!(session_ids.len(), 10);
}

#[tokio::test]
async fn session_cookie_is_host_prefixed_lax_and_private() {
    let (pool, _guard) = crate::common::db::setup_test_db().await.unwrap();

    let state = CookieProbeState {
        db: pool,
        cookie_key: cja::server::cookies::CookieKey::generate(),
    };
    let app = probe_router(state.clone());

    use tower::ServiceExt as _;
    let response = app
        .oneshot(
            http::Request::builder()
                .uri("/probe")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let set_cookie = response.headers()[http::header::SET_COOKIE]
        .to_str()
        .unwrap();
    assert!(
        set_cookie.starts_with("__Host-session_id="),
        "got: {set_cookie}"
    );
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("Secure"));
    assert!(set_cookie.contains("Path=/"));
    assert!(set_cookie.contains("SameSite=Lax"));

    // The cookie value must actually be private: the raw (ciphertext) value
    // must not parse as a UUID, must decrypt with the state key to a UUID,
    // and that UUID must exist in `sessions`.
    let raw_value = set_cookie
        .strip_prefix("__Host-session_id=")
        .and_then(|rest| rest.split(';').next())
        .expect("cookie value");
    assert!(
        Uuid::parse_str(raw_value).is_err(),
        "cookie value is plaintext: {raw_value}"
    );
    let mut jar = tower_cookies::cookie::CookieJar::new();
    jar.add_original(tower_cookies::cookie::Cookie::parse(set_cookie.to_owned()).unwrap());
    let decrypted = jar
        .private(&state.cookie_key.0)
        .get(SESSION_COOKIE_NAME)
        .expect("cookie must decrypt with the state key");
    let session_id =
        Uuid::parse_str(decrypted.value()).expect("decrypted cookie value must be a UUID");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM sessions WHERE session_id = $1")
        .bind(session_id)
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(rows, 1, "decrypted session id must exist in sessions");
}

// -------- DEV-2192: from_db error semantics --------

/// A session whose DB load always fails (pool outage / decode error shape).
#[derive(Clone, Debug)]
struct ErroringSession {
    inner: CJASession,
}

#[async_trait::async_trait]
impl AppSession for ErroringSession {
    async fn from_db(_pool: &PgPool, _session_id: Uuid) -> cja::Result<Option<Self>> {
        Err(color_eyre::eyre::eyre!("injected from_db failure"))
    }

    async fn create(pool: &PgPool) -> cja::Result<Self> {
        Ok(Self {
            inner: CJASession::create(pool).await?,
        })
    }

    fn from_inner(inner: CJASession) -> Self {
        Self { inner }
    }

    fn inner(&self) -> &CJASession {
        &self.inner
    }
}

#[tokio::test]
async fn from_db_error_returns_500_and_leaves_cookie_unchanged() {
    let (pool, _guard) = crate::common::db::setup_test_db().await.unwrap();

    let state = CookieProbeState {
        db: pool,
        cookie_key: cja::server::cookies::CookieKey::generate(),
    };
    // `CookieManagerLayer` is load-bearing: without it the extractor
    // rejects (empty 500) before the handler runs, which would false-green
    // this test.
    let app = axum::Router::new()
        .route(
            "/probe",
            axum::routing::get(|Session(_session): Session<ErroringSession>| async { "ok" }),
        )
        .layer(tower_cookies::CookieManagerLayer::new())
        .with_state(state.clone());

    // Any well-formed cookie UUID: a real outage fails every session load,
    // so always-Err is the faithful injection.
    let cookie = mint_session_cookie(Uuid::new_v4(), &state.cookie_key);

    use tower::ServiceExt as _;
    let response = app
        .oneshot(
            http::Request::builder()
                .uri("/probe")
                .header(http::header::COOKIE, cookie)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 500);
    assert!(
        !response.headers().contains_key(http::header::SET_COOKIE),
        "a failed load must not mint an anonymous session over the cookie: {:?}",
        response.headers().get(http::header::SET_COOKIE)
    );
}

#[tokio::test]
async fn missing_session_row_creates_new_session() {
    let (pool, _guard) = crate::common::db::setup_test_db().await.unwrap();

    let state = CookieProbeState {
        db: pool.clone(),
        cookie_key: cja::server::cookies::CookieKey::generate(),
    };
    let app = probe_router(state.clone());

    let sent_id = Uuid::new_v4();
    let cookie = mint_session_cookie(sent_id, &state.cookie_key);

    use tower::ServiceExt as _;
    let response = app
        .oneshot(
            http::Request::builder()
                .uri("/probe")
                .header(http::header::COOKIE, cookie)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);

    // Control for from_db_error_returns_500: the Ok(None) path succeeds and
    // mints a NEW session cookie (different id), and that id exists.
    let raw = response
        .headers()
        .get(http::header::SET_COOKIE)
        .expect("Ok(None) must mint a new session cookie")
        .to_str()
        .unwrap();
    let mut jar = tower_cookies::cookie::CookieJar::new();
    jar.add_original(tower_cookies::cookie::Cookie::parse(raw.to_owned()).unwrap());
    let decrypted = jar
        .private(&state.cookie_key.0)
        .get(SESSION_COOKIE_NAME)
        .expect("new cookie must decrypt");
    let new_id = Uuid::parse_str(decrypted.value()).expect("must be a UUID");
    assert_ne!(new_id, sent_id);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM sessions WHERE session_id = $1")
        .bind(new_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 1);
}

// -------- DEV-2192: prune --------

/// Backdate `session_id` by `interval`, disabling the `update_sessions_updated_at`
/// trigger around the UPDATE (the trigger re-stamps every UPDATE).
pub(super) async fn backdate_session(pool: &PgPool, session_id: Uuid, interval: &str) {
    sqlx::query("ALTER TABLE sessions DISABLE TRIGGER update_sessions_updated_at")
        .execute(pool)
        .await
        .unwrap();
    let result = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE sessions SET updated_at = now() - interval '{interval}' WHERE session_id = $1"
    )))
    .bind(session_id)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(result.rows_affected(), 1, "backdate must hit its row");
    sqlx::query("ALTER TABLE sessions ENABLE TRIGGER update_sessions_updated_at")
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn prune_deletes_only_idle_sessions() {
    let (pool, _guard) = crate::common::db::setup_test_db().await.unwrap();

    let fresh = TestSession::create(&pool).await.unwrap();
    let idle = TestSession::create(&pool).await.unwrap();
    backdate_session(&pool, idle.inner.session_id, "40 days").await;

    let deleted = cja::server::session::prune(&pool, std::time::Duration::from_hours(30 * 24))
        .await
        .unwrap();
    assert_eq!(deleted, 1);

    let idle_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM sessions WHERE session_id = $1")
        .bind(idle.inner.session_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(idle_rows, 0, "idle session must be pruned");
    let fresh_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM sessions WHERE session_id = $1")
        .bind(fresh.inner.session_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(fresh_rows, 1, "fresh session must survive");
}

#[tokio::test]
async fn prune_rejects_idle_below_twice_refresh_interval() {
    let (pool, _guard) = crate::common::db::setup_test_db().await.unwrap();

    let just_below = (ACTIVITY_REFRESH_MIN_INTERVAL * 2)
        .checked_sub(std::time::Duration::from_secs(1))
        .unwrap();
    let result = cja::server::session::prune(&pool, just_below).await;
    assert!(result.is_err(), "prune(idle just below 2x) must refuse");
    let result = cja::server::session::prune(&pool, ACTIVITY_REFRESH_MIN_INTERVAL).await;
    assert!(result.is_err(), "prune(idle == interval) must refuse");
    let result = cja::server::session::prune(&pool, ACTIVITY_REFRESH_MIN_INTERVAL * 2).await;
    assert!(result.is_ok(), "prune(idle == 2x) must run");
}

// -------- DEV-2192: throttled activity refresh --------

#[tokio::test]
async fn stale_session_updated_at_is_refreshed_after_request() {
    let (pool, _guard) = crate::common::db::setup_test_db().await.unwrap();

    let session = TestSession::create(&pool).await.unwrap();
    backdate_session(&pool, session.inner.session_id, "2 hours").await;

    let state = CookieProbeState {
        db: pool.clone(),
        cookie_key: cja::server::cookies::CookieKey::generate(),
    };
    let app = probe_router(state.clone());
    let cookie = mint_session_cookie(session.inner.session_id, &state.cookie_key);

    use tower::ServiceExt as _;
    let response = app
        .oneshot(
            http::Request::builder()
                .uri("/probe")
                .header(http::header::COOKIE, cookie)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);

    let updated_at: jiff::Timestamp = sqlx::query_scalar::<_, jiff_sqlx::Timestamp>(
        "SELECT updated_at FROM sessions WHERE session_id = $1",
    )
    .bind(session.inner.session_id)
    .fetch_one(&pool)
    .await
    .unwrap()
    .to_jiff();
    assert!(
        updated_at > jiff::Timestamp::now() - jiff::SignedDuration::from_mins(1),
        "stale session must have been refreshed, got {updated_at}"
    );
}

/// Pass-by-design (mutation evidence): a fresh session's `updated_at` is
/// byte-identical after a request — the throttle means no UPDATE ran at all.
#[tokio::test]
async fn fresh_session_updated_at_is_not_touched_by_request() {
    let (pool, _guard) = crate::common::db::setup_test_db().await.unwrap();

    let session = TestSession::create(&pool).await.unwrap();
    backdate_session(&pool, session.inner.session_id, "10 minutes").await;
    let before: jiff::Timestamp = sqlx::query_scalar::<_, jiff_sqlx::Timestamp>(
        "SELECT updated_at FROM sessions WHERE session_id = $1",
    )
    .bind(session.inner.session_id)
    .fetch_one(&pool)
    .await
    .unwrap()
    .to_jiff();

    let state = CookieProbeState {
        db: pool.clone(),
        cookie_key: cja::server::cookies::CookieKey::generate(),
    };
    let app = probe_router(state.clone());
    let cookie = mint_session_cookie(session.inner.session_id, &state.cookie_key);

    use tower::ServiceExt as _;
    let response = app
        .oneshot(
            http::Request::builder()
                .uri("/probe")
                .header(http::header::COOKIE, cookie)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);

    let after: jiff::Timestamp = sqlx::query_scalar::<_, jiff_sqlx::Timestamp>(
        "SELECT updated_at FROM sessions WHERE session_id = $1",
    )
    .bind(session.inner.session_id)
    .fetch_one(&pool)
    .await
    .unwrap()
    .to_jiff();
    assert_eq!(
        before, after,
        "no UPDATE may run for a session refreshed within the interval"
    );
}

/// Pass-by-design (mutation evidence): a failing activity refresh is logged
/// and swallowed — the request still succeeds.
#[tokio::test]
async fn failed_activity_refresh_does_not_fail_the_request() {
    let (pool, _guard) = crate::common::db::setup_test_db().await.unwrap();

    let session = TestSession::create(&pool).await.unwrap();
    backdate_session(&pool, session.inner.session_id, "2 hours").await;

    sqlx::query(
        "CREATE FUNCTION cja_2192_block_updates() RETURNS trigger AS \
         $$ BEGIN RAISE EXCEPTION 'injected update failure'; END $$ LANGUAGE plpgsql",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER cja_2192_block_updates_trigger \
         BEFORE UPDATE ON sessions FOR EACH ROW \
         EXECUTE FUNCTION cja_2192_block_updates()",
    )
    .execute(&pool)
    .await
    .unwrap();

    let state = CookieProbeState {
        db: pool.clone(),
        cookie_key: cja::server::cookies::CookieKey::generate(),
    };
    let app = probe_router(state.clone());
    let cookie = mint_session_cookie(session.inner.session_id, &state.cookie_key);

    use tower::ServiceExt as _;
    let response = app
        .oneshot(
            http::Request::builder()
                .uri("/probe")
                .header(http::header::COOKIE, cookie)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "failed refresh must not 500");

    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM sessions WHERE session_id = $1")
        .bind(session.inner.session_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 1, "session row must survive");

    sqlx::query("DROP TRIGGER cja_2192_block_updates_trigger ON sessions")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DROP FUNCTION cja_2192_block_updates")
        .execute(&pool)
        .await
        .unwrap();
}

mod transitions {
    use super::*;
    use axum::{
        body::Body,
        extract::State,
        http::{Request, StatusCode, header::SET_COOKIE},
        response::Response,
        routing::post,
    };
    use cja::server::{
        cookies::{CookieJar, CookieKey},
        session::{self, Flash},
    };
    use tower::ServiceExt as _;
    const USER: Uuid = Uuid::from_bytes([1; 16]);

    async fn setup() -> (CookieProbeState, cja::testing::test_db::TestDatabaseGuard) {
        let (db, guard) = crate::common::db::setup_test_db().await.unwrap();
        (
            CookieProbeState {
                db,
                cookie_key: CookieKey::generate(),
            },
            guard,
        )
    }
    async fn send(state: &CookieProbeState, path: &str, cookie: Option<&str>) -> Response {
        async fn login(
            State(a): State<CookieProbeState>,
            jar: CookieJar<CookieProbeState>,
        ) -> StatusCode {
            match session::login(&a, &jar, USER).await {
                Ok(row) => {
                    assert_eq!(row.user_id, Some(USER));
                    StatusCode::OK
                }
                Err(e) if e.downcast_ref::<session::StaleSession>().is_some() => {
                    StatusCode::CONFLICT
                }
                Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
            }
        }
        async fn nil(State(a): State<CookieProbeState>, jar: CookieJar<CookieProbeState>) {
            assert!(session::login(&a, &jar, Uuid::nil()).await.is_err());
        }
        async fn logout(State(a): State<CookieProbeState>, jar: CookieJar<CookieProbeState>) {
            session::logout(&a, &jar).await.unwrap();
        }
        let router = axum::Router::new()
            .route("/login", post(login))
            .route("/nil", post(nil))
            .route("/logout", post(logout))
            .layer(tower_cookies::CookieManagerLayer::new())
            .with_state(state.clone());
        let mut req = Request::post(path);
        if let Some(c) = cookie {
            req = req.header("cookie", c);
        }
        router
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }
    fn issued(r: &Response, a: &CookieProbeState) -> Uuid {
        assert_eq!(r.status(), 200);
        let mut jar = tower_cookies::cookie::CookieJar::new();
        jar.add_original(
            tower_cookies::Cookie::parse(r.headers()[SET_COOKIE].to_str().unwrap().to_owned())
                .unwrap(),
        );
        jar.private(&a.cookie_key)
            .get(SESSION_COOKIE_NAME)
            .unwrap()
            .value()
            .parse()
            .unwrap()
    }
    async fn ids(p: &PgPool) -> Vec<Uuid> {
        sqlx::query_scalar("SELECT session_id FROM sessions")
            .fetch_all(p)
            .await
            .unwrap()
    }
    async fn seed(a: &CookieProbeState) -> (CJASession, String) {
        let row = CJASession::create(&a.db).await.unwrap();
        let c = mint_session_cookie(row.session_id, &a.cookie_key);
        session::set_flash(&a.db, row.session_id, session::FLASH_TYPE_INFO, "hi")
            .await
            .unwrap();
        (row, c)
    }
    fn message() -> Flash {
        Flash {
            message: "hi".into(),
            kind: "info".into(),
        }
    }
    #[tokio::test]
    async fn login_rotates_session_id_and_binds_user() {
        let (a, _guard) = setup().await;
        let (old, c) = seed(&a).await;
        let id = issued(&send(&a, "/login", Some(&c)).await, &a);
        assert_ne!(id, old.session_id);
        assert_eq!(ids(&a.db).await, [id]);
        let new = CJASession::load(&a.db, id).await.unwrap().unwrap();
        assert_eq!(new.user_id, Some(USER));
        assert_eq!(new.created_at, old.created_at);
        assert_eq!(
            session::take_flash(&a.db, id).await.unwrap(),
            Some(message())
        );
    }
    #[tokio::test]
    async fn login_without_existing_session_creates_one() {
        let (a, _guard) = setup().await;
        let id = issued(&send(&a, "/login", None).await, &a);
        assert_eq!(
            CJASession::load(&a.db, id).await.unwrap().unwrap().user_id,
            Some(USER)
        );
    }
    #[tokio::test]
    async fn login_rejects_stale_rotation() {
        let (a, _guard) = setup().await;
        let (_, c) = seed(&a).await;
        let (x, y) = tokio::join!(send(&a, "/login", Some(&c)), send(&a, "/login", Some(&c)));
        let (win, lose) = if x.status() == 200 { (x, y) } else { (y, x) };
        let id = issued(&win, &a);
        for r in [lose, send(&a, "/login", Some(&c)).await] {
            assert_eq!(r.status(), 409);
            assert!(!r.headers().contains_key(SET_COOKIE));
        }
        assert_eq!(ids(&a.db).await, [id]);
    }
    #[tokio::test]
    async fn login_insert_failure_rolls_back() {
        let (a, _guard) = setup().await;
        let (old, c) = seed(&a).await;
        sqlx::query("ALTER TABLE sessions ADD CHECK(user_id IS NULL)")
            .execute(&a.db)
            .await
            .unwrap();
        let r = send(&a, "/login", Some(&c)).await;
        assert_eq!(r.status(), 500);
        assert!(!r.headers().contains_key(SET_COOKIE));
        assert_eq!(ids(&a.db).await, [old.session_id]);
        assert_eq!(
            session::take_flash(&a.db, old.session_id).await.unwrap(),
            Some(message())
        );
    }
    #[tokio::test]
    async fn login_rejects_nil_user_id() {
        let (a, _guard) = setup().await;
        let r = send(&a, "/nil", None).await;
        assert_eq!(r.status(), 200);
        assert!(!r.headers().contains_key(SET_COOKIE));
        assert_eq!(ids(&a.db).await, Vec::<Uuid>::new());
    }
    #[tokio::test]
    async fn logout_deletes_row_and_expires_cookie() {
        let (a, _guard) = setup().await;
        let (_, c) = seed(&a).await;
        let r = send(&a, "/logout", Some(&c)).await;
        assert_eq!(r.status(), 200);
        assert!(
            r.headers()[SET_COOKIE]
                .to_str()
                .unwrap()
                .contains("Expires=Thu, 01 Jan 1970")
        );
        assert_eq!(ids(&a.db).await, Vec::<Uuid>::new());
    }
    #[tokio::test]
    async fn logout_is_idempotent_without_cookie() {
        let (a, _guard) = setup().await;
        let (old, _) = seed(&a).await;
        let r = send(&a, "/logout", None).await;
        assert_eq!(r.status(), 200);
        assert!(!r.headers().contains_key(SET_COOKIE));
        assert_eq!(ids(&a.db).await, [old.session_id]);
    }
    #[tokio::test]
    async fn set_flash_then_take_flash_clears() {
        let (a, _guard) = setup().await;
        let (row, _) = seed(&a).await;
        let id = row.session_id;
        assert_eq!(
            session::take_flash(&a.db, id).await.unwrap(),
            Some(message())
        );
        let before = CJASession::load(&a.db, id).await.unwrap().unwrap();
        assert_eq!(session::take_flash(&a.db, id).await.unwrap(), None);
        assert_eq!(
            CJASession::load(&a.db, id)
                .await
                .unwrap()
                .unwrap()
                .updated_at,
            before.updated_at
        );
    }
    #[tokio::test]
    async fn flash_on_missing_session() {
        let (a, _guard) = setup().await;
        let id = Uuid::new_v4();
        assert_eq!(session::take_flash(&a.db, id).await.unwrap(), None);
        assert!(session::set_flash(&a.db, id, "info", "hi").await.is_err());
    }
    #[tokio::test]
    async fn take_flash_is_single_shot_under_concurrency() {
        let (a, _guard) = setup().await;
        let (row, _) = seed(&a).await;
        let take = || session::take_flash(&a.db, row.session_id);
        let (x, y) = tokio::join!(take(), take());
        let (x, y) = (x.unwrap(), y.unwrap());
        assert_ne!(x.is_some(), y.is_some());
        assert_eq!(x.or(y), Some(message()));
    }
}

// ---- DEV-2274: cross-site cookieless POST guard ----

/// Encrypt an arbitrary plaintext exactly as the server writes the session
/// cookie (used for decryptable-but-not-a-UUID cookies).
fn mint_plaintext_cookie(plaintext: &str, key: &cja::server::cookies::CookieKey) -> String {
    let key = key.0.clone();
    let mut jar = tower_cookies::cookie::CookieJar::new();
    jar.private_mut(&key)
        .add(tower_cookies::cookie::Cookie::new(
            SESSION_COOKIE_NAME,
            plaintext.to_owned(),
        ));
    jar.get(SESSION_COOKIE_NAME).unwrap().to_string()
}

mod cross_site_guard {
    use super::*;
    use tower::ServiceExt as _;

    // Test-only routes at the two original paths; never production routes.
    async fn logout_handler(Session(_session): Session<TestSession>) -> &'static str {
        "ok"
    }
    async fn discoverable_handler(Session(_session): Session<TestSession>) -> &'static str {
        "ok"
    }
    // `Session` runs first, then `Json` fails -> 400 pre-fix.
    async fn json_handler(
        _session: Session<TestSession>,
        _json: axum::Json<serde_json::Value>,
    ) -> &'static str {
        "ok"
    }
    async fn bodyless_handler(Session(_session): Session<TestSession>) -> &'static str {
        "ok"
    }
    async fn both_methods_handler(Session(_session): Session<TestSession>) -> &'static str {
        "ok"
    }

    fn guard_router(state: CookieProbeState) -> axum::Router {
        axum::Router::new()
            .route("/auth/logout", axum::routing::post(logout_handler))
            .route(
                "/auth/discoverable/start",
                axum::routing::post(discoverable_handler),
            )
            .route("/json", axum::routing::post(json_handler))
            .route("/bodyless", axum::routing::post(bodyless_handler))
            .route(
                "/both",
                axum::routing::get(both_methods_handler).put(both_methods_handler),
            )
            .layer(tower_cookies::CookieManagerLayer::new())
            .with_state(state)
    }

    async fn setup() -> (CookieProbeState, cja::testing::test_db::TestDatabaseGuard) {
        let (db, guard) = crate::common::db::setup_test_db().await.unwrap();
        (
            CookieProbeState {
                db,
                cookie_key: cja::server::cookies::CookieKey::generate(),
            },
            guard,
        )
    }

    struct Outcome {
        status: u16,
        set_cookie: Option<String>,
        rows_delta: i64,
    }

    impl Outcome {
        fn report(&self) -> String {
            format!(
                "status={} set_cookie={:?} rows_delta={:+}",
                self.status, self.set_cookie, self.rows_delta
            )
        }
        fn assert_blocked(&self) {
            assert!(
                self.status == 403 && self.set_cookie.is_none() && self.rows_delta == 0,
                "expected blocked (403, no set-cookie, +0 rows):\n  {}",
                self.report()
            );
        }
        fn assert_minted(&self) {
            assert!(
                self.status == 200
                    && self
                        .set_cookie
                        .as_deref()
                        .is_some_and(|c| c.starts_with("__Host-session_id="))
                    && self.rows_delta == 1,
                "expected minted (200, session set-cookie, +1 row):\n  {}",
                self.report()
            );
        }
    }

    async fn row_count(pool: &PgPool) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM sessions")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn send(
        state: &CookieProbeState,
        method: &str,
        path: &str,
        fetch_site: Option<&str>,
        cookie: Option<&str>,
        json_body: Option<&str>,
    ) -> Outcome {
        let before = row_count(&state.db).await;
        let mut req = http::Request::builder().method(method).uri(path);
        if let Some(site) = fetch_site {
            req = req.header("sec-fetch-site", site);
        }
        if let Some(c) = cookie {
            req = req.header(http::header::COOKIE, c);
        }
        let body = match json_body {
            Some(b) => {
                req = req.header(http::header::CONTENT_TYPE, "application/json");
                axum::body::Body::from(b.to_owned())
            }
            None => axum::body::Body::empty(),
        };
        let response = guard_router(state.clone())
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let after = row_count(&state.db).await;
        Outcome {
            status: response.status().as_u16(),
            set_cookie: response
                .headers()
                .get(http::header::SET_COOKIE)
                .map(|v| v.to_str().unwrap().to_owned()),
            rows_delta: after - before,
        }
    }

    #[tokio::test]
    async fn cross_site_cookieless_post_logout_is_rejected() {
        let (state, _guard) = setup().await;
        send(
            &state,
            "POST",
            "/auth/logout",
            Some("cross-site"),
            None,
            None,
        )
        .await
        .assert_blocked();
    }

    #[tokio::test]
    async fn cross_site_cookieless_post_discoverable_start_is_rejected() {
        let (state, _guard) = setup().await;
        send(
            &state,
            "POST",
            "/auth/discoverable/start",
            Some("cross-site"),
            None,
            None,
        )
        .await
        .assert_blocked();
    }

    #[tokio::test]
    async fn cross_site_cookieless_post_with_downstream_rejection_mints_nothing() {
        let (state, _guard) = setup().await;
        // Malformed JSON: pre-fix, Session mints first and Json then 400s.
        send(&state, "POST", "/json", Some("cross-site"), None, Some("{"))
            .await
            .assert_blocked();
    }

    #[tokio::test]
    async fn cross_site_cookieless_post_bodyless_handler_is_rejected() {
        let (state, _guard) = setup().await;
        send(&state, "POST", "/bodyless", Some("cross-site"), None, None)
            .await
            .assert_blocked();
    }

    #[tokio::test]
    async fn cross_site_get_is_served() {
        let (state, _guard) = setup().await;
        send(&state, "GET", "/both", Some("cross-site"), None, None)
            .await
            .assert_minted();
    }

    #[tokio::test]
    async fn cross_site_head_is_served() {
        let (state, _guard) = setup().await;
        send(&state, "HEAD", "/both", Some("cross-site"), None, None)
            .await
            .assert_minted();
    }

    #[tokio::test]
    async fn cross_site_put_is_blocked() {
        let (state, _guard) = setup().await;
        send(&state, "PUT", "/both", Some("cross-site"), None, None)
            .await
            .assert_blocked();
    }

    #[tokio::test]
    async fn same_site_cookieless_post_mints_as_today() {
        let (state, _guard) = setup().await;
        send(
            &state,
            "POST",
            "/auth/logout",
            Some("same-site"),
            None,
            None,
        )
        .await
        .assert_minted();
    }

    #[tokio::test]
    async fn same_origin_cookieless_post_mints_as_today() {
        let (state, _guard) = setup().await;
        send(
            &state,
            "POST",
            "/auth/logout",
            Some("same-origin"),
            None,
            None,
        )
        .await
        .assert_minted();
    }

    #[tokio::test]
    async fn missing_fetch_site_mints_as_today() {
        let (state, _guard) = setup().await;
        send(&state, "POST", "/auth/logout", None, None, None)
            .await
            .assert_minted();
    }

    #[tokio::test]
    async fn sec_fetch_site_none_is_served() {
        let (state, _guard) = setup().await;
        send(&state, "POST", "/auth/logout", Some("none"), None, None)
            .await
            .assert_minted();
    }

    #[tokio::test]
    async fn cross_site_padded_fetch_site_is_blocked() {
        let (state, _guard) = setup().await;
        send(
            &state,
            "POST",
            "/auth/logout",
            Some(" cross-site "),
            None,
            None,
        )
        .await
        .assert_blocked();
    }

    #[tokio::test]
    async fn cross_site_case_insensitive_fetch_site_is_blocked() {
        let (state, _guard) = setup().await;
        send(
            &state,
            "POST",
            "/auth/logout",
            Some("Cross-Site"),
            None,
            None,
        )
        .await
        .assert_blocked();
    }

    #[tokio::test]
    async fn cross_site_post_with_valid_cookie_is_served() {
        let (state, _guard) = setup().await;
        let row = CJASession::create(&state.db).await.unwrap();
        let cookie = mint_session_cookie(row.session_id, &state.cookie_key);
        let out = send(
            &state,
            "POST",
            "/auth/logout",
            Some("cross-site"),
            Some(&cookie),
            None,
        )
        .await;
        assert!(
            out.status == 200 && out.set_cookie.is_none() && out.rows_delta == 0,
            "valid cookie must be served without rewriting it:\n  {}",
            out.report()
        );
        let exists: i64 = sqlx::query_scalar("SELECT count(*) FROM sessions WHERE session_id = $1")
            .bind(row.session_id)
            .fetch_one(&state.db)
            .await
            .unwrap();
        assert_eq!(exists, 1, "original row must survive");
    }

    #[tokio::test]
    async fn cross_site_post_with_undecryptable_cookie_is_blocked() {
        let (state, _guard) = setup().await;
        let cookie = format!("{SESSION_COOKIE_NAME}=not-valid-private-ciphertext");
        send(
            &state,
            "POST",
            "/auth/logout",
            Some("cross-site"),
            Some(&cookie),
            None,
        )
        .await
        .assert_blocked();
    }

    #[tokio::test]
    async fn cross_site_post_with_decrypted_non_uuid_cookie_uses_existing_fallback() {
        let (state, _guard) = setup().await;
        let cookie = mint_plaintext_cookie("not-a-uuid", &state.cookie_key);
        send(
            &state,
            "POST",
            "/auth/logout",
            Some("cross-site"),
            Some(&cookie),
            None,
        )
        .await
        .assert_minted();
    }

    #[tokio::test]
    async fn cross_site_post_with_stale_uuid_cookie_mints_as_today() {
        let (state, _guard) = setup().await;
        let stale_id = Uuid::new_v4();
        let cookie = mint_session_cookie(stale_id, &state.cookie_key);
        let before = row_count(&state.db).await;
        let response = guard_router(state.clone())
            .oneshot(
                http::Request::builder()
                    .method("POST")
                    .uri("/auth/logout")
                    .header("sec-fetch-site", "cross-site")
                    .header(http::header::COOKIE, cookie)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let set = response.headers()[http::header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned();
        assert!(set.starts_with("__Host-session_id="), "{set}");
        assert_eq!(row_count(&state.db).await - before, 1);
        let mut jar = tower_cookies::cookie::CookieJar::new();
        jar.add_original(tower_cookies::Cookie::parse(set).unwrap());
        let issued: Uuid = jar
            .private(&state.cookie_key.0)
            .get(SESSION_COOKIE_NAME)
            .unwrap()
            .value()
            .parse()
            .unwrap();
        assert_ne!(issued, stale_id, "a fresh session id must be issued");
    }
}

/// Real-browser reproduction of the forced sign-out (DEV-2274). Ignored: needs
/// `agent-browser` + Chromium (with `certutil` on PATH for CA import) and two
/// loopback TLS listeners. Never runs in CI.
mod browser {
    use super::*;
    use std::{
        process::Stdio,
        sync::{Arc, Mutex},
        time::Duration,
    };

    const SLUG: &str = "cja-impl-dev-2274";
    const STEP: Duration = Duration::from_secs(30);

    #[derive(Clone, Debug)]
    struct Record {
        path: String,
        method: String,
        sec_fetch_site: Option<String>,
        had_session_cookie: bool,
        status: u16,
        set_cookie: bool,
    }

    #[derive(Default)]
    struct Shared {
        records: Mutex<Vec<Record>>,
        marker: Mutex<Option<Uuid>>,
        check_uuid: Mutex<Option<Uuid>>,
    }

    impl Shared {
        fn find(&self, path: &str, method: &str) -> Option<Record> {
            self.records
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|r| r.path == path && r.method == method)
                .cloned()
        }
    }

    async fn capture(
        axum::extract::State(shared): axum::extract::State<Arc<Shared>>,
        req: axum::extract::Request,
        next: axum::middleware::Next,
    ) -> axum::response::Response {
        let path = req.uri().path().to_owned();
        let method = req.method().to_string();
        let sec_fetch_site = req
            .headers()
            .get("sec-fetch-site")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let had_session_cookie = req
            .headers()
            .get_all(http::header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(';'))
            .any(|pair| {
                pair.trim()
                    .split_once('=')
                    .is_some_and(|(name, _)| name == SESSION_COOKIE_NAME)
            });
        let response = next.run(req).await;
        let set_cookie = response
            .headers()
            .get_all(http::header::SET_COOKIE)
            .iter()
            .any(|v| {
                v.to_str()
                    .is_ok_and(|v| v.starts_with("__Host-session_id="))
            });
        shared.records.lock().unwrap().push(Record {
            path,
            method,
            sec_fetch_site,
            had_session_cookie,
            status: response.status().as_u16(),
            set_cookie,
        });
        response
    }

    async fn start(
        axum::Extension(shared): axum::Extension<Arc<Shared>>,
        Session(session): Session<TestSession>,
    ) -> axum::response::Html<String> {
        let id = session.inner().session_id;
        shared.marker.lock().unwrap().get_or_insert(id);
        axum::response::Html("<p>session started</p>".to_owned())
    }

    async fn check(
        axum::Extension(shared): axum::Extension<Arc<Shared>>,
        Session(session): Session<TestSession>,
    ) -> axum::response::Html<String> {
        let id = session.inner().session_id;
        *shared.check_uuid.lock().unwrap() = Some(id);
        let marker = *shared.marker.lock().unwrap();
        axum::response::Html(if marker == Some(id) {
            "<p>SAME AS ORIGINAL</p>".to_owned()
        } else {
            "<p>DIFFERENT SESSION</p>".to_owned()
        })
    }

    async fn logout(Session(_session): Session<TestSession>) -> &'static str {
        "logged out"
    }

    fn tls_acceptor(
        ca: &(rcgen::CertificateParams, rcgen::KeyPair, rcgen::Certificate),
    ) -> tokio_rustls::TlsAcceptor {
        let issuer = rcgen::Issuer::from_params(&ca.0, &ca.1);
        let leaf_key = rcgen::KeyPair::generate().unwrap();
        let leaf = rcgen::CertificateParams::new(vec!["127.0.0.1".into(), "127.0.0.2".into()])
            .unwrap()
            .signed_by(&leaf_key, &issuer)
            .unwrap();
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf.der().clone(), ca.2.der().clone()],
            rustls::pki_types::PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into()),
        )
        .unwrap();
        tokio_rustls::TlsAcceptor::from(Arc::new(config))
    }

    fn serve(
        listener: tokio::net::TcpListener,
        acceptor: tokio_rustls::TlsAcceptor,
        router: axum::Router,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let acceptor = acceptor.clone();
                let router = router.clone();
                tokio::spawn(async move {
                    let Ok(stream) = acceptor.accept(stream).await else {
                        return;
                    };
                    let service = hyper_util::service::TowerToHyperService::new(router);
                    let _ = hyper_util::server::conn::auto::Builder::new(
                        hyper_util::rt::TokioExecutor::new(),
                    )
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
                });
            }
        })
    }

    /// Run one `agent-browser` call; returns (success, stdout). Stdout may
    /// hold a raw cookie, so callers never print it.
    async fn ab(ca_pem: &str, args: &[&str]) -> Result<(bool, String), String> {
        let mut cmd = tokio::process::Command::new("agent-browser");
        cmd.args([
            "--namespace",
            SLUG,
            "--session",
            SLUG,
            "--ca-cert",
            ca_pem,
            "--idle-timeout",
            "30s",
        ])
        .args(args)
        .env_remove("HTTPS_PROXY")
        .env_remove("HTTP_PROXY")
        .env_remove("https_proxy")
        .env_remove("http_proxy")
        .env("NO_PROXY", "127.0.0.1,127.0.0.2,localhost,::1")
        .stdin(Stdio::null())
        .kill_on_drop(true);
        let out = tokio::time::timeout(STEP, cmd.output())
            .await
            .map_err(|_| format!("agent-browser {:?} timed out", args.first()))?
            .map_err(|e| format!("agent-browser {:?} failed to spawn: {e}", args.first()))?;
        Ok((
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        ))
    }

    async fn ab_ok(ca_pem: &str, args: &[&str]) -> Result<String, String> {
        let (ok, out) = ab(ca_pem, args).await?;
        if ok {
            Ok(out)
        } else {
            // Never include stdout: `cookies get` would leak the cookie.
            Err(format!("agent-browser {args:?} exited non-zero"))
        }
    }

    fn find_cookie(value: &serde_json::Value) -> Option<String> {
        match value {
            serde_json::Value::Object(map) => {
                if map.get("name").and_then(|n| n.as_str()) == Some(SESSION_COOKIE_NAME) {
                    return map.get("value").and_then(|v| v.as_str()).map(str::to_owned);
                }
                map.values().find_map(find_cookie)
            }
            serde_json::Value::Array(items) => items.iter().find_map(find_cookie),
            _ => None,
        }
    }

    async fn session_cookie(ca_pem: &str) -> Result<String, String> {
        let out = ab_ok(ca_pem, &["cookies", "get", "--json"]).await?;
        let json: serde_json::Value =
            serde_json::from_str(&out).map_err(|_| "cookies get output was not JSON".to_owned())?;
        match find_cookie(&json) {
            Some(c) if !c.is_empty() => Ok(c),
            _ => Err("session cookie missing or empty in browser".to_owned()),
        }
    }

    async fn poll<T>(mut f: impl AsyncFnMut() -> Option<T>) -> Result<T, String> {
        let deadline = tokio::time::Instant::now() + STEP;
        loop {
            if let Some(v) = f().await {
                return Ok(v);
            }
            if tokio::time::Instant::now() > deadline {
                return Err("timed out polling".to_owned());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    #[derive(Debug)]
    struct Observation {
        start_status: u16,
        logout: Record,
        rows_delta: i64,
        original_row_exists: bool,
        cookie_unchanged: bool,
        check: Record,
        marker_same: bool,
    }

    async fn drive(
        ca_pem: &str,
        shared: &Arc<Shared>,
        pool: &PgPool,
        victim: std::net::SocketAddr,
        attacker: std::net::SocketAddr,
    ) -> Result<Observation, String> {
        let victim_url = format!("https://{victim}");
        ab_ok(ca_pem, &["open", &format!("{victim_url}/start")]).await?;
        ab_ok(ca_pem, &["wait", "--load", "load"]).await?;
        let start = shared.find("/start", "GET").ok_or("no /start record")?;
        let marker = (*shared.marker.lock().unwrap()).ok_or("no marker session recorded")?;
        let cookie_before = session_cookie(ca_pem).await?;

        let before: i64 = sqlx::query_scalar("SELECT count(*) FROM sessions")
            .fetch_one(pool)
            .await
            .map_err(|e| e.to_string())?;
        ab_ok(ca_pem, &["open", &format!("https://{attacker}/")]).await?;
        let logout = poll(async || shared.find("/auth/logout", "POST"))
            .await
            .map_err(|e| format!("no /auth/logout POST record: {e}"))?;
        ab_ok(ca_pem, &["wait", "--url", "**/auth/logout"]).await?;
        ab_ok(ca_pem, &["wait", "--load", "load"]).await?;
        let want_url = format!("{victim_url}/auth/logout");
        poll(async || {
            let (ok, out) = ab(ca_pem, &["get", "url"]).await.ok()?;
            (ok && out.trim() == want_url).then_some(())
        })
        .await
        .map_err(|e| format!("browser never committed the logout URL: {e}"))?;

        let cookie_after = session_cookie(ca_pem).await?;
        let after: i64 = sqlx::query_scalar("SELECT count(*) FROM sessions")
            .fetch_one(pool)
            .await
            .map_err(|e| e.to_string())?;
        let exists: i64 = sqlx::query_scalar("SELECT count(*) FROM sessions WHERE session_id = $1")
            .bind(marker)
            .fetch_one(pool)
            .await
            .map_err(|e| e.to_string())?;

        ab_ok(ca_pem, &["open", &format!("{victim_url}/check")]).await?;
        ab_ok(ca_pem, &["wait", "--load", "load"]).await?;
        let check = shared.find("/check", "GET").ok_or("no /check record")?;
        let check_uuid = (*shared.check_uuid.lock().unwrap()).ok_or("no /check session")?;

        Ok(Observation {
            start_status: start.status,
            logout,
            rows_delta: after - before,
            original_row_exists: exists == 1,
            cookie_unchanged: cookie_before == cookie_after,
            check,
            marker_same: check_uuid == marker,
        })
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "browser test: requires agent-browser + Chromium + two loopback listeners; run explicitly"]
    async fn browser_cross_site_cookieless_post_forced_signout() {
        let (pool, _guard) = crate::common::db::setup_test_db().await.unwrap();
        let state = CookieProbeState {
            db: pool.clone(),
            cookie_key: cja::server::cookies::CookieKey::generate(),
        };
        let shared = Arc::new(Shared::default());

        let ca_key = rcgen::KeyPair::generate().unwrap();
        let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::DigitalSignature,
        ];
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let ca_path = temp.path().join("ca.pem");
        std::fs::write(&ca_path, ca_cert.pem()).unwrap();
        let ca_pem = ca_path.to_str().unwrap().to_owned();
        let acceptor = tls_acceptor(&(ca_params, ca_key, ca_cert));

        let victim_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let attacker_listener = tokio::net::TcpListener::bind("127.0.0.2:0").await.unwrap();
        let victim = victim_listener.local_addr().unwrap();
        let attacker = attacker_listener.local_addr().unwrap();

        let victim_router = axum::Router::new()
            .route("/start", axum::routing::get(start))
            .route("/check", axum::routing::get(check))
            .route("/auth/logout", axum::routing::post(logout))
            .layer(axum::Extension(shared.clone()))
            .layer(tower_cookies::CookieManagerLayer::new())
            .layer(axum::middleware::from_fn_with_state(
                shared.clone(),
                capture,
            ))
            .with_state(state);
        let attack_page = format!(
            "<html><body><form method=\"POST\" action=\"https://{victim}/auth/logout\"></form>\
             <script>document.forms[0].submit()</script></body></html>"
        );
        let attacker_router = axum::Router::new().route(
            "/",
            axum::routing::get(move || {
                let page = attack_page.clone();
                async move { axum::response::Html(page) }
            }),
        );
        let servers = [
            serve(victim_listener, acceptor.clone(), victim_router),
            serve(attacker_listener, acceptor, attacker_router),
        ];

        let result = drive(&ca_pem, &shared, &pool, victim, attacker).await;
        // Close the private browser before the DB guard drops, on every path.
        let _ = ab(&ca_pem, &["close"]).await;
        for s in servers {
            s.abort();
        }
        let obs = result.unwrap_or_else(|e| panic!("browser drive failed: {e}"));

        let summary = format!(
            "BROWSER_CHECK status={} set_cookie={} rows_delta={:+} cookie={} marker={} \
             check_session_cookie={} check_set_cookie={}",
            obs.logout.status,
            obs.logout.set_cookie,
            obs.rows_delta,
            if obs.cookie_unchanged {
                "unchanged"
            } else {
                "replaced"
            },
            if obs.marker_same { "SAME" } else { "DIFFERENT" },
            obs.check.had_session_cookie,
            obs.check.set_cookie,
        );
        println!("{summary}");

        // Invariants for both runs, asserted first.
        assert_eq!(obs.start_status, 200, "{summary}");
        assert_eq!(obs.logout.method, "POST", "{summary}");
        assert_eq!(
            obs.logout.sec_fetch_site.as_deref(),
            Some("cross-site"),
            "{summary}"
        );
        assert!(
            !obs.logout.had_session_cookie,
            "POST carried a cookie: {summary}"
        );
        assert!(obs.original_row_exists, "original row missing: {summary}");
        assert!(obs.check.had_session_cookie, "{summary}");
        assert!(!obs.check.set_cookie, "{summary}");
        // The real gate: the fixed outcome.
        assert!(
            obs.logout.status == 403
                && !obs.logout.set_cookie
                && obs.rows_delta == 0
                && obs.cookie_unchanged
                && obs.marker_same,
            "forced sign-out reproduced: {summary}"
        );
    }
}
