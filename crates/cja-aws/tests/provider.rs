//! The whole exchange through the public API, against fake lanyard and STS.
#![cfg(unix)]

mod support;

use std::{collections::BTreeMap, sync::Arc};

use cja_aws::Error;
use support::{FakeLanyard, ROLE, failure, fake_sts, form, provider, success};
use wiremock::{MockServer, ResponseTemplate};

const HOUR: i64 = 3600;

async fn sts_requests(sts: &MockServer) -> Vec<wiremock::Request> {
    sts.received_requests().await.unwrap()
}

#[tokio::test]
async fn first_call_assumes_the_role_and_later_calls_reuse_it() {
    let lanyard = FakeLanyard::start(None);
    let sts = fake_sts(vec![success(1, HOUR)]).await;
    let provider = provider(&lanyard.socket(), &sts);

    for _ in 0..3 {
        let credentials = provider.credentials().await.unwrap();
        assert_eq!(credentials.access_key_id(), "key-id-1");
        assert_eq!(credentials.secret_access_key(), "canary-secret-key-1");
        assert_eq!(credentials.session_token(), "canary-session-token-1");
    }

    assert_eq!(lanyard.mints(), 1);
    let requests = sts_requests(&sts).await;
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method.as_str(), "POST");
    assert_eq!(request.url.path(), "/");
    assert_eq!(request.url.query(), None);
    assert!(!request.headers.contains_key("authorization"));
    let expected = BTreeMap::from(
        [
            ("Action", "AssumeRoleWithWebIdentity"),
            ("Version", "2011-06-15"),
            ("RoleArn", ROLE),
            ("RoleSessionName", "cja-aws"),
            ("WebIdentityToken", "CanaryToken.1"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned())),
    );
    assert_eq!(form(request), expected);
}

#[tokio::test]
async fn concurrent_calls_near_expiry_renew_once() {
    let lanyard = FakeLanyard::start(None);
    let sts = fake_sts(vec![success(1, 60), success(2, HOUR)]).await;
    let provider = Arc::new(provider(&lanyard.socket(), &sts));
    let first = provider.credentials().await.unwrap();
    assert_eq!(first.access_key_id(), "key-id-1");

    let calls: Vec<_> = (0..10)
        .map(|_| {
            let provider = provider.clone();
            tokio::spawn(async move { provider.credentials().await })
        })
        .collect();
    for call in calls {
        call.await.unwrap().unwrap();
    }

    let later = provider.credentials().await.unwrap();
    assert_eq!(later.access_key_id(), "key-id-2");
    assert_eq!(sts_requests(&sts).await.len(), 2);
    assert_eq!(lanyard.mints(), 2);
}

#[tokio::test]
async fn failed_renewal_keeps_the_valid_session() {
    let lanyard = FakeLanyard::start(None);
    let outage = || Box::new(failure(500, "InternalFailure", "down"));
    let sts = fake_sts(vec![success(1, 60), outage(), outage(), outage()]).await;
    let provider = provider(&lanyard.socket(), &sts);
    provider.credentials().await.unwrap();

    let credentials = provider.credentials().await.unwrap();
    assert_eq!(credentials.access_key_id(), "key-id-1");
    assert_eq!(sts_requests(&sts).await.len(), 2);
}

#[tokio::test]
async fn invalid_identity_token_is_retried_with_a_fresh_token() {
    let lanyard = FakeLanyard::start(None);
    let invalid = Box::new(failure(400, "InvalidIdentityToken", "no key"));
    let sts = fake_sts(vec![invalid, success(1, HOUR)]).await;

    let credentials = provider(&lanyard.socket(), &sts)
        .credentials()
        .await
        .unwrap();

    assert_eq!(credentials.access_key_id(), "key-id-1");
    assert_eq!(lanyard.mints(), 2);
    let tokens: Vec<_> = sts_requests(&sts)
        .await
        .iter()
        .map(|request| form(request)["WebIdentityToken"].clone())
        .collect();
    assert_eq!(tokens, ["CanaryToken.1", "CanaryToken.2"]);
}

#[tokio::test]
async fn invalid_identity_token_is_retried_only_once() {
    let lanyard = FakeLanyard::start(None);
    let invalid = || Box::new(failure(400, "InvalidIdentityToken", "no key"));
    let sts = fake_sts(vec![invalid(), invalid(), success(1, HOUR)]).await;

    let error = provider(&lanyard.socket(), &sts)
        .credentials()
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "AWS AssumeRoleWithWebIdentity returned HTTP 400 (InvalidIdentityToken)"
    );
    assert_eq!(sts_requests(&sts).await.len(), 2);
}

#[tokio::test]
async fn access_denied_is_not_retried() {
    let lanyard = FakeLanyard::start(None);
    let denied = Box::new(failure(403, "AccessDenied", "no"));
    let sts = fake_sts(vec![denied, success(1, HOUR)]).await;

    let error = provider(&lanyard.socket(), &sts)
        .credentials()
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        Error::Status {
            status: 403,
            code: Some("AccessDenied"),
            ..
        }
    ));
    assert_eq!(sts_requests(&sts).await.len(), 1);
}

#[tokio::test]
async fn missing_socket_names_the_lanyard_step() {
    let dir = tempfile::tempdir().unwrap();
    let sts = fake_sts(vec![success(1, HOUR)]).await;

    let error = provider(&dir.path().join("missing.sock"), &sts)
        .credentials()
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        Error::Step {
            step: "lanyard ID token",
            ..
        }
    ));
    assert!(sts_requests(&sts).await.is_empty());
}

#[tokio::test]
async fn redirects_are_not_followed() {
    let lanyard = FakeLanyard::start(None);
    let target = fake_sts(vec![success(1, HOUR)]).await;
    // A 307 would re-send the body, token included.
    for status in [302, 307] {
        let redirect = ResponseTemplate::new(status).insert_header("location", target.uri());
        let sts = fake_sts(vec![Box::new(redirect)]).await;
        let error = provider(&lanyard.socket(), &sts)
            .credentials()
            .await
            .unwrap_err();
        assert!(
            matches!(error, Error::Status { status: got, code: None, .. } if got == status),
            "{error}"
        );
    }
    assert!(sts_requests(&target).await.is_empty());
}
