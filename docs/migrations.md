# Migrations: adoption and rewrite guide

cja owns one correct "connect + migrate everything" path. Apps call it instead
of hand-rolling `setup_db_pool`, and stop vendoring cja's framework migrations.

This guide is the reference for the `cja::db` API (`connect_and_migrate`,
`migrate_all`, `combined_migrator`, `combined_migrator!`, `MIGRATION_LOCK_ID`).
**No production writes happen as part of cja changes**: every ledger rewrite
below is executed per app by DEV-1354 after rehearsing twice on a disposable
copy.

## 1. The model

`combined_migrator(app)` merges cja's embedded `crates/cja/migrations/` with
the app's own set into ONE migrator:

- Entries are grouped by version. Each side (cja, app) may contribute at most
  one forward migration (`Simple`/`ReversibleUp`) and at most one down
  migration (`ReversibleDown`) per version. Two from one side is an error even
  with equal SQL.
- A forward (or down) migration present on both sides must have equal
  checksums: identical copies are deduplicated (cja's entry wins, so an app
  `Simple` copy of cja's `ReversibleUp` dedupes into cja's pair). Unequal
  copies are rejected before any database contact, naming the version.
- A down migration with no forward at its version is rejected.
- One deterministic ordering: ascending version.
- `ignore_missing` is on, so unrelated rows in `_sqlx_migrations` (siblings
  such as `cja-passport`) are tolerated. Sibling crates run their own
  migrations **before** `migrate_all` — see
  `crates/cja-passport/README.md` for the passport boot order.
- The app migrator must use the default `_sqlx_migrations` table and no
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

## 4. Deleting vendored copies

Byte-identical copies (arena, bookworm, eyes, formchat, hookstream, prn, shop)
may be deleted immediately or kept: the merge deduplicates both. Delete the
copies in the same PR that adopts `connect_and_migrate` and
`combined_migrator!`; nothing about the ledger changes, because versions are
unchanged.

For every other class, the ledger must be reconciled first. Every class shares
this procedure.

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
- Session advisory locks break under transaction-mode poolers (PgBouncer, Neon
  pooled endpoints). Use a direct endpoint for `connect_and_migrate`.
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
2. Rollback: inverse guarded ledger statement first, then redeploy the old
   binary.
