# Architecture

## Embedded frontend assets

An app's `build.rs` calls `cja-build` with optional `assets/` static files and
TypeScript/JavaScript entries from `frontend/`. Native tsc checks the
`tsconfig.json` once and Rolldown bundles each entry into a minified IIFE (or
single-chunk ESM) with an external source map. The builder hashes final bytes
with SHA-256, writes hashed copies under its owned
`OUT_DIR/cja-assets/`, and generates `OUT_DIR/cja_assets.rs` last. The
`cja::include_assets!` macro embeds those bytes and exposes a manifest plus
scoped logical-name lookup. At startup, `cja::assets::router` validates all
manifest URLs and registers concrete Axum routes. A source change reruns the
build script; serving never reads an asset from disk. Cargo watches the static
root, frontend root, tsconfig chain, tsc-listed app files and ambient
declarations, and Rolldown's resolved files. Source map labels are relative to
the frontend root and contain `sourcesContent`. `AssetsBuilder::tailwind`
takes a manifest-relative CSS input and a logical `.css` name. The root CSS
uses `@import "tailwindcss" source(none);` and explicit directory `@source`
paths relative to that CSS file. Local `./` and `../` `.css` imports are
validated recursively, and all CSS files and scan roots stay inside the app's
manifest directory. Cargo watches the CSS graph and every explicit scan root,
including Rust Maud templates. Tailwind's minified output uses the same hashed,
embedded manifest path as static files; ordinary CSS may still use `static_dir`.
The scanner accepts only the [documented at-rule allow-list](../crates/cja/README.md#tailwind-css-inputs),
depth-zero root directives, ASCII outside strings/comments, and literal source
directories without globs.
`cja-build` watches existing ancestor `.gitignore`, `.ignore`, and
`.git/info/exclude` files, including the common Git directory's exclude in a
worktree or a submodule Git directory's exclude. Watching those files can cause
an extra rebuild even when Tailwind does not use a particular exclude file.
A newly created ancestor
ignore file is noticed on the next rerun, not immediately. Docker builds omit
`.git/info/exclude` because `.dockerignore` removes `.git`.

CJA has an Axum HTTP server and, by default, Postgres-backed Jobs and Cron subsystems. Defaults enable `postgres`, `jobs`, and `cron`; the chain is `cron → jobs → postgres`. Without defaults, `cja = { version = "...", default-features = false }` serves routes and uses tracing and cookies without SQLx. Everything coordinates through a shared `AppState` trait and `CancellationToken` for graceful shutdown.

## Crate Structure

```
Cargo.toml          — Workspace root, clippy/lint config
crates/
  cja/              — Core framework library
  cja-build/        — Compile-time static hashing, type checking, and bundling
  cja.app/          — Example application (canonical usage reference)
  cli/              — `cja` CLI tool (project scaffolding)
```

### Module Tree (`crates/cja/src/`)

```
lib.rs             — Re-exports (uuid, color_eyre, maud, jiff; sqlx and jiff_sqlx with postgres)
app_state.rs       — AppState trait
setup.rs           — tracing initialization (stdout + Eyes + optional PostHog OTLP)
db.rs              — With postgres: run_migrations() (framework-only apps); combined_migrator() and the combined_migrator! test macro; combined_migrator_with()/merge_migrators() take any number of named MigrationSets; migrate_all()/connect_and_migrate() run the merged set under the boot advisory lock
tasks.rs           — Supervisor, ShutdownBudget, NamedTask, wait_for_first_error
jobs/
  mod.rs           — Job trait, enqueue logic, constants (DEFAULT_MAX_RETRIES, DEFAULT_HEARTBEAT_INTERVAL, DEFAULT_RECLAIM_WINDOW)
  worker.rs        — job_worker(), JobWorkerConfig, polling loop, retry/dead-letter logic, FOR UPDATE SKIP LOCKED
  registry.rs      — JobRegistry trait, impl_job_registry! macro
cron/
  mod.rs           — Re-exports
  registry.rs      — CronRegistry, Schedule enum (Interval | Cron), CronJob
  worker.rs        — Cron Worker tick loop with configurable poll interval and timezone
server/
  mod.rs           — run_server(), middleware stack (request-user + tracing + cookies)
  app.rs           — App: default router + per-host routers, host dispatch
  error.rs         — standard ServerError/ApiError (HTML + JSON, opaque 500 bodies)
  health.rs        — health_router(): GET /health (liveness + bounded DB probe, 200/503 JSON)
  routes.rs        — Typed routes: TypedPath derive (cja-macros) + RouterExt/WithQueryParams re-exports (axum-extra typed-routing)
  cookies/
    cookie_key.rs  — CookieKey (from COOKIE_KEY env or auto-generated)
    cookie_jar.rs  — CookieJar Axum extractor
  user.rs          — With postgres, SessionUser, CurrentUser and OptionalUser
  csrf.rs          — Session and user bound HMAC form tokens
  session.rs       — With postgres: CJASession, AppSession trait, Session<A> extractor
  page.rs          — Page wrapper for HTML responses
  page/factory.rs  — Factory Axum extractor
  trace.rs         — Tracer (MakeSpan + OnResponse), record_request_user, RequestUserLayer
testing/
  mod.rs           — Test-support exports
  test_db.rs       — With postgres: isolated PostgreSQL database lifecycle and stale reaping
  mock_oauth/      — Feature-gated mock OAuth server for integration tests
```

## Typed Routes

`server::routes` re-exports the trait stack (`TypedPath`, `RouterExt`,
`WithQueryParams`) from `axum-extra`'s `typed-routing` feature, and the
`TypedPath` derive comes from cja's own `cja-macros` proc-macro crate (a
port of axum-macros 0.5.1's `typed_path.rs`). The derive is cja-owned
because its generated code is `::cja`-rooted: an app crate only needs its
`cja` dependency for both the trait impls and the percent-encoding helpers
(`routes::__private`) to resolve — it must not have to depend on
`axum-extra`/`axum` directly. The single `TypedPath` name carries both
bindings via a doc-hidden `reexports` module: a glob re-export of
`axum_extra::routing` (which binds the trait in the type namespace and
axum-macros' derive in the macro namespace) shadowed in the macro namespace
by an explicit re-export of cja's derive — two plain `pub use` statements
would collide (E0252) in the macro namespace.

The derive supports only `#[typed_path(...)]`; axum-extra's `rejection(...)`
attribute (advertised by the re-exported trait's rustdoc) is not supported —
handler-side rejections use the default `PathRejection`.

## Key Traits

### `AppState` (`app_state.rs`)

Central trait all applications must implement. Provides a cookie key and version string; `db()` exists with `postgres`. Cloned per-request — wrap expensive resources in `Arc`.

```rust
pub trait AppState: Clone + Send + Sync + 'static {
    fn version(&self) -> &str;
    #[cfg(feature = "postgres")]
    fn db(&self) -> &sqlx::PgPool;
    fn cookie_key(&self) -> &CookieKey;
}
```

Without `postgres`, a cloneable state with a `CookieKey` can implement only
`version()` and `cookie_key()`. The `db`, `server::session`, and
`testing::test_db` modules and the `sqlx`/`jiff_sqlx` re-exports are conditional.
`DATABASE_URL` and migrations apply to the default/Postgres path.

`git_sha()` is a defaulted method (`"unknown"`) symmetric with `version()`;
apps override both from `cja::build_info!()`. The health endpoint and
state-aware Eyes manifests read them from state.

### `Job<AS>` (`jobs/mod.rs`)

Defines a background job type. Key members:
- `NAME: &'static str` — unique identifier used for routing
- `run(&self, app_state) -> Result<()>` — job logic
- `run_with_cancellation(&self, app_state, token, slot) -> Result<()>` — override for graceful shutdown support; move `slot` into `spawn_blocking` to hold the concurrency budget across blocking work that outlives the attempt
- `enqueue(self, app_state, context, priority) -> Result<()>` — inserts job into the `jobs` table
- `MAX_RUNTIME: Duration` — per-attempt wall-clock limit the worker enforces (default 15 min; override per type with a larger `Duration`)
- `CONCURRENCY: Concurrency` — per-process concurrency cap enforced at claim (default `Unlimited`; `PerProcess(n)` excludes saturated types from claims; `PerProcessShared { key, limit }` shares one named budget across job types, all declaring the same `limit`)

### Job enqueue evidence

The `jobs.enqueue` span contains `job.id`, `job.name`, `job.context`,
`job.priority`, `job.created_at`, and `job.run_at` when it is created. The UUID
is the same value inserted into `jobs` and later emitted as `job.id` by
`worker.run_job`. The legacy `self`, `context`, and `priority` fields remain.

A `Job enqueued` event (`event_type=job_enqueued`, `job_id`, `job.name`) is
emitted only after the insert succeeds. The span alone proves an enqueue was
attempted; the receipt proves it was persisted. Serialization and database
failures emit an error carrying the attempted job ID and never emit a receipt.
Tracing remains synchronous enqueue-only instrumentation; no telemetry I/O is
awaited by job insertion. A cron enqueue emits its receipt only after the cron
claim transaction commits.

### `JobRegistry<AS>` (`jobs/registry.rs`)

Dispatches jobs by name to their handler. Generated by the `impl_job_registry!` macro:

```rust
cja::impl_job_registry!(AppState, NoopJob, CancellableDemoJob);
// Generates a `Jobs` struct implementing JobRegistry
```

The macro also uses each registered type's `MAX_RUNTIME` and `CONCURRENCY` consts to generate the required `max_runtime(name)` and `concurrency(name)`. The worker consults `max_runtime(name)` to bound each attempt and `concurrency(name)` to exclude saturated types from claims.

### `AppSession` (`server/session.rs`)

The built-in `CJASession` implements `AppSession` and carries `user_id: Option<Uuid>`.
Include it in custom row projections. Login consumes the private cookie's row
and rotates the ID transactionally, carrying creation time and flash. Logout
deletes the row and expires its cookie. Flash consumption locks and clears once.
CurrentUser and OptionalUser resolve the live binding via SessionUser and refresh
activity on success. Missing users get a redirect or 401, or None for OptionalUser.
Database errors give 500. Passport uses its own sidecar identity.

Trait for custom session types backed by the `sessions` table:
- `from_db(pool, session_id) -> Result<Option<Self>>` (`Ok(None)` = missing row, extractor creates a session; `Err` = load failure, extractor 500s)
- `create(pool) -> Result<Self>`
- `from_inner(CJASession) -> Self`
- `inner(&self) -> &CJASession`

The `Session<A>` extractor automatically loads or creates sessions from the `__Host-session_id` cookie (private, `HttpOnly`, `Secure`, `SameSite=Lax`) and refreshes `updated_at` at most once per `ACTIVITY_REFRESH_MIN_INTERVAL`. Lifecycle exits: `cja::server::session::prune(pool, idle)` (cron-schedulable idle deletion), `clear_session_cookie(jar)`, and cja-passport's `POST /auth/logout` (row delete + cookie clear). cja-passport replaces the session row (new id) on every successful login, so a pre-authentication cookie never authenticates.

## Data Flow

### HTTP Request Flow

```
Incoming request
  → TcpListener (or systemfd handoff)
    → CookieManagerLayer
      → RequestUserLayer (task-local user slot, zero-allocation)
        → tower-http TraceLayer (MakeSpan + OnResponse)
          → Axum Router (your routes)
            → Handler (with extractors: Session, CookieJar, State, etc.)
              → Response
```

### Health endpoint

`cja::server::health_router::<AS>()` is a mergeable router fragment serving
`GET`/`HEAD /health` (merge it before `.with_state(...)`). The body is JSON
`{status, version, git_sha, database_reachable}` with `Cache-Control:
no-store`. With `postgres` it runs a `SELECT 1` bounded by
`DATABASE_CHECK_TIMEOUT` (5s, covering pool acquisition) and answers `503`
with `"unavailable"` on failure. Without `postgres` there is no probe: always
`200` with `database_reachable: null`. A `200` says nothing about workers or
crons. Boot-time DB failures produce no response at all (the listener starts
after connect/migrate), so watchdogs need their own timeout.

### Job Flow

```
enqueue() → INSERT INTO jobs (with priority, payload, context)
  → Worker poll loop (every sleep_duration)
    → SELECT ... FOR UPDATE SKIP LOCKED (claims one row and charges an expired lease)
      → Claim excludes types at their per-process CONCURRENCY cap (saturated types skipped, not parked on)
      → Deserialize payload → JobRegistry::run_job() → Job::run()
        → Heartbeat `locked_at` while the handler runs
        → Body runs under Job::MAX_RUNTIME (default 15m): on expiry, the future is dropped and charged like a returned error
        → On success: DELETE FROM jobs
        → On returned error or caught panic (error_count < max_retries):
            UPDATE jobs SET error_count += 1,
              run_at = NOW() + 2^(error_count+1) seconds
        → On JobYield: UPDATE jobs SET locked_by = NULL, locked_at = NULL (no charge)
        → On unknown job name: release uncharged, run_at = NOW() + 30s
           (hourly past 1h of row age; dead-letter past 14 days);
           on undeserializable payload: dead-letter without retries
        → On terminal failure or terminal expired lease:
            INSERT INTO dead_letter_jobs with final count + DELETE FROM jobs
        → Per-process concurrency slot released when the attempt finalizes
           (success, failure, MAX_RUNTIME expiry, yield, lease loss, drain)
```

The `FOR UPDATE SKIP LOCKED` clause makes claim and expired-lease accounting atomic across workers. Priority ordering is `ORDER BY priority DESC, run_at ASC, created_at ASC`. Owners are plain UUID strings. `locked_at` is the last successful heartbeat, and every owned lock older than the reclaim window can be charged and reclaimed. `JobWorkerConfig` defaults to a 30-second heartbeat, 120-second reclaim window, and the Supervisor-aligned 1-second body drain. Its reclaim window must be at least three heartbeat intervals. Missing heartbeats count as failed attempts, while completion and graceful drain do not; a `JobYield` error and an unknown job name release uncharged (unknown names: 30s, hourly past 1h of row age, dead-letter past 14 days). When the heartbeat loses ownership or the watchdog expires, the worker drops the body without finalizing the row. Graceful drain releases only its own locks. Infrastructure panics outside the caught handler future still trigger supervisor shutdown and platform restart; an abandoned row is charged on expiry. Jobs must be idempotent. Attempts exceeding `Job::MAX_RUNTIME` are dropped and charged as retryable failures whose error names the limit. Dropping cancels async work only; work inside `spawn_blocking` keeps running. A job type may also declare a per-type in-process cap via `Job::CONCURRENCY` (`Concurrency::PerProcess(n)`) or a shared named budget via `Concurrency::PerProcessShared { key, limit }`. Every type declaring the same key counts against one in-process counter and must specify the same limit (conflicting limits fail worker startup). Both are enforced at claim through a saturated-name exclusion in the claim SQL (a scan filter; the ordered walk is unchanged only when nothing is saturated), with raced claims released uncharged via `JobYield`. Counts live in memory per process — not cross-instance — so the effective limit on an outside resource is cap × instances. A body can move its `slot` (the `run_with_cancellation` parameter) into `spawn_blocking` so the budget stays held until that blocking work ends; an unbounded closure saturates its scope until process exit (fail-closed).

`JobWorkerConfig.idle_poll_gate` optionally shares a process-local `IdlePollGate` among workers. Its permits limit periodic idle claims; a worker keeps a permit across empty sleeps and releases it before running a job or its heartbeat. A successful autocommit `Job::enqueue` calls `AppState::job_enqueued`, which an app may override to wake one parked worker for one extra claim. Direct SQL, other processes, transactional enqueue, due retries, and expired leases do not provide this local wake; the periodic claimers discover them. Notifications may coalesce or be lost, so SQL remains authoritative with the same priority order. `JobWorkerConfig.type_concurrency` carries process-shared per-type running counts (default `ConcurrencyTracker::process_shared()`, which is also `ConcurrencyTracker::default()`; inject `ConcurrencyTracker::isolated()` to isolate embedded test fleets).

### Cron Flow

```
CronRegistry (name → schedule + job or callback)
  → Worker tick loop
    → Cheap schedule pre-filter on database time
    → Begin claim; first check cron_pauses against the database clock (paused → skip, write nothing)
    → Lock crons row; re-check due against database time
      → Job: insert queue row + stamp cron in one transaction
      → Callback: commit cron stamp, then invoke callback
```

The pre-filter and the claim re-check both run on database time
(`clock_timestamp()`). A `last_run_at` ahead of the database clock fires on
the next tick with a WARN and is restamped with the claim time; it no longer
pauses the cron. Registering two crons with the same name — callback and job
names share one namespace — panics at registration.

Any single cron can be paused and resumed at runtime with SQL against the
app's database — no deploy, no restart. The `cron_pauses` table (one row per
paused cron) is consulted inside the cron claim, compared against
`clock_timestamp()`, so host/DB clock skew can neither create nor clear a
pause, and it stops the cron on every scheduler sharing the database. A
claim that already passed its pause check when the pause commits may still
commit one more fire; a pause stops new enqueues only — rows already in
`jobs` (and their retries) keep running. Schedulers still running an older
cja ignore the table entirely. The operator statements:

```sql
-- Pause a cron that has already fired (a typo matches nothing: INSERT 0 0).
-- Re-running a pause replaces the existing expiry — run Inspect first if
-- someone else may have paused the cron
INSERT INTO cron_pauses (name, paused_until)
SELECT name, now() + interval '4 hours' FROM crons WHERE name = 'TurnRetentionJob'
ON CONFLICT (name) DO UPDATE
  SET paused_until = EXCLUDED.paused_until, paused_at = clock_timestamp()
RETURNING name, paused_until;

-- Pause a cron that has never fired ('infinity' pauses indefinitely).
-- A typo is undetectable in this form: Inspect shows last_run_at NULL for a never-fired cron and
-- for a typo alike — compare RETURNING name character by character against
-- the registry source; any later crons-row check must use the registry name
-- (never the text you typed) and can only report after the cron already fired.
INSERT INTO cron_pauses (name, paused_until)
VALUES ('FreshJob', now() + interval '4 hours')
ON CONFLICT (name) DO UPDATE
  SET paused_until = EXCLUDED.paused_until, paused_at = clock_timestamp()
RETURNING name, paused_until;

-- Resume (DELETE 0: no row matched this name — check the spelling first, then
-- Inspect; a mistyped resume leaves the real pause in force, possibly
-- indefinitely, and a silenced cron_missed will not tell you)
DELETE FROM cron_pauses WHERE name = 'TurnRetentionJob';

-- Inspect (in_force; a NULL last_run_at means never fired or a typo)
SELECT p.name, p.paused_at, p.paused_until,
       p.paused_until > clock_timestamp() AS in_force,
       c.last_run_at
FROM cron_pauses p LEFT JOIN crons c ON c.name = p.name
ORDER BY p.name;

-- Tell a future last_run_at apart from a pause: in_force true means a pause,
-- anything else (false or NULL) means skew (the cron fires, WARNs, restamps)
SELECT c.name, c.last_run_at, p.paused_until > clock_timestamp() AS in_force
FROM crons c LEFT JOIN cron_pauses p ON p.name = c.name
WHERE c.last_run_at > now();
```

Cron jobs are regular `Job` implementations — the cron system just handles scheduling the enqueue.

Every cron claim uses the unique index on `crons.name` and a bounded row lock.
`register_job` and `register_job_with_cron` check due time against database time,
then commit the queue insert and `last_run_at` update in one transaction. This
commits exactly one enqueue per due interval or cron slot across schedulers.
A crash before commit rolls back both writes and the next tick retries. Job
execution remains at-least-once under worker lease and retry semantics.

`register` and `register_with_cron` commit the timestamp claim before running
the callback. They invoke a callback at most once per interval; callback error
or process death skips the interval, and the next one fires normally. Each
cron's tick failure is logged at `error` with the cron name and the loop
continues with the next cron and the next tick; if the `crons` table cannot be
read the tick is skipped (recoverable errors log a warning) and retried on the
next poll; `Worker::run` returns only on shutdown, so a Supervisor-spawned
cron worker no longer ends the process on cron errors. A panicking callback
is not caught: under the Supervisor it ends the process. Its claim has
already committed, so the restart does not retry it immediately, but a
callback that always panics ends the process again each interval. Lock,
statement, and idle-transaction timeouts are fixed inside the scheduler.
During a rollout, an older scheduler overlapping an upgraded one can still
double-fire.

## Database Schema

### `jobs`

| Column | Type | Description |
|--------|------|-------------|
| `job_id` | `UUID PRIMARY KEY` | Unique job identifier |
| `name` | `TEXT NOT NULL` | Job type name (matches `Job::NAME`) |
| `payload` | `JSONB NOT NULL` | Serialized job data |
| `priority` | `INT NOT NULL` | Higher value = runs first (default 0) |
| `run_at` | `TIMESTAMPTZ NOT NULL` | When the job becomes eligible to run |
| `created_at` | `TIMESTAMPTZ NOT NULL` | When the job was enqueued |
| `locked_at` | `TIMESTAMPTZ` | Last successful heartbeat (claim time initially) |
| `locked_by` | `TEXT` | Worker UUID string used as the exact ownership key |
| `context` | `TEXT NOT NULL` | Human-readable enqueue context |
| `error_count` | `INTEGER NOT NULL DEFAULT 0` | Number of failed attempts |
| `last_error_message` | `TEXT` | Most recent error |
| `last_failed_at` | `TIMESTAMPTZ` | Most recent failure timestamp |

The `jobs` table carries a `jobs_lock_pair_check` CHECK constraint (`(locked_by IS NULL) = (locked_at IS NULL)`): a row must hold both lock columns or neither.

### `dead_letter_jobs`

| Column | Type | Description |
|--------|------|-------------|
| `id` | `UUID PRIMARY KEY DEFAULT gen_random_uuid()` | Row ID |
| `original_job_id` | `UUID NOT NULL` | Original job's ID |
| `name` | `TEXT NOT NULL` | Job type name |
| `payload` | `JSONB NOT NULL` | Serialized job data |
| `context` | `TEXT NOT NULL` | Enqueue context |
| `priority` | `INT NOT NULL` | Original priority |
| `error_count` | `INTEGER NOT NULL` | Total failure count |
| `last_error_message` | `TEXT` | Final error message |
| `created_at` | `TIMESTAMPTZ NOT NULL` | Original creation time |
| `failed_at` | `TIMESTAMPTZ NOT NULL DEFAULT NOW()` | When moved to dead letter |

### `crons`

| Column | Type | Description |
|--------|------|-------------|
| `cron_id` | `UUID PRIMARY KEY` | Cron entry ID |
| `name` | `TEXT NOT NULL` | Unique cron job name (unique index) |
| `last_run_at` | `TIMESTAMPTZ NOT NULL` | Last execution time |
| `created_at` | `TIMESTAMPTZ NOT NULL` | Entry creation time |
| `updated_at` | `TIMESTAMPTZ NOT NULL` | Last update time |

### `cron_pauses`

Created by migration `20261110120000_AddCronPauses`. A row means "this cron
is paused until `paused_until`"; no row means "not paused". Row presence
plus a database-clock comparison is the whole semantics — nothing about a
pause is derivable from or confusable with `last_run_at`.

| Column | Type | Description |
|--------|------|-------------|
| `name` | `TEXT PRIMARY KEY` | Cron name, same namespace as `crons.name`. No FK: `crons` rows are created lazily by the first claim, and a pause must be able to precede that first fire |
| `paused_until` | `TIMESTAMPTZ NOT NULL` | Pause in force while `> clock_timestamp()`; `'infinity'` pauses indefinitely |
| `paused_at` | `TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp()` | When the pause was last set; read by the inspect statement and the worker's boot schema probe |

Expired rows linger, inert. The cron claim (`CronJob::claim_due`) is the
single authority for paused-ness.

### `sessions`

| Column | Type | Description |
|--------|------|-------------|
| `session_id` | `UUID PRIMARY KEY DEFAULT gen_random_uuid()` | Session ID |
| `user_id` | `UUID NULL` | App identity, NULL for anonymous. CHECK rejects nil |
| `flash_message` | `TEXT NULL` | Pending one-shot message |
| `flash_type` | `TEXT NULL` | App-defined message kind |
| `created_at` | `TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP` | Creation time |
| `updated_at` | `TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP` | Auto-updated via trigger |

Before applying migration `20261219120000`, back up sessions and inspect existing
columns, defaults, dependent constraints and nil UUIDs. The three columns must
be nullable UUID/text/text with no identity or generation and either no default
or literal typed NULL. Only NULL means anonymous. Reconcile incompatible columns,
nil rows or a reserved `sessions_user_id_not_nil` constraint in an operator-reviewed
app change before retrying. Failure rolls back DDL and leaves the version unapplied.

There is no down migration. For binary rollback restore the previous compatible
library and CLI together, keep the additive schema and ledger, and test the
previous app against them. If reversal is essential, back up data, check ownership
and dependencies and review a separate forward migration. Never automatically
drop app columns or constraints, edit applied migrations or delete ledger rows.

The `sessions` table has an `update_updated_at_column()` trigger that automatically sets `updated_at` on updates.

## Graceful Shutdown

HTTP callers can use `server::run_server_until(routes, shutdown_future)` to
stop accepting connections and drain existing requests. It preserves the
standard tracing/cookie middleware and `PORT`/systemfd listener setup.
`server::serve_until(listener, routes, shutdown_future)` accepts a listener
owned by the application. The original `run_server` remains available.

## Multiple Hosts

`run_server_until` and `serve_until` take `impl Into<server::App>`; a plain
`Router` converts as before. `App::new(default).host(hosts, router)` serves
`router` for requests whose host is one of `hosts` (the `Host` header, else
the URI authority; ASCII case, port and a trailing dot are ignored) and
`default` for everything else. Dispatch happens before route matching, and
the tracing and cookie layers wrap each router, so `http.route` on
`server.request` spans stays the matched template on every host.
`App::into_router()` returns the exact served stack for tests.
`record_request_user` works on every host router because `App::into_router`
applies `prepare_routes` — including `RequestUserLayer` — to each.

Cron cancellation takes effect between ticks and during the polling sleep.
An active tick finishes its callbacks and persists successful `last_run_at`
updates before returning; callback errors are logged, not propagated,
including during shutdown.
Applications must await workers after cancellation and impose a drain deadline
when a callback or HTTP response can run indefinitely.

`tasks::Supervisor` owns the sequence so applications do not hand-roll it:

1. `Supervisor::new(budget)` registers SIGTERM and SIGINT (Fly sends SIGINT by default, Cloud Run and Kubernetes SIGTERM) and creates the shared `CancellationToken`
2. The app spawns its server, job workers and cron through the supervisor, passing each `supervisor.shutdown_token()`
3. `supervisor.run()` waits for a signal or for any task to exit on its own, then cancels the token
4. Workers stop claiming jobs; an in-flight job gets `ShutdownBudget::job_drain` to finish, then is dropped and `cleanup_worker_locks()` releases its lock so another instance re-runs it immediately instead of after the reclaim window
5. Tasks still running at `ShutdownBudget::deadline()` (`job_drain + exit_grace`) are aborted. Long-lived connections such as WebSockets make this routine, since they hold axum's graceful shutdown open
6. `run()` returns `Ok` for a signal, `Err` when a task ended the process by itself

The budget, plus the telemetry flush the app runs after `supervisor.run()` returns (`TelemetryShutdownHandle::shutdown`, bounded at 3s when a sink is stalled), has to fit the platform's kill window: Cloud Run sends SIGKILL a fixed 10 seconds after SIGTERM, Fly after `kill_timeout` (5 seconds unless `fly.toml` raises it). The default `JobWorkerConfig.shutdown_drain_timeout` equals `ShutdownBudget::from_env().job_drain` (1s). The Supervisor process deadline adds the positive `exit_grace` (0.5s by default) for release SQL; override with `CJA_SHUTDOWN_JOB_DRAIN_SECS` / `CJA_SHUTDOWN_EXIT_GRACE_SECS` or by constructing `ShutdownBudget` directly. Work still running when the platform kills the process keeps its job locks until the reclaim window (120 seconds after the last refresh by default). When constructing a custom Supervisor budget in code, pass `JobWorkerConfig { shutdown_drain_timeout: supervisor.budget().job_drain, ..Default::default() }` to `job_worker`. On Cloud Run the supervisor warns at boot when the budget cannot fit.

`NamedTask` and `wait_for_first_error` remain for apps that manage shutdown themselves. Note that a signal-handler task which simply returns ends `wait_for_first_error` without draining anything.

## Durable agent runs (cja-llm)

Durable agent runs are rig `AgentRun`s persisted in `agent_runs` /
`agent_messages` and advanced by a **chain of `AdvanceRunJob` rows — one
step (a model call, a tool batch, or an ask suspension) per job attempt**.
Each step's final persist commits the run state, the next-step job row
(`jobs.context = agent-run-step:<kind>`), and the lease release in ONE
transaction, reusing any surviving unlocked row for the run (duplicate
rows converge instead of multiplying into parallel chains). Terminal and
waiting states (done, failed, cancelled, waiting on ask) enqueue nothing,
so each attempt is bounded like any other job and a deploy interrupts at
most one step. `durable::recover_orphans` (registered as a cron)
re-enqueues runs whose job rows were dead-lettered. See
`crates/cja-llm/README.md` for the full model: kinds, leases, ask/answer
suspension, failure classification, and the enqueue/wake contract.

## Migration Locations

These migration directories feed the merged migrator:

| Location | Purpose | Used by |
|----------|---------|---------|
| `crates/cja/migrations/` | **Source of truth** for the framework schema | embedded via `sqlx::migrate!("./migrations")` by `cja::db::combined_migrator` / `run_migrations` |
| `crates/cja-passport/migrations/` | Passport users, sessions, login attempts and MCP OAuth | embedded by `cja_passport::combined_migrator` behind the `migrations` feature |
| `crates/cja.app/migrations/` | The example app's OWN migrations only | `sqlx::migrate!()` in `cja_site` |

`cja::db::combined_migrator` merges cja's embedded set with an app's: grouped by
version, one forward and one down per set, identical copies deduplicated
(equal checksums), differing copies and unpaired downs rejected before any
database contact, `ignore_missing` on for sibling rows. `migrate_all` /
`connect_and_migrate` additionally validate applied checksums up front and run
the merged set on one pinned connection under the boot advisory lock
(`MIGRATION_LOCK_ID`, try-lock polling). CLI-generated apps and cja.app both
call `cja::db::connect_and_migrate`. See [the migrations guide](migrations.md).

cja can't depend on cja-passport, so `cja_passport::combined_migrator`,
`migrate_all`, `connect_and_migrate` and the `combined_migrator!` test macro
live there. They pass Passport's set to `cja::db::combined_migrator_with`, which
merges `[cja, cja-passport, app]`. `crates/cja-passport-app-fixture` is an app
of that shape for the acceptance tests.

`cja migrate run|status` (`crates/cli`) does not embed cja's migrations: it
locates the cja revision the app's `Cargo.lock` pins (`cargo metadata --locked`),
reads that checkout's `migrations/`, merges it with the app's via
`cja::db::merge_migrators`, and applies it through `cja::db::migrate_all_with`,
the same code the boot path uses. cja-passport's locked `migrations/` join the
merge only when the selected app's own dependency entry enables the `migrations`
feature (`crates/cli/src/locked.rs`).

### Schema contract

`crates/cja/src/contract.rs` defines every SQL statement cja runs against its
tables once (jobs, dead letters, crons, sessions). The runtime code binds those
constants and `cja::db::check_schema` asks Postgres to *prepare* the same
constants on one pooled connection, comparing parameter and result types. The
job worker's startup check, the cron boot probe and `cja migrate status` reuse
it; `cja-passkey` carries its own copy of the checker for its tables.

Product events are declared through `cja::product_event!`. This explicit boundary
keeps operational tracing events out of the PostHog capture API. Only declared
properties plus the reserved `service.name` are sent. Capture uses a bounded
async queue and shares the telemetry shutdown budget with Eyes and OTLP.
