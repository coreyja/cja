use crate::{Error, Passkeys, PublicKeyCredential, RequestChallengeResponse, Result, challenge};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use color_eyre::eyre::WrapErr;
use sqlx::{PgPool, Postgres, Row, Transaction};
use uuid::Uuid;
use webauthn_rs::prelude::{DiscoverableAuthentication, DiscoverableKey, Passkey};

pub struct LoginAttempt<'a> {
    rp: &'a Passkeys,
    assertion: PublicKeyCredential,
    state: DiscoverableAuthentication,
    is_cli_auth: bool,
}
#[derive(Debug)]
pub struct Authenticated {
    pub user_id: Uuid,
    pub passkey_id: Uuid,
    pub is_cli_auth: bool,
}
impl Passkeys {
    #[tracing::instrument(skip_all)]
    pub async fn start_login(
        &self,
        pool: &PgPool,
        session: Uuid,
        is_cli_auth: bool,
    ) -> Result<RequestChallengeResponse> {
        let (options, state) = self
            .verifier
            .start_discoverable_authentication()
            .wrap_err("start login")?;
        challenge::store(pool, session, None, "authentication", is_cli_auth, &state).await?;
        Ok(options)
    }
    #[tracing::instrument(skip_all)]
    pub async fn consume_login(
        &self,
        pool: &PgPool,
        session: Uuid,
        assertion: PublicKeyCredential,
    ) -> Result<LoginAttempt<'_>> {
        let (state, is_cli_auth) =
            challenge::consume(pool, session, None, "authentication").await?;
        Ok(LoginAttempt {
            rp: self,
            state,
            assertion,
            is_cli_auth,
        })
    }
}
impl LoginAttempt<'_> {
    /// Commit immediately on success. Never acquire an account lock after this key lock.
    #[tracing::instrument(skip_all)]
    pub async fn verify(self, tx: &mut Transaction<'_, Postgres>) -> Result<Authenticated> {
        let id = self.assertion.get_credential_id();
        let row = sqlx::query(
            "SELECT passkey_id, user_id, passkey
         FROM passkey_credentials
         WHERE credential_id=$1 FOR UPDATE",
        )
        .bind(URL_SAFE_NO_PAD.encode(id))
        .fetch_optional(&mut **tx)
        .await
        .wrap_err("lock passkey")?
        .ok_or(Error::Refused)?;
        let user_id: Uuid = row.try_get("user_id").wrap_err("read owner")?;
        let passkey_id: Uuid = row.try_get("passkey_id").wrap_err("read key ID")?;
        if self
            .assertion
            .get_user_unique_id()
            .is_some_and(|h| h != user_id.as_bytes())
        {
            return Err(Error::Refused);
        }
        let mut stored: Passkey =
            serde_json::from_value(row.try_get("passkey").wrap_err("read key")?)
                .wrap_err("decode key")?;
        if stored.cred_id().as_ref() != id {
            return Err(Error::Refused);
        }
        // Includes CredentialPossibleCompromise. Updating the counter alone cannot reject stale assertions.
        let result = self
            .rp
            .verifier
            .finish_discoverable_authentication(
                &self.assertion,
                self.state,
                &[DiscoverableKey::from(stored.clone())],
            )
            .map_err(|_| Error::Refused)?;
        stored.update_credential(&result).ok_or(Error::Refused)?;
        let json = serde_json::to_value(stored).wrap_err("encode updated key")?;
        let rows = sqlx::query(
            "UPDATE passkey_credentials
         SET passkey=$1, last_used_at=clock_timestamp()
         WHERE passkey_id=$2 AND user_id=$3",
        )
        .bind(json)
        .bind(passkey_id)
        .bind(user_id)
        .execute(&mut **tx)
        .await
        .wrap_err("record login")?;
        if rows.rows_affected() != 1 {
            return Err(Error::Refused);
        }
        Ok(Authenticated {
            user_id,
            passkey_id,
            is_cli_auth: self.is_cli_auth,
        })
    }
}
