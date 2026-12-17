use crate::{Enrollment, Error, Result};
use color_eyre::eyre::WrapErr;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sqlx::{PgPool, Row};
use uuid::Uuid;
use webauthn_rs::prelude::PasskeyRegistration;

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind")]
pub(crate) enum Registration {
    #[serde(rename = "signup-v1")]
    Signup {
        handle: Uuid,
        context: serde_json::Value,
        registration: PasskeyRegistration,
    },
    #[serde(rename = "existing-v1")]
    Existing {
        purpose: Enrollment,
        registration: PasskeyRegistration,
    },
}

pub(crate) async fn store(
    pool: &PgPool,
    session: Uuid,
    owner: Option<Uuid>,
    kind: &str,
    cli: bool,
    state: &impl Serialize,
) -> Result<()> {
    let json = serde_json::to_string(state).wrap_err("encode challenge")?;
    sqlx::query(
        "INSERT INTO webauthn_challenges(session_id, user_id, state, kind, is_cli_auth, expires_at, created_at)
         VALUES ($1, $2, $3, $4, $5, clock_timestamp()+interval '300 seconds', clock_timestamp())
         ON CONFLICT(session_id) DO UPDATE
         SET user_id=excluded.user_id, state=excluded.state,
         kind=excluded.kind, is_cli_auth=excluded.is_cli_auth,
         expires_at=excluded.expires_at, created_at=excluded.created_at",
    )
    .bind(session)
    .bind(owner)
    .bind(json)
    .bind(kind)
    .bind(cli)
    .execute(pool)
    .await
    .wrap_err("replace challenge")?;
    Ok(())
}

pub(crate) async fn consume<T: DeserializeOwned>(
    pool: &PgPool,
    session: Uuid,
    owner: Option<Uuid>,
    kind: &str,
) -> Result<(T, bool)> {
    let row = sqlx::query(
        "DELETE FROM webauthn_challenges WHERE session_id=$1 AND kind=$2
         AND user_id IS NOT DISTINCT FROM $3 AND expires_at>clock_timestamp() RETURNING state,is_cli_auth",
    )
    .bind(session)
    .bind(kind)
    .bind(owner)
    .fetch_optional(pool)
    .await
    .wrap_err("consume challenge")?
    .ok_or(Error::Refused)?;
    let state: &str = row.try_get("state").wrap_err("read state")?;
    Ok((
        serde_json::from_str(state).wrap_err("decode challenge")?,
        row.try_get("is_cli_auth").wrap_err("read CLI hint")?,
    ))
}
