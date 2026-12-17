use super::{Failure, Uuid};
use sqlx::{PgPool, Postgres, Transaction, query, query_scalar};
type Tx<'a> = Transaction<'a, Postgres>;

#[derive(Clone, Copy, sqlx::FromRow)]
pub(super) struct BrowserSession {
    pub session_id: Uuid,
    pub csrf: Uuid,
    pub user_id: Option<Uuid>,
}

pub(super) async fn admit(pool: &PgPool, bucket: &str, limit: i32) -> sqlx::Result<bool> {
    Ok(query(
        "INSERT INTO demo_limits VALUES ($1,date_trunc('minute',statement_timestamp()),1)
         ON CONFLICT(bucket) DO UPDATE SET window_start=excluded.window_start,
         used=CASE WHEN excluded.window_start>demo_limits.window_start THEN 1 ELSE demo_limits.used+1 END
         WHERE excluded.window_start>demo_limits.window_start OR
         (excluded.window_start=demo_limits.window_start AND demo_limits.used<$2) RETURNING used",
    )
    .bind(bucket)
    .bind(limit)
    .fetch_optional(pool)
    .await?
    .is_some())
}

pub(super) async fn budget(pool: &PgPool, bucket: &str, limit: i32) -> Result<(), Failure> {
    if admit(pool, bucket, limit).await? {
        Ok(())
    } else {
        Err(Failure::Busy)
    }
}

pub(crate) async fn sweep(pool: &PgPool) -> sqlx::Result<()> {
    for statement in [
        "DELETE FROM webauthn_challenges WHERE expires_at<=clock_timestamp()",
        "DELETE FROM demo_sessions WHERE expires_at<=clock_timestamp()",
        "DELETE FROM demo_users WHERE expires_at<=clock_timestamp()",
    ] {
        query(statement).execute(pool).await?;
    }
    Ok(())
}

pub(super) async fn load(pool: &PgPool, id: Uuid) -> sqlx::Result<Option<BrowserSession>> {
    sqlx::query_as("SELECT session_id,s.user_id,csrf
         FROM demo_sessions s LEFT JOIN demo_users u USING(user_id)
         WHERE session_id=$1 AND s.expires_at>clock_timestamp() AND (s.user_id IS NULL OR u.expires_at>clock_timestamp())")
         .bind(id).fetch_optional(pool).await
}

async fn capacity_lock(pool: &PgPool) -> sqlx::Result<Tx<'_>> {
    let mut tx = pool.begin().await?;
    query("SELECT pg_advisory_xact_lock(3210)")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

pub(super) async fn anonymous(pool: &PgPool) -> Result<BrowserSession, Failure> {
    budget(pool, "sessions", 120).await?;
    let mut tx = capacity_lock(pool).await?;
    if query_scalar::<_, i64>("SELECT count(*) FROM demo_sessions")
        .fetch_one(&mut *tx)
        .await?
        >= 5000
    {
        return Err(Failure::SessionsFull);
    }
    let s = sqlx::query_as(
        "INSERT INTO demo_sessions(session_id,csrf,expires_at)
         VALUES ($1,$2,clock_timestamp()+interval '15 minutes') RETURNING *",
    )
    .bind(Uuid::new_v4())
    .bind(Uuid::new_v4())
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(s)
}

pub(super) async fn check_space<'a>(
    db: impl sqlx::Executor<'a, Database = Postgres>,
) -> Result<(), Failure> {
    if query_scalar::<_, i64>("SELECT count(*) FROM demo_users")
        .fetch_one(db)
        .await?
        >= 1000
    {
        return Err(Failure::AccountFull);
    }
    Ok(())
}

pub(super) async fn commit_signup(
    pool: &PgPool,
    s: BrowserSession,
    proof: cja_passkey::VerifiedRegistration,
) -> Result<Uuid, Failure> {
    let owner = proof.handle();
    let mut tx = capacity_lock(pool).await?;
    check_space(&mut *tx).await?;
    query("INSERT INTO demo_users VALUES($1,clock_timestamp()+interval '24 hours')")
        .bind(owner)
        .execute(&mut *tx)
        .await?;
    proof.insert(&mut tx, "Demo passkey").await?;
    rotate(tx, s, owner).await
}

async fn lock_owner(tx: &mut Tx<'_>, owner: Uuid) -> Result<(), Failure> {
    query(
        "SELECT user_id FROM demo_users
         WHERE user_id=$1 AND expires_at>clock_timestamp() FOR UPDATE",
    )
    .bind(owner)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Failure::Refused)?;
    Ok(())
}

pub(super) async fn login(pool: &PgPool, s: BrowserSession, owner: Uuid) -> Result<Uuid, Failure> {
    let mut tx = pool.begin().await?;
    lock_owner(&mut tx, owner).await?;
    rotate(tx, s, owner).await
}

async fn rotate(mut tx: Tx<'_>, s: BrowserSession, owner: Uuid) -> Result<Uuid, Failure> {
    let fresh = Uuid::new_v4();
    if query(
        "DELETE FROM demo_sessions WHERE session_id=$1 AND csrf=$2
         AND user_id IS NULL AND expires_at>clock_timestamp()",
    )
    .bind(s.session_id)
    .bind(s.csrf)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        != 1
    {
        return Err(Failure::Stale);
    }
    query(
        "INSERT INTO demo_sessions SELECT $1,user_id,$2,
         least(expires_at,clock_timestamp()+interval '1 hour')
         FROM demo_users WHERE user_id=$3 AND expires_at>clock_timestamp() RETURNING session_id",
    )
    .bind(fresh)
    .bind(Uuid::new_v4())
    .bind(owner)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Failure::Refused)?;
    tx.commit().await?;
    Ok(fresh)
}

pub(super) async fn end(pool: &PgPool, s: BrowserSession, delete: bool) -> Result<(), Failure> {
    let owner = s.user_id.ok_or(Failure::Stale)?;
    let mut tx = pool.begin().await?;
    lock_owner(&mut tx, owner).await?;
    if query(
        "DELETE FROM demo_sessions WHERE session_id=$1 AND csrf=$2
         AND user_id=$3 AND expires_at>clock_timestamp()",
    )
    .bind(s.session_id)
    .bind(s.csrf)
    .bind(owner)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        != 1
    {
        return Err(Failure::Stale);
    }
    if delete {
        query("DELETE FROM demo_users WHERE user_id=$1")
            .bind(owner)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}
