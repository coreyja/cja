//! Mint on GET for a hidden input named csrf or X-CSRF-Token header. Verify
//! against the live session and user before any POST side effects. Logout,
//! rotation and `COOKIE_KEY` changes invalidate outstanding tokens. Never log them.
use super::cookies::CookieKey;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::hmac;
use uuid::Uuid;

fn csrf_key(cookie_key: &CookieKey) -> hmac::Key {
    let root = hmac::Key::new(hmac::HMAC_SHA256, cookie_key.master());
    hmac::Key::new(
        hmac::HMAC_SHA256,
        hmac::sign(&root, b"cja.sessions.csrf.v1").as_ref(),
    )
}
fn csrf_message(session_id: Uuid, user_id: Option<Uuid>) -> Vec<u8> {
    let mut bytes = session_id.as_bytes().to_vec();
    bytes.push(u8::from(user_id.is_some()));
    if let Some(id) = user_id {
        bytes.extend_from_slice(id.as_bytes());
    }
    bytes
}
/// URL-safe unpadded encoding of the 32-byte tag.
#[must_use]
pub fn mint_csrf(cookie_key: &CookieKey, session_id: Uuid, user_id: Option<Uuid>) -> String {
    URL_SAFE_NO_PAD
        .encode(hmac::sign(&csrf_key(cookie_key), &csrf_message(session_id, user_id)).as_ref())
}
/// Reject malformed tokens before constant-time tag verification.
#[must_use]
pub fn verify_csrf(
    cookie_key: &CookieKey,
    session_id: Uuid,
    user_id: Option<Uuid>,
    token: &str,
) -> bool {
    if token.len() != 43 {
        return false;
    }
    let Ok(tag) = URL_SAFE_NO_PAD.decode(token) else {
        return false;
    };
    tag.len() == 32
        && hmac::verify(
            &csrf_key(cookie_key),
            &csrf_message(session_id, user_id),
            &tag,
        )
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn encoding_and_binding() {
        let key = CookieKey::generate();
        let id = Uuid::from_bytes([7; 16]);
        let uid = Uuid::from_bytes([8; 16]);
        let users = [None, Some(Uuid::nil()), Some(uid)];
        for user in users {
            let mut expected = vec![7; 16];
            match user {
                None => expected.push(0),
                Some(u) => {
                    expected.push(1);
                    expected.extend_from_slice(u.as_bytes());
                }
            }
            assert_eq!(csrf_message(id, user), expected);
            let token = mint_csrf(&key, id, user);
            assert_eq!(token.len(), 43);
            assert_eq!(token, mint_csrf(&key, id, user));
            for other in users.into_iter().chain([Some(id)]) {
                assert_eq!(verify_csrf(&key, id, other, &token), user == other);
            }
            assert!(!verify_csrf(&key, uid, user, &token));
            assert!(!verify_csrf(&CookieKey::generate(), id, user, &token));
        }
    }
    #[test]
    fn malformed_tokens_are_rejected() {
        let key = CookieKey::generate();
        for token in [
            String::new(),
            "!".repeat(43),
            URL_SAFE_NO_PAD.encode([0; 31]),
            URL_SAFE_NO_PAD.encode([0; 33]),
        ] {
            assert!(!verify_csrf(&key, Uuid::nil(), None, &token));
        }
    }

    mod props {
        use super::*;
        use proptest::prelude::*;

        fn uuid() -> impl Strategy<Value = Uuid> {
            any::<[u8; 16]>().prop_map(Uuid::from_bytes)
        }

        proptest! {
            /// A minted token verifies for exactly the (session, user) pair it was
            /// minted for.
            #[test]
            fn mint_verifies_only_its_binding(
                session in uuid(),
                user in proptest::option::of(uuid()),
                other_session in uuid(),
                other_user in proptest::option::of(uuid()),
            ) {
                let key = CookieKey::generate();
                let token = mint_csrf(&key, session, user);
                prop_assert_eq!(token.len(), 43);
                prop_assert!(verify_csrf(&key, session, user, &token));
                prop_assert_eq!(
                    verify_csrf(&key, other_session, other_user, &token),
                    (other_session, other_user) == (session, user)
                );
            }

            /// Changing any single character of a valid token makes it fail.
            #[test]
            fn any_single_char_edit_is_rejected(
                session in uuid(),
                user in proptest::option::of(uuid()),
                index in 0usize..43,
                replacement in proptest::sample::select(
                    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_+/=!".to_vec()
                ),
            ) {
                let key = CookieKey::generate();
                let token = mint_csrf(&key, session, user);
                let mut bytes = token.clone().into_bytes();
                prop_assume!(bytes[index] != replacement);
                bytes[index] = replacement;
                let tampered = String::from_utf8(bytes).unwrap();
                prop_assert!(!verify_csrf(&key, session, user, &tampered));
            }

            /// Arbitrary input never verifies (and never panics).
            #[test]
            fn arbitrary_strings_are_rejected(token in ".{0,64}") {
                let key = CookieKey::generate();
                prop_assert!(!verify_csrf(&key, Uuid::nil(), None, &token));
            }
        }
    }
}
