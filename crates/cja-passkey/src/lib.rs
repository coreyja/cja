//! Passkeys for app-owned accounts. See README.md for the host transaction and session contract.
mod authentication;
mod challenge;
pub mod contract;
mod credentials;
mod registration;

pub use authentication::{Authenticated, LoginAttempt};
pub use contract::{ContractError, ContractProblem, check_schema};
pub use credentials::{CredentialSummary, RevokeOutcome, list, rename, revoke};
pub use registration::{Enrollment, VerifiedRegistration};
use url::Url;
pub use webauthn_rs::prelude::{
    CreationChallengeResponse, PublicKeyCredential, RegisterPublicKeyCredential,
    RequestChallengeResponse,
};
use webauthn_rs::prelude::{Webauthn, WebauthnBuilder};

pub const SCHEMA_SQL: &str = include_str!("../schema.sql");
pub const CLIENT_JS: &str = include_str!("../frontend/passkeys.mjs");

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid relying party configuration")]
    InvalidConfig,
    #[error("ceremony refused")]
    Refused,
    #[error("credential name exceeds 100 characters")]
    InvalidName,
    #[error("credential already registered")]
    DuplicateCredential,
    #[error("internal passkey error")]
    Internal(#[from] color_eyre::Report),
}
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy)]
pub enum ResidentPolicy {
    Preferred,
    Required,
}
pub struct Passkeys {
    verifier: Webauthn,
    resident: ResidentPolicy,
}
impl Passkeys {
    pub fn new(rp_id: &str, rp_name: &str, origin: Url, resident: ResidentPolicy) -> Result<Self> {
        if !(origin.scheme() == "https"
            || (origin.scheme() == "http" && origin.domain() == Some("localhost")))
            || origin.domain().is_none_or(|host| host.contains('*'))
            || origin.path() != "/"
            || !origin.username().is_empty()
            || origin.password().is_some()
            || origin.query().is_some()
            || origin.fragment().is_some()
            || rp_id.is_empty()
            || rp_id.contains('*')
            || rp_name.trim().is_empty()
        {
            return Err(Error::InvalidConfig);
        }
        let verifier = WebauthnBuilder::new(rp_id, &origin)
            .and_then(|b| b.rp_name(rp_name).build())
            .map_err(|_| Error::InvalidConfig)?;
        drop(origin);
        Ok(Self { verifier, resident })
    }
}
