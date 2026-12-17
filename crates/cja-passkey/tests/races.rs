mod support;
#[path = "support/zero_counter.rs"]
mod zero_counter;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use cja_passkey::*;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use support::*;
use tokio::{
    sync::Barrier,
    time::{Duration, timeout},
};
use uuid::Uuid;

type Tx = Transaction<'static, Postgres>;
const LIMIT: Duration = Duration::from_secs(10);

async fn participant(pool: &PgPool) -> (Tx, i32) {
    let mut tx = pool.begin().await.unwrap();
    let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    (tx, pid)
}

async fn observe(pool: &PgPool, blocker: i32, waiter: i32) {
    let mut observer = pool.acquire().await.unwrap();
    loop {
        let is_waiting: bool = sqlx::query_scalar("SELECT $1 = ANY(pg_blocking_pids($2))")
            .bind(blocker)
            .bind(waiter)
            .fetch_one(&mut *observer)
            .await
            .unwrap();
        if is_waiting {
            break;
        }
        tokio::task::yield_now().await;
    }
}

async fn release(pool: &PgPool, holder: Tx, blocker: i32, waiter: i32) {
    observe(pool, blocker, waiter).await;
    holder.commit().await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn single_use(pool: PgPool) {
    timeout(LIMIT, async {
        let s = setup(&pool).await;
        let keys = rp();
        let owner = Uuid::new_v4();
        let mut d = device();
        let r = signup(&pool, &keys, s, owner, &mut d).await;
        let barrier = Barrier::new(2);
        let finish = async || {
            barrier.wait().await;
            keys.finish_signup(&pool, s, r.clone()).await
        };
        let (proof, _) = winner(tokio::join!(finish(), finish()));
        let mut tx = pool.begin().await.unwrap();
        let id = attach(&mut tx, proof).await;
        tx.commit().await.unwrap();
        let a = assertion(&pool, &keys, s, &mut d).await;
        let consume = async || {
            barrier.wait().await;
            keys.consume_login(&pool, s, a.clone()).await
        };
        let attempt = winner(tokio::join!(consume(), consume()));
        let mut tx = pool.begin().await.unwrap();
        assert_eq!(attempt.verify(&mut tx).await.unwrap().passkey_id, id);
        tx.commit().await.unwrap();
        assert!(list(&pool, owner).await.unwrap()[0].last_used_at.is_some());
    })
    .await
    .unwrap();
}
fn winner<T>(pair: (Result<T>, Result<T>)) -> T {
    match pair {
        (Ok(value), Err(Error::Refused)) | (Err(Error::Refused), Ok(value)) => value,
        _ => panic!("expected one winner and one refusal"),
    }
}

fn counter(a: &PublicKeyCredential) -> u32 {
    let bytes = URL_SAFE_NO_PAD
        .decode(json!(a)["response"]["authenticatorData"].as_str().unwrap())
        .unwrap();
    u32::from_be_bytes(bytes[33..37].try_into().unwrap())
}
fn stored(key: &Value) -> u32 {
    key["cred"]["counter"].to_string().parse().unwrap()
}

#[sqlx::test(migrations = false)]
async fn unchanged_zero_counter_records_login(pool: PgPool) {
    let s = setup(&pool).await;
    let keys = rp();
    let mut d = zero_counter::device();
    let (owner, id) = enrolled(&pool, &keys, s, &mut d).await;
    let (before, last) = snapshot(&mut pool.begin().await.unwrap()).await;
    assert!(last.is_none());
    assert_eq!(stored(&before), 0);
    assert_eq!(before["cred"]["backup_eligible"], true);
    assert_eq!(before["cred"]["backup_state"], true);

    let options = keys.start_login(&pool, s, false).await.unwrap();
    let response = d.do_authentication(origin(), options).unwrap();
    assert_eq!(counter(&response), 0);
    let attempt = keys.consume_login(&pool, s, response).await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    let auth = attempt.verify(&mut tx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!((auth.user_id, auth.passkey_id), (owner, id));
    let (after, last) = snapshot(&mut pool.begin().await.unwrap()).await;
    assert_eq!(after, before);
    assert!(last.is_some());
}

#[sqlx::test(migrations = false)]
async fn stale_counter(pool: PgPool) {
    timeout(LIMIT, async {
        let s = setup(&pool).await;
        let keys = rp();
        let mut d = device();
        let (owner, id) = enrolled(&pool, &keys, s, &mut d).await;
        let other = session(&pool).await;
        let low = assertion(&pool, &keys, s, &mut d).await;
        let high = assertion(&pool, &keys, other, &mut d).await;
        let (lower, higher) = (counter(&low), counter(&high));
        let first = keys.consume_login(&pool, other, high).await.unwrap();
        let second = keys.consume_login(&pool, s, low).await.unwrap();
        let (mut holder, pid) = participant(&pool).await;
        let (mut waiter, waiting) = participant(&pool).await;
        let initial = stored(&snapshot(&mut holder).await.0);
        assert!(initial < lower && lower < higher);
        let result = first.verify(&mut holder).await.unwrap();
        assert_eq!((result.user_id, result.passkey_id), (owner, id));
        let (key, time) = snapshot(&mut holder).await;
        let stamp: jiff::Timestamp = time.unwrap().into();
        assert_eq!(stored(&key), higher);
        let (result, ()) = tokio::join!(
            second.verify(&mut waiter),
            release(&pool, holder, pid, waiting)
        );
        assert!(matches!(result, Err(Error::Refused)));
        waiter.rollback().await.unwrap();
        let mut fresh = pool.begin().await.unwrap();
        let (actual, last) = snapshot(&mut fresh).await;
        assert_eq!(stored(&actual), higher);
        assert_eq!(actual, key);
        assert_eq!(jiff::Timestamp::from(last.unwrap()), stamp);
    })
    .await
    .unwrap();
}

#[sqlx::test(migrations = false)]
async fn deletion_wins(pool: PgPool) {
    timeout(LIMIT, async {
        let s = setup(&pool).await;
        let keys = rp();
        let mut d = device();
        let (owner, id) = enrolled(&pool, &keys, s, &mut d).await;
        let a = assertion(&pool, &keys, s, &mut d).await;
        let attempt = keys.consume_login(&pool, s, a).await.unwrap();
        let (mut holder, pid) = participant(&pool).await;
        let (mut waiter, waiting) = participant(&pool).await;
        lock(&mut holder, owner).await;
        assert_eq!(
            revoke(&mut holder, owner, id, |_| true).await.unwrap(),
            RevokeOutcome::Revoked
        );
        let (result, ()) = tokio::join!(
            attempt.verify(&mut waiter),
            release(&pool, holder, pid, waiting)
        );
        assert!(matches!(result, Err(Error::Refused)));
        waiter.rollback().await.unwrap();
        assert_eq!(list(&pool, owner).await.unwrap(), []);
    })
    .await
    .unwrap();
}

async fn remove(mut tx: Tx, owner: Uuid, id: Uuid) -> RevokeOutcome {
    lock(&mut tx, owner).await;
    let alt: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM alternate_logins WHERE user_id=$1)")
            .bind(owner)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    let outcome = revoke(&mut tx, owner, id, |n| n > 0 || alt).await.unwrap();
    tx.commit().await.unwrap();
    outcome
}

async fn removal(pool: PgPool, mixed: bool) {
    let s = setup(&pool).await;
    let keys = rp();
    let (owner, id) = enrolled(&pool, &keys, s, &mut device()).await;
    if mixed {
        sqlx::query("INSERT INTO alternate_logins VALUES($1)")
            .bind(owner)
            .execute(&pool)
            .await
            .unwrap();
    } else {
        sqlx::query(
            "INSERT INTO passkey_credentials(user_id,credential_id,passkey) VALUES($1,'AQ','{}')",
        )
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    }
    let (mut holder, pid) = participant(&pool).await;
    let (waiter, waiting) = participant(&pool).await;
    lock(&mut holder, owner).await;
    let change = async {
        observe(&pool, pid, waiting).await;
        if mixed {
            let rows = sqlx::query("DELETE FROM alternate_logins WHERE user_id=$1")
                .bind(owner)
                .execute(&mut *holder)
                .await
                .unwrap();
            assert_eq!(rows.rows_affected(), 1);
        } else {
            let other: Uuid = sqlx::query_scalar(
                "SELECT passkey_id FROM passkey_credentials WHERE passkey_id<>$1",
            )
            .bind(id)
            .fetch_one(&mut *holder)
            .await
            .unwrap();
            assert_eq!(
                revoke(&mut holder, owner, other, |n| n == 1).await.unwrap(),
                RevokeOutcome::Revoked
            );
        }
        holder.commit().await.unwrap();
    };
    let (outcome, ()) = tokio::join!(remove(waiter, owner, id), change);
    assert_eq!(outcome, RevokeOutcome::Denied);
    let left = list(&pool, owner).await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].passkey_id, id);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM alternate_logins")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[sqlx::test(migrations = false)]
async fn mixed_methods(pool: PgPool) {
    timeout(LIMIT, removal(pool, true)).await.unwrap();
}
#[sqlx::test(migrations = false)]
async fn two_keys(pool: PgPool) {
    timeout(LIMIT, removal(pool, false)).await.unwrap();
}
