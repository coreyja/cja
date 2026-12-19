//! The shared HTTP transport to the LLM gateway.
//!
//! `GatewayHttp` implements rig's [`HttpClientExt`] over a `setec::Dialer`:
//! the host network by default, or an in-process tailnet node. Everything the
//! crate sends goes through it — staged retries, timeouts, tracing, and the
//! two-layer stripping of key-shaped headers.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt as _;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use rig_core::http_client::{
    BoxedStream, Error as HttpError, HttpClientExt, LazyBody, MultipartForm, Result as HttpResult,
    StreamingResponse,
};
use tokio_rustls::TlsConnector;
use tracing::Instrument as _;

use crate::Error;
use crate::config::{DialerChoice, LlmConfig, RetryPolicy};

/// Marker prefix on [`TransportError::Connect`] variants. The classifier in
/// `error.rs` matches this substring in rig's relayed error text to classify
/// connect-phase failures; keep it stable.
pub(crate) const CONNECT_MARKER: &str = "cja-llm transport connect:";

/// Marker prefix on [`TransportError::Timeout`]. Like [`CONNECT_MARKER`], the
/// classifier depends on this exact string.
pub(crate) const TIMEOUT_MARKER: &str = "cja-llm transport timeout:";

/// Marker prefix on [`TransportError::BodyLimit`]. Like the other markers,
/// the classifier in `error.rs` matches this substring in rig's relayed
/// error text; keep it stable.
pub(crate) const BODY_LIMIT_MARKER: &str = "cja-llm transport body-limit:";

/// Key-shaped headers that never leave the process. The middleware
/// ([`GatewayHeaders`]) removes rig's placeholder `authorization`; this list
/// is the transport-side backstop on every rebuild of the request.
const STRIPPED_HEADERS: &[&str] = &["authorization", "x-api-key", "api-key", "x-goog-api-key"];

/// Error bodies are read for classification but never trusted to be huge.
const MAX_ERROR_BODY: usize = 64 * 1024;

/// Response-less transport failures, wrapped into
/// `rig_core::http_client::Error::Instance` for rig.
///
/// The `Display` strings are load-bearing: they start with the marker
/// constants and ride verbatim into rig's error text on both paths rig can
/// surface them (`PromptError::Provider` via `ProviderError::Http`, and
/// `PromptError::Report` via the serve adapter, whose `message` is the
/// source's `Display`). The classifier in `error.rs` matches the markers
/// there, so never reword these casually.
#[derive(Debug, thiserror::Error)]
pub(crate) enum TransportError {
    /// The connect phase (dial, TLS, HTTP handshake) exceeded its budget.
    /// Nothing was sent.
    #[error(
        "cja-llm transport connect: timed out after {0:?} before the request was sent; is this node on the tailnet with a policy grant to llm:443 (tag:llm on port 443)?"
    )]
    ConnectTimeout(Duration),
    /// The connect phase failed outright. Nothing was sent.
    #[error(
        "cja-llm transport connect: failed before the request was sent: {source}; is this node on the tailnet with a policy grant to llm:443 (tag:llm on port 443)?"
    )]
    Connect {
        #[source]
        source: std::io::Error,
    },
    /// The request deadline elapsed after the request was queued to the
    /// connection. The gateway drains and bills such attempts upstream, so
    /// this is never retried.
    #[error(
        "cja-llm transport timeout: request exceeded its deadline after the request was sent ({0:?} budget; the gateway may still bill the attempt)"
    )]
    Timeout(Duration),
    /// A 2xx reply's body exceeded the success-body cap while being read.
    /// The call completed upstream (and may be billed); the reader stopped
    /// at cap + 1 bytes, never draining the remainder. Terminal.
    #[error(
        "cja-llm transport body-limit: the reply body exceeded the {cap}-byte success-body cap; the attempt is not retried"
    )]
    BodyLimit {
        /// The configured cap in bytes — the only value in the message,
        /// never body content.
        cap: usize,
    },
}

/// rig middleware applied at the transport boundary: strip rig's placeholder
/// `Authorization` header and stamp `X-App`. The gateway ignores `X-App` for
/// access, identity, and budget — it is a Bifrost log dimension only.
#[derive(Clone)]
pub(crate) struct GatewayHeaders {
    pub(crate) app: http::HeaderValue,
}

impl rig_core::http_client::middleware::HttpMiddleware for GatewayHeaders {
    fn before_request_headers<'a>(
        &'a self,
        _exchange: rig_core::http_client::middleware::Exchange<'a>,
        headers: &'a mut http::HeaderMap,
    ) -> rig_core::wasm_compat::WasmBoxedFuture<'a, HttpResult<()>> {
        Box::pin(async move {
            headers.remove(http::header::AUTHORIZATION);
            headers.insert(
                http::header::HeaderName::from_static("x-app"),
                self.app.clone(),
            );
            Ok(())
        })
    }
}

/// The spawned hyper connection driver: resolves when the connection ends.
type Driver = tokio::task::JoinHandle<Result<(), hyper::Error>>;

/// The single HTTP transport every cja-llm request takes: HTTPS (or loopback
/// HTTP, tests only) over a `setec::Dialer`, one fresh connection per attempt.
#[derive(Clone)]
pub(crate) struct GatewayHttp {
    inner: Arc<Inner>,
}

struct Inner {
    host: String,
    port: u16,
    host_header: String,
    tls: Option<TlsConnector>,
    dialer: Arc<dyn setec::Dialer>,
    app: String,
    connect_timeout: Duration,
    request_timeout: Duration,
    stream_idle_timeout: Duration,
    max_success_body: usize,
    retries: RetryPolicy,
    user_agent: http::HeaderValue,
}

impl GatewayHttp {
    /// Builds the transport for `config`. `https` verifies the server against
    /// the Mozilla root set; `http` exists solely so the test fake can serve
    /// on loopback.
    pub(crate) fn new(config: &LlmConfig) -> Result<Self, Error> {
        let tls = match config.gateway.scheme() {
            "https" => Some(tls_connector()?),
            "http" => None,
            other => {
                return Err(Error::Config(format!(
                    "gateway URL scheme {other:?} is not supported; use https in production (http is for tests)"
                )));
            }
        };
        let host = config
            .gateway
            .host_str()
            .ok_or_else(|| Error::Config("gateway URL has no host".into()))?
            .to_owned();
        let port = config
            .gateway
            .port_or_known_default()
            .ok_or_else(|| Error::Config("gateway URL has no port".into()))?;
        let host_header = match config.gateway.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.clone(),
        };
        let dialer: Arc<dyn setec::Dialer> = match &config.dialer {
            DialerChoice::Host => Arc::new(setec::TcpDialer),
            #[cfg(feature = "tailnet")]
            DialerChoice::Tailnet(tailnet) => tailnet.clone(),
            DialerChoice::Custom(dialer) => dialer.clone(),
        };
        Ok(Self {
            inner: Arc::new(Inner {
                host,
                port,
                host_header,
                tls,
                dialer,
                app: config.app_name.clone(),
                connect_timeout: config.connect_timeout,
                request_timeout: config.request_timeout,
                stream_idle_timeout: config.stream_idle_timeout,
                max_success_body: config.max_success_body,
                retries: config.retries.clone(),
                user_agent: http::HeaderValue::from_str(&format!(
                    "cja-llm/{}",
                    env!("CARGO_PKG_VERSION")
                ))
                .expect("user agent is a valid header value"),
            }),
        })
    }
}

/// An explicit provider, so the connector never depends on the process-wide
/// rustls default when several crypto backends are linked. No ALPN: the
/// gateway's tsnet `ListenTLS` listener is HTTP/1.1 only. Copied from
/// `setec::tls_connector`.
fn tls_connector() -> Result<TlsConnector, Error> {
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| Error::Config(format!("building the TLS connector: {e}")))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

/// Whether a `try_send_request` failure may be retried: only when hyper
/// recovered the request (its documented "never fully sent" guarantee), which
/// is exactly `message().is_some()`.
///
/// The wire-level middle case (a queue reject on a live connection) cannot be
/// produced with one-request-per-connection — hyper rejects only when the
/// dispatch channel is full or closed, and `TrySendError`'s fields are
/// `pub(crate)` in hyper, so it cannot be hand-built either. The real tests
/// bound both sides (`connect_timeout…` proves pre-queue failures retry,
/// `post_queue_reset_is_terminal` proves post-queue failures don't), and
/// hyper's documented `message()` contract covers the rest. Do not "add" a
/// fake test for the middle case.
fn should_retry_queue_reject(recovered: Option<&http::Request<Full<Bytes>>>) -> bool {
    recovered.is_some()
}

/// Aborts the spawned hyper connection driver when dropped, unless disarmed
/// (the streaming path hands the driver to the body stream's own guard).
struct AbortOnDrop(Option<Driver>);

impl AbortOnDrop {
    fn disarm(mut self) -> Driver {
        self.0.take().expect("driver present until disarmed")
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(driver) = self.0.take() {
            driver.abort();
        }
    }
}

/// The model name in a JSON request body, for the tracing span. The model
/// string only — never any other body content.
fn request_model(body: &[u8]) -> Option<String> {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()?
        .get("model")?
        .as_str()
        .map(str::to_owned)
}

/// `prompt_tokens`/`completion_tokens` from a buffered chat-completions
/// reply, for the tracing span.
fn response_usage(body: &[u8]) -> Option<(u64, u64)> {
    let value = serde_json::from_slice::<serde_json::Value>(body).ok()?;
    usage_from(value.get("usage")?)
}

/// Rebuilds the outgoing request for one attempt: rig's method and URI
/// (origin form: path and query verbatim), headers minus every key-shaped
/// one (the process-boundary backstop), explicit `host`, and the fixed
/// `user-agent`. hyper derives `content-length` from the body.
fn build_request(
    inner: &Inner,
    parts: &http::request::Parts,
    body: Bytes,
) -> Result<http::Request<Full<Bytes>>, http::Error> {
    let path_and_query = parts
        .uri
        .path_and_query()
        .map_or_else(|| "/".to_owned(), |pq| pq.as_str().to_owned());
    let mut builder = http::Request::builder()
        .method(parts.method.clone())
        .uri(path_and_query)
        .version(parts.version);
    for (name, value) in &parts.headers {
        if STRIPPED_HEADERS.contains(&name.as_str()) {
            continue;
        }
        builder = builder.header(name.clone(), value.clone());
    }
    builder = builder
        .header(http::header::HOST, &inner.host_header)
        .header(http::header::USER_AGENT, &inner.user_agent);
    builder.body(Full::new(body))
}

/// Dial + TLS + HTTP/1 handshake + driver spawn, bounded by the connect
/// timeout — which is itself clamped to the call's total request deadline,
/// so a short `request_timeout` cannot be overrun by a long connect phase.
/// Nothing has been sent when this fails, so failures here — deadline
/// elapse included — are retryable [`TransportError::Connect*`]s.
async fn connect(
    inner: &Inner,
    deadline: tokio::time::Instant,
) -> Result<
    (
        hyper::client::conn::http1::SendRequest<Full<Bytes>>,
        AbortOnDrop,
    ),
    TransportError,
> {
    let now = tokio::time::Instant::now();
    let connect_deadline = deadline.min(now + inner.connect_timeout);
    let budget = connect_deadline.saturating_duration_since(now);
    match tokio::time::timeout_at(connect_deadline, connect_phase(inner)).await {
        Ok(Ok(pair)) => Ok(pair),
        Ok(Err(transport_error)) => Err(transport_error),
        Err(_elapsed) => Err(TransportError::ConnectTimeout(budget)),
    }
}

async fn connect_phase(
    inner: &Inner,
) -> Result<
    (
        hyper::client::conn::http1::SendRequest<Full<Bytes>>,
        AbortOnDrop,
    ),
    TransportError,
> {
    let conn = inner
        .dialer
        .dial(&inner.host, inner.port)
        .await
        .map_err(|source| TransportError::Connect { source })?;
    let conn: Box<dyn setec::Connection> = match &inner.tls {
        Some(tls) => {
            let name =
                rustls::pki_types::ServerName::try_from(inner.host.clone()).map_err(|e| {
                    TransportError::Connect {
                        source: std::io::Error::other(e),
                    }
                })?;
            Box::new(
                tls.connect(name, conn)
                    .await
                    .map_err(|source| TransportError::Connect { source })?,
            )
        }
        None => conn,
    };
    let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(conn))
        .await
        .map_err(|e| TransportError::Connect {
            source: std::io::Error::other(e),
        })?;
    Ok((sender, AbortOnDrop(Some(tokio::spawn(connection)))))
}

/// The error body did not complete before the call's total deadline.
/// The request was queued, so the attempt is a terminal timeout — never
/// reinterpreted as an HTTP status (the reply was incomplete) or retried.
struct DeadlineElapsed;

/// Reads a non-success reply's body — capped at [`MAX_ERROR_BODY`] bytes
/// *while reading*, so a huge error envelope is never buffered unbounded —
/// and its seconds-form `Retry-After`, for status classification.
/// `Err(DeadlineElapsed)` only when the read times out
/// ([`CapEnd::TimedOut`]): a body end, a buffer that filled to the cap,
/// or a mid-body read error all classify by the status head that arrived
/// (the connection is torn down by the caller either way).
async fn read_error_body(
    response: http::Response<Incoming>,
    deadline: tokio::time::Instant,
) -> Result<(String, http::HeaderMap, Option<Duration>), DeadlineElapsed> {
    let (parts, body) = response.into_parts();
    let retry_after = parts
        .headers
        .get(http::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs);
    // The bytes are capped *before* lossy decoding: a cut mid-way through a
    // multi-byte character decodes to U+FFFD instead of panicking the way
    // `String::truncate` at a non-char boundary does. The first 64 KiB
    // carries every discriminator the classifier needs (`error`/`type` are
    // top-level fields of the gateway and Bifrost envelopes).
    let (bytes, end) = read_capped(body, deadline, MAX_ERROR_BODY).await;
    if matches!(end, CapEnd::TimedOut) {
        return Err(DeadlineElapsed);
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Ok((text, parts.headers, retry_after))
}

/// How a capped body read ended. `Ended` covers both a clean body end
/// and the buffer reaching the read limit: the bytes returned (never
/// more than the limit) are all this read will produce, and a caller
/// that must know whether the body continued past the limit reads with
/// `limit = cap + 1` and checks the byte count.
enum CapEnd {
    /// The stream ended, or the buffer filled to the read limit.
    Ended,
    /// The body stream errored mid-read; the bytes read so far are
    /// returned alongside.
    ReadError(hyper::Error),
    /// The deadline elapsed before the read finished.
    TimedOut,
}

/// Reads up to `limit` bytes of a body, stopping at the limit, and
/// returns the bytes read (never more than `limit`) plus how the read
/// ended ([`CapEnd`]). The loop never polls again once the buffer holds
/// `limit` bytes, so nothing past the limit is buffered or read. A clean
/// body end and a buffer that filled to the limit are both [`CapEnd::Ended`];
/// the error path treats a mid-read error as ended too — the connection is
/// torn down by the caller either way, so not draining it is fine — a
/// read-failure body is still classified by the status head that arrived,
/// while a deadline expiry is the caller's timeout instead.
async fn read_capped(
    body: Incoming,
    deadline: tokio::time::Instant,
    limit: usize,
) -> (Bytes, CapEnd) {
    let mut stream = http_body_util::BodyStream::new(body);
    let mut buf: Vec<u8> = Vec::new();
    let mut end = CapEnd::Ended;
    while buf.len() < limit {
        match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(Some(Ok(frame))) => {
                let Ok(data) = frame.into_data() else {
                    continue; // trailers carry no classification content
                };
                let remaining = limit - buf.len();
                buf.extend_from_slice(&data[..data.len().min(remaining)]);
            }
            Ok(Some(Err(error))) => {
                end = CapEnd::ReadError(error);
                break;
            }
            Ok(None) => break, // end stays Ended
            Err(_elapsed) => {
                end = CapEnd::TimedOut;
                break;
            }
        }
    }
    (Bytes::from(buf), end)
}

/// The gateway body for a streamed 2xx reply, as rig's `BoxedStream`: each
/// frame bounded by the idle timeout; a timeout ends the stream with
/// [`TransportError::Timeout`]; dropping the stream aborts the connection
/// driver, which cancels the request.
///
/// The call's completion event is deferred to the body's end (or error):
/// usage only arrives in the final SSE chunks, so a response-head event
/// would report a false zero. When the body ends — normally, on a read
/// error, or on the idle timeout — the event fires once, with the usage the
/// scanner accumulated. A caller that drops the stream cancels the call;
/// no completion event fires for it.
fn into_boxed_stream(
    response: http::Response<Incoming>,
    driver: Driver,
    idle_timeout: Duration,
    span: tracing::Span,
    started: std::time::Instant,
) -> StreamingResponse {
    let (parts, body) = response.into_parts();
    let status = parts.status.as_u16();
    let state = StreamState {
        body: http_body_util::BodyStream::new(body),
        _guard: StreamGuard(Some(driver)),
        scanner: UsageScanner::default(),
        span,
        started,
        status,
        ended: false,
        emitted: false,
    };
    let boxed: BoxedStream = Box::pin(futures::stream::unfold(state, move |state| {
        stream_next_item(state, idle_timeout)
    }));
    http::Response::from_parts(parts, boxed)
}

/// Aborts the spawned hyper connection driver when dropped, keeping the
/// connection from outliving the stream the consumer holds.
struct StreamGuard(Option<Driver>);

impl Drop for StreamGuard {
    fn drop(&mut self) {
        if let Some(driver) = self.0.take() {
            driver.abort();
        }
    }
}

/// The unfold state of a streamed 2xx body: frames under the idle timeout,
/// usage scanned for the deferred completion event, and the connection
/// driver guarded so dropping the stream cancels the request.
struct StreamState {
    body: http_body_util::BodyStream<Incoming>,
    _guard: StreamGuard,
    scanner: UsageScanner,
    span: tracing::Span,
    started: std::time::Instant,
    status: u16,
    ended: bool,
    emitted: bool,
}

impl StreamState {
    /// Fires the deferred completion event, exactly once, with the
    /// final latency and whatever usage the scanner saw. Mirrors
    /// `emit_completion_event` for the loop-driven (unary) outcomes.
    fn emit_completion(&mut self) {
        if self.emitted {
            return;
        }
        self.emitted = true;
        let usage = self.scanner.last_usage();
        let latency_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.span.record("latency_ms", latency_ms);
        if let Some((input, output)) = usage {
            self.span.record("input_tokens", input);
            self.span.record("output_tokens", output);
        }
        self.span.in_scope(|| {
            tracing::info!(
                target: "cja_llm::http",
                status = self.status,
                latency_ms,
                input_tokens = usage.map_or(0, |usage| usage.0),
                output_tokens = usage.map_or(0, |usage| usage.1),
                "gateway http call finished"
            );
        });
    }
}

impl Drop for StreamState {
    /// rig's decoder stops at the `[DONE]` sentinel and drops the body
    /// without draining it (`Flow::Ended` breaks the read loop), so the
    /// normal-completion path usually ends here rather than at body
    /// end. A drop *without* the sentinel is a consumer cancellation:
    /// no completion event fires for it — a cancelled call has no final
    /// usage, and a zero-token "finished" record is exactly the false
    /// telemetry this deferral exists to avoid.
    fn drop(&mut self) {
        if self.scanner.saw_done() {
            self.emit_completion();
        }
    }
}

/// One unfold step of the streamed body: the next frame under the idle
/// timeout, or the end/error transition — each terminal transition fires
/// the deferred completion event.
type NextItem = std::pin::Pin<
    Box<dyn std::future::Future<Output = Option<(HttpResult<Bytes>, StreamState)>> + Send>,
>;

fn stream_next_item(mut state: StreamState, idle_timeout: Duration) -> NextItem {
    Box::pin(async move {
        loop {
            if state.ended {
                return None;
            }
            match tokio::time::timeout(idle_timeout, state.body.next()).await {
                Ok(Some(Ok(frame))) => match frame.into_data() {
                    Ok(bytes) => {
                        if let Some((input, output)) = state.scanner.scan(&bytes) {
                            state.span.record("input_tokens", input);
                            state.span.record("output_tokens", output);
                        }
                        return Some((Ok(bytes), state));
                    }
                    // Trailers and other non-data frames never reach
                    // rig.
                    Err(_frame) => {}
                },
                Ok(Some(Err(error))) => {
                    state.ended = true;
                    state.emit_completion();
                    return Some((Err(HttpError::instance(error)), state));
                }
                Ok(None) => {
                    state.emit_completion();
                    return None;
                }
                Err(_elapsed) => {
                    state.ended = true;
                    state.emit_completion();
                    let error = TransportError::Timeout(idle_timeout);
                    return Some((Err(HttpError::instance(error)), state));
                }
            }
        }
    })
}

/// Scans SSE-ish byte chunks for a chat-completions usage object, for the
/// tracing span and the deferred stream completion event. Never blocks the
/// stream: incomplete lines buffer until a newline arrives; the buffer
/// resets past 64 KiB so a pathological stream cannot grow it without
/// bound. Also remembers the `[DONE]` sentinel: rig's decoder stops there
/// and drops the body without draining it, so the sentinel is what tells a
/// drop apart from a cancellation.
#[derive(Default)]
struct UsageScanner {
    buf: Vec<u8>,
    last: Option<(u64, u64)>,
    done: bool,
}

impl UsageScanner {
    fn scan(&mut self, chunk: &[u8]) -> Option<(u64, u64)> {
        self.buf.extend_from_slice(chunk);
        let mut usage = None;
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim();
            let Some(payload) = line.strip_prefix("data: ") else {
                continue;
            };
            if payload == "[DONE]" {
                self.done = true;
                continue;
            }
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(payload)
                && let Some(found) = value.get("usage").and_then(usage_from)
            {
                usage = Some(found);
            }
        }
        if self.buf.len() > MAX_ERROR_BODY {
            self.buf.clear();
        }
        if let Some(found) = usage {
            self.last = Some(found);
        }
        usage
    }

    /// The most recent usage the stream reported, if any — the SSE final
    /// usage chunk arrives after the deltas, so this is what the deferred
    /// completion event reports.
    fn last_usage(&self) -> Option<(u64, u64)> {
        self.last
    }

    /// Whether the wire's `[DONE]` sentinel arrived.
    fn saw_done(&self) -> bool {
        self.done
    }
}

fn usage_from(usage: &serde_json::Value) -> Option<(u64, u64)> {
    Some((
        usage.get("prompt_tokens")?.as_u64()?,
        usage.get("completion_tokens")?.as_u64()?,
    ))
}

/// Which end state an attempt drives to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Buffer the whole 2xx body before returning (rig's unary path).
    Unary,
    /// Stop at the 2xx response head; the body then streams (rig's
    /// streaming path).
    Streaming,
}

/// What the attempt loop hands back to the `HttpClientExt` methods.
enum LoopOutcome {
    Unary(http::Response<Bytes>),
    Streamed(StreamingResponse),
}

/// Tracing data for one attempt: the model/app/attempt fields are on the
/// span already; these complete when the attempt ends. Never request or
/// response content.
struct AttemptData {
    status: Option<u16>,
    latency: std::time::Duration,
    usage: Option<(u64, u64)>,
}

/// What one attempt produced, for the loop to act on.
enum AttemptResult {
    Done {
        outcome: LoopOutcome,
        data: AttemptData,
    },
    /// Nothing was sent (connect-phase or queue-reject failure), or the
    /// status was retryable (429, 5xx, or the once-only stale virtual
    /// key): retry when attempts and deadline allow.
    Retry {
        error: HttpError,
        retry_after: Option<Duration>,
        stale_key: bool,
        data: AttemptData,
    },
    /// Never retry: the request may have reached the gateway and been
    /// billed (post-queue failure, timeout, non-retryable status).
    Terminal { error: HttpError, data: AttemptData },
}

impl AttemptResult {
    fn data(&self) -> &AttemptData {
        match self {
            Self::Done { data, .. } | Self::Retry { data, .. } | Self::Terminal { data, .. } => {
                data
            }
        }
    }
}

/// The staged attempt loop every cja-llm request runs: connect (retryable),
/// send (terminal once queued), status classification (429/5xx and the
/// once-only stale-key retry retry; 402, the wrapper 403s, and every other
/// 4xx do not), all under one total deadline that also caps the backoff.
#[expect(
    clippy::result_large_err,
    reason = "rig's HttpClientExt fixes the error type"
)]
async fn run_loop(
    inner: Arc<Inner>,
    parts: http::request::Parts,
    body: Bytes,
    mode: Mode,
) -> Result<LoopOutcome, HttpError> {
    let deadline = tokio::time::Instant::now() + inner.request_timeout;
    let model = request_model(&body).unwrap_or_else(|| "unknown".to_owned());
    let app = inner.app.clone();
    let max_attempts = inner.retries.max_attempts.max(1);
    let mut stale_key_used = false;
    let mut last_error: Option<HttpError> = None;

    for attempt in 1..=max_attempts {
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        let span = tracing::info_span!(
            "cja_llm.http",
            app = %app,
            model = %model,
            attempt,
            status = tracing::field::Empty,
            latency_ms = tracing::field::Empty,
            input_tokens = tracing::field::Empty,
            output_tokens = tracing::field::Empty,
        );
        let attempts_remain = attempt < max_attempts;
        let stale_key_available = !stale_key_used && attempts_remain;
        let result = run_attempt(
            inner.as_ref(),
            &parts,
            &body,
            deadline,
            mode,
            span.clone(),
            stale_key_available,
        )
        .instrument(span.clone())
        .await;
        record_completion(&span, result.data());
        // A streamed outcome is not finished: its body still has to flow.
        // Defer the completion event to the body's end (or error), where
        // the SSE usage chunk is known — see `into_boxed_stream`.
        if !matches!(
            &result,
            AttemptResult::Done {
                outcome: LoopOutcome::Streamed(_),
                ..
            }
        ) {
            emit_completion_event(&span, result.data());
        }
        match result {
            AttemptResult::Done { outcome, .. } => return Ok(outcome),
            AttemptResult::Retry {
                error,
                retry_after,
                stale_key,
                ..
            } => {
                last_error = Some(error);
                if stale_key {
                    stale_key_used = true;
                }
                let Some(delay) = retryable_delay(&inner.retries, attempt, retry_after, deadline)
                else {
                    break;
                };
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
            }
            AttemptResult::Terminal { error, .. } => {
                last_error = Some(error);
                break;
            }
        }
    }
    Err(last_error
        .unwrap_or_else(|| HttpError::instance(TransportError::Timeout(inner.request_timeout))))
}

/// One attempt: connect (bounded by the connect timeout), send (hyper's
/// `try_send_request`, so a queue reject is distinguishable from a
/// post-queue failure), then either buffer the body, hand back a live
/// stream, or classify a non-success status.
async fn run_attempt(
    inner: &Inner,
    parts: &http::request::Parts,
    body: &Bytes,
    deadline: tokio::time::Instant,
    mode: Mode,
    span: tracing::Span,
    stale_key_available: bool,
) -> AttemptResult {
    let started = std::time::Instant::now();
    let data_no_status = |usage| AttemptData {
        status: None,
        latency: started.elapsed(),
        usage,
    };

    let (mut sender, driver) = match connect(inner, deadline).await {
        Ok(pair) => pair,
        Err(transport_error) => {
            // Nothing was sent: retryable, with the grant hint in the marker.
            return AttemptResult::Retry {
                error: HttpError::instance(transport_error),
                retry_after: None,
                stale_key: false,
                data: data_no_status(None),
            };
        }
    };
    let request = match build_request(inner, parts, body.clone()) {
        Ok(request) => request,
        Err(error) => {
            drop(sender);
            return AttemptResult::Terminal {
                error: HttpError::from(error),
                data: data_no_status(None),
            };
        }
    };

    let response = match send_and_await(inner, &mut sender, request, deadline).await {
        Ok(response) => response,
        Err(result) => return result,
    };

    let status = response.status();
    let data_with_status = AttemptData {
        status: Some(status.as_u16()),
        latency: started.elapsed(),
        usage: None,
    };

    if !status.is_success() {
        if let Ok((text, headers, retry_after)) = read_error_body(response, deadline).await {
            drop(sender);
            let error = HttpError::non_success_with_details(status, headers, text.clone());
            return classify_status(
                status,
                &text,
                retry_after,
                stale_key_available,
                error,
                data_with_status,
            );
        }
        // The total deadline expired mid-error-body: the reply was
        // incomplete, so its status must not be surfaced as a
        // classification (and 429 must not be retried). The request was
        // queued, so this is the terminal post-queue timeout.
        drop(sender);
        return AttemptResult::Terminal {
            error: HttpError::instance(TransportError::Timeout(inner.request_timeout)),
            data: data_with_status,
        };
    }

    finish_success(
        inner, mode, response, sender, driver, deadline, status, started, span,
    )
    .await
}

/// The success half of an attempt: buffer the body (unary) under the
/// deadline, capped at `max_success_body`, or hand the live stream back
/// (streaming).
#[expect(clippy::too_many_arguments, reason = "attempt state run_attempt owns")]
async fn finish_success(
    inner: &Inner,
    mode: Mode,
    response: http::Response<Incoming>,
    sender: hyper::client::conn::http1::SendRequest<Full<Bytes>>,
    driver: AbortOnDrop,
    deadline: tokio::time::Instant,
    status: http::StatusCode,
    started: std::time::Instant,
    span: tracing::Span,
) -> AttemptResult {
    let data = AttemptData {
        status: Some(status.as_u16()),
        latency: started.elapsed(),
        usage: None,
    };
    match mode {
        Mode::Unary => {
            let (response_parts, incoming) = response.into_parts();
            // Read with limit = cap + 1 (saturating so usize::MAX means
            // "no cap" instead of wrapping to 0): a buffer that reaches
            // the limit holds cap + 1 bytes, which is itself proof the
            // body exceeded the cap — no post-fill poll, and nothing
            // past the limit is buffered. Per-poll `timeout_at(deadline,
            // ...)` inside `read_capped` is equivalent to the old single
            // outer `timeout_at` over `collect()`: same absolute
            // deadline, sequential polls.
            let limit = inner.max_success_body.saturating_add(1);
            let (bytes, end) = read_capped(incoming, deadline, limit).await;
            match end {
                CapEnd::Ended if bytes.len() <= inner.max_success_body => {
                    let usage = response_usage(&bytes);
                    drop(sender);
                    drop(driver);
                    AttemptResult::Done {
                        outcome: LoopOutcome::Unary(http::Response::from_parts(
                            response_parts,
                            bytes,
                        )),
                        data: AttemptData {
                            status: Some(status.as_u16()),
                            latency: started.elapsed(),
                            usage,
                        },
                    }
                }
                // The buffer reached cap + 1 bytes: the body is over the
                // cap. The prefix bytes are dropped unlogged — no body
                // content in the error, the span, or anywhere else.
                CapEnd::Ended => {
                    drop(sender);
                    AttemptResult::Terminal {
                        error: HttpError::instance(TransportError::BodyLimit {
                            cap: inner.max_success_body,
                        }),
                        data,
                    }
                }
                CapEnd::ReadError(error) => {
                    drop(sender);
                    AttemptResult::Terminal {
                        error: HttpError::instance(error),
                        data,
                    }
                }
                CapEnd::TimedOut => {
                    drop(sender);
                    AttemptResult::Terminal {
                        error: HttpError::instance(TransportError::Timeout(inner.request_timeout)),
                        data,
                    }
                }
            }
        }
        Mode::Streaming => {
            drop(sender);
            AttemptResult::Done {
                outcome: LoopOutcome::Streamed(into_boxed_stream(
                    response,
                    driver.disarm(),
                    inner.stream_idle_timeout,
                    span,
                    started,
                )),
                data,
            }
        }
    }
}

/// Queues the request and awaits the response head. `try_send_request`'s
/// future resolves with the head, a protocol error after the request was
/// queued (`message()` is None — terminal, the gateway may bill it), or a
/// queue reject with the request recovered (`message()` is Some — the one
/// post-handshake failure that may be retried).
#[expect(
    clippy::result_large_err,
    reason = "rig's HttpClientExt fixes the error type"
)]
async fn send_and_await(
    inner: &Inner,
    sender: &mut hyper::client::conn::http1::SendRequest<Full<Bytes>>,
    request: http::Request<Full<Bytes>>,
    deadline: tokio::time::Instant,
) -> Result<http::Response<Incoming>, AttemptResult> {
    let data = || AttemptData {
        status: None,
        latency: std::time::Duration::ZERO,
        usage: None,
    };
    match tokio::time::timeout_at(deadline, sender.try_send_request(request)).await {
        Ok(Ok(response)) => Ok(response),
        Ok(Err(e)) => {
            let recovered = should_retry_queue_reject(e.message());
            let error = HttpError::instance(std::io::Error::other(e.into_error()));
            Err(if recovered {
                // Queue reject with the request recovered: hyper's documented
                // "never fully sent" guarantee — nothing to bill.
                AttemptResult::Retry {
                    error,
                    retry_after: None,
                    stale_key: false,
                    data: data(),
                }
            } else {
                // Queued, maybe written: the gateway may bill it.
                AttemptResult::Terminal {
                    error,
                    data: data(),
                }
            })
        }
        Err(_elapsed) => Err(AttemptResult::Terminal {
            error: HttpError::instance(TransportError::Timeout(inner.request_timeout)),
            data: data(),
        }),
    }
}

/// Status classification for a non-success reply: 429 and 5xx retry with
/// backoff (the gateway's two 502 bodies mean no upstream call was made);
/// the stale-virtual-key bodies get exactly one ordinary, attempt-consuming
/// retry when the gateway may self-heal; everything else — 402, the
/// wrapper 403s, other 4xx — is terminal.
fn classify_status(
    status: http::StatusCode,
    body: &str,
    retry_after: Option<Duration>,
    stale_key_available: bool,
    error: HttpError,
    data: AttemptData,
) -> AttemptResult {
    if status == http::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        return AttemptResult::Retry {
            error,
            retry_after,
            stale_key: false,
            data,
        };
    }
    if stale_key_available && is_stale_virtual_key(status, body) {
        return AttemptResult::Retry {
            error,
            retry_after: None,
            stale_key: true,
            data,
        };
    }
    AttemptResult::Terminal { error, data }
}

/// Bifrost's stale-virtual-key bodies: 401 `access_not_found` or 403
/// `access_blocked`, classified by body `type` so they are never confused
/// with the gateway wrapper's identity 403.
fn is_stale_virtual_key(status: http::StatusCode, body: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    let Some(body_type) = value.get("type").and_then(serde_json::Value::as_str) else {
        return false;
    };
    (status == http::StatusCode::UNAUTHORIZED && body_type == "access_not_found")
        || (status == http::StatusCode::FORBIDDEN && body_type == "access_blocked")
}

/// The delay before the next attempt: a seconds-form `Retry-After` is a
/// floor — exactly `after` clamped to `max_backoff`, never jittered down
/// (retrying earlier than the server asked usually burns the attempt on
/// another 429) — while the exponential path uses full jitter. `None` when
/// the deadline leaves no room, ending the loop with the last failure.
fn retryable_delay(
    policy: &RetryPolicy,
    attempt: u32,
    retry_after: Option<Duration>,
    deadline: tokio::time::Instant,
) -> Option<Duration> {
    let delay = if let Some(after) = retry_after {
        after.min(policy.max_backoff)
    } else {
        let base = policy
            .initial_backoff
            .saturating_mul(2u32.saturating_pow(attempt.saturating_sub(1)))
            .min(policy.max_backoff);
        // Full jitter: uniform in [0, base].
        Duration::from_secs_f64(base.as_secs_f64() * fastrand::f64())
    };
    let now = tokio::time::Instant::now();
    (now + delay < deadline).then_some(delay)
}

/// Records the completion data on the attempt's span: status, latency,
/// and — when the response reported them — token counts. Content is never
/// recorded.
fn record_completion(span: &tracing::Span, data: &AttemptData) {
    let AttemptData {
        status,
        latency,
        usage,
    } = data;
    if let Some(status) = status {
        span.record("status", *status);
    }
    let latency_ms = u64::try_from(latency.as_millis()).unwrap_or(u64::MAX);
    span.record("latency_ms", latency_ms);
    if let Some((input, output)) = usage {
        span.record("input_tokens", input);
        span.record("output_tokens", output);
    }
}

/// Emits the completion event inside the span. Events carry their own
/// fields for every subscriber (Eyes sees events, not `record()`ed span
/// fields), so this is the Eyes-visible record of a finished call — and it
/// must fire exactly once per logical call, when its outcome is final.
/// Unary calls emit here from the loop; streamed calls emit when their
/// body ends or errors (see `into_boxed_stream`), so the usage the SSE
/// body reports is in the event instead of a false zero.
fn emit_completion_event(span: &tracing::Span, data: &AttemptData) {
    let AttemptData {
        status,
        latency,
        usage,
    } = data;
    let latency_ms = u64::try_from(latency.as_millis()).unwrap_or(u64::MAX);
    span.in_scope(|| {
        tracing::info!(
            target: "cja_llm::http",
            status = status.unwrap_or(0),
            latency_ms,
            input_tokens = usage.map_or(0, |usage| usage.0),
            output_tokens = usage.map_or(0, |usage| usage.1),
            "gateway http call finished"
        );
    });
}

impl HttpClientExt for GatewayHttp {
    /// Sends a unary request: the attempt loop runs to a buffered 2xx body,
    /// then the lazy body resolves immediately to `U::from(bytes)`.
    fn send<T, U>(
        &self,
        req: http::Request<T>,
    ) -> impl Future<Output = HttpResult<http::Response<LazyBody<U>>>> + Send + 'static
    where
        T: Into<Bytes> + Send,
        U: From<Bytes> + Send + 'static,
    {
        let inner = self.inner.clone();
        let (parts, body) = req.into_parts();
        let body = body.into();
        async move {
            let LoopOutcome::Unary(response) = run_loop(inner, parts, body, Mode::Unary).await?
            else {
                unreachable!("the unary loop never returns a live stream");
            };
            Ok(response.map(|bytes| {
                let lazy: LazyBody<U> = Box::pin(async move { Ok(U::from(bytes)) });
                lazy
            }))
        }
    }

    /// Sends a multipart request through the same unary path. cja-llm never
    /// sends multipart; the method satisfies the trait.
    fn send_multipart<U>(
        &self,
        req: http::Request<MultipartForm>,
    ) -> impl Future<Output = HttpResult<http::Response<LazyBody<U>>>> + Send + 'static
    where
        U: From<Bytes> + Send + 'static,
    {
        let (mut parts, form) = req.into_parts();
        let (content_type, body) = form.encode();
        if let Ok(value) = http::HeaderValue::from_str(&content_type) {
            parts.headers.insert(http::header::CONTENT_TYPE, value);
        }
        let inner = self.inner.clone();
        async move {
            let LoopOutcome::Unary(response) = run_loop(inner, parts, body, Mode::Unary).await?
            else {
                unreachable!("the unary loop never returns a live stream");
            };
            Ok(response.map(|bytes| {
                let lazy: LazyBody<U> = Box::pin(async move { Ok(U::from(bytes)) });
                lazy
            }))
        }
    }

    /// Sends a streaming request: the attempt loop runs only to the 2xx
    /// response head; the body then streams frame by frame under the idle
    /// timeout. Dropping the returned stream cancels the request.
    fn send_streaming<T>(
        &self,
        req: http::Request<T>,
    ) -> impl Future<Output = HttpResult<StreamingResponse>> + Send
    where
        T: Into<Bytes> + Send,
    {
        let inner = self.inner.clone();
        let (parts, body) = req.into_parts();
        let body = body.into();
        async move {
            let LoopOutcome::Streamed(response) =
                run_loop(inner, parts, body, Mode::Streaming).await?
            else {
                unreachable!("the streaming loop never returns a buffered body");
            };
            Ok(response)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_reject_decision_is_pure() {
        let request = http::Request::post("/v1/chat/completions")
            .body(Full::new(Bytes::new()))
            .unwrap();
        // See the comment on should_retry_queue_reject: the middle case is
        // bounded by the real transport tests plus hyper's documented
        // message() contract, not by a hand-built fake.
        assert!(should_retry_queue_reject(Some(&request)));
        assert!(!should_retry_queue_reject(None));
    }

    /// A seconds-form `Retry-After` is a floor: exactly `after` clamped to
    /// `max_backoff`, never jittered down. The exponential path keeps full
    /// jitter within its base.
    #[test]
    fn retry_after_is_a_floor_not_a_jitter_ceiling() {
        let policy = RetryPolicy {
            max_attempts: 3,
            initial_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_secs(30),
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3600);

        for _ in 0..50 {
            assert_eq!(
                retryable_delay(&policy, 1, Some(Duration::from_secs(1)), deadline),
                Some(Duration::from_secs(1)),
                "a present Retry-After is honored exactly, never jittered"
            );
        }
        assert_eq!(
            retryable_delay(&policy, 1, Some(Duration::from_secs(60)), deadline),
            Some(Duration::from_secs(30)),
            "clamped to max_backoff"
        );

        for attempt in 1..=5u32 {
            let base = policy
                .initial_backoff
                .saturating_mul(2u32.saturating_pow(attempt.saturating_sub(1)))
                .min(policy.max_backoff);
            let delay = retryable_delay(&policy, attempt, None, deadline)
                .expect("the far deadline always leaves room");
            assert!(
                delay <= base,
                "the exponential path stays within its base: {delay:?} > {base:?}"
            );
        }
    }

    #[test]
    fn usage_extraction_reads_only_the_usage_object() {
        let body = serde_json::json!({
            "choices": [{"message": {"content": "secret-ish text"}}],
            "usage": {"prompt_tokens": 11, "completion_tokens": 7}
        });
        assert_eq!(response_usage(body.to_string().as_bytes()), Some((11, 7)));
        assert_eq!(response_usage(b"not json"), None);
        assert_eq!(
            response_usage(serde_json::json!({"usage": {}}).to_string().as_bytes()),
            None
        );
    }

    #[test]
    fn request_model_extracts_the_model_string() {
        let body = serde_json::json!({"model": "anthropic/claude-haiku-5-5", "messages": []});
        assert_eq!(
            request_model(body.to_string().as_bytes()).as_deref(),
            Some("anthropic/claude-haiku-5-5")
        );
        assert_eq!(request_model(b"multipart-bytes"), None);
    }

    #[test]
    fn scanner_finds_usage_across_chunk_splits() {
        let mut scanner = UsageScanner::default();
        let chunk = b"data: {\"choices\":[]}\n\ndata: {\"usage\":{\"prompt_tok";
        assert_eq!(scanner.scan(chunk), None);
        let rest = b"ens\":3,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n";
        assert_eq!(scanner.scan(rest), Some((3, 2)));
        // The deferred stream completion event reports the retained usage,
        // which only arrives with the final chunks.
        assert_eq!(scanner.last_usage(), Some((3, 2)));
        assert_eq!(UsageScanner::default().last_usage(), None);
        // The sentinel tells a normal completion (rig drops the body at
        // `[DONE]`) apart from a consumer cancellation.
        assert!(scanner.saw_done());
        assert!(!UsageScanner::default().saw_done());
    }
}
