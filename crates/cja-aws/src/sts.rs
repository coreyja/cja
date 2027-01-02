//! Lanyard token -> STS session, with every error stripped of response text.

use std::{error::Error as _, fmt::Write as _, io};

use jiff::Timestamp;
use serde::Deserialize;
use zeroize::Zeroizing;

use crate::{AwsCredentials, AwsCredentialsConfig, Error, cache::Session};

pub(crate) const STEP: &str = "AWS AssumeRoleWithWebIdentity";
const AUDIENCE: &str = "sts.amazonaws.com";
const INVALID_IDENTITY_TOKEN: &str = "InvalidIdentityToken";
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct AssumeRoleResponse {
    assume_role_with_web_identity_result: AssumeRoleResult,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct AssumeRoleResult {
    credentials: StsCredentials,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct StsCredentials {
    access_key_id: String,
    secret_access_key: Zeroizing<String>,
    session_token: Zeroizing<String>,
    expiration: Timestamp,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ErrorResponse {
    error: ErrorDetail,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ErrorDetail {
    code: Zeroizing<String>,
}

/// Mints a token and assumes the role. lanyard regenerates its signing key on
/// restart, so a restart between the two gives `InvalidIdentityToken`; that
/// gets one retry with a fresh token.
pub(crate) async fn exchange(
    http: &reqwest::Client,
    config: &AwsCredentialsConfig,
) -> Result<Session, Error> {
    match mint_and_assume(http, config).await {
        Err(
            error @ Error::Status {
                code: Some(INVALID_IDENTITY_TOKEN),
                ..
            },
        ) => {
            tracing::warn!(%error, "Retrying with a fresh lanyard token");
            mint_and_assume(http, config).await
        }
        result => result,
    }
}

async fn mint_and_assume(
    http: &reqwest::Client,
    config: &AwsCredentialsConfig,
) -> Result<Session, Error> {
    let token = cja_tailnet::lanyard_id_token(&config.lanyard_socket, AUDIENCE)
        .await
        .map_err(redact_lanyard)?;
    assume(http, config, &token).await
}

async fn assume(
    http: &reqwest::Client,
    config: &AwsCredentialsConfig,
    token: &str,
) -> Result<Session, Error> {
    let response = http
        .post(config.sts_endpoint.clone())
        .form(&[
            ("Action", "AssumeRoleWithWebIdentity"),
            ("Version", "2011-06-15"),
            ("RoleArn", &config.role_arn),
            ("RoleSessionName", &config.role_session_name),
            ("WebIdentityToken", token),
        ])
        .send()
        .await
        .map_err(|e| transport_error(STEP, e))?;
    let status = response.status();
    let body = read_body(response).await?;
    if !status.is_success() {
        return Err(Error::Status {
            step: STEP,
            status: status.as_u16(),
            code: error_code(&body),
        });
    }
    parse_credentials(&body).map(Session::new)
}

async fn read_body(mut response: reqwest::Response) -> Result<Zeroizing<Vec<u8>>, Error> {
    let mut bytes = Zeroizing::new(Vec::new());
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| transport_error(STEP, e))?
    {
        if chunk.len() > MAX_RESPONSE_BYTES - bytes.len() {
            return Err(step_error(STEP, "response exceeded 64 KiB"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn parse_credentials(body: &[u8]) -> Result<AwsCredentials, Error> {
    // The parse error can quote the input, so it is dropped.
    let malformed = || step_error(STEP, "malformed response");
    let parsed: AssumeRoleResponse = quick_xml::de::from_reader(body).map_err(|_| malformed())?;
    let StsCredentials {
        access_key_id,
        secret_access_key,
        session_token,
        expiration,
    } = parsed.assume_role_with_web_identity_result.credentials;
    if access_key_id.is_empty() || secret_access_key.is_empty() || session_token.is_empty() {
        return Err(malformed());
    }
    Ok(AwsCredentials {
        access_key_id,
        secret_access_key,
        session_token,
        expires_at: expiration,
    })
}

fn error_code(body: &[u8]) -> Option<&'static str> {
    let parsed: ErrorResponse = quick_xml::de::from_reader(body).ok()?;
    known_code(&parsed.error.code)
}

/// Returns our own literal, never the response's text: a code is untrusted and
/// could hold the token.
fn known_code(code: &str) -> Option<&'static str> {
    Some(match code {
        "AccessDenied" => "AccessDenied",
        "ExpiredTokenException" => "ExpiredTokenException",
        "IDPCommunicationError" => "IDPCommunicationError",
        "IDPRejectedClaim" => "IDPRejectedClaim",
        "InternalFailure" => "InternalFailure",
        INVALID_IDENTITY_TOKEN => INVALID_IDENTITY_TOKEN,
        "RegionDisabledException" => "RegionDisabledException",
        "ServiceUnavailable" => "ServiceUnavailable",
        "Throttling" => "Throttling",
        "ValidationError" => "ValidationError",
        _ => return None,
    })
}

/// `cja_tailnet::Error` can hold response text, so only its step, status and
/// transport reason are kept.
fn redact_lanyard(error: cja_tailnet::Error) -> Error {
    match error {
        cja_tailnet::Error::IdentityStatus { step, status, .. } => Error::Status {
            step,
            status,
            code: None,
        },
        cja_tailnet::Error::Identity { step, source } => {
            let reason = if let Some(e) = source.downcast_ref::<reqwest::Error>() {
                with_sources(e)
            } else if let Some(e) = source.downcast_ref::<io::Error>() {
                e.to_string()
            } else {
                // A `serde_json` message can quote the token.
                "malformed response".to_owned()
            };
            Error::Step { step, reason }
        }
        _ => step_error("lanyard ID token", "unexpected error"),
    }
}

/// Drops the URL, whose path is caller-supplied when the endpoint is overridden.
pub(crate) fn transport_error(step: &'static str, error: reqwest::Error) -> Error {
    Error::Step {
        step,
        reason: with_sources(&error.without_url()),
    }
}

fn with_sources(error: &reqwest::Error) -> String {
    let mut reason = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        let _ = write!(reason, ": {error}");
        source = error.source();
    }
    reason
}

fn step_error(step: &'static str, reason: &str) -> Error {
    Error::Step {
        step,
        reason: reason.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUCCESS: &str = r#"<AssumeRoleWithWebIdentityResponse xmlns="https://sts.amazonaws.com/doc/2011-06-15/">
  <AssumeRoleWithWebIdentityResult>
    <SubjectFromWebIdentityToken>app:test</SubjectFromWebIdentityToken>
    <Audience>sts.amazonaws.com</Audience>
    <AssumedRoleUser>
      <Arn>arn:aws:sts::123456789012:assumed-role/test/cja-aws</Arn>
      <AssumedRoleId>role-id:cja-aws</AssumedRoleId>
    </AssumedRoleUser>
    <Credentials>
      <SessionToken>canary-session-token</SessionToken>
      <SecretAccessKey>canary-secret-key</SecretAccessKey>
      <Expiration>2027-01-02T13:00:00Z</Expiration>
      <AccessKeyId>key-id</AccessKeyId>
    </Credentials>
    <Provider>arn:aws:iam::123456789012:oidc-provider/lanyard.coreyja.cafe</Provider>
  </AssumeRoleWithWebIdentityResult>
  <ResponseMetadata><RequestId>request-id</RequestId></ResponseMetadata>
</AssumeRoleWithWebIdentityResponse>"#;

    fn error_xml(code: &str) -> String {
        format!(
            r#"<ErrorResponse xmlns="https://sts.amazonaws.com/doc/2011-06-15/">
  <Error>
    <Type>Sender</Type>
    <Code>{code}</Code>
    <Message>The ID Token provided is not a valid JWT. (...)</Message>
  </Error>
  <RequestId>bdc7c4fd-331e-4757-930c-878173aa50e8</RequestId>
</ErrorResponse>"#
        )
    }

    #[test]
    fn parses_a_success_response() {
        let credentials = parse_credentials(SUCCESS.as_bytes()).unwrap();
        assert_eq!(credentials.access_key_id(), "key-id");
        assert_eq!(credentials.secret_access_key(), "canary-secret-key");
        assert_eq!(credentials.session_token(), "canary-session-token");
        assert_eq!(
            credentials.expires_at(),
            "2027-01-02T13:00:00Z".parse().unwrap()
        );
    }

    #[test]
    fn missing_empty_and_invalid_fields_are_malformed() {
        let cases = [
            SUCCESS.replace("<AccessKeyId>key-id</AccessKeyId>", ""),
            SUCCESS.replace("key-id", ""),
            SUCCESS.replace("canary-secret-key", ""),
            SUCCESS.replace("canary-session-token", ""),
            SUCCESS.replace("2027-01-02T13:00:00Z", "canary"),
            SUCCESS.replace("</Credentials>", ""),
            "not xml".to_owned(),
            String::new(),
        ];
        for body in cases {
            assert_ne!(body, SUCCESS);
            let error = parse_credentials(body.as_bytes()).unwrap_err();
            assert_eq!(
                error.to_string(),
                "AWS AssumeRoleWithWebIdentity failed: malformed response",
                "{body}"
            );
        }
    }

    #[test]
    fn only_known_error_codes_are_kept() {
        for code in ["InvalidIdentityToken", "AccessDenied", "Throttling"] {
            assert_eq!(error_code(error_xml(code).as_bytes()), Some(code));
        }
        for code in ["CanaryToken.1", "accessdenied", ""] {
            assert_eq!(error_code(error_xml(code).as_bytes()), None, "{code:?}");
        }
        assert_eq!(error_code(b"<html>Bad gateway</html>"), None);
        assert_eq!(error_code(b"AccessDenied"), None);
    }

    #[tokio::test]
    async fn response_body_is_capped_at_64_kib() {
        let response = |len| reqwest::Response::from(axum::http::Response::new(vec![b'x'; len]));

        let body = read_body(response(MAX_RESPONSE_BYTES)).await.unwrap();
        assert_eq!(body.len(), MAX_RESPONSE_BYTES);

        let error = read_body(response(MAX_RESPONSE_BYTES + 1))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "AWS AssumeRoleWithWebIdentity failed: response exceeded 64 KiB"
        );
    }
}
