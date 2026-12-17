use crate::{
    CreationChallengeResponse, Error, Passkeys, RegisterPublicKeyCredential, ResidentPolicy,
    Result,
    challenge::{self, Registration},
    credentials,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use color_eyre::eyre::WrapErr;
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;
use webauthn_rs::prelude::{CredentialID, Passkey, PasskeyRegistration};
use webauthn_rs_proto::ResidentKeyRequirement;

#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq, Copy, Clone)]
pub enum Enrollment {
    Add,
    Recovery,
}

pub struct VerifiedRegistration {
    handle: Uuid,
    key: Passkey,
    hint: Option<bool>,
}
impl Passkeys {
    fn options(
        &self,
        handle: Uuid,
        username: &str,
        display: &str,
        exclude: Option<Vec<CredentialID>>,
    ) -> Result<(CreationChallengeResponse, PasskeyRegistration)> {
        let (mut options, state) = self
            .verifier
            .start_passkey_registration(handle, username, display, exclude)
            .wrap_err("start registration")?;
        let selection = options
            .public_key
            .authenticator_selection
            .as_mut()
            .ok_or(Error::InvalidConfig)?;
        selection.require_resident_key = matches!(self.resident, ResidentPolicy::Required);
        selection.resident_key = Some(match self.resident {
            ResidentPolicy::Preferred => ResidentKeyRequirement::Preferred,
            ResidentPolicy::Required => ResidentKeyRequirement::Required,
        });
        Ok((options, state))
    }
    #[tracing::instrument(skip_all)]
    pub async fn start_signup(
        &self,
        pool: &PgPool,
        session: Uuid,
        handle: Uuid,
        username: &str,
        display: &str,
        context: Value,
    ) -> Result<CreationChallengeResponse> {
        let (options, registration) = self.options(handle, username, display, None)?;
        challenge::store(
            pool,
            session,
            None,
            "registration",
            false,
            &Registration::Signup {
                handle,
                context,
                registration,
            },
        )
        .await?;
        Ok(options)
    }
    #[tracing::instrument(skip_all)]
    pub async fn start_enrollment(
        &self,
        pool: &PgPool,
        session: Uuid,
        owner: Uuid,
        purpose: Enrollment,
        username: &str,
        display: &str,
    ) -> Result<CreationChallengeResponse> {
        let ids = credentials::exclusions(pool, owner).await?;
        let (options, registration) = self.options(owner, username, display, Some(ids))?;
        challenge::store(
            pool,
            session,
            Some(owner),
            "registration",
            false,
            &Registration::Existing {
                purpose,
                registration,
            },
        )
        .await?;
        Ok(options)
    }
    fn verify(
        &self,
        handle: Uuid,
        response: &RegisterPublicKeyCredential,
        state: &PasskeyRegistration,
    ) -> Result<VerifiedRegistration> {
        let key = self
            .verifier
            .finish_passkey_registration(response, state)
            .map_err(|_| Error::Refused)?;
        Ok(VerifiedRegistration {
            handle,
            key,
            hint: response.extensions.cred_props.as_ref().and_then(|p| p.rk),
        })
    }
    #[tracing::instrument(skip_all)]
    pub async fn finish_signup(
        &self,
        pool: &PgPool,
        session: Uuid,
        response: RegisterPublicKeyCredential,
    ) -> Result<(VerifiedRegistration, Value)> {
        let (
            Registration::Signup {
                handle,
                context,
                registration,
            },
            _,
        ) = challenge::consume(pool, session, None, "registration").await?
        else {
            return Err(Error::Refused);
        };
        Ok((self.verify(handle, &response, &registration)?, context))
    }
    #[tracing::instrument(skip_all)]
    pub async fn finish_enrollment(
        &self,
        pool: &PgPool,
        session: Uuid,
        owner: Uuid,
        purpose: Enrollment,
        response: RegisterPublicKeyCredential,
    ) -> Result<VerifiedRegistration> {
        let (
            Registration::Existing {
                purpose: expected,
                registration,
            },
            _,
        ) = challenge::consume(pool, session, Some(owner), "registration").await?
        else {
            return Err(Error::Refused);
        };
        if expected != purpose {
            return Err(Error::Refused);
        }
        self.verify(owner, &response, &registration)
    }
}
impl VerifiedRegistration {
    pub fn handle(&self) -> Uuid {
        self.handle
    }
    /// Unsigned client hint. Never use for authorization.
    pub fn resident_hint(&self) -> Option<bool> {
        self.hint
    }
    #[tracing::instrument(skip_all)]
    pub async fn insert(self, tx: &mut Transaction<'_, Postgres>, name: &str) -> Result<Uuid> {
        let id = URL_SAFE_NO_PAD.encode(self.key.cred_id());
        let json = serde_json::to_value(self.key).wrap_err("encode passkey")?;
        let result = sqlx::query_scalar(
            "INSERT INTO passkey_credentials(user_id, credential_id, passkey, name)
         VALUES($1, $2, $3, $4)
         RETURNING passkey_id",
        )
        .bind(self.handle)
        .bind(id)
        .bind(json)
        .bind(credentials::normalize(name)?)
        .fetch_one(&mut **tx)
        .await;
        if let Err(sqlx::Error::Database(e)) = &result
            && e.code().as_deref() == Some("23505")
            && e.constraint() == Some("passkey_credentials_credential_id_key")
        {
            return Err(Error::DuplicateCredential);
        }
        Ok(result.wrap_err("insert passkey")?)
    }
}
