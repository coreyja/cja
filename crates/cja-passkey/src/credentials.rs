use crate::{Error, Result};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use color_eyre::eyre::WrapErr;
use sqlx::{PgPool, Postgres, Row, Transaction};
use uuid::Uuid;
use webauthn_rs::prelude::CredentialID;

pub(crate) fn normalize(name: &str) -> Result<&str> {
    let name = name.trim();
    match name.chars().count() {
        0 => Ok("Passkey"),
        1..=100 => Ok(name),
        _ => Err(Error::InvalidName),
    }
}
pub(crate) async fn exclusions(pool: &PgPool, owner: Uuid) -> Result<Vec<CredentialID>> {
    sqlx::query_scalar::<_, String>(
        "SELECT credential_id
         FROM passkey_credentials
         WHERE user_id=$1
         ORDER BY created_at DESC, passkey_id LIMIT 20",
    )
    .bind(owner)
    .fetch_all(pool)
    .await
    .wrap_err("list exclusions")?
    .into_iter()
    .map(|id| {
        Ok(URL_SAFE_NO_PAD
            .decode(id)
            .wrap_err("decode credential ID")?
            .into())
    })
    .collect()
}

#[derive(Debug, PartialEq, Eq)]
pub struct CredentialSummary {
    pub passkey_id: Uuid,
    pub name: String,
    pub created_at: jiff::Timestamp,
    pub last_used_at: Option<jiff::Timestamp>,
}
#[tracing::instrument(skip_all)]
pub async fn list(pool: &PgPool, owner: Uuid) -> Result<Vec<CredentialSummary>> {
    let rows = sqlx::query(
        "SELECT passkey_id, name, created_at, last_used_at
         FROM passkey_credentials
         WHERE user_id=$1
         ORDER BY created_at DESC, passkey_id",
    )
    .bind(owner)
    .fetch_all(pool)
    .await
    .wrap_err("list passkeys")?;
    rows.into_iter()
        .map(|r| {
            Ok(CredentialSummary {
                passkey_id: r.try_get("passkey_id").wrap_err("read ID")?,
                name: r.try_get("name").wrap_err("read name")?,
                created_at: r
                    .try_get::<jiff_sqlx::Timestamp, _>("created_at")
                    .wrap_err("read creation time")?
                    .into(),
                last_used_at: r
                    .try_get::<Option<jiff_sqlx::Timestamp>, _>("last_used_at")
                    .wrap_err("read last use")?
                    .map(Into::into),
            })
        })
        .collect()
}
#[tracing::instrument(skip_all)]
pub async fn rename(
    tx: &mut Transaction<'_, Postgres>,
    owner: Uuid,
    id: Uuid,
    name: &str,
) -> Result<bool> {
    Ok(
        sqlx::query("UPDATE passkey_credentials SET name=$3 WHERE user_id=$1 AND passkey_id=$2")
            .bind(owner)
            .bind(id)
            .bind(normalize(name)?)
            .execute(&mut **tx)
            .await
            .wrap_err("rename key")?
            .rows_affected()
            == 1,
    )
}

#[derive(Debug, PartialEq, Eq)]
pub enum RevokeOutcome {
    NotFound,
    Denied,
    Revoked,
}
/// First lock the account FOR NO KEY UPDATE, then read alternate methods in a
/// separate statement on the same READ COMMITTED transaction. See crate docs.
#[tracing::instrument(skip_all)]
pub async fn revoke(
    tx: &mut Transaction<'_, Postgres>,
    owner: Uuid,
    id: Uuid,
    allow: impl FnOnce(i64) -> bool + Send,
) -> Result<RevokeOutcome> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT passkey_id
         FROM passkey_credentials
         WHERE user_id=$1
         ORDER BY passkey_id FOR UPDATE",
    )
    .bind(owner)
    .fetch_all(&mut **tx)
    .await
    .wrap_err("lock inventory")?;
    if !ids.contains(&id) {
        return Ok(RevokeOutcome::NotFound);
    }
    if !allow(i64::try_from(ids.len() - 1).wrap_err("count remaining keys")?) {
        return Ok(RevokeOutcome::Denied);
    }
    let rows = sqlx::query("DELETE FROM passkey_credentials WHERE user_id=$1 AND passkey_id=$2")
        .bind(owner)
        .bind(id)
        .execute(&mut **tx)
        .await
        .wrap_err("delete key")?;
    if rows.rows_affected() != 1 {
        return Err(Error::Refused);
    }
    Ok(RevokeOutcome::Revoked)
}
