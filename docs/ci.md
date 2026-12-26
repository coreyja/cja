# Reusable CI workflows

cja publishes five `workflow_call` workflows under `.github/workflows/`. They are the single source of truth for the fmt / clippy / test / sqlx / deploy split that cja apps otherwise copy by hand (and drift on: Postgres versions, sqlx-cli install methods, checkout versions, Rust versions). `cja new` and `cja init` generate a `ci.yml` that calls them.

## The workflows

| Workflow | Job | Inputs (default) | Notes |
|---|---|---|---|
| `rust-fmt.yml` | Check Formatting | none | `cargo fmt --all -- --check`; rust-cache off |
| `rust-clippy.yml` | Clippy | none | `cargo clippy --all-targets -- -D warnings` with `SQLX_OFFLINE=true` |
| `rust-test-pg.yml` | Test | `db-name` (`test_db`), `postgres-version` (`"16"`), `extra-setup` (`""`), `runner` (`ubuntu-latest`) | Postgres service on a tmpfs data dir; `cargo test --all-targets` with `SQLX_OFFLINE=true` and a live `DATABASE_URL` |
| `rust-sqlx-check.yml` | SQLx Offline Cache | `db-name` (`test_db`), `postgres-version` (`"16"`), `migrate-command` (`sqlx migrate run`) | Installs a pinned sqlx-cli, creates the DB, runs migrations, then `cargo sqlx prepare --workspace --check -- --all-targets` |
| `fly-deploy.yml` | Deploy to Fly.io | `enabled` (`false`); secret `FLY_API_TOKEN` (required) | `flyctl deploy --remote-only --ha=false --build-arg GIT_SHA=<sha>` |

(`sqlx-check.yml` and `check-rust.yml` in the same directory are cja's own internal lanes and are not for consumers.)

Pins, so callers don't drift:

- Postgres 16.
- sqlx-cli `0.9.0`, installed with `--locked --no-default-features --features rustls,postgres,sqlx-toml`. The `sqlx-toml` feature is what makes the CLI read `sqlx.toml`'s type overrides.
- Toolchain: `actions-rust-lang/setup-rust-toolchain@v1` with no `toolchain` input, so it installs whatever the caller's `rust-toolchain.toml` says (stable if the repo has none).
- `actions/checkout@v4`.

The `runs-on` for a cross-repo reusable workflow lives in cja's copy, so merge cja's workflow change before consumers depend on it. The `runner` input on `rust-test-pg.yml` exists for per-repo overrides.

### Deploy

- `fly-deploy.yml` declares `FLY_API_TOKEN` under `on.workflow_call.secrets`. Callers map it explicitly:
  `secrets: { FLY_API_TOKEN: ${{ secrets.FLY_API_TOKEN }} }`. Do not use `secrets: inherit`: it only crosses to callers in the same organization or enterprise, `coreyja/cja` is a user account, and an unmapped secret reads as an empty string with no warning (the diagnostic is the echoed `env` block in the job log).
- The caller calls the workflow unconditionally and passes `enabled:`. Do not put an `if:` on the caller job: a skipped `workflow_call` caller never materializes its inner jobs, so a ruleset-required check named "Deploy to Fly.io" goes missing and PRs sit BLOCKED with all-green checks (mull #880). The inner job's `if: inputs.enabled` reports "skipped", which rulesets accept (mull #1027).
- The inner job serializes with `concurrency: deploy-${{ github.workflow }}` and `cancel-in-progress: false`. The group is per caller workflow name within the repo, so repos that deploy the same Fly app from more than one workflow must share one group (one group per Fly app is the rule). Concurrency alone guarantees neither FIFO nor delivery of every pending run.
- `--ha=false` keeps initial resource use low; replica count is a capacity choice. The README documents one committed job enqueue per due interval or slot across current schedulers sharing a database; execution remains at-least-once, and overlapping an older scheduler during a rollout can double-fire.

## The generated `ci.yml`

```yaml
name: CI

on:
  push:
    branches:
      - main
  pull_request:

jobs:
  fmt:
    uses: 'coreyja/cja/.github/workflows/rust-fmt.yml@<ref>'

  clippy:
    uses: 'coreyja/cja/.github/workflows/rust-clippy.yml@<ref>'

  test:
    uses: 'coreyja/cja/.github/workflows/rust-test-pg.yml@<ref>'
    with:
      db-name: myapp_test

  sqlx-check:
    uses: 'coreyja/cja/.github/workflows/rust-sqlx-check.yml@<ref>'
    with:
      db-name: myapp_test

  cargo-deny:
    name: Cargo Deny
    runs-on: ubuntu-latest
    steps:
      # checkout, install cargo-binstall (retried download, then run),
      # `cargo binstall --no-confirm cargo-deny@0.22.3`,
      # `cargo deny check bans`

  deploy:
    needs: [fmt, clippy, test, sqlx-check, cargo-deny]
    uses: 'coreyja/cja/.github/workflows/fly-deploy.yml@<ref>'
    with:
      enabled: ${{ github.ref == 'refs/heads/main' && github.event_name == 'push' && vars.FLY_DEPLOY_ENABLED == 'true' }}
    secrets:
      FLY_API_TOKEN: ${{ secrets.FLY_API_TOKEN }}
```

The generated file omits `--locked` everywhere because a fresh scaffold has no `Cargo.lock` yet.

### cargo-deny and `deny.toml`

cargo-deny stays an inline job (four steps) rather than a sixth reusable workflow. The generated `deny.toml` bans EOL TLS stacks (`rustls < 0.23`, `rustls-webpki < 0.103.16`) and allows git sources from the `coreyja` and `coreyja-studio` GitHub organizations. CI runs `cargo deny check bans` only; there is no `[licenses]` section.

The "Install cargo-binstall" step saves the installer script to `$RUNNER_TEMP` and then runs it as a separate command. curl makes the initial download plus up to five retries on any error. The step sets `shell: bash`, which GitHub runs with `-eo pipefail`, so the installer only runs after a successful download, and a download or installer that fails also fails this step.

## Adopting in an existing repo

1. Copy the `jobs:` block from the generated `ci.yml` above, set `db-name`, and pick the ref (see below).
2. Add a `rust-toolchain.toml` (the workflows read it).
3. Map `FLY_API_TOKEN` explicitly in the deploy job.
4. Follow the deploy opt-in checklist below.

`cja init` does this for you in an existing project: it writes the same files, never overwrites one that already exists (if `ci.yml` exists, it prints the manual adoption pointer instead), and appends `[lints]` to `Cargo.toml` only when the manifest has no `lints` key.

## Choosing the ref

The ref in each `uses:` mirrors the pin on the generated `cja` and `cja-build` dependencies:

- `cja new` / `cja init` default: both Cargo dependencies and all five workflow refs use the full 40-character build revision of the CLI.
- `--branch <name>`: both dependencies and all five refs use that exact branch, slashes included.
- A CLI build with no usable git SHA falls back to `main` for both, with a single warning.

Example with `--branch main`:

```yaml
  fmt:
    uses: 'coreyja/cja/.github/workflows/rust-fmt.yml@main'
```

With `--github https://github.com/owner/fork.git` the Cargo dependency keeps the URL while the workflow slug becomes `owner/fork` (a trailing `.git` is dropped). A fork must carry both dependencies and the five workflows at the selected ref. A `--github` value that isn't an `https://github.com/...` URL skips `ci.yml` generation with a warning; adopt manually from this page.

To update, change both Cargo dependencies and all five `uses:` refs together. Real callers need all five files published at the selected ref, so a default-revision project needs a CLI built from a pushed commit that contains the workflows.

`cja init` generates its binary as `<package>-cja` when `src/main.rs` or an existing `[[bin]]` already owns the package name (or the name you pass to `--bin-name`), points the Dockerfile at that binary, and keeps an existing `build.rs`.

The consumer's `main` controls the push trigger and the deploy condition independently of where the workflows come from. For another default branch, adjust both the `push` filter and the `enabled:` expression; PR triggers are independent.

## Deploy opt-in checklist

Deploys are off by default: with no repository opt-in, no Fly job runs even on `main`.

1. Leave `FLY_DEPLOY_ENABLED` unset for the first CI-only push.
2. Create the app with `fly launch --no-deploy`, and check that `fly.toml`'s `app` is the name it created.
3. `flyctl secrets set DATABASE_URL=...` on the app. The app's boot `wrap_err`s without it, so a deploy without it crash-loops while the machine reads `started`.
4. Set a stable Fly `COOKIE_KEY` for sessions (base64 of at least 32 random bytes); ephemeral keys lose sessions on restart.
5. Map the GitHub `FLY_API_TOKEN` secret, then set the repository variable `FLY_DEPLOY_ENABLED=true` for future pushes to `main`.
6. After the first enabled merge, verify the main run's deploy job conclusion is `success`, not merely that the run is green (a skipped deploy is green). A green deploy is not proof of boot for scale-to-zero apps (deploys preserve stopped machines): check `flyctl logs` or `/health`.

`fly.toml` is always-on (`auto_stop_machines = "off"`, `min_machines_running = 1`, roughly $2/mo on `shared-cpu-1x`) when jobs or cron are enabled, because a stopped machine stops the scheduler and job worker. It scales to zero only for `--no-jobs --no-cron`.

The Dockerfile is a four-stage cargo-chef build. The `-bookworm` builder tag matching the `debian:bookworm-slim` runtime is load-bearing (it avoids `GLIBC_2.3x not found` crash-loops), and a build-time `ldd` check guards it. `GIT_SHA` is the only source for the build SHA because `.dockerignore` excludes `.git`. `.sqlx/` is not in `.dockerignore`: once an app has `query!` macros, commit `.sqlx/` so `SQLX_OFFLINE=true` image builds work. Before bumping the workspace toolchain, check that a `lukemathwalker/cargo-chef:0.1.78-rust-<channel>-bookworm` tag exists.

## Merged schema and `sqlx prepare`

Boot calls `cja::db::connect_and_migrate` with `sqlx::migrate!()` and merges cja's and the app's migrations under the boot lock (see [migrations.md](migrations.md) §9). The default `migrate-command` (`sqlx migrate run`) is enough for a day-one app whose `migrations/` holds only `.gitkeep`. For app migrations, or query macros that reference cja's framework tables, replace it with the merged runner:

```yaml
  sqlx-check:
    uses: 'coreyja/cja/.github/workflows/rust-sqlx-check.yml@<ref>'
    with:
      db-name: myapp_test
      migrate-command: |
        set -euo pipefail
        cargo install --git https://github.com/coreyja/cja --branch main --locked cja-cli
        if [ ! -f Cargo.lock ]; then cargo generate-lockfile; fi
        cja migrate run
```

Adjust the install source for forks. `--locked` locks the tool build independently of the consumer's lockfile. Commit a current `Cargo.lock` when you can; never regenerate a stale committed lock silently, because `cja migrate` resolves the app's cja via `cargo metadata --locked`. `cja sync-migrations` remains only for apps that already vendor cja's migrations.

## Troubleshooting

- Test or sqlx jobs dying in about 15 seconds with no cargo output: Docker Hub rate-limited the unauthenticated `postgres:16` service pull. `gh run rerun --failed`. Durable fix: a mirror (`public.ecr.aws/docker/library/postgres:16`) or an authenticated pull. The deploy job `needs:` them and is skipped, not failed.
- `actions/checkout` "repository not found" on private repos is a transient flake; rerun, possibly twice.
- actionlint input complaints can be stale bundled action metadata. Check the action's `action.yml` at the ref before "fixing". Conversely, actionlint misses a mis-quoted `--health-cmd`; keep `pg_isready` argument-free.
- Local pre-push replica of CI's lint step: `SQLX_OFFLINE=true cargo clippy --all-targets -- -D warnings`.
