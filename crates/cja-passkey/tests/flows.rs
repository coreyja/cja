mod support;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use cja_passkey::*;
use serde_json::{Value, json};
use sqlx::PgPool;
use support::*;
use uuid::Uuid;

#[sqlx::test(migrations = false)]
async fn lifecycle(pool: PgPool) {
    let s = setup(&pool).await;
    let keys = rp();
    let mut d = device();
    let (owner, id) = enrolled(&pool, &keys, s, &mut d).await;
    let mapped: i64 = sqlx::query_scalar("SELECT app_id FROM users WHERE user_id=$1")
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(mapped, 42);
    let mut a = json!(assertion(&pool, &keys, s, &mut d).await);
    a["response"]["userHandle"] = json!(B64.encode(owner.as_bytes()));
    let attempt = keys
        .consume_login(&pool, s, serde_json::from_value(a).unwrap())
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    let (before, last) = snapshot(&mut tx).await;
    assert!(last.is_none());
    let auth = attempt.verify(&mut tx).await.unwrap();
    assert_eq!(
        (auth.user_id, auth.passkey_id, auth.is_cli_auth),
        (owner, id, true)
    );
    let (after, last) = snapshot(&mut tx).await;
    assert!(last.is_some());
    assert_eq!(before["cred"]["cred_id"], after["cred"]["cred_id"]);
    tx.commit().await.unwrap();
    let inventory = list(&pool, owner).await.unwrap();
    assert_eq!(inventory[0].name, "Passkey");
    assert!(inventory[0].last_used_at.is_some());
    let mut ids = vec![id];
    for purpose in [Enrollment::Add, Enrollment::Recovery] {
        let opts = keys
            .start_enrollment(&pool, s, owner, purpose, "a", "A")
            .await
            .unwrap();
        let r = device().do_registration(origin(), opts).unwrap();
        let proof = keys
            .finish_enrollment(&pool, s, owner, purpose, r)
            .await
            .unwrap();
        let mut tx = pool.begin().await.unwrap();
        lock(&mut tx, owner).await;
        ids.insert(0, proof.insert(&mut tx, " phone ").await.unwrap());
        tx.commit().await.unwrap();
    }
    let inventory = list(&pool, owner).await.unwrap();
    assert_eq!(
        inventory.iter().map(|k| k.passkey_id).collect::<Vec<_>>(),
        ids
    );
    assert_eq!(inventory[0].name, "phone");
    let other = Uuid::new_v4();
    let mut tx = pool.begin().await.unwrap();
    lock(&mut tx, owner).await;
    assert!(!rename(&mut tx, other, id, "foreign").await.unwrap());
    assert_eq!(
        revoke(&mut tx, other, id, |_| panic!()).await.unwrap(),
        RevokeOutcome::NotFound
    );
    let max = "猫".repeat(100);
    assert!(matches!(
        rename(&mut tx, owner, id, &format!("{max}x")).await,
        Err(Error::InvalidName)
    ));
    assert!(
        rename(&mut tx, owner, id, &format!(" {max} "))
            .await
            .unwrap()
    );
    assert_eq!(
        revoke(&mut tx, owner, ids[0], |n| n == 2).await.unwrap(),
        RevokeOutcome::Revoked
    );
    tx.rollback().await.unwrap();
    assert_eq!(list(&pool, owner).await.unwrap(), inventory);
    let mut tx = pool.begin().await.unwrap();
    lock(&mut tx, owner).await;
    assert!(rename(&mut tx, owner, id, &max).await.unwrap());
    for key in &ids[..2] {
        assert_eq!(
            revoke(&mut tx, owner, *key, |n| n > 0).await.unwrap(),
            RevokeOutcome::Revoked
        );
    }
    assert_eq!(
        revoke(&mut tx, owner, id, |n| n > 0).await.unwrap(),
        RevokeOutcome::Denied
    );
    tx.commit().await.unwrap();
    assert_eq!(list(&pool, owner).await.unwrap()[0].name, max);
    let mut tx = pool.begin().await.unwrap();
    lock(&mut tx, owner).await;
    sqlx::query("INSERT INTO alternate_logins VALUES($1)")
        .bind(owner)
        .execute(&mut *tx)
        .await
        .unwrap();
    let alternate: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT FROM alternate_logins WHERE user_id=$1)")
            .bind(owner)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!(
        revoke(&mut tx, owner, id, |n| n > 0 || alternate)
            .await
            .unwrap(),
        RevokeOutcome::Revoked
    );
    tx.commit().await.unwrap();
    assert_eq!(list(&pool, owner).await.unwrap(), []);
}

#[test]
fn config() {
    for bad in [
        "http://login.example.com",
        "https://login.example.com/path",
        "https://login.example.com?x",
        "https://login.example.com/#x",
        "https://a:b@login.example.com",
        "https://elsewhere.example.org",
    ] {
        assert!(matches!(
            Passkeys::new(
                "login.example.com",
                "app",
                bad.parse().unwrap(),
                ResidentPolicy::Preferred
            ),
            Err(Error::InvalidConfig)
        ));
    }
    assert!(
        Passkeys::new(
            "localhost",
            "app",
            "http://localhost:8080".parse().unwrap(),
            ResidentPolicy::Required
        )
        .is_ok()
    );
}

#[sqlx::test(migrations = false)]
async fn browser_login_replaces_cli_login(pool: PgPool) {
    let s = setup(&pool).await;
    let keys = rp();
    let mut d = device();
    let (owner, id) = enrolled(&pool, &keys, s, &mut d).await;

    keys.start_login(&pool, s, true).await.unwrap();
    let browser = keys.start_login(&pool, s, false).await.unwrap();
    let response = sign(&pool, browser, &mut d).await;
    let attempt = keys.consume_login(&pool, s, response).await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    let auth = attempt.verify(&mut tx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        (auth.user_id, auth.passkey_id, auth.is_cli_auth),
        (owner, id, false)
    );
}

#[sqlx::test(migrations = false)]
async fn binding(pool: PgPool) {
    let s = setup(&pool).await;
    let owner = Uuid::new_v4();
    for (policy, label, required) in [
        (ResidentPolicy::Preferred, "preferred", false),
        (ResidentPolicy::Required, "required", true),
    ] {
        let keys = Passkeys::new("login.example.com", "Example", origin(), policy).unwrap();
        let opts = json!(
            keys.start_signup(&pool, s, owner, "a", "A", Value::Null)
                .await
                .unwrap()
        );
        let selection = &opts["publicKey"]["authenticatorSelection"];
        assert_eq!(selection["residentKey"], label);
        assert_eq!(selection["requireResidentKey"], required);
        assert_eq!(selection["userVerification"], "required");
        assert_eq!(opts["publicKey"]["extensions"]["credProps"], true);
    }
    let keys = rp();
    for case in ["valid", "origin", "rp"] {
        let mut opts = json!(
            keys.start_signup(&pool, s, owner, "a", "A", Value::Null)
                .await
                .unwrap()
        );
        if case == "rp" {
            opts["publicKey"]["rp"]["id"] = json!("example.com");
        }
        let client = if case == "origin" {
            "https://login.example.com:8443".parse().unwrap()
        } else {
            origin()
        };
        let response = device()
            .do_registration(client, serde_json::from_value(opts).unwrap())
            .unwrap();
        let result = keys.finish_signup(&pool, s, response).await;
        if case == "valid" {
            assert_eq!(result.unwrap().0.handle(), owner);
        } else {
            assert!(matches!(result, Err(Error::Refused)));
        }
    }
}

#[sqlx::test(migrations = false)]
async fn slots(pool: PgPool) {
    let s = setup(&pool).await;
    let keys = rp();
    let owner = Uuid::new_v4();
    let mut d = device();
    let r = signup(&pool, &keys, s, owner, &mut d).await;
    assert!(matches!(
        keys.finish_signup(&pool, session(&pool).await, r.clone())
            .await,
        Err(Error::Refused)
    ));
    let (proof, _) = keys.finish_signup(&pool, s, r.clone()).await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    attach(&mut tx, proof).await;
    tx.rollback().await.unwrap();
    assert_eq!(list(&pool, owner).await.unwrap(), []);
    assert!(matches!(
        keys.finish_signup(&pool, s, r).await,
        Err(Error::Refused)
    ));
    let (owner, _) = enrolled(&pool, &keys, s, &mut d).await;
    let a = assertion(&pool, &keys, s, &mut d).await;
    let start_add = async || {
        let opts = keys
            .start_enrollment(&pool, s, owner, Enrollment::Add, "a", "A")
            .await
            .unwrap();
        device().do_registration(origin(), opts).unwrap()
    };
    let r = start_add().await;
    assert!(matches!(
        keys.consume_login(&pool, s, a).await,
        Err(Error::Refused)
    ));
    assert!(matches!(
        keys.finish_enrollment(&pool, s, Uuid::new_v4(), Enrollment::Add, r.clone())
            .await,
        Err(Error::Refused)
    ));
    let proof = keys
        .finish_enrollment(&pool, s, owner, Enrollment::Add, r)
        .await
        .unwrap();
    assert_eq!(proof.handle(), owner);

    // A purpose mismatch consumes a matching slot, unlike a wrong kind or owner.
    let r = start_add().await;
    assert!(matches!(
        keys.finish_enrollment(&pool, s, owner, Enrollment::Recovery, r.clone())
            .await,
        Err(Error::Refused)
    ));
    assert!(matches!(
        keys.finish_enrollment(&pool, s, owner, Enrollment::Add, r)
            .await,
        Err(Error::Refused)
    ));
    let old = signup(&pool, &keys, s, owner, &mut d).await;
    let new = signup(&pool, &keys, s, owner, &mut d).await;
    for r in [old, new] {
        assert!(matches!(
            keys.finish_signup(&pool, s, r).await,
            Err(Error::Refused)
        ));
    }
    let r = signup(&pool, &keys, s, owner, &mut d).await;
    sqlx::query("UPDATE webauthn_challenges SET expires_at=clock_timestamp()")
        .execute(&pool)
        .await
        .unwrap();
    assert!(matches!(
        keys.finish_signup(&pool, s, r).await,
        Err(Error::Refused)
    ));
    let r = signup(&pool, &keys, s, owner, &mut d).await;
    sqlx::query("UPDATE webauthn_challenges SET state='bad'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(matches!(
        keys.finish_signup(&pool, s, r).await,
        Err(Error::Internal(_))
    ));
}

#[sqlx::test(migrations = false)]
async fn login_failures(pool: PgPool) {
    let s = setup(&pool).await;
    let keys = rp();
    let mut d = device();
    let (owner, _) = enrolled(&pool, &keys, s, &mut d).await;
    let initial = snapshot(&mut pool.begin().await.unwrap()).await.0;
    for case in [
        "rollback",
        "wrong",
        "short",
        "signature",
        "unknown",
        "corrupt",
    ] {
        let original = assertion(&pool, &keys, s, &mut d).await;
        assert!(matches!(
            keys.consume_login(&pool, Uuid::new_v4(), original.clone())
                .await,
            Err(Error::Refused)
        ));
        let mut a = json!(original);
        match case {
            "wrong" => a["response"]["userHandle"] = json!(B64.encode(Uuid::new_v4().as_bytes())),
            "short" => a["response"]["userHandle"] = json!(B64.encode(&owner.as_bytes()[..15])),
            "signature" => {
                let mut sig = a["response"]["signature"].as_str().unwrap().to_owned();
                let i = sig.len() - 2;
                sig.replace_range(i..=i, if sig.as_bytes()[i] == b'A' { "B" } else { "A" });
                a["response"]["signature"] = json!(sig);
            }
            "unknown" => a["rawId"] = json!("AQ"),
            "rollback" => a["response"]["userHandle"] = Value::Null,
            _ => {}
        }
        let attempt = keys
            .consume_login(&pool, s, serde_json::from_value(a).unwrap())
            .await
            .unwrap();
        let mut tx = pool.begin().await.unwrap();
        if case == "corrupt" {
            sqlx::query("UPDATE passkey_credentials SET passkey='{}'")
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        let result = attempt.verify(&mut tx).await;
        match case {
            "rollback" => {
                assert_eq!(result.unwrap().user_id, owner);
                assert!(snapshot(&mut tx).await.1.is_some());
            }
            "corrupt" => assert!(matches!(result, Err(Error::Internal(_)))),
            _ => assert!(matches!(result, Err(Error::Refused)), "{case}: {result:?}"),
        }
        tx.rollback().await.unwrap();
        assert!(matches!(
            keys.consume_login(&pool, s, original).await,
            Err(Error::Refused)
        ));
        let (key, last) = snapshot(&mut pool.begin().await.unwrap()).await;
        assert_eq!(initial, key);
        assert!(last.is_none());
    }
}

#[sqlx::test(migrations = false)]
async fn arena_storage(pool: PgPool) {
    use webauthn_rs::prelude::WebauthnBuilder;
    let s = setup(&pool).await;
    let owner = Uuid::new_v4();
    let mut d = device();
    let server = WebauthnBuilder::new("login.example.com", &origin())
        .unwrap()
        .build()
        .unwrap();
    let (options, state) = server
        .start_passkey_registration(owner, "a", "A", None)
        .unwrap();
    let r = d.do_registration(origin(), options).unwrap();
    let key = server.finish_passkey_registration(&r, &state).unwrap();
    sqlx::query("INSERT INTO users VALUES($1)")
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO passkey_credentials(user_id, credential_id, passkey)
         VALUES($1, $2, $3)
         RETURNING passkey_id",
    )
    .bind(owner)
    .bind(B64.encode(key.cred_id()))
    .bind(json!(key))
    .fetch_one(&pool)
    .await
    .unwrap();
    let keys = rp();
    let a = assertion(&pool, &keys, s, &mut d).await;
    let attempt = keys.consume_login(&pool, s, a).await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    let auth = attempt.verify(&mut tx).await.unwrap();
    assert_eq!((auth.user_id, auth.passkey_id), (owner, id));
    tx.commit().await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn exclusions(pool: PgPool) {
    let s = setup(&pool).await;
    let keys = rp();
    let owner = Uuid::new_v4();
    let other = Uuid::new_v4();
    sqlx::query("INSERT INTO users VALUES($1),($2)")
        .bind(owner)
        .bind(other)
        .execute(&pool)
        .await
        .unwrap();
    for i in 1_u8..=66 {
        sqlx::query(
            "INSERT INTO passkey_credentials(user_id, credential_id, passkey, created_at)
         VALUES($1, $2,'{}', to_timestamp($3))",
        )
        .bind(if i == 66 { other } else { owner })
        .bind(B64.encode([i]))
        .bind(f64::from(i))
        .execute(&pool)
        .await
        .unwrap();
    }
    let opts = json!(
        keys.start_enrollment(&pool, s, owner, Enrollment::Add, "a", "A")
            .await
            .unwrap()
    );
    let ids: Vec<_> = opts["publicKey"]["excludeCredentials"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        (46_u8..=65)
            .rev()
            .map(|i| B64.encode([i]))
            .collect::<Vec<_>>()
    );
    assert_eq!(list(&pool, owner).await.unwrap().len(), 65);
    assert_eq!(
        json!(keys.start_login(&pool, s, false).await.unwrap())["publicKey"]["allowCredentials"],
        json!([])
    );
}

#[sqlx::test(migrations = false)]
async fn constraint_mapping(pool: PgPool) {
    let s = setup(&pool).await;
    let keys = rp();
    let owner = Uuid::new_v4();
    sqlx::query("INSERT INTO users VALUES($1)")
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    for duplicate in [true, false] {
        let r = signup(&pool, &keys, s, owner, &mut device()).await;
        let id = json!(r)["rawId"].as_str().unwrap().to_owned();
        let (proof, _) = keys.finish_signup(&pool, s, r).await.unwrap();
        let mut tx = pool.begin().await.unwrap();
        if !duplicate {
            sqlx::query("ALTER TABLE passkey_credentials ADD UNIQUE(name)")
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        sqlx::query(
            "INSERT INTO passkey_credentials(user_id,credential_id,passkey) VALUES($1,$2,'{}')",
        )
        .bind(owner)
        .bind(if duplicate { id } else { "AQ".into() })
        .execute(&mut *tx)
        .await
        .unwrap();
        let result = proof.insert(&mut tx, "Passkey").await;
        if duplicate {
            assert!(matches!(result, Err(Error::DuplicateCredential)));
        } else {
            assert!(matches!(result, Err(Error::Internal(_))));
        }
        tx.rollback().await.unwrap();
    }
}

#[sqlx::test(migrations = false)]
async fn browser_hint_and_replacement(pool: PgPool) {
    let s = setup(&pool).await;
    let keys = rp();
    let owner = Uuid::new_v4();
    keys.start_login(&pool, s, true).await.unwrap();
    sqlx::query("UPDATE webauthn_challenges SET created_at = now() - interval '1 day'")
        .execute(&pool)
        .await
        .unwrap();
    let mut response = json!(signup(&pool, &keys, s, owner, &mut device()).await);
    let fresh: bool = sqlx::query_scalar(
        "SELECT NOT is_cli_auth AND user_id IS NULL AND kind='registration'
         AND abs(extract(epoch FROM expires_at-created_at)-300)<0.1
         FROM webauthn_challenges WHERE session_id=$1",
    )
    .bind(s)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(fresh);
    response.as_object_mut().unwrap().remove("extensions");
    response["clientExtensionResults"] = json!({"credProps":{"rk":false}});
    let (proof, _) = keys
        .finish_signup(&pool, s, serde_json::from_value(response).unwrap())
        .await
        .unwrap();
    assert_eq!(proof.resident_hint(), Some(false));
}
