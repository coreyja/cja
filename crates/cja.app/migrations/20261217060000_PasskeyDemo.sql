CREATE TABLE demo_users (
    user_id UUID PRIMARY KEY,
    expires_at TIMESTAMPTZ NOT NULL
);
CREATE INDEX demo_users_expiry ON demo_users(expires_at);

CREATE TABLE demo_sessions (
    session_id UUID PRIMARY KEY,
    user_id UUID REFERENCES demo_users(user_id) ON DELETE CASCADE,
    csrf UUID NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL
);
CREATE INDEX demo_sessions_expiry ON demo_sessions(expires_at);
CREATE INDEX demo_sessions_owner ON demo_sessions(user_id);

CREATE TABLE demo_limits (
    bucket TEXT PRIMARY KEY,
    window_start TIMESTAMPTZ NOT NULL,
    used INTEGER NOT NULL
);

-- DEV-2851: passkey login methods + server-side WebAuthn challenge state.
CREATE TABLE passkey_credentials (
    passkey_id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id UUID NOT NULL REFERENCES demo_users (user_id) ON DELETE CASCADE,
    -- base64url(webauthn credential id) — unpadded URL-safe alphabet,
    -- matching webauthn-rs Base64UrlSafeData's serialization.
    credential_id TEXT NOT NULL UNIQUE,
    -- Serialized webauthn_rs::prelude::Passkey: the COSE public key, sign
    -- counter, transports, UV/backup flags as one unit (webauthn-rs 0.5's
    -- Passkey has private fields; the unit is its sanctioned storage form).
    passkey JSONB NOT NULL,
    name TEXT NOT NULL DEFAULT 'Passkey',
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    last_used_at TIMESTAMPTZ
);

CREATE INDEX passkey_credentials_user_id_idx ON passkey_credentials (user_id);

CREATE TABLE webauthn_challenges (
    session_id UUID PRIMARY KEY REFERENCES demo_sessions (session_id) ON DELETE CASCADE,
    user_id UUID REFERENCES demo_users (user_id) ON DELETE CASCADE,
    -- serde JSON of registration envelope (kind='registration') or
    -- DiscoverableAuthentication (kind='authentication').
    state TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('registration', 'authentication')),
    is_cli_auth BOOLEAN NOT NULL DEFAULT FALSE,
    expires_at TIMESTAMPTZ NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE INDEX demo_challenge_expiry ON webauthn_challenges(expires_at);
