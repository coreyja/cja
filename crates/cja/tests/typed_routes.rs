//! Integration tests for `cja::server::routes`.
//!
//! These live outside the cja crate on purpose: the derive's generated impls
//! are `::cja`-rooted, and a crate is not in its own extern prelude.

use axum::{Router, body::Body, routing::get};
use cja::server::App;
use cja::server::routes::{RouterExt, TypedPath};
use http::{Request, StatusCode};
use proptest::prelude::*;
use serde::{Deserialize, Serialize};
use tower::ServiceExt as _;

#[derive(TypedPath, Deserialize)]
#[typed_path("/posts/{slug}")]
struct PostShow {
    slug: String,
}

async fn show(p: PostShow) -> String {
    p.slug
}

/// The headline behavior: a link built from the route struct, hit through
/// the router, reaches its handler.
#[tokio::test]
async fn a_built_link_hits_its_handler() {
    let router: Router = Router::new().typed_get(show);
    let response = router
        .oneshot(
            Request::get(PostShow { slug: "42".into() }.to_string())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(String::from_utf8(body.to_vec()).unwrap(), "42");
}

/// Typed and plain string routes share one router, so an app can migrate one
/// route at a time.
#[tokio::test]
async fn typed_and_plain_routes_share_a_router() {
    async fn plain() -> &'static str {
        "plain"
    }
    let router: Router = Router::new().typed_get(show).route("/plain", get(plain));

    for (url, expected) in [("/posts/typed", "typed"), ("/plain", "plain")] {
        let response = router
            .clone()
            .oneshot(Request::get(url).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{url}");
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(String::from_utf8(body.to_vec()).unwrap(), expected);
    }
}

/// The deterministic encoding anchor: `/`, space, non-ASCII, and backslash
/// all percent-encode; unreserved characters stay raw.
#[test]
fn links_percent_encode_params() {
    assert_eq!(
        PostShow {
            slug: "a b/c?d#e%20döß\\".into()
        }
        .to_string(),
        "/posts/a%20b%2Fc%3Fd%23e%2520d%C3%B6%C3%9F%5C"
    );
}

/// Browsers treat a raw `\` as `/` in http(s) paths, so a first-segment link
/// like `/\evil.com` would resolve to `//evil.com` — a different origin
/// (rust-url uses `SPECIAL_PATH_SEGMENT` = `PATH_SEGMENT` + `\` for
/// http(s) paths for exactly this reason). Backslashes in parameters must
/// percent-encode, and the encoded link must still round-trip through the
/// router to the original value.
#[tokio::test]
async fn backslash_param_encodes_and_round_trips() {
    let router: Router = Router::new().typed_get(show);
    let url = PostShow {
        slug: "\\evil.com".into(),
    }
    .to_string();
    assert_eq!(url, "/posts/%5Cevil.com");
    let response = router
        .oneshot(Request::get(url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(String::from_utf8(body.to_vec()).unwrap(), "\\evil.com");
}

/// Query params ride along typed: `with_query_params` appends a flat struct
/// of scalars, `Option`s, or `Vec`s after the path. Other shapes (nested
/// structs, maps, non-struct values) panic when rendered.
#[test]
fn query_params_are_typed() {
    #[derive(TypedPath)]
    #[typed_path("/posts")]
    struct PostIndex;

    #[derive(Serialize)]
    struct Pagination {
        page: u32,
    }

    // The leading `?&` is the URL-spec-legal quirk upstream documents —
    // asserted verbatim so a dependency change can't silently alter it.
    assert_eq!(
        PostIndex
            .with_query_params(Pagination { page: 3 })
            .to_uri()
            .to_string(),
        "/posts?&page=3"
    );
}

/// Typed routes bind to per-host routers (`App::host`): the engine host
/// serves the route, the default router does not.
#[tokio::test]
async fn typed_route_binds_to_a_host_router() {
    let app = App::new(Router::new().route("/", get(|| async { "site" })))
        .host(["engine.example.com"], Router::new().typed_get(show));
    let router = app.into_router();

    let response = router
        .clone()
        .oneshot(
            Request::get(
                PostShow {
                    slug: "hosted".into(),
                }
                .to_string(),
            )
            .header("host", "engine.example.com")
            .body(Body::empty())
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(String::from_utf8(body.to_vec()).unwrap(), "hosted");

    // Same path, different host: the default router has no `/posts/{slug}`.
    let response = router
        .oneshot(
            Request::get(
                PostShow {
                    slug: "hosted".into(),
                }
                .to_string(),
            )
            .header("host", "example.com")
            .body(Body::empty())
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

/// Tuple structs map captures positionally — the same declare/register/build
/// flow with unnamed fields.
#[tokio::test]
async fn tuple_struct_routes_build_and_extract() {
    #[derive(TypedPath, Deserialize)]
    #[typed_path("/teams/{team}/members/{member}")]
    struct TeamMember(String, u32);

    async fn member(m: TeamMember) -> String {
        format!("{}:{}", m.0, m.1)
    }

    let router: Router = Router::new().typed_get(member);
    let url = TeamMember("core ops".into(), 7).to_string();
    assert_eq!(url, "/teams/core%20ops/members/7");
    let response = router
        .oneshot(Request::get(url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(String::from_utf8(body.to_vec()).unwrap(), "core ops:7");
}

proptest! {
    #[test]
    fn slug_round_trips(slug in "[^\\x00]{1,64}") {
        let router: Router = Router::new().typed_get(show);
        let url = PostShow { slug: slug.clone() }.to_string();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let response = rt
            .block_on(router.oneshot(Request::get(url).body(Body::empty()).unwrap()))
            .unwrap();
        prop_assert_eq!(response.status(), StatusCode::OK);
        let body = rt
            .block_on(axum::body::to_bytes(response.into_body(), usize::MAX))
            .unwrap();
        prop_assert_eq!(body.as_ref(), slug.as_bytes());
    }
}

/// A plain unit-struct route (no params): the built link must reach its
/// handler through the router. This is the route shape cja.app (`Landing`,
/// `Status`) and scaffolded apps (`Home`) use for their own routes, so the
/// declare → register → build → request flow needs coverage on the success
/// path, not just rendering.
#[tokio::test]
async fn unit_route_built_link_hits_its_handler() {
    #[derive(TypedPath)]
    #[typed_path("/status")]
    struct Status;

    async fn status(_: Status) -> &'static str {
        "up"
    }

    let url = Status.to_string();
    assert_eq!(url, "/status");
    let router: Router = Router::new().typed_get(status);
    let response = router
        .oneshot(Request::get(url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(String::from_utf8(body.to_vec()).unwrap(), "up");
}

/// Under `.nest()` the EXTRACTOR works — axum 0.8's `nest` strips the prefix
/// from the request URI before handlers run (`StripPrefix` in
/// `path_router.rs`), so the extractor's path comparison sees the nested
/// remainder and matches — but links built from the route struct never
/// include the nest prefix: `Health.to_string()` is `/health`, which this
/// router 404s. Routes whose links must work should declare the full path on
/// the struct and register it with `.merge()` or on the top-level (or a
/// host) router instead.
#[tokio::test]
async fn unit_route_composes_under_nest() {
    #[derive(TypedPath)]
    #[typed_path("/health")]
    struct Health;

    async fn health(_: Health) -> &'static str {
        "healthy"
    }

    let router: Router = Router::new().nest("/api", Router::new().typed_get(health));

    let response = router
        .clone()
        .oneshot(Request::get("/api/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(String::from_utf8(body.to_vec()).unwrap(), "healthy");

    // The nested route only exists under the prefix: the bare path misses
    // the router's route table entirely (404 before the handler runs).
    let response = router
        .oneshot(Request::get("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

/// Pinned review finding (round 1): a static segment with matchit-escaped
/// literal braces (`{{x}}` matches the literal text `{x}`) must build a link
/// that reaches its handler. The `{{`/`}}` escape is the same in matchit and
/// in `format!`, so the static segment needs no extra escaping; re-escaping
/// it renders `/lit/{{x}}/7`, which the router 404s.
#[tokio::test]
async fn literal_brace_segment_link_hits_its_handler() {
    #[derive(TypedPath, Deserialize)]
    #[typed_path("/lit/{{x}}/{id}")]
    struct Braced {
        id: u32,
    }

    async fn braced(b: Braced) -> String {
        b.id.to_string()
    }

    let url = Braced { id: 7 }.to_string();
    assert_eq!(url, "/lit/{x}/7");
    let router: Router = Router::new().typed_get(braced);
    let response = router
        .oneshot(Request::get(url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

/// Pinned review finding (round 1): the unit-struct extractor must compare
/// the request path against the literal text the route matches — matchit's
/// `{{`/`}}` escapes resolved — not the raw `TypedPath::PATH` pattern. A
/// unit route with an escaped literal brace builds the link `/unit/{x}`,
/// and the extractor accepts that path (comparing against the raw pattern
/// would reject it with 404).
#[tokio::test]
async fn literal_brace_unit_route_link_hits_its_handler() {
    #[derive(TypedPath)]
    #[typed_path("/unit/{{x}}")]
    struct UnitBraced;

    async fn unit_braced(_: UnitBraced) -> &'static str {
        "unit"
    }

    let url = UnitBraced.to_string();
    assert_eq!(url, "/unit/{x}");
    let router: Router = Router::new().typed_get(unit_braced);
    let response = router
        .oneshot(Request::get(url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

/// A capture field named `f` must not collide with the generated `Display`
/// implementation's formatter parameter — the generated code reserves the
/// `__cja_` prefix for its own bindings, so any field name works.
#[tokio::test]
async fn capture_named_f_builds_and_serves() {
    #[derive(TypedPath, Deserialize)]
    #[typed_path("/files/{f}")]
    struct FileRoute {
        f: String,
    }

    async fn file(r: FileRoute) -> String {
        r.f
    }

    let router: Router = Router::new().typed_get(file);
    let url = FileRoute { f: "a.txt".into() }.to_string();
    assert_eq!(url, "/files/a.txt");
    let response = router
        .oneshot(Request::get(url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(String::from_utf8(body.to_vec()).unwrap(), "a.txt");
}
