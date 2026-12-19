//! Standard HTTP error types for cja apps.
//!
//! Opaque bodies by default: 5xx responses never include error text.
//! 4xx responses include the error's first line; both log the full cause
//! chain with `{:#}` (4xx and redirects at debug, 5xx at error).
//!
//! `ServerError` renders opaque HTML pages; `ApiError` renders JSON.
//! Both are eyre-backed and carry the same policy:
//!
//! - `ServerError::new(err)` — 500
//! - `ServerError::with_status(status, err)` — normalized 4xx/5xx body
//! - `ServerError::with_redirect(location, err)` — 303 + Location, no body
//! - `.detail(true)` — force-enable the dev-mode detail view
//!
//! `From<E: Into<Report>>` converts bare `?` results into 500s; the
//! [`ResultExt`] trait on `Result<T, E>` adds `.with_status(status)` /
//! `.with_redirect(location)` (and JSON counterparts `with_api_status` /
//! `with_api_redirect`).
//!
//! 5xx bodies are `<h1>{code} {reason}</h1><p>Something went wrong.</p>`
//! (HTML) / `{"error":"internal server error"}` (JSON). 4xx bodies carry the
//! error's first line. `Cache-Control: no-store` is set on body responses.
//! Detail mode appends the full cause chain (HTML: `<pre>`; JSON: a `detail`
//! field).

use axum::{
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use color_eyre::eyre::Report;
use maud::{DOCTYPE, html};

/// An eyre-backed error that renders as an opaque HTML page.
pub struct ServerError {
    inner: ErrorInner,
}

/// An eyre-backed error that renders as JSON `{"error": "..."}`.
pub struct ApiError {
    inner: ErrorInner,
}

#[derive(Clone, Copy)]
enum Format {
    Html,
    Json,
}

/// Body responses and redirects are distinct, so there is no shared status
/// field. The redirect arm holds the raw location and validates it at render
/// time.
enum InnerState {
    Body { status: StatusCode, detail: bool },
    Redirect(String),
}

struct ErrorInner {
    report: Report,
    state: InnerState,
}

/// Keep 400..=599, everything else becomes 500.
fn normalize_status(status: StatusCode) -> StatusCode {
    if (400..=599).contains(&status.as_u16()) {
        status
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    }
}

impl ErrorInner {
    fn from_report(report: impl Into<Report>) -> Self {
        Self::with_status(StatusCode::INTERNAL_SERVER_ERROR, report)
    }

    fn with_status(status: StatusCode, report: impl Into<Report>) -> Self {
        Self {
            report: report.into(),
            state: InnerState::Body {
                status,
                detail: false,
            },
        }
    }

    fn with_redirect(location: impl Into<String>, report: impl Into<Report>) -> Self {
        Self {
            report: report.into(),
            state: InnerState::Redirect(location.into()),
        }
    }

    fn detail(mut self, on: bool) -> Self {
        if let InnerState::Body { detail, .. } = &mut self.state {
            *detail = on;
        }
        self
    }

    fn into_response(self, format: Format) -> Response {
        let chain = format!("{:#}", self.report);
        match self.state {
            InnerState::Redirect(location) => {
                // Validate before logging: an un-encodable location must not
                // produce a 303 without a Location header.
                if let Ok(value) = HeaderValue::try_from(location.as_str()) {
                    // The location is never logged; it may carry auth codes.
                    tracing::debug!(error = %chain, status = %StatusCode::SEE_OTHER, "redirect");
                    (StatusCode::SEE_OTHER, [(header::LOCATION, value)]).into_response()
                } else {
                    tracing::error!(
                        error = %chain,
                        status = %StatusCode::INTERNAL_SERVER_ERROR,
                        "request error"
                    );
                    render(
                        format,
                        StatusCode::INTERNAL_SERVER_ERROR,
                        &self.report,
                        false,
                    )
                }
            }
            InnerState::Body { status, detail } => {
                let status = normalize_status(status);
                if status.is_server_error() {
                    tracing::error!(error = %chain, status = %status, "request error");
                } else {
                    tracing::debug!(error = %chain, status = %status, "client error");
                }
                render(format, status, &self.report, detail)
            }
        }
    }
}

macro_rules! error_type {
    ($name:ident, $format:expr) => {
        impl $name {
            /// A 500 error.
            pub fn new(report: impl Into<Report>) -> Self {
                Self {
                    inner: ErrorInner::from_report(report),
                }
            }

            /// An error with the given status (normalized to 400–599, else 500).
            pub fn with_status(status: StatusCode, report: impl Into<Report>) -> Self {
                Self {
                    inner: ErrorInner::with_status(status, report),
                }
            }

            /// A 303 redirect to `location`, with no body.
            pub fn with_redirect(location: impl Into<String>, report: impl Into<Report>) -> Self {
                Self {
                    inner: ErrorInner::with_redirect(location, report),
                }
            }

            /// Enable or disable the dev-mode detail view (ignored by redirects).
            #[must_use]
            pub fn detail(self, on: bool) -> Self {
                Self {
                    inner: self.inner.detail(on),
                }
            }
        }

        impl<E: Into<Report>> From<E> for $name {
            fn from(e: E) -> Self {
                Self::new(e)
            }
        }

        impl IntoResponse for $name {
            fn into_response(self) -> Response {
                self.inner.into_response($format)
            }
        }
    };
}

error_type!(ServerError, Format::Html);
error_type!(ApiError, Format::Json);

/// Adds `.with_status` / `.with_redirect` to `Result`s.
pub trait ResultExt<T>: Sized {
    /// Map the error to a [`ServerError`] with `status`.
    ///
    /// # Errors
    /// Returns the wrapped error.
    fn with_status(self, status: StatusCode) -> Result<T, ServerError>;
    /// Map the error to a [`ServerError`] redirect (303).
    ///
    /// # Errors
    /// Returns the wrapped error.
    fn with_redirect(self, location: impl Into<String>) -> Result<T, ServerError>;
    /// Map the error to an [`ApiError`] with `status`.
    ///
    /// # Errors
    /// Returns the wrapped error.
    fn with_api_status(self, status: StatusCode) -> Result<T, ApiError>;
    /// Map the error to an [`ApiError`] redirect (303).
    ///
    /// # Errors
    /// Returns the wrapped error.
    fn with_api_redirect(self, location: impl Into<String>) -> Result<T, ApiError>;
}

impl<T, E: Into<Report>> ResultExt<T> for Result<T, E> {
    fn with_status(self, status: StatusCode) -> Result<T, ServerError> {
        self.map_err(|e| ServerError::with_status(status, e))
    }
    fn with_redirect(self, location: impl Into<String>) -> Result<T, ServerError> {
        self.map_err(|e| ServerError::with_redirect(location, e))
    }
    fn with_api_status(self, status: StatusCode) -> Result<T, ApiError> {
        self.map_err(|e| ApiError::with_status(status, e))
    }
    fn with_api_redirect(self, location: impl Into<String>) -> Result<T, ApiError> {
        self.map_err(|e| ApiError::with_redirect(location, e))
    }
}

/// Read `CJA_ERROR_DETAIL` once at boot. Call this when building app state
/// and thread the bool down via `.detail(...)` — not per request.
#[must_use]
pub fn error_detail_from_env() -> bool {
    parse_detail(std::env::var("CJA_ERROR_DETAIL").ok().as_deref())
}

fn parse_detail(value: Option<&str>) -> bool {
    value
        .map(str::trim)
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("on"))
}

fn render(format: Format, status: StatusCode, report: &Report, detail: bool) -> Response {
    let (content_type, body) = match format {
        Format::Html => (
            "text/html; charset=utf-8",
            html_body(status, report, detail),
        ),
        Format::Json => ("application/json", json_body(status, report, detail)),
    };
    (
        status,
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

fn first_line(report: &Report) -> String {
    let message = report.to_string();
    message.lines().next().unwrap_or_default().to_string()
}

fn html_body(status: StatusCode, report: &Report, detail: bool) -> String {
    let title = format!(
        "{} {}",
        status.as_u16(),
        status.canonical_reason().unwrap_or("Error")
    );
    let message = if status.is_server_error() {
        "Something went wrong.".to_string()
    } else {
        first_line(report)
    };
    html! {
        (DOCTYPE)
        html lang="en" {
            head { meta charset="utf-8"; title { (title) } }
            body {
                h1 { (title) }
                p { (message) }
                @if detail {
                    pre { code { (format!("{report:#}")) } }
                }
            }
        }
    }
    .into_string()
}

fn json_body(status: StatusCode, report: &Report, detail: bool) -> String {
    let message = if status.is_server_error() {
        "internal server error".to_string()
    } else {
        first_line(report)
    };
    let mut value = serde_json::json!({ "error": message });
    if detail {
        value["detail"] = serde_json::Value::String(format!("{report:#}"));
    }
    value.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use color_eyre::eyre::{Context as _, eyre};

    async fn parts(r: Response) -> (StatusCode, axum::http::HeaderMap, String) {
        let (p, b) = r.into_parts();
        let b = axum::body::to_bytes(b, usize::MAX).await.unwrap();
        (p.status, p.headers, String::from_utf8(b.to_vec()).unwrap())
    }

    fn op() -> crate::Result<()> {
        Err::<(), Report>(eyre!("inner sentinel")).wrap_err("outer sentinel")
    }
    fn html_handler() -> Result<(), ServerError> {
        op()?;
        Ok(())
    }
    fn json_handler() -> Result<(), ApiError> {
        op()?;
        Ok(())
    }

    const OPAQUE_JSON: &str = r#"{"error":"internal server error"}"#;

    #[tokio::test]
    async fn bare_question_mark_is_opaque_500() {
        let (s, h, b) = parts(html_handler().unwrap_err().into_response()).await;
        assert_eq!(s, 500);
        assert_eq!(h[header::CACHE_CONTROL], "no-store");
        assert_eq!(h[header::CONTENT_TYPE], "text/html; charset=utf-8");
        assert!(b.contains("<h1>500 Internal Server Error</h1>"));
        assert!(b.contains("Something went wrong."));
        assert!(!b.contains("sentinel"));

        let (s, h, b) = parts(json_handler().unwrap_err().into_response()).await;
        assert_eq!(s, 500);
        assert_eq!(h[header::CACHE_CONTROL], "no-store");
        assert_eq!(h[header::CONTENT_TYPE], "application/json");
        assert_eq!(b, OPAQUE_JSON);
    }

    #[tokio::test]
    async fn new_500_hides_text() {
        let (_, _, b) =
            parts(ServerError::new(eyre!("sensitive internal detail")).into_response()).await;
        assert!(!b.contains("sensitive"));
        let (_, _, b) =
            parts(ApiError::new(eyre!("sensitive internal detail")).into_response()).await;
        assert_eq!(b, OPAQUE_JSON);
    }

    #[tokio::test]
    async fn detail_shows_chain_only_when_on() {
        let e = op()
            .map_err(|e| ServerError::from(e).detail(true))
            .unwrap_err();
        let (_, _, b) = parts(e.into_response()).await;
        assert!(b.contains("outer sentinel") && b.contains("inner sentinel"));
        let e = op()
            .map_err(|e| ApiError::from(e).detail(true))
            .unwrap_err();
        let (s, _, b) = parts(e.into_response()).await;
        assert_eq!(s, 500);
        let v: serde_json::Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["error"], "internal server error");
        assert_eq!(v["detail"], "outer sentinel: inner sentinel");

        let (_, _, b) = parts(json_handler().unwrap_err().into_response()).await;
        assert!(!b.contains("detail"));
    }

    #[tokio::test]
    async fn detail_html_is_escaped() {
        let e = ServerError::new(eyre!("<script>alert(1)</script>")).detail(true);
        let (_, _, b) = parts(e.into_response()).await;
        assert!(b.contains("&lt;script&gt;"));
        assert!(!b.contains("<script>"));
    }

    #[tokio::test]
    async fn status_4xx_shows_first_line_not_chain() {
        let e = ServerError::with_status(
            StatusCode::NOT_FOUND,
            Report::new(std::fmt::Error).wrap_err("post not found\nsecond line"),
        );
        let (s, h, b) = parts(e.into_response()).await;
        assert_eq!(s, 404);
        assert_eq!(h[header::CACHE_CONTROL], "no-store");
        assert!(b.contains("<h1>404 Not Found</h1>"));
        assert!(b.contains("<p>post not found</p>"));
        assert!(!b.contains("second line"));
        assert!(!b.contains("formatter"));

        let e = ApiError::with_status(
            StatusCode::BAD_REQUEST,
            eyre!("post not found").wrap_err("outer msg\nmore"),
        );
        let (s, _, b) = parts(e.into_response()).await;
        assert_eq!(s, 400);
        assert_eq!(b, r#"{"error":"outer msg"}"#);
    }

    #[tokio::test]
    async fn result_ext_maps_status() {
        let e = Err::<(), _>(eyre!("busy"))
            .with_api_status(StatusCode::TOO_MANY_REQUESTS)
            .unwrap_err();
        let (s, _, b) = parts(e.into_response()).await;
        assert_eq!(s, 429);
        assert_eq!(b, r#"{"error":"busy"}"#);

        let e = Err::<(), _>(eyre!("gone"))
            .with_status(StatusCode::GONE)
            .unwrap_err();
        let (s, _, b) = parts(e.into_response()).await;
        assert_eq!(s, 410);
        assert!(b.contains("<p>gone</p>"));
    }

    #[tokio::test]
    async fn status_normalization() {
        let (s, _, b) = parts(
            ServerError::with_status(StatusCode::SERVICE_UNAVAILABLE, eyre!("secret"))
                .into_response(),
        )
        .await;
        assert_eq!(s, 503);
        assert!(b.contains("503 Service Unavailable"));
        assert!(!b.contains("secret"));
        let (s, _, b) = parts(
            ApiError::with_status(StatusCode::SERVICE_UNAVAILABLE, eyre!("secret")).into_response(),
        )
        .await;
        assert_eq!(s, 503);
        assert_eq!(b, OPAQUE_JSON);

        let weird = [
            StatusCode::OK,
            StatusCode::FOUND,
            StatusCode::from_u16(600).unwrap(),
        ];
        for st in weird {
            let (s, _, b) = parts(ServerError::with_status(st, eyre!("x")).into_response()).await;
            assert_eq!(s, 500);
            assert!(b.contains("<h1>500 Internal Server Error</h1>"));
            let (s, _, b) = parts(ApiError::with_status(st, eyre!("x")).into_response()).await;
            assert_eq!(s, 500);
            assert_eq!(b, OPAQUE_JSON);
        }
        let (s, _, _) = parts(
            ServerError::with_status(StatusCode::TOO_MANY_REQUESTS, eyre!("x")).into_response(),
        )
        .await;
        assert_eq!(s, 429);
    }

    #[tokio::test]
    async fn redirect_is_303_with_location_and_no_body() {
        for r in [
            ServerError::with_redirect("/login", eyre!("nope"))
                .detail(true)
                .into_response(),
            ApiError::with_redirect("/login", eyre!("nope")).into_response(),
        ] {
            let (s, h, b) = parts(r).await;
            assert_eq!(s, StatusCode::SEE_OTHER);
            assert_eq!(h[header::LOCATION], "/login");
            assert!(h.get(header::CACHE_CONTROL).is_none());
            assert_eq!(b, "");
        }
        let e = Err::<(), _>(eyre!("x")).with_redirect("/a").unwrap_err();
        assert_eq!(parts(e.into_response()).await.1[header::LOCATION], "/a");
        let e = Err::<(), _>(eyre!("x"))
            .with_api_redirect("/b")
            .unwrap_err();
        assert_eq!(parts(e.into_response()).await.1[header::LOCATION], "/b");
    }

    #[tokio::test]
    async fn invalid_redirect_location_is_opaque_500() {
        let (s, h, b) =
            parts(ServerError::with_redirect("bad\nlocation", eyre!("secret")).into_response())
                .await;
        assert_eq!(s, 500);
        assert!(h.get(header::LOCATION).is_none());
        assert_eq!(h[header::CACHE_CONTROL], "no-store");
        assert!(b.contains("<h1>500 Internal Server Error</h1>"));
        assert!(!b.contains("secret"));
        let (s, h, b) =
            parts(ApiError::with_redirect("bad\nlocation", eyre!("secret")).into_response()).await;
        assert_eq!(s, 500);
        assert!(h.get(header::LOCATION).is_none());
        assert_eq!(h[header::CACHE_CONTROL], "no-store");
        assert_eq!(b, OPAQUE_JSON);
    }

    #[test]
    fn parse_detail_values() {
        for v in ["true", "1", "on", "TRUE", " On "] {
            assert!(parse_detail(Some(v)), "{v}");
        }
        for v in [Some("yes"), Some("0"), Some(""), None] {
            assert!(!parse_detail(v));
        }
    }
}
