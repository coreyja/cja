use super::*;
use axum::{
    body::{Body as HttpBody, to_bytes},
    http::Request,
};
use sqlx::{PgPool, query, query_scalar};
use tower::ServiceExt;
use webauthn_authenticator_rs::{WebauthnAuthenticator, softpasskey::SoftPasskey};

#[test]
fn settings() {
    let prod = Demo::new(false, "8080").unwrap();
    assert_eq!(prod.origin, "https://cja.app");
    let id = Uuid::new_v4();
    assert_eq!(
        prod.cookie(Some(id)),
        format!("__Host-cja-demo={id}; Path=/; HttpOnly; SameSite=Lax; Secure")
    );
    assert_eq!(
        prod.cookie(None),
        "__Host-cja-demo=; Max-Age=0; Path=/; HttpOnly; SameSite=Lax; Secure"
    );
    let local = Demo::new(true, "3000").unwrap();
    assert_eq!(local.origin, "http://localhost:3000");
    assert!(!local.cookie(Some(id)).contains("Secure"));
    assert!(Demo::new(true, "0").is_err());
    let mut h = HeaderMap::new();
    for expected in [Some(id), None] {
        h.append(COOKIE, format!("cja-demo-local={id}").parse().unwrap());
        assert_eq!(local.id(&h), expected);
    }
    assert!(
        include_str!("../../migrations/20261217060000_PasskeyDemo.sql").contains(
            &cja_passkey::SCHEMA_SQL
                .replace("REFERENCES users", "REFERENCES demo_users")
                .replace("REFERENCES sessions", "REFERENCES demo_sessions")
        )
    );
}

async fn setup(p: &PgPool) -> Router {
    crate::migrate(p).await.unwrap();
    crate::routes::router(AppState {
        db: p.clone(),
        demo: Demo::new(true, "3000").unwrap().into(),
        cookie_key: cja::server::cookies::CookieKey::from_env_or_generate().unwrap(),
        heartbeat_schedule: crate::heartbeat::schedule(&crate::heartbeat::cron_registry().unwrap()),
    })
    .unwrap()
}
async fn request(
    r: &Router,
    path: &str,
    s: Option<BrowserSession>,
) -> (StatusCode, HeaderMap, String) {
    let mut req = Request::builder().uri(path);
    if path != Page::PATH {
        req = req
            .method("POST")
            .header(ORIGIN, "http://localhost:3000")
            .header(CONTENT_TYPE, "application/json");
    }
    if let Some(s) = s {
        req = req
            .header(COOKIE, format!("cja-demo-local={}", s.session_id))
            .header("x-demo-csrf", s.csrf.to_string());
    }
    let (parts, b) = r
        .clone()
        .oneshot(req.body(HttpBody::from("{}")).unwrap())
        .await
        .unwrap()
        .into_parts();
    (
        parts.status,
        parts.headers,
        String::from_utf8(to_bytes(b, usize::MAX).await.unwrap().to_vec()).unwrap(),
    )
}
async fn count(p: &PgPool, sql: &'static str) -> i64 {
    query_scalar(sql).fetch_one(p).await.unwrap()
}
async fn minute(p: &PgPool) -> i64 {
    count(
        p,
        "SELECT extract(epoch FROM date_trunc('minute',statement_timestamp()))::bigint",
    )
    .await
}
async fn exec(p: &PgPool, sql: &'static str) {
    query(sql).execute(p).await.unwrap();
}
async fn proof(p: &PgPool, s: BrowserSession) -> cja_passkey::VerifiedRegistration {
    let origin = "https://login.example.com".parse().unwrap();
    let keys = Passkeys::new(
        "login.example.com",
        "Example",
        origin,
        ResidentPolicy::Preferred,
    )
    .unwrap();
    let handle = Uuid::new_v4();
    let name = alias(handle);
    let opts = keys
        .start_signup(
            p,
            s.session_id,
            handle,
            &name,
            &name,
            serde_json::Value::Null,
        )
        .await
        .unwrap();
    let response = WebauthnAuthenticator::new(SoftPasskey::new(true))
        .do_registration("https://login.example.com".parse().unwrap(), opts)
        .unwrap();
    keys.finish_signup(p, s.session_id, response)
        .await
        .unwrap()
        .0
}

#[sqlx::test(migrations = false)]
async fn capacity(p: PgPool) {
    let r = setup(&p).await;
    let q = PgPool::connect_with((*p.connect_options()).clone())
        .await
        .unwrap();
    for retry in [false, true] {
        let start = minute(&p).await;
        let (a, b, c) = tokio::join!(
            store::admit(&p, "race", 2),
            store::admit(&q, "race", 2),
            store::admit(&p, "race", 2)
        );
        if minute(&p).await != start {
            assert!(!retry);
            exec(&p, "DELETE FROM demo_limits").await;
            continue;
        }
        assert_eq!(
            [a, b, c]
                .into_iter()
                .filter(|v| matches!(v, Ok(true)))
                .count(),
            2
        );
        break;
    }
    exec(
        &p,
        "UPDATE demo_limits SET window_start=window_start-interval '1 minute'",
    )
    .await;
    assert!(store::admit(&q, "race", 2).await.unwrap());
    assert_eq!(
        count(
            &p,
            "SELECT used::bigint FROM demo_limits WHERE bucket='race'"
        )
        .await,
        1
    );
    exec(&p,"INSERT INTO demo_users SELECT gen_random_uuid(),now()+interval '1 hour' FROM generate_series(1,999)").await;
    let a = store::anonymous(&p).await.unwrap();
    let b = store::anonymous(&q).await.unwrap();
    let x = proof(&p, a).await;
    let y = proof(&q, b).await;
    let (u, v) = (x.handle(), y.handle());
    let (win, owner, fresh, lose, absent) = match tokio::join!(
        store::commit_signup(&p, a, x),
        store::commit_signup(&q, b, y)
    ) {
        (Ok(id), Err(Failure::AccountFull)) => (a, u, id, b, v),
        (Err(Failure::AccountFull), Ok(id)) => (b, v, id, a, u),
        other => panic!("{other:?}"),
    };
    assert_eq!(count(&p, "SELECT count(*) FROM demo_users").await, 1000);
    assert_eq!(
        count(&p, "SELECT count(*) FROM webauthn_challenges").await,
        0
    );
    assert_eq!(
        query_scalar::<_, Uuid>("SELECT user_id FROM passkey_credentials")
            .fetch_all(&p)
            .await
            .unwrap(),
        [owner]
    );
    assert!(
        query("SELECT 1 FROM demo_users WHERE user_id=$1")
            .bind(absent)
            .fetch_optional(&p)
            .await
            .unwrap()
            .is_none()
    );
    assert!(store::load(&p, win.session_id).await.unwrap().is_none());
    assert_eq!(
        store::load(&p, fresh).await.unwrap().unwrap().user_id,
        Some(owner)
    );
    let old = store::load(&p, lose.session_id).await.unwrap().unwrap();
    assert_eq!((old.csrf, old.user_id), (lose.csrf, None));
    let (status, h, body) = request(&r, SignupStart::PATH, Some(lose)).await;
    assert_eq!(status, 429);
    assert_eq!(h[RETRY_AFTER], "300");
    assert_eq!(body, r#"{"error":"account_full"}"#);
    assert_eq!(
        count(&p, "SELECT count(*) FROM webauthn_challenges").await,
        0
    );
    let (status, _, body) = request(&r, LoginStart::PATH, Some(lose)).await;
    assert_eq!(status, 200);
    assert!(body.contains("publicKey"));
    q.close().await;
}

fn fallback((status, h, body): (StatusCode, HeaderMap, String), code: u16, delay: &str) {
    assert_eq!(status, code);
    assert_eq!(h[RETRY_AFTER], delay);
    assert_eq!(h[CACHE_CONTROL], "no-store");
    assert!(!h.contains_key(SET_COOKIE));
    for part in ["can’t load", delay, "href=\"/passkeys\"", "href=\"/\""] {
        assert!(body.contains(part));
    }
    for part in ["data-csrf", "data-action", "demo.mjs", "Signed in"] {
        assert!(!body.contains(part));
    }
}
#[sqlx::test(migrations = false)]
async fn unavailable(p: PgPool) {
    let r = setup(&p).await;
    let a = store::anonymous(&p).await.unwrap();
    let id = store::commit_signup(&p, a, proof(&p, a).await)
        .await
        .unwrap();
    let live = store::load(&p, id).await.unwrap().unwrap();
    for retry in [false, true] {
        let start = minute(&p).await;
        exec(&p,"UPDATE demo_limits SET used=120,window_start=date_trunc('minute',statement_timestamp()) WHERE bucket='sessions'").await;
        let result = request(&r, Page::PATH, None).await;
        if minute(&p).await != start {
            assert!(!retry);
            exec(&p, "DELETE FROM demo_sessions WHERE user_id IS NULL").await;
            continue;
        }
        fallback(result, 429, "60");
        break;
    }
    exec(&p, "DELETE FROM demo_limits").await;
    exec(&p,"INSERT INTO demo_sessions SELECT gen_random_uuid(),NULL,gen_random_uuid(),now()-interval '1 minute' FROM generate_series(1,4999)").await;
    fallback(request(&r, Page::PATH, None).await, 429, "300");
    assert!(
        request(&r, Page::PATH, Some(live))
            .await
            .2
            .contains(&alias(live.user_id.unwrap()))
    );
    let (status, h, b) = request(&r, Delete::PATH, Some(live)).await;
    assert_eq!(status, 200);
    assert_eq!(b, "{}");
    assert!(h[SET_COOKIE].to_str().unwrap().contains("Max-Age=0"));
    p.close().await;
    fallback(request(&r, Page::PATH, None).await, 503, "60");
}

#[sqlx::test(migrations = false)]
async fn lifecycle(p: PgPool) {
    let r = setup(&p).await;
    exec(&p, "INSERT INTO sessions DEFAULT VALUES").await;
    let a = store::anonymous(&p).await.unwrap();
    let x = proof(&p, a).await;
    exec(&p, "UPDATE demo_sessions SET expires_at=now()").await;
    assert_eq!(store::commit_signup(&p, a, x).await, Err(Failure::Stale));
    assert_eq!(count(&p, "SELECT count(*) FROM demo_users").await, 0);
    assert_eq!(request(&r, LoginStart::PATH, Some(a)).await.0, 401);
    let b = store::anonymous(&p).await.unwrap();
    let x = proof(&p, b).await;
    let owner = x.handle();
    let id = store::commit_signup(&p, b, x).await.unwrap();
    let c = store::anonymous(&p).await.unwrap();
    let ((Ok(other), Err(Failure::Stale)) | (Err(Failure::Stale), Ok(other))) =
        tokio::join!(store::login(&p, c, owner), store::login(&p, c, owner))
    else {
        panic!()
    };
    let s = store::load(&p, id).await.unwrap().unwrap();
    exec(&p,"INSERT INTO webauthn_challenges(session_id,state,kind,expires_at) SELECT session_id,'{}','authentication',now()+interval '1 minute' FROM demo_sessions WHERE user_id IS NOT NULL").await;
    store::end(&p, s, false).await.unwrap();
    assert_eq!(
        count(&p, "SELECT count(*) FROM webauthn_challenges").await,
        1
    );
    let d = store::anonymous(&p).await.unwrap();
    store::login(&p, d, owner).await.unwrap();
    store::end(&p, store::load(&p, other).await.unwrap().unwrap(), true)
        .await
        .unwrap();
    assert_eq!(
        count(
            &p,
            "SELECT count(*) FROM demo_sessions WHERE user_id IS NOT NULL"
        )
        .await,
        0
    );
    assert_eq!(
        count(&p, "SELECT count(*) FROM passkey_credentials").await,
        0
    );
    let e = store::anonymous(&p).await.unwrap();
    let expired = store::commit_signup(&p, e, proof(&p, e).await)
        .await
        .unwrap();
    exec(&p, "UPDATE demo_users SET expires_at=now()").await;
    assert!(store::load(&p, expired).await.unwrap().is_none());
    let f = store::anonymous(&p).await.unwrap();
    assert_eq!(request(&r, LoginStart::PATH, Some(f)).await.0, 200);
    exec(&p, "UPDATE webauthn_challenges SET expires_at=now()").await;
    store::sweep(&p).await.unwrap();
    assert_eq!(count(&p, "SELECT count(*) FROM demo_users").await, 0);
    assert_eq!(
        count(&p, "SELECT count(*) FROM webauthn_challenges").await,
        0
    );
    assert_eq!(count(&p, "SELECT count(*) FROM demo_sessions").await, 1);
    assert!(store::load(&p, f.session_id).await.unwrap().is_some());
    assert_eq!(count(&p, "SELECT count(*) FROM sessions").await, 1);
}
