# cja-aws

Short-lived AWS credentials for a cja app, from its lanyard identity. The app
stores no AWS key: `cja-aws` mints a lanyard token over the app's Unix socket,
exchanges it at STS with `AssumeRoleWithWebIdentity`, and keeps the session in
memory. Nothing is written to disk.

```rust,ignore
use cja_aws::{AwsCredentialsConfig, LanyardCredentialProvider};

let provider = LanyardCredentialProvider::new(AwsCredentialsConfig::from_env()?)?;

// Cheap to call for every request.
let credentials = provider.credentials().await?;
credentials.access_key_id();
credentials.secret_access_key();
credentials.session_token();
```

Create one provider per role and share it. An adapter for an AWS client, such as
an `object_store` `CredentialProvider`, belongs in the app.

## Configuration

| Variable | Default |
|---|---|
| `AWS_ROLE_ARN` | required |
| `AWS_REGION` | required; selects the regional STS endpoint |
| `LANYARD_SOCKET` | `/run/lanyard/lanyard.sock` |

An empty value counts as unset. For a region outside the `amazonaws.com`
partition (China), call `AwsCredentialsConfig::with_sts_endpoint`.

## Setup

- **Socket:** bind-mount the directory holding only this app's lanyard socket at
  `/run/lanyard`. The socket is `srw-rw----` with a per-app group, so the
  container also needs that group. Without it, calls fail at the
  `lanyard ID token` step with a permission error.
- **IAM role:** trust the `lanyard.coreyja.cafe` OIDC provider for
  `sts:AssumeRoleWithWebIdentity`, and pin both the audience and the app:

  ```json
  "StringEquals": {
    "lanyard.coreyja.cafe:aud": "sts.amazonaws.com",
    "lanyard.coreyja.cafe:sub": "app:<name>"
  }
  ```

- **CA certificates:** the image must have them. Without any,
  `LanyardCredentialProvider::new` fails at the `building HTTP client` step.
- **Clock:** hosts need a synchronized clock. With a clock more than 5 minutes
  slow, the provider can return a session that AWS already treats as expired.

## Renewal and failures

- There is no background task. A call renews the session when less than 5
  minutes of it remain; an idle app makes no STS calls.
- One renewal runs at a time. While the session is valid, only the caller that
  renews it waits, and the others get the current credentials. With no valid
  session, all callers wait and share the result.
- If a renewal fails while the session is valid, the failure is logged, callers
  keep the current credentials, and the next attempt is at least 30 seconds
  later. Once the session has expired, callers get the error, which names the
  failed step.
- `InvalidIdentityToken` gets one retry with a fresh token, because a lanyard
  restart between minting and using a token causes it. A wrong audience or
  issuer gives the same code and still fails after the retry.
- Errors, logs and `Debug` output never contain response text, tokens or secret
  keys. An STS error code is shown only if it is on a fixed list.
