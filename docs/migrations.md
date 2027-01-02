# Migrations: adoption and rewrite guide

cja owns one correct "connect + migrate everything" path. Apps call it instead
of hand-rolling `setup_db_pool`, and stop vendoring cja's framework migrations.

This guide is the reference for the `cja::db` API (`connect_and_migrate`,
`migrate_all`, `combined_migrator`, `combined_migrator!`, `MIGRATION_LOCK_ID`).
cja-passport has the same entry points for apps that also apply its migrations.
**No production writes happen as part of cja changes**: every ledger rewrite
below is executed per app by DEV-1354 after rehearsing twice on a disposable
copy.

## 1. The model

`combined_migrator(app)` merges cja's embedded `crates/cja/migrations/` with
the app's own set into ONE migrator. Apps that use cja-passport call
`cja_passport::combined_migrator(app)`, which merges three sets: cja's,
cja-passport's and the app's. The rules are the same for any number of sets:

- Entries are grouped by version. Each set may contribute at most one forward
  migration (`Simple`/`ReversibleUp`) and at most one down migration
  (`ReversibleDown`) per version. Two from one set is an error even with equal
  SQL.
- A forward (or down) migration present in more than one set must have equal
  checksums: identical copies are deduplicated (the framework's entry wins, so
  an app `Simple` copy of cja's `ReversibleUp` dedupes into cja's pair).
  Unequal copies are rejected before any database contact, naming both sets and
  the version.
- A down migration with no forward at its version in any set is rejected.
- One deterministic ordering across all sets: ascending version. An app
  migration can reference a cja or cja-passport table (a foreign key to
  `passport_users`, for example) as long as its version is later than the
  migration that creates the table.
- `ignore_missing` is on, so unrelated rows in `_sqlx_migrations` (siblings
  such as `cja-llm`) are tolerated. cja-llm still runs its own migrations as a
  separate step; see `crates/cja-llm/README.md`.
- Every set must use the default `_sqlx_migrations` table and no
  `create_schemas`.

`migrate_all` then takes the boot lock (section 6), **validates applied
checksums first**, and runs the merged migrator on the same connection. The
preflight exists because sqlx applies pending migrations in order and only
notices a drifted applied row when it reaches it: with `ignore_missing` an
edited applied migration could otherwise surface after earlier DDL has already
run. Drift is now refused before any pending migration runs; unknown sibling
versions are ignored.

## 2. Boot adoption

Before (hand-rolled, the lock released through the pool or never closed):

```rust
let pool = PgPoolOptions::new().max_connections(5).connect(&url).await?;
// ... pg_advisory_lock / run_migrations / second migrator / pg_advisory_unlock
```

After:

```rust
let pool = cja::db::connect_and_migrate(&url, &sqlx::migrate!()).await?;
```

Use `cja::db::migrate_all(&pool, &sqlx::migrate!())` when you already own a
pool. Pass the RAW app migrator, not a combined one. Framework-only apps
(no migrations of their own) can stay on `cja::db::run_migrations`.

Apps that use cja-passport enable its `migrations` feature and call the
cja-passport versions instead. Section 9 explains why the feature must be on the
app's own dependency entry.

```toml
cja-passport = { git = "https://github.com/coreyja/cja", features = ["migrations"] }
```

```rust
let pool = cja_passport::connect_and_migrate(&url, &sqlx::migrate!()).await?;
// or, with a pool you already own:
cja_passport::migrate_all(&pool, &sqlx::migrate!()).await?;
```

Point the URL at a **direct** Postgres endpoint (see section 6).

## 3. Test adoption

`#[sqlx::test]` only sees `./migrations`; that is why apps vendored copies.
In the app's **lib** crate:

```rust
// src/lib.rs
cja::combined_migrator!(); // emits `pub static MIGRATOR` (use `combined_migrator!(NAME)` for another name)

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn my_test(pool: sqlx::PgPool) { /* cja + app schema */ }
```

The macro must live in a lib target. A bin-only app uses
`#[sqlx::test(migrations = false)]` and calls `cja::db::migrate_all` in a test
helper. The static panics on a merge conflict, so it is for tests only; boot
paths use the `Result`-returning functions.

A cja-passport app (with the `migrations` feature) declares
`cja_passport::combined_migrator!();` instead. It emits the same `MIGRATOR`
static, with Passport's tables included.

## 4. Deleting vendored copies

Byte-identical copies (bookworm, eyes, formchat, hookstream, prn, shop)
may be deleted immediately or kept: the merge deduplicates both. Delete the
copies in the same PR that adopts `connect_and_migrate` and
`combined_migrator!`; nothing about the ledger changes, because versions are
unchanged. The same goes for copies of cja-passport's migrations in an app that
adopts the cja-passport entry points. First apply the merged set to an empty
database: an existing one already has the tables and can't show that one is
missing.

### Arena exception

Arena's existing framework copies match cja's by version and checksum, so the
section 1 deduplication lets Arena **delete** them while every existing ledger
row stays intact. Arena PR #511 deletes all twelve vendored framework files,
including `AddDeadLetterJobs` and `AddJobsPollIndex`, which Arena carried as
`.up`/`.down` pairs and cja ships as plain `.sql` files with matching forward
checksums.

Arena owns its sessions table and omitted cja's `AddSessions`
(`20250413182934`). The merged migrator applies that missing version even
though later versions are already applied (see "Out-of-order pickup is safe"
in section 5). Its table creation uses `IF NOT EXISTS`, but its unconditional
`CREATE TRIGGER update_sessions_updated_at` would collide with Arena's
surviving trigger of the same name, so two Arena guard migrations bracket it.
Each guard runs its own guarded `DO $$` block; the sequence is neither one
atomic step nor idempotent. A failure after the first guard leaves the renamed
trigger active; a failure after the middle row leaves both triggers present.

On an existing adopted database three new successful `_sqlx_migrations` rows
appear, in ascending order, with no manual inserts or rewrites:

1. Arena `20250413180000` verifies and renames `update_sessions_updated_at` on
   `sessions` to `update_sessions_updated_at_legacy`, keeping timestamp updates
   active.
2. cja `20250413182934` (`AddSessions`) preserves the table and installs the
   replacement trigger under the original name. Both triggers temporarily call
   `update_updated_at_column()`.
3. Arena `20250414000000` verifies both triggers and drops only the renamed
   legacy trigger.

The manual ledger reconciliation shared by the section 5 classes (Common
preamble steps 1-6) is not part of Arena adoption or recovery: Arena's
adoption is a pure section 1 deletion with no ledger rewrite. Step 7 still
applies to Arena as to every deployed app: dump the ledger, diff the framework
rows against the pinned cja's files with `sha384sum`, stop on drift, and
rehearse the new boot on a copy. Any future ledger reconciliation is a
separately reviewed change that follows the preamble.

**Recovery is roll forward only.** From the first guard commit onward, even if
adoption stops partway, the unmodified old binary may fail on restart with
`VersionMissing` because it lacks the new versions. Follow the compatible
recovery image procedure in Arena's
[`docs/job-migrations.md`](https://github.com/BattlesnakeOfficial/arena/blob/48eb79a801c69186ee534fd1e213a8eece08f98f/docs/job-migrations.md).
Never reverse the ledger, run guard downs, run `sqlx migrate revert`, or apply
`AddSessions.down.sql` for Arena: that file runs `DROP TABLE IF EXISTS
Sessions` and `DROP FUNCTION IF EXISTS update_updated_at_column()`, and that
function is shared with users, battlesnakes, games and other tables (Arena's
runbook, "Deployment and rollback").

For every other class, the ledger must be reconciled first. Every §5 class
shares the procedure below.

### Common preamble

1. **Quiesce** the app: stop every instance and any `sqlx migrate run`.
   Advisory locks serialize boots, not psql sessions.
2. **Snapshot** the rows you will touch and save the output for rollback:
   `SELECT version, description, success, encode(checksum, 'hex'), execution_time FROM _sqlx_migrations ORDER BY version;`
3. Take the boot lock on ONE held psql session
   (`SELECT pg_advisory_lock(x'DBDBDBDBDBDBDB'::bigint)`, which is
   `cja::db::MIGRATION_LOCK_ID`) and do the work in a single transaction.
4. Assert the affected row count after every guarded statement.
5. COMMIT; unlock.
6. Rehearse the whole procedure twice on a disposable copy
   (`createdb -T <source> <copy>`), including the ROLLBACK. Never use
   `sqlx migrate revert`.
7. Pre-adoption precheck for every deployed app: dump
   `SELECT version, description, encode(checksum, 'hex') FROM _sqlx_migrations ORDER BY version;`
   and diff against the pinned cja's files. The canonical checksum of a file is
   `sha384sum <file>` (sqlx's checksum is SHA-384 of the SQL text). Rehearse the
   new boot on a copy.

## 5. Renumbered, hand-merged and drifted copies

### Renumbered copies (cookies, coreyja.com)

SQL byte-identical to cja's, different versions. Per version, by snapshot:

1. Target (cja version) absent, source (app version) present with the canonical
   checksum (verify with a diff first; the checksum is PRESERVED, never
   overwritten):
   ```sql
   UPDATE _sqlx_migrations SET version = $cja_version, description = $cja_description
   WHERE version = $app_version AND checksum = decode($canonical_hex, 'hex')
     AND NOT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = $cja_version);
   ```
   Expect exactly 1 row.
2. Target present canonical and source absent: nothing to do.
3. Target present canonical and source present canonical: guarded delete of the
   source (`DELETE FROM _sqlx_migrations WHERE version = $app_version AND checksum = decode($canonical_hex, 'hex')`,
   expect 1). Rollback = re-INSERT the snapshotted row.
4. Source present with a NON-canonical checksum: STOP. It is a drifted copy;
   never blind-rewrite.
5. Target present with a NON-canonical checksum: STOP and investigate.

**Rollback** (before restarting an older binary): the inverse guarded UPDATE
restoring version and description from the snapshot. An old binary that sees a
rewritten row replays its vendored DDL on the next boot (sqlx-core
`migrator.rs` applies any version missing from the ledger). `git revert` of the
adoption PR keeping the migration files is safe; reverting the ledger requires
the guarded inverse.

### Hand-merged schema owners (gar, fluoddity, pfp.blue, domains)

Baseline all **9 cja forward versions** after a schema precheck proves the live
database is a superset of cja's schema:

- tables `jobs`, `dead_letter_jobs`, `crons`, `cron_pauses`, `sessions`;
- `jobs.error_count`, `jobs.last_error_message`, `jobs.last_failed_at` columns;
- index `idx_jobs_fetch_next`;
- constraint `jobs_lock_pair_check` present AND validated
  (`SELECT convalidated FROM pg_constraint WHERE conname = 'jobs_lock_pair_check';`).
  If absent or invalid, run `ALTER TABLE jobs ADD CONSTRAINT ... NOT VALID` /
  `... VALIDATE CONSTRAINT` first, matching cja's two migrations.
- lock-pair precheck: `SELECT count(*) FROM jobs WHERE (locked_by IS NULL) <> (locked_at IS NULL);`
  must be 0, otherwise do not proceed.

Then baseline only what is missing:

```sql
INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
SELECT v.version, v.description, true, decode(v.checksum_hex, 'hex'), -1
FROM (VALUES (20231210151519, 'AddJobsTable', '<hex>') /* ... all 9 forward versions ... */)
     AS v(version, description, checksum_hex)
WHERE NOT EXISTS (SELECT 1 FROM _sqlx_migrations m WHERE m.version = v.version);
```

Record exactly which rows were added; that set only is the rollback
(`DELETE FROM _sqlx_migrations WHERE version IN (<added set>)`).

### Drifted copies (UpGuardian, coreyja.com)

Older `AddSessions` SQL and dropped `IF NOT EXISTS` mean a matching checksum is
NOT proof that the live objects match cja's canonical schema. Reconcile the
actual schema first (column types, defaults, constraint state), THEN adopt via
the renumbered or baseline path above.

### Out-of-order pickup is safe

`run()` applies any version absent from `_sqlx_migrations` regardless of order,
but a straggler that depends on newer DDL breaks fresh replays. The merged set
sorts deterministically, so fresh databases always replay in version order.

## 6. The boot lock

`migrate_all` keeps the pinned-connection discipline cookies and cja.app had, and adopts arena's try-lock polling, once:

- one pooled connection, `close_on_drop()`, pinned for the whole run;
- `pg_try_advisory_lock(MIGRATION_LOCK_ID)` in a polling loop (1s), **not** the
  blocking `pg_advisory_lock`;
- the merged migrator runs on that same held connection;
- explicit `pg_advisory_unlock` and explicit close on every path, errors
  combined (migration/preflight error wins, then unlock, then close).

Why polling: a session parked in blocking `pg_advisory_lock` holds an open
snapshot that a concurrent `CREATE INDEX CONCURRENTLY` waits on. Hand-rolled
boots in that shape hang indefinitely (no wait-graph cycle, so deadlock
detection never fires) or deadlock. Two helper-shaped boots never park.

Rules:

- Advisory locks are database-scoped, so the id serializes every instance
  sharing one database. cja.app, arena and hookstream already use
  `MIGRATION_LOCK_ID`; cookies (`0xC00C1E50`) and bookworm
  (`0xB00B000B000B00`) use different ids and serialize only on sqlx's internal
  lock until they adopt the helper.
- **Mixed-fleet hazard**: while an old blocking-lock booter can still run
  against the same database, a new `CREATE INDEX CONCURRENTLY` migration can
  deadlock with it (reported as 40P01). Foreign blocking booters on sqlx's
  internal lock remain a residual hazard.
- Never set `lock_timeout` / `statement_timeout` before taking the boot lock;
  the helper sets no timeouts and its poll loop is deliberately unbounded.
- **Transaction-mode poolers are refused.** When the host contains `-pooler.`
  (Neon pooled endpoint), `connect_and_migrate` refuses before connecting, and
  `migrate_all` / `cja migrate run` refuse before taking the boot lock. For any
  other pooler, all three refuse when the statement right after
  `pg_try_advisory_lock` runs on a different backend or does not see the lock
  in `pg_locks`. Both errors say `use the direct endpoint`. The second check
  only fires when the pooler actually switches backends, so a PgBouncer that
  reuses one backend can still pass it: configure a direct endpoint
  regardless. If the second check fires, the lock may stay on the pooler's
  server backend until the pooler recycles it (`server_lifetime` /
  `server_idle_timeout`) or an operator terminates that backend. There is no
  override. Apps may keep a pooled URL for their runtime pool, but must migrate
  through the direct one (for Neon: the same host without `-pooler`).
- If you hand-roll anyway: pin one connection, never unlock through the pool,
  poll rather than park, always close before returning.

## 7. Non-transactional migrations (`CREATE INDEX CONCURRENTLY`)

- Start the file with `-- no-transaction` and put exactly ONE statement in it.
- While ANY instance of the old shape (blocking `pg_advisory_lock` boot) can
  still run against the database, do not ship a NEW `CREATE INDEX CONCURRENTLY`
  migration in the same rollout window as helper adoption: helper first, CIC
  after every instance boots the new way.
- An aborted CIC leaves an INVALID index and NO ledger row; the next boot's
  plain `CREATE INDEX CONCURRENTLY` fails loudly ("already exists"). That is
  intended. Recovery: check `pg_index.indisvalid` and `pg_get_indexdef`; if
  invalid, `DROP INDEX CONCURRENTLY <idx>;` then reboot. Never use
  `IF NOT EXISTS` to paper over it.
- After any CIC boot verify both the ledger row and `indisvalid`.

## 8. Deploy and rollback summary

1. Rehearse on a copy; snapshot; quiesce; ledger rewrite (if any); deploy the
   adoption PR; verify `_sqlx_migrations` and `Migration lock unlocked` in logs.
   Confirm the migrating `DATABASE_URL` is a direct endpoint (no `-pooler.`)
   before deploying a cja bump that includes DEV-3344.
2. Rollback for the section 5 rewrites: inverse guarded ledger statement
   first, then redeploy the old binary. This does not apply to Arena.
3. Arena: roll forward only. After the first guard commits, the old binary may
   fail with `VersionMissing`. Do not reverse the ledger or run any down
   migration; recover with a compatible image per Arena's
   `docs/job-migrations.md` (see section 4, Arena exception).

## 9. The `cja migrate` CLI

`cja migrate run` and `cja migrate status` (the `cja` binary from `cja-cli`)
apply or inspect the same merged set the boot path uses, so developers and CI
no longer need `sqlx migrate run`. `sqlx migrate add` and `cargo sqlx prepare`
keep working as before.

```bash
cja migrate run     # apply cja's (locked revision) + the app's migrations as one set, plus cja-passport's if opted in
cja migrate status  # read-only: pending/applied/drifted/dirty + schema contract
```

Use a direct Postgres endpoint via `DATABASE_URL` or `--database-url`.
The CLI reads `sqlx.toml` from the selected package or virtual root. To change
the default `migrations/` directory, set `migrations-dir = "./ddl"` under
`[migrate]`. Include the leading `./` for a single directory name, as
required by `sqlx::migrate!()`.
`--source <DIR>` overrides that path and resolves relative to the current
directory. If the default `migrations/` directory is absent and no path is
configured, the CLI applies only the framework's migrations.

**Locked-revision discovery.** The CLI never embeds cja's migrations. It runs
`cargo metadata --locked`, walks the resolved dependency graph from the selected
app package and reads `migrations/` from that cja checkout, so the installed CLI
version does not affect which cja migrations run. It does matter for
cja-passport: CLIs older than the `migrations` feature ignore Passport, and an
app migration that references its tables then fails on a fresh database. Upgrade
the CLI together with the cja pin. A missing or stale `Cargo.lock` is an error (exit 2),
never an unlocked fallback. In a workspace: `--manifest-path` selects a package;
otherwise the package whose directory is the current directory; otherwise every
member (a virtual root uses one shared directory at the workspace root).
If the selected members reach more than one distinct cja package, the CLI lists
the candidates and refuses; rerun with `--manifest-path` or from the member's
directory. `cja sync-migrations` uses the same discovery.

**cja-passport's migrations are opt-in.** The CLI adds them to the merged set,
from the locked checkout, when the app enables the crate's `migrations` feature.
That is the same feature the boot and test entry points need. Enable it on an
unconditional `[dependencies]` entry of the selected package (a
`workspace = true` entry is fine):

```toml
[dependencies]
cja-passport = { git = "https://github.com/coreyja/cja", features = ["migrations"] }
```

- Only the selected package's own entry counts. A library that requests the
  feature doesn't opt the app in, even though Cargo then compiles the entry
  points for the whole build.
- With cja-passport in the graph but no opt-in, its migrations are left out and
  the CLI prints `cja-passport: in the dependency graph, migrations not
  included`. Copies in the app's own `migrations/` still count as the app's
  migrations and are reported as applied. Without copies, existing Passport
  ledger rows are unrelated sibling rows.
- The CLI can't know which build boots, so it refuses a `migrations` feature
  that is only on an optional or `[target.…]` entry, or that the app forwards
  from its own `[features]` (`auth = ["cja-passport/migrations"]`), unless the
  dependency also declares it unconditionally. It also refuses two different
  cja-passport packages that both have it enabled.
- When no single package is selected, the workspace members that use cja must
  agree. If some opt in and others don't, the CLI lists both groups and
  refuses until `--manifest-path` (or the member's directory) selects one.

These refusals exit 2 before connecting. `cja sync-migrations` copies only
cja's files and is not affected by any of this.

**`status` is strictly read-only**: no advisory lock, no DDL, no ledger writes.
It reports pending versions, checksum drift, successful unrelated (sibling)
rows (ignored), and every failed (`success = false`) row as dirty, including
unknown versions, because sqlx refuses to run at all with any dirty row.
A known row can be both dirty and drifted. In that case, the CLI reports both. It
exits 1 on drift, a dirty row, a contract failure or an unverified contract.
`run` keeps the boot path's refusal: applied-checksum drift stops it before any
pending DDL runs (section 5). Neither command repairs a ledger.

**Version skew.** `status` runs the contract check compiled into the CLI only
when the locked cja's `src/contract.rs` is byte-identical to the one the CLI
was built with. Otherwise it still reports migrations, prints `schema contract:
unverified` with the reason, never prepares the CLI's own statements, and exits
1: the authoritative check is the one compiled against the app's locked cja,
i.e. the app's contract test below. Identity is irrelevant to `run`.

**Limits.** Like boot, the CLI requires `table-name = "_sqlx_migrations"`
and an empty `create-schemas` list. The CLI also rejects `ignored-chars`
because the runtime loader would compute different checksums. These checks
apply even with `--source`. Both commands exit 2 before connecting if settings are
invalid or a supplied path fails to resolve to a readable directory.
`run` exits 0 on success and 1 on execution failure. `status` exits 0 for a
clean report and 1 for problems.

A CI step: `cja migrate status --database-url "$DATABASE_URL"`.

## 10. The schema contract check

Every statement cja runs against its own tables (job enqueue/claim/complete/
fail, dead-lettering, crons, sessions) is defined once in
`crates/cja/src/contract.rs`. The runtime code binds those constants, and the
check asks Postgres to *prepare* the very same statements (nothing executes) and
compares parameter and result column types with what cja binds and decodes. It
fails on a missing table or column, a type mismatch, or a statement Postgres
rejects, names the statement and the problem, collects EVERY problem in one
report, and points at `cja migrate run`. Columns an app adds to a cja table are
fine.

It runs in three places:

- **Worker startup** (jobs group). A definite mismatch is fatal; an unreachable
  database, closed pool or timeout logs a warning and falls through to the
  retrying worker loop. If the check is interrupted after finding problems, the
  report says "coverage incomplete" and is still fatal. The cron worker runs the
  same check for its group, log-only.
- **`cja migrate status`** (see above).
- **Your CI**, with one test:

```rust
#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn schema_contract_passes(pool: sqlx::PgPool) {
    cja::db::check_schema(&pool).await.unwrap();
}
```

`cja::db::check_schema` is strict (an unverifiable check is `Err` too) and covers
the core groups only (jobs, crons, sessions). `check_schema_for(pool, &[Group::Jobs])`
restricts it. Apps using passkeys also call `cja_passkey::check_schema(&pool)`;
a jobs-only consumer never needs the passkey schema.

The check acquires ONE connection from the pool you pass (normal pool wait
applies; release your own leases first on a single-connection pool) and clears
that connection's prepared-statement cache so Postgres is asked afresh.

**Emergency valve.** `CJA_SCHEMA_CONTRACT=warn` makes the worker log a definite
mismatch at `error!` and start anyway. It is not a fix: the default (unset) is
fatal, there is no `off`, and `check_schema` / `cja migrate status` ignore it.
Postgres infers parameter types from context; if a supported Postgres version
infers differently from the contract, the check fails loudly and the contract
is what gets fixed.

Adopting in an existing app: Arena follows the §4 Arena exception (roll
forward only; recovery is a compatible image per Arena's runbook). Apps in the
§5 classes reconcile the schema and the ledger first (section 5), record the
prior state, and keep the ledger rewrite guarded and reversible. The CLI never
rewrites a ledger or edits an app.
