//! Exactly one test: it installs a process-wide `TRACE` subscriber and proves
//! that no token or secret reaches logs, `Debug` output or errors.
#![cfg(unix)]

mod support;

use std::{
    error::Error as StdError,
    fmt::Write as _,
    io,
    path::Path,
    sync::{Arc, Mutex},
};

use cja_aws::Error;
use support::{FakeLanyard, failure, fake_sts, form, provider, provider_at, success, success_xml};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing_subscriber::fmt::{MakeWriter, format::FmtSpan};
use wiremock::{Request, Respond, ResponseTemplate};

const CANARIES: [&str; 3] = ["CanaryToken", "canary-secret-key", "canary-session-token"];
const HOUR: i64 = 3600;

#[derive(Clone, Default)]
struct SharedWriter(Arc<Mutex<Vec<u8>>>);

impl SharedWriter {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

impl<'a> MakeWriter<'a> for SharedWriter {
    type Writer = Self;

    fn make_writer(&'a self) -> Self {
        self.clone()
    }
}

impl io::Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[track_caller]
fn assert_no_canary(text: &str) {
    for canary in CANARIES {
        if let Some(line) = text.lines().find(|line| line.contains(canary)) {
            panic!("{canary} leaked: {line}");
        }
    }
}

/// `{}` and `{:?}` of the error and its whole `source()` chain are clean.
#[track_caller]
fn assert_clean_error(error: &Error) {
    let mut shown = String::new();
    let mut next: Option<&dyn StdError> = Some(error);
    while let Some(error) = next {
        writeln!(shown, "{error}\n{error:?}").unwrap();
        next = error.source();
    }
    assert_no_canary(&shown);
}

/// An STS error whose whole `<Code>` is the token it was sent.
fn token_as_code(status: u16) -> Box<dyn Respond> {
    Box::new(move |request: &Request| {
        let token = &form(request)["WebIdentityToken"];
        assert!(token.starts_with("CanaryToken."));
        failure(status, token, &format!("bad token {token}"))
    })
}

async fn cold_error(socket: &Path, script: Vec<Box<dyn Respond>>) -> Error {
    let sts = fake_sts(script).await;
    let error = provider(socket, &sts).credentials().await.unwrap_err();
    assert_clean_error(&error);
    error
}

async fn success_path() {
    let lanyard = FakeLanyard::start(None);
    let sts = fake_sts(vec![success(1, HOUR)]).await;
    let provider = provider(&lanyard.socket(), &sts);
    let credentials = provider.credentials().await.unwrap();
    // Positive control: the canaries really went through.
    assert_eq!(lanyard.mints(), 1);
    assert_eq!(credentials.secret_access_key(), "canary-secret-key-1");
    assert_eq!(credentials.session_token(), "canary-session-token-1");
    let shown = format!("{provider:?} {credentials:?}");
    assert!(shown.contains(support::ROLE) && shown.contains("key-id-1"));
    assert_no_canary(&shown);
}

async fn failed_renewal_path() {
    let lanyard = FakeLanyard::start(None);
    let sts = fake_sts(vec![success(1, 60), token_as_code(418)]).await;
    let provider = provider(&lanyard.socket(), &sts);
    provider.credentials().await.unwrap();
    let credentials = provider.credentials().await.unwrap();
    assert_eq!(credentials.access_key_id(), "key-id-1");
    assert_eq!(sts.received_requests().await.unwrap().len(), 2);
}

async fn sts_error_paths() {
    let lanyard = FakeLanyard::start(None);
    let error = cold_error(&lanyard.socket(), vec![token_as_code(403)]).await;
    assert!(matches!(
        error,
        Error::Status {
            status: 403,
            code: None,
            ..
        }
    ));

    // The second body parses up to a type mismatch that quotes its input.
    for body in [
        "canary-secret-key canary-session-token".to_owned(),
        success_xml(1, "canary-secret-key-as-expiration"),
    ] {
        let reply = ResponseTemplate::new(200).set_body_string(body);
        let error = cold_error(&lanyard.socket(), vec![Box::new(reply)]).await;
        assert_eq!(
            error.to_string(),
            "AWS AssumeRoleWithWebIdentity failed: malformed response"
        );
    }
}

/// STS drops the connection, so the error comes from reqwest, whose message
/// would quote the endpoint URL.
async fn sts_transport_error_path() {
    let lanyard = FakeLanyard::start(None);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/distinctive-endpoint-path",
        listener.local_addr().unwrap()
    );
    let server = tokio::spawn(async move { drop(listener.accept().await.unwrap()) });
    let error = provider_at(&lanyard.socket(), &endpoint)
        .credentials()
        .await
        .unwrap_err();
    server.await.unwrap();
    // Positive control: the token was minted, so the failure is at STS.
    assert_eq!(lanyard.mints(), 1);
    assert!(
        matches!(
            error,
            Error::Step {
                step: "AWS AssumeRoleWithWebIdentity",
                ..
            }
        ),
        "{error}"
    );
    let shown = format!("{error} {error:?}");
    assert!(!shown.contains("distinctive-endpoint-path"), "{shown}");
    assert_clean_error(&error);
}

async fn lanyard_error_paths() {
    let lanyard = FakeLanyard::start(Some((500, "could not sign CanaryToken.7")));
    assert_eq!(
        cold_error(&lanyard.socket(), vec![]).await.to_string(),
        "lanyard ID token returned HTTP 500 (no recognized error code)"
    );

    let lanyard = FakeLanyard::start(Some((200, r#""CanaryToken.8""#)));
    assert_eq!(
        cold_error(&lanyard.socket(), vec![]).await.to_string(),
        "lanyard ID token failed: malformed response"
    );
}

async fn truncated_lanyard_response_path() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("lanyard.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(br#"{"audience":"sts.amazonaws.com"}"#) {
            assert!(stream.read_buf(&mut request).await.unwrap() > 0);
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 500\r\n\r\n{\"token\":\"CanaryToken.9")
            .await
            .unwrap();
    });
    let error = cold_error(&socket, vec![]).await;
    server.await.unwrap();
    assert!(
        matches!(&error, Error::Step { step: "lanyard ID token", reason } if reason != "malformed response"),
        "{error}"
    );
}

#[tokio::test]
async fn no_secret_reaches_logs_debug_or_errors() {
    let capture = SharedWriter::default();
    // `try_init`, unlike `set_global_default`, also bridges the `log` crate,
    // which reqwest logs through.
    tracing_subscriber::fmt()
        .with_writer(capture.clone())
        .with_max_level(tracing::Level::TRACE)
        .with_span_events(FmtSpan::FULL)
        .with_ansi(false)
        .try_init()
        .expect("no other global subscriber");

    success_path().await;
    failed_renewal_path().await;
    sts_error_paths().await;
    sts_transport_error_path().await;
    lanyard_error_paths().await;
    truncated_lanyard_response_path().await;

    let logs = capture.text();
    let warning = logs
        .lines()
        .find(|line| line.contains("AWS credential renewal failed"))
        .expect("the failed renewal is logged");
    assert!(warning.contains("HTTP 418"), "{warning}");
    assert!(logs.contains("starting new connection"), "no reqwest logs");
    assert_no_canary(&logs);
}
