# Try passkeys locally

Use disposable PostgreSQL databases and a role with CREATEDB. Run from the
workspace root. These examples use peer authentication with an explicit role.
Run one test suite at a time on the cluster because SQLx generates test DB names.

```sh
export CARGO_BUILD_BUILD_DIR=/tmp/cja-demo-build CARGO_TARGET_DIR=/tmp/cja-demo-target
export SQLX_OFFLINE=true RUST_TEST_THREADS=1
createdb cja_demo_3210
export DATABASE_URL="postgres://$(id -un)@%2Fvar%2Frun%2Fpostgresql/cja_demo_3210"
cargo fmt --check
cargo clippy -p cja-site --all-targets -- -D warnings
cargo test -p cja-site
cargo test -p cja-passkey
ss -ltnp 'sport = :3000'
CJA_DEMO_LOCAL=true PORT=3000 JOBS_DISABLED=true CRON_DISABLED=true cargo run -p cja-site --bin cja-site
```

Start only on a free port. Confirm the listener PID belongs to this run.
Local mode trusts only http://localhost:3000 with the selected port.
Production uses https://cja.app. Both require resident credentials.
Use synthetic data only. In another terminal run the following from the root.
If necessary set PORT to the same free port in both terminals.

```sh
work=$(mktemp -d)
cp crates/cja.app/tests/passkeys.spec.cjs "$work/"
cd "$work"
npm install @playwright/test@1.58.2
npx playwright install chromium
npx playwright test passkeys.spec.cjs --workers=1
```

The suite uses Chromium’s virtual authenticator and writes a signed-in
375px screenshot to /tmp/cja-demo-3210.png. Keep traces off and never print
credential objects. To inspect runner privacy, capture server output with
RUST_LOG=info,cja=trace,tower_http=trace and confirm POST request spans appear
without synthetic-csrf-marker or synthetic-body-marker. Stop the server with
Ctrl-C and check the port again.

## Storage and admission

The site migration copies cja-passkey’s schema with separate demo parents.
Sessions last 15 minutes anonymously and up to one hour after authentication.
Accounts expire after 24 hours. The server sweeps every five minutes even
with jobs and cron disabled. Expired rows count toward the 1,000 account and
5,000 session caps until removed. Shared minute budgets allow 120 new sessions,
20 signup starts, 60 login starts and 100 finishes. Heavy traffic can temporarily
exhaust these budgets. Existing sessions can still sign out or delete accounts.

## Live SQLx and image checks

Follow .github/workflows/sqlx-check.yml on a second empty database.

```sh
unset SQLX_OFFLINE
export CARGO_BUILD_BUILD_DIR=/tmp/cja-live-build CARGO_TARGET_DIR=/tmp/cja-live-target
createdb cja_demo_sql
export DATABASE_URL="postgres://$(id -un)@%2Fvar%2Frun%2Fpostgresql/cja_demo_sql"
(cd crates/cja && cargo sqlx migrate run)
(cd crates/cja.app && cargo sqlx migrate run --ignore-missing)
(cd crates/cja-passport && cargo sqlx migrate run --ignore-missing)
./scripts/sqlx.sh --check
docker build -t cja-demo-check .
docker run --rm --entrypoint sh cja-demo-check -ec 'dpkg-query -W libssl3 openssl && ldd /usr/local/bin/cja-site'
```

Confirm libcrypto resolves and no libraries are missing. Smoke boot with the
first disposable database and check /passkeys before stopping the container.
