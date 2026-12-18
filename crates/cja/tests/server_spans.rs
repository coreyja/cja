//! `server.request` span fields through the stack cja serves.
//!
//! This is its own test binary so it can install one global subscriber, as
//! production does. A per-test scoped subscriber races other test threads
//! for the span callsite's cached interest and silently records nothing.

use std::sync::{Arc, Mutex, OnceLock};

use axum::{Router, body::Body, routing::get};
use cja::server::App;
use http::Request;
use tower::ServiceExt as _;
use tracing::{Subscriber, field::Visit};
use tracing_subscriber::{Layer, layer::Context, prelude::*, registry::LookupSpan};

/// The `server.request` span fields this suite asserts on, as captured by
/// the global subscriber: the matched route template, the full `uri` and
/// `url.query`. A field that was never recorded — `url.query` on a request
/// without a query, say — stays `None`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct RequestFields {
    route: Option<String>,
    uri: Option<String>,
    query: Option<String>,
}

/// `server.request` span fields as recorded when each span is created.
#[derive(Clone, Default)]
struct SpanRequests(Arc<Mutex<Vec<RequestFields>>>);

fn span_requests() -> &'static SpanRequests {
    static REQUESTS: OnceLock<SpanRequests> = OnceLock::new();
    REQUESTS.get_or_init(|| {
        let requests = SpanRequests::default();
        tracing::subscriber::set_global_default(
            tracing_subscriber::registry().with(requests.clone()),
        )
        .expect("install one test tracing subscriber");
        requests
    })
}

impl Visit for RequestFields {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        match field.name() {
            "http.route" => self.route = Some(value.to_owned()),
            "uri" => self.uri = Some(value.to_owned()),
            "url.query" => self.query = Some(value.to_owned()),
            _ => {}
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        // `%uri` display formatting routes through this callback: tracing's
        // display wrapper formats the value unquoted via its Debug impl.
        if field.name() == "uri" {
            self.uri = Some(format!("{value:?}"));
        }
    }
}

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for SpanRequests {
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        _id: &tracing::Id,
        _ctx: Context<'_, S>,
    ) {
        if attrs.metadata().name() != "server.request" {
            return;
        }
        let mut fields = RequestFields::default();
        attrs.record(&mut fields);
        self.0.lock().unwrap().push(fields);
    }
}

async fn send(app: App, host: &str, path: &str) {
    let request = Request::get(path)
        .header("host", host)
        .body(Body::empty())
        .unwrap();
    app.into_router().oneshot(request).await.unwrap();
}

/// One expected `server.request` row: route, full `uri`, and `url.query`
/// (`None` when the request had no query).
fn row(route: &str, uri: &str, query: Option<&str>) -> RequestFields {
    RequestFields {
        route: Some(route.to_owned()),
        uri: Some(uri.to_owned()),
        query: query.map(str::to_owned),
    }
}

#[tokio::test]
async fn server_request_span_fields_on_every_host() {
    let requests = span_requests();
    let app = App::new(Router::new().route("/games/{id}", get(|| async { "site" }))).host(
        ["engine.example.com"],
        Router::new().route("/games/{id}/frames", get(|| async { "engine" })),
    );
    let plain = Router::new().route("/games/{id}", get(|| async { "plain" }));

    send(app.clone(), "example.com", "/games/1").await;
    send(app.clone(), "engine.example.com", "/games/1/frames").await;
    send(app, "engine.example.com", "/missing").await;
    send(plain.into(), "example.com", "/games/1").await;

    // The canonical OAuth callback, on a dedicated app whose handler
    // captures the query it received: the span must be masked, the
    // handler must still see the original credentials.
    let received_query = Arc::new(Mutex::new(None));
    let canonical = {
        let received = Arc::clone(&received_query);
        App::new(Router::new().route(
            "/auth/callback",
            get(move |uri: http::Uri| {
                *received.lock().unwrap() = uri.query().map(str::to_owned);
                async {}
            }),
        ))
    };
    send(
        canonical,
        "example.com",
        "/auth/callback?code=abc&state=xyz&iss=https%3A%2F%2Fissuer.test",
    )
    .await;
    assert_eq!(
        received_query.lock().unwrap().as_deref(),
        Some("code=abc&state=xyz&iss=https%3A%2F%2Fissuer.test"),
        "the handler must receive the original, unredacted query"
    );

    let callback = App::new(Router::new().route("/auth/callback", get(|| async {})));
    send(
        callback.clone(),
        "example.com",
        "/auth/callback?token=t&access_token=a&refresh_token=r&id_token=i&client_secret=s==&token=again",
    )
    .await;
    send(
        callback.clone(),
        "example.com",
        "/auth/callback?%63ode=x&STATE=&state&bad=%ZZ&code=%FF&&",
    )
    .await;
    send(
        callback.clone(),
        "example.com",
        "/auth/callback?postcode=1&token_count=2&key=k&q=a+b%20c%26code%3Dx&&q=&flag&",
    )
    .await;
    // A trailing `?` is a present, empty query — distinct from no query.
    send(callback.clone(), "example.com", "/auth/callback?").await;
    send(
        callback,
        "example.com",
        "https://example.com:8443/auth/callback?code=x?y&page=2",
    )
    .await;

    // Snapshot after every send, so assertions run outside the capture
    // lock and a failure cannot poison it.
    let rows: Vec<RequestFields> = requests.0.lock().unwrap().clone();
    assert_eq!(rows.len(), 10, "one server.request span per request sent");

    assert_eq!(
        rows,
        vec![
            // Host routing: the matched route template on every host,
            // with an empty fallback for unmatched paths, and requests
            // without a query record no `url.query`.
            row("/games/{id}", "/games/1", None),
            row("/games/{id}/frames", "/games/1/frames", None),
            row("", "/missing", None),
            row("/games/{id}", "/games/1", None),
            // The canonical OAuth callback: credentials masked in both
            // fields, names kept, other values verbatim.
            row(
                "/auth/callback",
                "/auth/callback?code=[redacted]&state=[redacted]&iss=https%3A%2F%2Fissuer.test",
                Some("code=[redacted]&state=[redacted]&iss=https%3A%2F%2Fissuer.test"),
            ),
            // Every credential flavor masks in order, including repeated
            // keys and the entire `s==` value.
            row(
                "/auth/callback",
                "/auth/callback?token=[redacted]&access_token=[redacted]&refresh_token=[redacted]&id_token=[redacted]&client_secret=[redacted]&token=[redacted]",
                Some(
                    "token=[redacted]&access_token=[redacted]&refresh_token=[redacted]&id_token=[redacted]&client_secret=[redacted]&token=[redacted]"
                ),
            ),
            // Percent-encoded names mask too; bare names, empty values,
            // malformed escapes in values and empty segments stay
            // verbatim.
            row(
                "/auth/callback",
                "/auth/callback?%63ode=[redacted]&STATE=[redacted]&state&bad=%ZZ&code=[redacted]&&",
                Some("%63ode=[redacted]&STATE=[redacted]&state&bad=%ZZ&code=[redacted]&&"),
            ),
            // Whole names only, after one percent decode: `postcode`,
            // `token_count` and `key` are not credentials, and encoded
            // delimiters inside values are not split.
            row(
                "/auth/callback",
                "/auth/callback?postcode=1&token_count=2&key=k&q=a+b%20c%26code%3Dx&&q=&flag&",
                Some("postcode=1&token_count=2&key=k&q=a+b%20c%26code%3Dx&&q=&flag&"),
            ),
            // A present empty query stays present and empty.
            row("/auth/callback", "/auth/callback?", Some("")),
            // Absolute targets: scheme, authority, port and path survive,
            // and the whole value — `x?y` included — is replaced.
            row(
                "/auth/callback",
                "https://example.com:8443/auth/callback?code=[redacted]&page=2",
                Some("code=[redacted]&page=2"),
            ),
        ]
    );
}
