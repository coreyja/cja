# cja-passkey

Add `cja-passkey = { path = "../cja/crates/cja-passkey" }` under dependencies
alongside SQLx 0.9 (Postgres), uuid, url and serde_json. WebAuthn crypto
requires OpenSSL. Neither cja nor cja-passport installs this crate or runs its SQL.

## Setup

Copy schema.sql (also SCHEMA_SQL) into an app migration after users and sessions.
Keep child columns and the credential uniqueness constraint name. Retarget parent
references as needed. For integer accounts add a UNIQUE NOT NULL UUID column
on users, backfill once, and use that immutable handle for every ceremony.
Never recycle UUIDs. Allocate the signup UUID before creating the account.
Use one storage namespace per RP. Keep the complete Passkey JSONB and unpadded
base64url TEXT lookup ID together. Challenge TEXT holds private JSON, including
pending form data. Do not use compact binary serializers for these types.

Construct once in app state from trusted settings, never the request Host.

```rust,ignore
let keys = Passkeys::new("login.example.com", "Example",
    "https://login.example.com:8443".parse()?, ResidentPolicy::Preferred)?;
```

Use a stable RP domain equal to the origin host or its registrable parent
and an exact HTTPS origin including any nondefault port. For local development
use localhost and http://localhost:3000. Preferred allows non-discoverable keys.
Required requests resident credentials. Preserve alternate access where needed.
The browser's resident_hint is unsigned. User verification does not prove email ownership.

Cap both webauthn_rs and webauthn_rs_core at INFO or stricter on **every**
logging/export layer. Version 0.5.5 traces registration state and responses
and logs attested data at debug. cja's rig filter does not cover this.
Apply a separate static tracing_subscriber::filter::Targets filter
(with_default(TRACE).with_target("webauthn_rs", INFO).with_target("webauthn_rs_core", INFO))
in addition to EnvFilter so span directives cannot widen it. Never log request
bodies, state, cookies, or unredacted error chains.

## Browser

Serve CLIENT_JS as text/javascript at /assets/passkeys.mjs. Use a secure
context. Here post is the app's same-origin JSON POST helper with CSRF token,
status checking and no-store caching. Also return Cache-Control: no-store.

```js
import {register, authenticate} from "/assets/passkeys.mjs";
async function signup(form, signal) {
  const options = await post("/signup/start", form);
  return post("/signup/finish", await register(options, {signal}));
}
async function login(signal, conditional = false) {
  const options = await post("/login/start", {});
  return post("/login/finish", await authenticate(options, {signal, conditional}));
}
```

Serialize prompts per session across tabs. Abort and settle conditional requests
before starting modal ones. Each start replaces the single slot across all
kinds. A stale answer can burn a replacement. On cancellation, refusal or
rollback start over. Consuming a challenge commits independently **before**
opening a business transaction. Delete expired rows periodically with
`DELETE FROM webauthn_challenges WHERE expires_at <= clock_timestamp()`.
Clear slots on logout even if retaining sessions. Validate live sessions and
CSRF at both endpoints, bound bodies and signup context, throttle attempts
and limit aggregate signups even across new emails, addresses and keys.
Software authenticators can complete signup.

## Host handlers

These fragments use app-specific helpers. Derive session and owner from live
server state. Propagate errors with ? and drop uncommitted transactions on
every failure. Map Refused to one generic rejection, InvalidName to validation
failure, DuplicateCredential to a safe conflict without identifying the owner,
Internal to a generic server error and InvalidConfig to startup failure.

```rust,ignore
// Start after validating form
let options = keys.start_signup(pool, session, Uuid::new_v4(), username,
    display, json!({"username":username,"email":email})).await?;

// Finish
let (proof, form) = keys.finish_signup(pool, session, response).await?;
let owner = proof.handle();
let mut tx = pool.begin().await?;
sqlx::query("INSERT INTO users(user_id,username,email) VALUES($1,$2,$3)")
    .bind(owner).bind(form["username"].as_str().ok_or(Error::Refused)?)
    .bind(form["email"].as_str().ok_or(Error::Refused)?)
    .execute(&mut *tx).await?;
// For a generated integer PK use INSERT INTO users(handle,username,email)
// VALUES($1,$2,$3) RETURNING app_id and resolve app_id by handle on login.
proof.insert(&mut tx, name).await?;
enqueue_email_verification(&mut tx, owner).await?;
tx.commit().await?;
```

For enrollment authorize both endpoints. Select Enrollment::Add for security
settings or Enrollment::Recovery for a restricted grant. Use READ COMMITTED.
Serialize all enrollment, grant checks and method changes with this account
lock first. FOR NO KEY UPDATE permits FK key-share checks. Always read grants
and alternate methods in subsequent statements. An EXISTS inside the locking
SELECT can see a pre-wait snapshot.

```rust,ignore
async fn lock(tx: &mut Transaction<'_, Postgres>, owner: Uuid) -> sqlx::Result<()> {
    sqlx::query("SELECT user_id FROM users WHERE user_id=$1 FOR NO KEY UPDATE")
        .bind(owner).fetch_one(&mut **tx).await?;
    Ok(())
}

let options = keys.start_enrollment(pool, session, owner, purpose, username, display).await?;
// Finish
let proof = keys.finish_enrollment(pool, session, owner, purpose, response).await?;
let mut tx = pool.begin().await?;
lock(&mut tx, owner).await?;
recheck_session_and_grant(&mut tx, session, owner, purpose).await?;
proof.insert(&mut tx, name).await?;
if purpose == Enrollment::Recovery {
    consume_grant(&mut tx, owner, session).await?;
    enqueue_notification(&mut tx, owner).await?;
}
tx.commit().await?; // only now consider granting ordinary access

let inventory = list(pool, owner).await?;
let mut tx = pool.begin().await?;
lock(&mut tx, owner).await?;
let found = rename(&mut tx, owner, id, name).await?;
tx.commit().await?;

let mut tx = pool.begin().await?;
lock(&mut tx, owner).await?;
let alternate: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM alternate_logins WHERE user_id=$1)")
    .bind(owner).fetch_one(&mut *tx).await?;
let outcome = revoke(&mut tx, owner, id, |remaining| remaining > 0 || alternate).await?;
tx.commit().await?;

// Removing the sole alternate method
let mut tx = pool.begin().await?;
lock(&mut tx, owner).await?;
let has_key: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM passkey_credentials WHERE user_id=$1)")
    .bind(owner).fetch_one(&mut *tx).await?;
if !has_key { return Err(Error::Refused.into()); }
sqlx::query("DELETE FROM alternate_logins WHERE user_id=$1").bind(owner).execute(&mut *tx).await?;
tx.commit().await?;
```

## Login and rotation

```rust,ignore
let options = keys.start_login(pool, session, is_cli_auth).await?;
// Finish
let attempt = keys.consume_login(pool, session, assertion).await?;
let mut tx = pool.begin().await?;
let auth = attempt.verify(&mut tx).await?;
tx.commit().await?; // release credential lock before taking any account lock
let mut tx = pool.begin().await?;
check_eligibility(&mut tx, auth.user_id).await?;
let deleted = sqlx::query("DELETE FROM sessions WHERE session_id=$1 AND user_id IS NULL AND expires_at>clock_timestamp()")
    .bind(session).execute(&mut *tx).await?;
if deleted.rows_affected() != 1 { return Err(Error::Refused.into()); }
let fresh = Uuid::new_v4();
insert_authenticated_session(&mut tx, fresh, auth.user_id).await?;
tx.commit().await?;
complete_login(fresh, auth.is_cli_auth).await?;
```

Adapt the live anonymous predicate to your schema. Require exactly one old
session invalidated atomically with creation of a fresh ID, including signup
auto-login. Never upgrade in place or rotate on refusal. Only after commit
issue a __Host- cookie with Path=/, Secure, HttpOnly, SameSite=Lax and no
Domain, or complete a separately authorized CLI flow. The CLI flag is a hint.
Revocation does not invalidate sessions already issued. Enforce that in the app.

## Arena cutover

Skip schema installation. Keep the RP, users.user_id UUID bytes, sessions.session_id,
encoded IDs and serialized 0.5.5 keys. Map username/email to signup context,
security and restricted recovery to their respective enrollment purposes and
the CLI hint to complete_login. Coordinate all instances, drain old prompts
for five minutes or clear ephemeral slots and restart them before switching
registration envelopes. Existing keys need no reenrollment.
