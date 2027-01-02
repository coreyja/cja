//! A fake lanyard on a real Unix socket and a scripted fake STS.

use std::{
    collections::{BTreeMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{Json, Router, http::StatusCode, routing::post};
use cja_aws::{AwsCredentialsConfig, LanyardCredentialProvider};
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate, matchers::any};

pub const ROLE: &str = "arn:aws:iam::123456789012:role/test";

pub struct FakeLanyard {
    dir: tempfile::TempDir,
    mints: Arc<AtomicUsize>,
}

impl FakeLanyard {
    /// Mints `CanaryToken.<n>` with a rising `n`, or always gives `answer`.
    pub fn start(answer: Option<(u16, &'static str)>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mints = Arc::new(AtomicUsize::new(0));
        let counter = mints.clone();
        let handler = move |Json(request): Json<Value>| async move {
            assert_eq!(request, json!({"audience": "sts.amazonaws.com"}));
            let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
            match answer {
                Some((status, body)) => (StatusCode::from_u16(status).unwrap(), body.to_owned()),
                None => (
                    StatusCode::OK,
                    json!({"token": format!("CanaryToken.{n}")}).to_string(),
                ),
            }
        };
        let app = Router::new().route("/token", post(handler));
        let listener = tokio::net::UnixListener::bind(dir.path().join("lanyard.sock")).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        Self { dir, mints }
    }

    pub fn socket(&self) -> PathBuf {
        self.dir.path().join("lanyard.sock")
    }

    pub fn mints(&self) -> usize {
        self.mints.load(Ordering::SeqCst)
    }
}

struct Script(Mutex<VecDeque<Box<dyn Respond>>>);

impl Respond for Script {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        match self.0.lock().unwrap().pop_front() {
            Some(reply) => reply.respond(request),
            // Distinctive, so an unexpected extra request fails visibly.
            None => ResponseTemplate::new(599),
        }
    }
}

/// Answers requests with `script`, in order.
pub async fn fake_sts(script: Vec<Box<dyn Respond>>) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(Script(Mutex::new(script.into())))
        .mount(&server)
        .await;
    server
}

pub fn provider(socket: &Path, sts: &MockServer) -> LanyardCredentialProvider {
    provider_at(socket, &sts.uri())
}

pub fn provider_at(socket: &Path, sts_endpoint: &str) -> LanyardCredentialProvider {
    let mut config = AwsCredentialsConfig::new(ROLE, "us-east-1")
        .unwrap()
        .with_sts_endpoint(sts_endpoint)
        .unwrap();
    socket.clone_into(&mut config.lanyard_socket);
    LanyardCredentialProvider::new(config).unwrap()
}

/// Session `n`, with `key-id-<n>` and canary secrets.
pub fn success_xml(n: u32, expiration: &str) -> String {
    format!(
        r#"<AssumeRoleWithWebIdentityResponse xmlns="https://sts.amazonaws.com/doc/2011-06-15/">
  <AssumeRoleWithWebIdentityResult>
    <Audience>sts.amazonaws.com</Audience>
    <Credentials>
      <SessionToken>canary-session-token-{n}</SessionToken>
      <SecretAccessKey>canary-secret-key-{n}</SecretAccessKey>
      <Expiration>{expiration}</Expiration>
      <AccessKeyId>key-id-{n}</AccessKeyId>
    </Credentials>
  </AssumeRoleWithWebIdentityResult>
</AssumeRoleWithWebIdentityResponse>"#
    )
}

pub fn success(n: u32, expires_in_secs: i64) -> Box<dyn Respond> {
    let expiration = Timestamp::now() + SignedDuration::from_secs(expires_in_secs);
    Box::new(ResponseTemplate::new(200).set_body_string(success_xml(n, &expiration.to_string())))
}

pub fn failure(status: u16, code: &str, message: &str) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_string(format!(
        r#"<ErrorResponse xmlns="https://sts.amazonaws.com/doc/2011-06-15/">
  <Error><Type>Sender</Type><Code>{code}</Code><Message>{message}</Message></Error>
  <RequestId>request-id</RequestId>
</ErrorResponse>"#
    ))
}

pub fn form(request: &Request) -> BTreeMap<String, String> {
    url::form_urlencoded::parse(&request.body)
        .into_owned()
        .collect()
}
