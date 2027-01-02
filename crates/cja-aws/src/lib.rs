//! Short-lived AWS credentials from an app's lanyard identity, with no stored
//! AWS key.
//!
//! [`LanyardCredentialProvider`] mints a lanyard token over the app's Unix
//! socket, exchanges it at STS with `AssumeRoleWithWebIdentity`, and keeps the
//! session in memory. It renews on demand, before the session expires, so
//! [`LanyardCredentialProvider::credentials`] is cheap to call per request.

use std::{fmt, path::PathBuf, sync::Arc, time::Duration};

use jiff::Timestamp;
use url::{Host, Url};
use zeroize::Zeroizing;

mod cache;
mod sts;

const HTTP_TIMEOUT: Duration = Duration::from_secs(10);

/// Errors name the failed step and never carry response text, which can quote
/// a token or secret. For the same reason no variant has a `source()`.
#[derive(Debug, Clone, thiserror::Error)]
pub enum Error {
    #[error("invalid AWS credentials config: {0}")]
    Config(String),
    #[error("{step} failed: {reason}")]
    Step { step: &'static str, reason: String },
    /// `code` is a known STS error code, e.g. `AccessDenied`. It is never text
    /// copied from the response; an unknown code is `None`.
    #[error("{step} returned HTTP {status} ({})", .code.unwrap_or("no recognized error code"))]
    Status {
        step: &'static str,
        status: u16,
        code: Option<&'static str>,
    },
}

/// Which role to assume, and where to reach lanyard and STS. None of it is
/// secret.
#[derive(Debug, Clone)]
pub struct AwsCredentialsConfig {
    pub role_arn: String,
    sts_endpoint: Url,
    pub lanyard_socket: PathBuf,
    /// Shown in `CloudTrail`. Default `cja-aws`.
    pub role_session_name: String,
}

impl AwsCredentialsConfig {
    /// Uses the regional STS endpoint in the `amazonaws.com` partition and the
    /// default lanyard socket.
    pub fn new(role_arn: impl Into<String>, region: &str) -> Result<Self, Error> {
        let role_arn = role_arn.into();
        if role_arn.is_empty() {
            return Err(Error::Config("the role ARN must not be empty".into()));
        }
        // The region becomes part of the host the token is sent to, so it must
        // not be able to change that host.
        let valid_region = !region.is_empty()
            && region
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'));
        if !valid_region {
            return Err(Error::Config(
                "the AWS region must be non-empty and use only a-z, 0-9 and -".into(),
            ));
        }
        let sts_endpoint = Url::parse(&format!("https://sts.{region}.amazonaws.com/"))
            .map_err(|_| Error::Config("the AWS region does not form a valid hostname".into()))?;
        Ok(Self {
            role_arn,
            sts_endpoint,
            lanyard_socket: PathBuf::from(cja_tailnet::LANYARD_SOCKET),
            role_session_name: "cja-aws".to_owned(),
        })
    }

    /// Overrides the STS endpoint: any `https` URL, or `http` to a literal
    /// loopback IP. The web-identity token is sent there, and `Debug` prints
    /// it, so userinfo, a query string and a fragment are rejected.
    pub fn with_sts_endpoint(mut self, endpoint: &str) -> Result<Self, Error> {
        // Never quote the value: a rejected one may hold a credential.
        let invalid = |rule: &str| Error::Config(format!("the STS endpoint {rule}"));
        let url = Url::parse(endpoint).map_err(|_| invalid("is not a valid URL"))?;
        let loopback = match url.host() {
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            _ => false,
        };
        if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
            return Err(invalid("must use https, or http to a loopback IP"));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(invalid("must not contain a username or password"));
        }
        if url.query().is_some() {
            return Err(invalid("must not contain a query string"));
        }
        if url.fragment().is_some() {
            return Err(invalid("must not contain a fragment"));
        }
        self.sts_endpoint = url;
        Ok(self)
    }

    /// Reads the config from the environment. An empty value counts as unset.
    ///
    /// | Variable | Default |
    /// |---|---|
    /// | `AWS_ROLE_ARN` | required |
    /// | `AWS_REGION` | required |
    /// | `LANYARD_SOCKET` | `/run/lanyard/lanyard.sock` |
    pub fn from_env() -> Result<Self, Error> {
        Self::from_lookup(|var| std::env::var(var).ok())
    }

    fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, Error> {
        let get = |var: &str| get(var).filter(|value| !value.is_empty());
        let required =
            |var: &str| get(var).ok_or_else(|| Error::Config(format!("{var} must be set")));
        let mut config = Self::new(required("AWS_ROLE_ARN")?, &required("AWS_REGION")?)?;
        if let Some(socket) = get("LANYARD_SOCKET") {
            config.lanyard_socket = PathBuf::from(socket);
        }
        Ok(config)
    }
}

/// One STS session's credentials. They are only valid together.
pub struct AwsCredentials {
    access_key_id: String,
    secret_access_key: Zeroizing<String>,
    session_token: Zeroizing<String>,
    expires_at: Timestamp,
}

impl AwsCredentials {
    pub fn access_key_id(&self) -> &str {
        &self.access_key_id
    }

    pub fn secret_access_key(&self) -> &str {
        &self.secret_access_key
    }

    pub fn session_token(&self) -> &str {
        &self.session_token
    }

    pub fn expires_at(&self) -> Timestamp {
        self.expires_at
    }
}

impl fmt::Debug for AwsCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AwsCredentials")
            .field("access_key_id", &self.access_key_id)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// Supplies current AWS credentials for one role. Share one per role.
pub struct LanyardCredentialProvider {
    config: AwsCredentialsConfig,
    http: reqwest::Client,
    cache: cache::SessionCache,
}

impl LanyardCredentialProvider {
    /// Makes no request; the first [`Self::credentials`] call does.
    pub fn new(config: AwsCredentialsConfig) -> Result<Self, Error> {
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            // Never re-send the token to another host.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| sts::transport_error("building HTTP client", e))?;
        Ok(Self {
            config,
            http,
            cache: cache::SessionCache::default(),
        })
    }

    /// The current credentials, from memory unless the session is missing or
    /// close to expiry. Only one renewal runs at a time. If it fails while the
    /// session is still valid, the failure is logged and the current
    /// credentials are returned.
    pub async fn credentials(&self) -> Result<Arc<AwsCredentials>, Error> {
        self.cache
            .get_or_renew(|| sts::exchange(&self.http, &self.config))
            .await
    }
}

impl fmt::Debug for LanyardCredentialProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LanyardCredentialProvider")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    const ROLE: &str = "arn:aws:iam::123456789012:role/test";

    fn lookup(vars: &[(&str, &str)]) -> Result<AwsCredentialsConfig, Error> {
        AwsCredentialsConfig::from_lookup(|var| {
            vars.iter()
                .find(|(name, _)| *name == var)
                .map(|(_, value)| (*value).to_owned())
        })
    }

    #[test]
    fn env_requires_role_and_region_and_defaults_the_socket() {
        let config = lookup(&[("AWS_ROLE_ARN", ROLE), ("AWS_REGION", "eu-west-2")]).unwrap();
        assert_eq!(config.role_arn, ROLE);
        assert_eq!(
            config.sts_endpoint.as_str(),
            "https://sts.eu-west-2.amazonaws.com/"
        );
        assert_eq!(
            config.lanyard_socket,
            Path::new("/run/lanyard/lanyard.sock")
        );

        let config = lookup(&[
            ("AWS_ROLE_ARN", ROLE),
            ("AWS_REGION", "us-east-1"),
            ("LANYARD_SOCKET", "/tmp/other.sock"),
        ])
        .unwrap();
        assert_eq!(config.lanyard_socket, Path::new("/tmp/other.sock"));
    }

    #[test]
    fn empty_env_values_count_as_unset() {
        let config = lookup(&[
            ("AWS_ROLE_ARN", ROLE),
            ("AWS_REGION", "us-east-1"),
            ("LANYARD_SOCKET", ""),
        ])
        .unwrap();
        assert_eq!(
            config.lanyard_socket,
            Path::new("/run/lanyard/lanyard.sock")
        );

        for (vars, missing) in [
            (vec![("AWS_REGION", "us-east-1")], "AWS_ROLE_ARN"),
            (
                vec![("AWS_ROLE_ARN", ""), ("AWS_REGION", "us-east-1")],
                "AWS_ROLE_ARN",
            ),
            (vec![("AWS_ROLE_ARN", ROLE)], "AWS_REGION"),
            (
                vec![("AWS_ROLE_ARN", ROLE), ("AWS_REGION", "")],
                "AWS_REGION",
            ),
        ] {
            assert_eq!(
                lookup(&vars).unwrap_err().to_string(),
                format!("invalid AWS credentials config: {missing} must be set")
            );
        }
    }

    #[test]
    fn region_cannot_change_the_sts_host() {
        let config = AwsCredentialsConfig::new(ROLE, "us-east-1").unwrap();
        assert_eq!(
            config.sts_endpoint.as_str(),
            "https://sts.us-east-1.amazonaws.com/"
        );
        for region in [
            "",
            "us-east-1.evil.com/",
            "us-east-1#",
            "a@evil",
            "US-EAST-1",
        ] {
            assert!(
                matches!(
                    AwsCredentialsConfig::new(ROLE, region),
                    Err(Error::Config(_))
                ),
                "accepted {region:?}"
            );
        }
    }

    #[test]
    fn empty_role_is_rejected() {
        assert!(matches!(
            AwsCredentialsConfig::new("", "us-east-1"),
            Err(Error::Config(_))
        ));
    }

    #[test]
    fn sts_endpoint_must_be_https_or_loopback() {
        let config = AwsCredentialsConfig::new(ROLE, "us-east-1").unwrap();
        for (endpoint, stored) in [
            (
                "https://sts.cn-north-1.amazonaws.com.cn/",
                "https://sts.cn-north-1.amazonaws.com.cn/",
            ),
            ("http://127.0.0.1:1234", "http://127.0.0.1:1234/"),
            ("http://[::1]:1234", "http://[::1]:1234/"),
        ] {
            let config = config.clone().with_sts_endpoint(endpoint).unwrap();
            assert_eq!(config.sts_endpoint.as_str(), stored);
        }

        for (endpoint, rule) in [
            ("http://sts.example.com/canary", "https"),
            ("http://localhost:1234/canary", "https"),
            ("http://10.0.0.1/canary", "https"),
            ("ftp://127.0.0.1/canary", "https"),
            ("https://canary@sts.example.com/", "username"),
            ("https://:canary@sts.example.com/", "username"),
            ("https://sts.example.com/?canary", "query"),
            ("https://sts.example.com/#canary", "fragment"),
            ("canary not a url", "valid URL"),
        ] {
            let error = config.clone().with_sts_endpoint(endpoint).unwrap_err();
            let shown = format!("{error} {error:?}");
            assert!(shown.contains(rule), "{endpoint}: {shown}");
            assert!(!shown.contains("canary"), "{endpoint}: {shown}");
        }
    }
}
