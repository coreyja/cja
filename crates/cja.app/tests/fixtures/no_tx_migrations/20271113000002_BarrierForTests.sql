-- Test-only barrier. Acquires instantly unless a test deliberately holds
-- session-level advisory lock 9182736455; released automatically at commit.
-- Used only by the gated concurrency test to park a boot mid-migration-set.
-- (Distinct from the boot MIGRATION_LOCK_ID and sqlx's internal lock.)
SELECT pg_advisory_xact_lock(9182736455);
