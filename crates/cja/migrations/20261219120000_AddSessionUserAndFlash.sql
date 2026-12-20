-- Applications own the user table and may add their own foreign key.
ALTER TABLE sessions
    ADD COLUMN IF NOT EXISTS user_id UUID,
    ADD COLUMN IF NOT EXISTS flash_message TEXT,
    ADD COLUMN IF NOT EXISTS flash_type TEXT;

-- Validate shared columns without evaluating application default expressions.
DO $session$
DECLARE
    c record;
BEGIN
    FOR c IN
        SELECT a.*, pg_get_expr(d.adbin, d.adrelid) AS expr,
               CASE WHEN attname = 'user_id' THEN 'uuid' ELSE 'text' END AS expected
        FROM pg_catalog.pg_attribute a
        LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
        WHERE a.attrelid = 'sessions'::regclass AND attnum > 0 AND NOT attisdropped
          AND attname IN ('user_id', 'flash_message', 'flash_type')
    LOOP
        IF c.atttypid <> c.expected::regtype OR c.attnotnull
           OR c.attidentity <> '' OR c.attgenerated <> ''
           OR (c.atthasdef AND c.expr IS DISTINCT FROM ('NULL::' || c.expected)) THEN
            RAISE EXCEPTION 'sessions.% expected nullable % with no identity, generation or non-null default. Found %, notnull %, identity %, generated %, default %',
                c.attname, c.expected, c.atttypid::regtype, c.attnotnull, c.attidentity, c.attgenerated, c.expr;
        END IF;
    END LOOP;
    IF EXISTS (SELECT FROM pg_catalog.pg_constraint WHERE conrelid = 'sessions'::regclass
               AND conname = 'sessions_user_id_not_nil') THEN
        RAISE EXCEPTION 'Reconcile reserved constraint name sessions_user_id_not_nil before upgrading';
    END IF;
END $session$;

ALTER TABLE sessions ADD CONSTRAINT sessions_user_id_not_nil
    CHECK (user_id IS NULL OR user_id <> '00000000-0000-0000-0000-000000000000'::uuid);
