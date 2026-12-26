-- Must run before cja's 20261219120000 adds its own sessions.user_id.
ALTER TABLE sessions DROP COLUMN IF EXISTS user_id;
