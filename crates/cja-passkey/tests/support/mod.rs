use cja_passkey::*;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use url::Url;
use uuid::Uuid;
use webauthn_authenticator_rs::{
    AuthenticatorBackend, WebauthnAuthenticator, softpasskey::SoftPasskey,
};

pub fn origin() -> Url {
    "https://login.example.com".parse().unwrap()
}
pub fn rp() -> Passkeys {
    Passkeys::new(
        "login.example.com",
        "Example",
        origin(),
        ResidentPolicy::Preferred,
    )
    .unwrap()
}
pub type Device = WebauthnAuthenticator<SoftPasskey>;
pub fn device() -> Device {
    WebauthnAuthenticator::new(SoftPasskey::new(true))
}
pub async fn setup(pool: &PgPool) -> Uuid {
    sqlx::raw_sql(
        "CREATE TABLE users(user_id uuid PRIMARY KEY,app_id bigint UNIQUE);
CREATE TABLE alternate_logins(user_id uuid PRIMARY KEY REFERENCES users(user_id));
CREATE TABLE sessions(session_id uuid PRIMARY KEY);",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::raw_sql(SCHEMA_SQL).execute(pool).await.unwrap();
    session(pool).await
}
pub async fn session(pool: &PgPool) -> Uuid {
    sqlx::query_scalar("INSERT INTO sessions VALUES(gen_random_uuid()) RETURNING session_id")
        .fetch_one(pool)
        .await
        .unwrap()
}
pub async fn signup(
    pool: &PgPool,
    keys: &Passkeys,
    s: Uuid,
    owner: Uuid,
    d: &mut WebauthnAuthenticator<impl AuthenticatorBackend>,
) -> RegisterPublicKeyCredential {
    let opts = keys
        .start_signup(pool, s, owner, "alice", "Alice", json!({"app":42}))
        .await
        .unwrap();
    d.do_registration(origin(), opts).unwrap()
}
pub async fn attach(tx: &mut Transaction<'_, Postgres>, proof: VerifiedRegistration) -> Uuid {
    sqlx::query("INSERT INTO users VALUES($1,42)")
        .bind(proof.handle())
        .execute(&mut **tx)
        .await
        .unwrap();
    proof.insert(tx, "  ").await.unwrap()
}
pub async fn enrolled(
    pool: &PgPool,
    keys: &Passkeys,
    s: Uuid,
    d: &mut WebauthnAuthenticator<impl AuthenticatorBackend>,
) -> (Uuid, Uuid) {
    let owner = Uuid::new_v4();
    let response = signup(pool, keys, s, owner, d).await;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM users")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    let (proof, context) = keys.finish_signup(pool, s, response).await.unwrap();
    assert_eq!(proof.handle(), owner);
    assert_eq!(context, json!({"app":42}));
    let mut tx = pool.begin().await.unwrap();
    let id = attach(&mut tx, proof).await;
    tx.commit().await.unwrap();
    (owner, id)
}
pub async fn assertion(
    pool: &PgPool,
    keys: &Passkeys,
    s: Uuid,
    d: &mut Device,
) -> PublicKeyCredential {
    let opts = keys.start_login(pool, s, true).await.unwrap();
    sign(pool, opts, d).await
}
pub async fn sign(
    pool: &PgPool,
    opts: RequestChallengeResponse,
    d: &mut Device,
) -> PublicKeyCredential {
    let mut client = serde_json::to_value(opts).unwrap();
    assert_eq!(client["publicKey"]["allowCredentials"], json!([]));
    let id: String = sqlx::query_scalar(
        "SELECT credential_id FROM passkey_credentials ORDER BY created_at LIMIT 1",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    // SoftPasskey needs an explicit selector. Only change the client copy.
    client["publicKey"]["allowCredentials"] = json!([{"type":"public-key","id":id}]);
    d.do_authentication(origin(), serde_json::from_value(client).unwrap())
        .unwrap()
}
pub async fn lock(tx: &mut Transaction<'_, Postgres>, owner: Uuid) {
    sqlx::query("SELECT user_id FROM users WHERE user_id=$1 FOR NO KEY UPDATE")
        .bind(owner)
        .fetch_one(&mut **tx)
        .await
        .unwrap();
}
pub async fn snapshot(tx: &mut Transaction<'_, Postgres>) -> (Value, Option<jiff_sqlx::Timestamp>) {
    sqlx::query_as("SELECT passkey,last_used_at FROM passkey_credentials")
        .fetch_one(&mut **tx)
        .await
        .unwrap()
}
