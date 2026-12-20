//! Every statement cja runs against its tables, defined once.
//! Runtime code and `check_schema` share these constants so the check cannot drift.
//!
//! The check asks Postgres to *prepare* (not execute) each statement on one
//! pooled connection and compares the parameter and result column types it
//! reports with what cja binds and decodes. `Executor::prepare` is sqlx's
//! stable API for that; `Executor::describe` is `#[doc(hidden)]`.
//!
//! This file is self-contained on purpose: `cja migrate status` compares its
//! bytes with the app's locked cja checkout before trusting the check (see
//! [`crate::db::CONTRACT_SOURCE`]). Do not add external inputs, generated
//! fragments or feature-dependent expansion here.
//!
//! Keep in sync with crates/cja-passkey/src/contract.rs (the passkey crate
//! carries its own copy of the checker so it stays free of a cja dependency).

use std::fmt;

use sqlx::{Column as _, Connection as _, Executor as _, Statement as _, TypeInfo as _};

/// A set of contract statements that belong together.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Group {
    /// `jobs` and `dead_letter_jobs`.
    Jobs,
    /// `crons` and `cron_pauses`.
    Crons,
    /// `sessions`.
    Sessions,
}

/// Postgres types cja binds or decodes, anchored on their (stable) OIDs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TypeHint {
    Uuid,
    Text,
    Jsonb,
    Int4,
    Int8,
    Float8,
    Bool,
    Timestamptz,
    UuidArray,
    TextArray,
}

impl TypeHint {
    pub(crate) fn oid(self) -> u32 {
        match self {
            Self::Uuid => 2950,
            Self::Text => 25,
            Self::Jsonb => 3802,
            Self::Int4 => 23,
            Self::Int8 => 20,
            Self::Float8 => 701,
            Self::Bool => 16,
            Self::Timestamptz => 1184,
            Self::UuidArray => 2951,
            Self::TextArray => 1009,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Uuid => "uuid",
            Self::Text => "text",
            Self::Jsonb => "jsonb",
            Self::Int4 => "int4",
            Self::Int8 => "int8",
            Self::Float8 => "float8",
            Self::Bool => "bool",
            Self::Timestamptz => "timestamptz",
            Self::UuidArray => "uuid[]",
            Self::TextArray => "text[]",
        }
    }
}

/// One expected result column.
#[derive(Clone, Copy, Debug)]
pub struct ResultSpec {
    pub name: &'static str,
    pub expected: TypeHint,
}

const fn col(name: &'static str, expected: TypeHint) -> ResultSpec {
    ResultSpec { name, expected }
}

/// One statement cja runs, with the types it binds and decodes.
#[derive(Debug)]
pub struct ContractStatement {
    /// Stable name, e.g. `jobs.claim`.
    pub name: &'static str,
    /// The only source of group membership (never filter by name prefix).
    pub group: Group,
    pub sql: &'static str,
    /// One entry per `$n` placeholder, in order.
    pub params: &'static [TypeHint],
    pub results: &'static [ResultSpec],
}

/// One definite way the database disagrees with cja's statements.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContractProblem {
    pub statement: &'static str,
    pub problem: String,
}

/// Outcome of a failed contract check.
#[derive(Debug)]
pub enum ContractError {
    /// The database definitely disagrees with cja's statements. Every problem
    /// found is listed.
    Mismatch(Vec<ContractProblem>),
    /// The check could not complete (unreachable database, closed pool,
    /// timeout, ...). Says nothing about the schema.
    Unverified(sqlx::Error),
}

impl fmt::Display for ContractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mismatch(problems) => {
                for p in problems {
                    writeln!(
                        f,
                        "schema contract check failed for '{}': {}",
                        p.statement, p.problem
                    )?;
                }
                write!(f, "Apply the framework migrations (`cja migrate run`).")
            }
            Self::Unverified(error) => {
                write!(f, "could not verify the schema contract: {error}")
            }
        }
    }
}

impl std::error::Error for ContractError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Mismatch(_) => None,
            Self::Unverified(error) => Some(error),
        }
    }
}

// ---------------------------------------------------------------------------
// The SQL cja runs. Runtime code binds these constants directly.
// ---------------------------------------------------------------------------

pub const JOBS_ENQUEUE: &str =
    "INSERT INTO jobs (job_id, name, payload, priority, run_at, created_at, context)
         VALUES ($1, $2, $3, $4, $5, $6, $7)";

pub const JOBS_CLAIM: &str = "WITH candidate AS MATERIALIZED (
                SELECT job_id, locked_by AS previous_locked_by,
                       error_count AS previous_error_count
                FROM jobs
                WHERE run_at <= NOW()
                  AND name <> ALL($3::text[])
                  AND (locked_by IS NULL OR locked_at < NOW() - $2::bigint * interval '1 microsecond')
                  AND (locked_by IS NULL OR error_count < 2147483647)
                ORDER BY priority DESC, run_at ASC, created_at ASC
                LIMIT 1 FOR UPDATE SKIP LOCKED
             ), updated AS (
                UPDATE jobs AS j
                SET locked_by = $1, locked_at = NOW(),
                    error_count = j.error_count + CASE WHEN c.previous_locked_by IS NULL THEN 0 ELSE 1 END,
                    last_error_message = CASE WHEN c.previous_locked_by IS NULL THEN j.last_error_message
                      ELSE 'Job lease expired (previous worker: ' || c.previous_locked_by || ')' END,
                    last_failed_at = CASE WHEN c.previous_locked_by IS NULL THEN j.last_failed_at ELSE NOW() END
                FROM candidate AS c WHERE j.job_id = c.job_id
                RETURNING j.job_id, j.name, j.payload, j.priority, j.run_at, j.created_at,
                          j.context, j.error_count, j.last_error_message, j.last_failed_at
             )
             SELECT u.*, c.previous_locked_by, c.previous_error_count FROM updated u
             JOIN candidate c ON u.job_id = c.job_id";

pub const JOBS_HEARTBEAT: &str =
    "UPDATE jobs SET locked_at = NOW() WHERE job_id = $1 AND locked_by = $2";

pub const JOBS_YIELD_RELEASE: &str = "UPDATE jobs SET locked_by = NULL, locked_at = NULL
                     WHERE job_id = $1 AND locked_by = $2";

pub const JOBS_UNKNOWN_RELEASE: &str = "UPDATE jobs SET locked_by = NULL, locked_at = NULL,
                     run_at = NOW() + CASE
                       WHEN created_at > NOW() - $4::double precision * interval '1 second'
                       THEN $3::double precision * interval '1 second'
                       ELSE $5::double precision * interval '1 second' END
                     WHERE job_id = $1 AND locked_by = $2
                       AND created_at > NOW() - $6::double precision * interval '1 second'";

pub const JOBS_RETRY_FINALIZE: &str = "UPDATE jobs SET locked_by = NULL, locked_at = NULL,
                     error_count = error_count + 1, last_error_message = $3,
                     last_failed_at = NOW(),
                     run_at = NOW() + POWER(2, error_count + 1) * interval '1 second'
                     WHERE job_id = $1 AND locked_by = $2 AND error_count < 2147483647";

pub const JOBS_COMPLETION_DELETE: &str = "DELETE FROM jobs WHERE job_id = $1 AND locked_by = $2";

pub const JOBS_CLEANUP_LOCKS: &str = "UPDATE jobs
         SET locked_by = NULL, locked_at = NULL
         WHERE locked_by = $1 AND NOT (job_id = ANY($2::uuid[]))";

pub const JOBS_DEAD_LETTER_EXISTS: &str =
    "SELECT EXISTS(SELECT 1 FROM jobs WHERE job_id = $1 AND locked_by = $2 FOR UPDATE)";

pub const JOBS_DEAD_LETTER_INSERT: &str =
    "INSERT INTO dead_letter_jobs (original_job_id, name, payload, context, priority,
              error_count, last_error_message, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)";

pub const CRONS_IS_PAUSED: &str = "SELECT EXISTS (
                SELECT 1 FROM cron_pauses
                WHERE name = $1 AND paused_until > clock_timestamp()
            )";

pub const CRONS_CLAIM_SELECT: &str =
    "SELECT last_run_at FROM crons WHERE name = $1 FOR UPDATE NOWAIT";

pub const CRONS_INSERT_ROW: &str =
    "INSERT INTO crons (cron_id, name, last_run_at, created_at, updated_at)
                     VALUES ($1, $2, clock_timestamp(), clock_timestamp(), clock_timestamp())
                     ON CONFLICT (name) DO NOTHING RETURNING cron_id";

pub const CRONS_RESTAMP: &str =
    "UPDATE crons SET last_run_at = $1, updated_at = $1 WHERE name = $2";

pub const CRONS_READ_ALL: &str = "SELECT name, last_run_at FROM crons";

pub const CRONS_CLOCK: &str = "SELECT clock_timestamp()";

pub const CRONS_PAUSES_PROBE: &str =
    "SELECT name, paused_until, paused_at FROM cron_pauses LIMIT 0";

pub const SESSIONS_PRUNE: &str =
    "DELETE FROM sessions WHERE updated_at < now() - make_interval(secs => $1)";

pub const SESSIONS_TOUCH: &str = "UPDATE sessions SET updated_at = now() \
         WHERE session_id = $1 AND updated_at < now() - make_interval(secs => $2)";

use TypeHint::{Bool, Float8, Int4, Int8, Jsonb, Text, TextArray, Timestamptz, Uuid, UuidArray};

pub const SESSIONS_LOAD: &str =
    "SELECT session_id, user_id, created_at, updated_at FROM sessions WHERE session_id = $1";
pub const SESSIONS_CREATE: &str =
    "INSERT INTO sessions DEFAULT VALUES RETURNING session_id, user_id, created_at, updated_at";
pub const SESSIONS_LOGIN_FRESH: &str = "INSERT INTO sessions (user_id) VALUES ($1) RETURNING session_id, user_id, created_at, updated_at";
pub const SESSIONS_ROTATE_TAKE: &str =
    "DELETE FROM sessions WHERE session_id = $1 RETURNING created_at, flash_message, flash_type";
pub const SESSIONS_ROTATE_INSERT: &str = "INSERT INTO sessions (user_id, created_at, flash_message, flash_type) VALUES ($1, $2, $3, $4) RETURNING session_id, user_id, created_at, updated_at";
pub const SESSIONS_LOGOUT: &str = "DELETE FROM sessions WHERE session_id = $1";
pub const SESSIONS_SET_FLASH: &str =
    "UPDATE sessions SET flash_message = $2, flash_type = $3 WHERE session_id = $1";
pub const SESSIONS_LOCK_FLASH: &str = "SELECT flash_message, flash_type FROM sessions WHERE session_id = $1 AND flash_message IS NOT NULL FOR UPDATE";
pub const SESSIONS_CLEAR_FLASH: &str = "UPDATE sessions SET flash_message = NULL, flash_type = NULL WHERE session_id = $1 AND flash_message IS NOT NULL";

static STATEMENTS: [ContractStatement; 28] = [
    ContractStatement {
        name: "jobs.enqueue",
        group: Group::Jobs,
        sql: JOBS_ENQUEUE,
        params: &[Uuid, Text, Jsonb, Int4, Timestamptz, Timestamptz, Text],
        results: &[],
    },
    ContractStatement {
        name: "jobs.claim",
        group: Group::Jobs,
        sql: JOBS_CLAIM,
        params: &[Text, Int8, TextArray],
        results: &[
            col("job_id", Uuid),
            col("name", Text),
            col("payload", Jsonb),
            col("priority", Int4),
            col("run_at", Timestamptz),
            col("created_at", Timestamptz),
            col("context", Text),
            col("error_count", Int4),
            col("last_error_message", Text),
            col("last_failed_at", Timestamptz),
            col("previous_locked_by", Text),
            col("previous_error_count", Int4),
        ],
    },
    ContractStatement {
        name: "jobs.heartbeat",
        group: Group::Jobs,
        sql: JOBS_HEARTBEAT,
        params: &[Uuid, Text],
        results: &[],
    },
    ContractStatement {
        name: "jobs.yield_release",
        group: Group::Jobs,
        sql: JOBS_YIELD_RELEASE,
        params: &[Uuid, Text],
        results: &[],
    },
    ContractStatement {
        name: "jobs.unknown_release",
        group: Group::Jobs,
        sql: JOBS_UNKNOWN_RELEASE,
        params: &[Uuid, Text, Float8, Float8, Float8, Float8],
        results: &[],
    },
    ContractStatement {
        name: "jobs.retry_finalize",
        group: Group::Jobs,
        sql: JOBS_RETRY_FINALIZE,
        params: &[Uuid, Text, Text],
        results: &[],
    },
    ContractStatement {
        name: "jobs.completion_delete",
        group: Group::Jobs,
        sql: JOBS_COMPLETION_DELETE,
        params: &[Uuid, Text],
        results: &[],
    },
    ContractStatement {
        name: "jobs.cleanup_locks",
        group: Group::Jobs,
        sql: JOBS_CLEANUP_LOCKS,
        params: &[Text, UuidArray],
        results: &[],
    },
    ContractStatement {
        name: "jobs.dead_letter_exists",
        group: Group::Jobs,
        sql: JOBS_DEAD_LETTER_EXISTS,
        params: &[Uuid, Text],
        results: &[col("exists", Bool)],
    },
    ContractStatement {
        name: "jobs.dead_letter_insert",
        group: Group::Jobs,
        sql: JOBS_DEAD_LETTER_INSERT,
        params: &[Uuid, Text, Jsonb, Text, Int4, Int4, Text, Timestamptz],
        results: &[],
    },
    ContractStatement {
        name: "crons.is_paused",
        group: Group::Crons,
        sql: CRONS_IS_PAUSED,
        params: &[Text],
        results: &[col("exists", Bool)],
    },
    ContractStatement {
        name: "crons.claim_select",
        group: Group::Crons,
        sql: CRONS_CLAIM_SELECT,
        params: &[Text],
        results: &[col("last_run_at", Timestamptz)],
    },
    ContractStatement {
        name: "crons.insert_row",
        group: Group::Crons,
        sql: CRONS_INSERT_ROW,
        params: &[Uuid, Text],
        results: &[col("cron_id", Uuid)],
    },
    ContractStatement {
        name: "crons.restamp",
        group: Group::Crons,
        sql: CRONS_RESTAMP,
        params: &[Timestamptz, Text],
        results: &[],
    },
    ContractStatement {
        name: "crons.read_all",
        group: Group::Crons,
        sql: CRONS_READ_ALL,
        params: &[],
        results: &[col("name", Text), col("last_run_at", Timestamptz)],
    },
    ContractStatement {
        name: "crons.clock",
        group: Group::Crons,
        sql: CRONS_CLOCK,
        params: &[],
        results: &[col("clock_timestamp", Timestamptz)],
    },
    ContractStatement {
        name: "crons.pauses_probe",
        group: Group::Crons,
        sql: CRONS_PAUSES_PROBE,
        params: &[],
        results: &[
            col("name", Text),
            col("paused_until", Timestamptz),
            col("paused_at", Timestamptz),
        ],
    },
    ContractStatement {
        name: "sessions.prune",
        group: Group::Sessions,
        sql: SESSIONS_PRUNE,
        params: &[Float8],
        results: &[],
    },
    ContractStatement {
        name: "sessions.touch",
        group: Group::Sessions,
        sql: SESSIONS_TOUCH,
        params: &[Uuid, Float8],
        results: &[],
    },
    ContractStatement {
        name: "sessions.load",
        group: Group::Sessions,
        sql: SESSIONS_LOAD,
        params: &[Uuid],
        results: &[
            col("session_id", Uuid),
            col("user_id", Uuid),
            col("created_at", Timestamptz),
            col("updated_at", Timestamptz),
        ],
    },
    ContractStatement {
        name: "sessions.create",
        group: Group::Sessions,
        sql: SESSIONS_CREATE,
        params: &[],
        results: &[
            col("session_id", Uuid),
            col("user_id", Uuid),
            col("created_at", Timestamptz),
            col("updated_at", Timestamptz),
        ],
    },
    ContractStatement {
        name: "sessions.login_fresh",
        group: Group::Sessions,
        sql: SESSIONS_LOGIN_FRESH,
        params: &[Uuid],
        results: &[
            col("session_id", Uuid),
            col("user_id", Uuid),
            col("created_at", Timestamptz),
            col("updated_at", Timestamptz),
        ],
    },
    ContractStatement {
        name: "sessions.rotate_take",
        group: Group::Sessions,
        sql: SESSIONS_ROTATE_TAKE,
        params: &[Uuid],
        results: &[
            col("created_at", Timestamptz),
            col("flash_message", Text),
            col("flash_type", Text),
        ],
    },
    ContractStatement {
        name: "sessions.rotate_insert",
        group: Group::Sessions,
        sql: SESSIONS_ROTATE_INSERT,
        params: &[Uuid, Timestamptz, Text, Text],
        results: &[
            col("session_id", Uuid),
            col("user_id", Uuid),
            col("created_at", Timestamptz),
            col("updated_at", Timestamptz),
        ],
    },
    ContractStatement {
        name: "sessions.logout",
        group: Group::Sessions,
        sql: SESSIONS_LOGOUT,
        params: &[Uuid],
        results: &[],
    },
    ContractStatement {
        name: "sessions.set_flash",
        group: Group::Sessions,
        sql: SESSIONS_SET_FLASH,
        params: &[Uuid, Text, Text],
        results: &[],
    },
    ContractStatement {
        name: "sessions.lock_flash",
        group: Group::Sessions,
        sql: SESSIONS_LOCK_FLASH,
        params: &[Uuid],
        results: &[col("flash_message", Text), col("flash_type", Text)],
    },
    ContractStatement {
        name: "sessions.clear_flash",
        group: Group::Sessions,
        sql: SESSIONS_CLEAR_FLASH,
        params: &[Uuid],
        results: &[],
    },
];

/// Every core contract statement, in check order.
#[must_use]
pub fn statements() -> &'static [ContractStatement] {
    &STATEMENTS
}

/// The statements in the given groups (filters on [`ContractStatement::group`]).
pub fn for_groups(groups: &[Group]) -> impl Iterator<Item = &'static ContractStatement> + '_ {
    STATEMENTS.iter().filter(|s| groups.contains(&s.group))
}

// ---------------------------------------------------------------------------
// The checker.
// ---------------------------------------------------------------------------

/// What Postgres reported for one type.
#[derive(Clone, Debug)]
struct Observed {
    oid: Option<u32>,
    name: String,
}

impl Observed {
    fn of(info: &sqlx::postgres::PgTypeInfo) -> Self {
        let oid = info.oid().map(|o| o.0);
        // SQLx displays built-ins in uppercase. Keep user-defined names intact
        // above PostgreSQL's reserved OID range (FirstNormalObjectId).
        let name = if oid.is_some_and(|id| id < 16_384) {
            info.name().to_ascii_lowercase()
        } else {
            info.name().to_owned()
        };
        Self { oid, name }
    }

    fn render(&self) -> String {
        match self.oid {
            Some(oid) => format!("{} (OID {oid})", self.name),
            None => self.name.clone(),
        }
    }
}

/// What Postgres reported for one prepared statement.
#[derive(Clone, Debug)]
struct Described {
    /// `None` when the driver reported only a parameter count.
    params: Option<Vec<Observed>>,
    columns: Vec<(String, Observed)>,
}

fn describe_statement(prepared: &sqlx::postgres::PgStatement) -> Described {
    let params = match prepared.parameters() {
        Some(sqlx::Either::Left(infos)) => Some(infos.iter().map(Observed::of).collect()),
        _ => None,
    };
    let columns = prepared
        .columns()
        .iter()
        .map(|c| (c.name().to_owned(), Observed::of(c.type_info())))
        .collect();
    Described { params, columns }
}

/// SQLSTATE class 42 (syntax error or access rule violation: undefined
/// table/column/function, datatype mismatch, insufficient privilege) is a
/// definite schema problem; everything else says nothing about the schema.
fn is_schema_error(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(sqlx::error::DatabaseError::code)
        .is_some_and(|code| code.starts_with("42"))
}

fn compare(stmt: &'static ContractStatement, described: &Described) -> Vec<ContractProblem> {
    let mut problems = Vec::new();
    let mut problem = |text: String| {
        problems.push(ContractProblem {
            statement: stmt.name,
            problem: text,
        });
    };

    match &described.params {
        None => problem("Postgres did not report parameter types".to_owned()),
        Some(actual) => {
            if actual.len() != stmt.params.len() {
                problem(format!(
                    "expected {} parameters, Postgres reports {}",
                    stmt.params.len(),
                    actual.len()
                ));
            }
            for (i, (want, got)) in stmt.params.iter().zip(actual).enumerate() {
                if got.oid != Some(want.oid()) {
                    problem(format!(
                        "parameter ${}: expected {} (OID {}), got {}",
                        i + 1,
                        want.name(),
                        want.oid(),
                        got.render()
                    ));
                }
            }
        }
    }

    if described.columns.len() != stmt.results.len() {
        problem(format!(
            "expected {} result columns, Postgres reports {}",
            stmt.results.len(),
            described.columns.len()
        ));
    }
    for (i, (want, (name, got))) in stmt.results.iter().zip(&described.columns).enumerate() {
        if name != want.name {
            problem(format!(
                "column {i}: expected name {}, got {name}",
                want.name
            ));
        }
        if got.oid != Some(want.expected.oid()) {
            problem(format!(
                "column {i} ({name}): expected {} (OID {}), got {}",
                want.expected.name(),
                want.expected.oid(),
                got.render()
            ));
        }
    }
    problems
}

/// Deterministic accumulator shared by the check loop and its tests.
#[derive(Default)]
struct Accumulator {
    problems: Vec<ContractProblem>,
    interrupted: Option<(&'static str, sqlx::Error)>,
}

impl Accumulator {
    /// Absorb one statement's outcome. `true` = keep going; `false` = an
    /// infrastructure failure interrupted the check (stop).
    fn absorb(
        &mut self,
        stmt: &'static ContractStatement,
        outcome: Result<Described, sqlx::Error>,
    ) -> bool {
        match outcome {
            Ok(described) => {
                self.problems.extend(compare(stmt, &described));
                true
            }
            Err(error) if is_schema_error(&error) => {
                let message = error
                    .as_database_error()
                    .map_or_else(|| error.to_string(), |e| e.message().to_owned());
                self.problems.push(ContractProblem {
                    statement: stmt.name,
                    problem: message,
                });
                true
            }
            Err(error) => {
                self.interrupted = Some((stmt.name, error));
                false
            }
        }
    }

    fn finish(self) -> Result<(), ContractError> {
        let Self {
            mut problems,
            interrupted,
        } = self;
        match interrupted {
            Some((_, error)) if problems.is_empty() => Err(ContractError::Unverified(error)),
            Some((statement, error)) => {
                problems.push(ContractProblem {
                    statement,
                    problem: format!("coverage incomplete: the check was interrupted ({error})"),
                });
                Err(ContractError::Mismatch(problems))
            }
            None if problems.is_empty() => Ok(()),
            None => Err(ContractError::Mismatch(problems)),
        }
    }
}

/// Check the given statements against the database behind `pool`.
///
/// Acquires ONE connection from the pool (normal pool wait applies; release
/// your own leases first on a single-connection pool), clears its prepared
/// statement cache so Postgres is asked afresh, and prepares each statement
/// in order on it. Nothing is executed.
///
/// # Errors
///
/// [`ContractError::Mismatch`] lists every definite problem;
/// [`ContractError::Unverified`] means the check could not complete.
pub async fn check_statements(
    pool: &sqlx::PgPool,
    statements: impl IntoIterator<Item = &'static ContractStatement>,
) -> Result<(), ContractError> {
    let mut statements = statements.into_iter().peekable();
    if statements.peek().is_none() {
        return Ok(());
    }
    let mut conn = pool.acquire().await.map_err(ContractError::Unverified)?;
    conn.clear_cached_statements()
        .await
        .map_err(ContractError::Unverified)?;

    let mut acc = Accumulator::default();
    for stmt in statements {
        let outcome = (&mut *conn)
            .prepare(sqlx::SqlStr::from_static(stmt.sql))
            .await
            .map(|prepared| describe_statement(&prepared));
        if !acc.absorb(stmt, outcome) {
            break;
        }
    }
    drop(conn);
    acc.finish()
}

/// Check every core group (jobs, crons, sessions). Strict: both a mismatch
/// and an unverifiable check are `Err`. Passkey tables are NOT covered; see
/// `cja_passkey::check_schema`.
///
/// # Errors
///
/// See [`check_statements`].
pub async fn check_schema(pool: &sqlx::PgPool) -> Result<(), ContractError> {
    check_statements(pool, STATEMENTS.iter()).await
}

/// [`check_schema`] restricted to `groups`.
///
/// # Errors
///
/// See [`check_statements`].
pub async fn check_schema_for(pool: &sqlx::PgPool, groups: &[Group]) -> Result<(), ContractError> {
    check_statements(pool, for_groups(groups)).await
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::collections::HashSet;

    use sqlx::error::{DatabaseError, ErrorKind};

    use super::*;

    #[derive(Debug)]
    struct FakeDb(&'static str);

    impl fmt::Display for FakeDb {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "fake database error {}", self.0)
        }
    }
    impl std::error::Error for FakeDb {}
    impl DatabaseError for FakeDb {
        fn message(&self) -> &'static str {
            "fake message"
        }
        fn code(&self) -> Option<Cow<'_, str>> {
            Some(Cow::Borrowed(self.0))
        }
        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }
        fn kind(&self) -> ErrorKind {
            ErrorKind::Other
        }
    }

    fn db_error(code: &'static str) -> sqlx::Error {
        sqlx::Error::Database(Box::new(FakeDb(code)))
    }

    fn observed(hint: TypeHint) -> Observed {
        Observed {
            oid: Some(hint.oid()),
            name: hint.name().to_owned(),
        }
    }

    fn matching(stmt: &ContractStatement) -> Described {
        Described {
            params: Some(stmt.params.iter().map(|h| observed(*h)).collect()),
            columns: stmt
                .results
                .iter()
                .map(|r| (r.name.to_owned(), observed(r.expected)))
                .collect(),
        }
    }

    fn stmt(name: &str) -> &'static ContractStatement {
        statements().iter().find(|s| s.name == name).unwrap()
    }

    #[test]
    fn names_and_sql_are_unique() {
        let names: HashSet<_> = statements().iter().map(|s| s.name).collect();
        let sqls: HashSet<_> = statements().iter().map(|s| s.sql).collect();
        assert_eq!(names.len(), statements().len());
        assert_eq!(sqls.len(), statements().len());
    }

    #[test]
    fn param_count_matches_highest_placeholder() {
        for s in statements() {
            let mut highest = 0_usize;
            let bytes = s.sql.as_bytes();
            for (i, b) in bytes.iter().enumerate() {
                if *b == b'$' {
                    let digits: String = s.sql[i + 1..]
                        .chars()
                        .take_while(char::is_ascii_digit)
                        .collect();
                    if let Ok(n) = digits.parse::<usize>() {
                        highest = highest.max(n);
                    }
                }
            }
            assert_eq!(s.params.len(), highest, "{}", s.name);
        }
    }

    #[test]
    fn type_oids_are_pinned() {
        assert_eq!(TypeHint::Uuid.oid(), 2950);
        assert_eq!(TypeHint::Text.oid(), 25);
        assert_eq!(TypeHint::Jsonb.oid(), 3802);
        assert_eq!(TypeHint::Int4.oid(), 23);
        assert_eq!(TypeHint::Int8.oid(), 20);
        assert_eq!(TypeHint::Float8.oid(), 701);
        assert_eq!(TypeHint::Bool.oid(), 16);
        assert_eq!(TypeHint::Timestamptz.oid(), 1184);
        assert_eq!(TypeHint::UuidArray.oid(), 2951);
        assert_eq!(TypeHint::TextArray.oid(), 1009);
    }

    #[test]
    fn groups_filter_on_the_group_field() {
        let jobs: Vec<_> = for_groups(&[Group::Jobs]).collect();
        assert!(!jobs.is_empty());
        assert!(jobs.iter().all(|s| s.group == Group::Jobs));
        let sessions: Vec<_> = for_groups(&[Group::Sessions]).map(|s| s.name).collect();
        assert_eq!(
            sessions,
            [
                "sessions.prune",
                "sessions.touch",
                "sessions.load",
                "sessions.create",
                "sessions.login_fresh",
                "sessions.rotate_take",
                "sessions.rotate_insert",
                "sessions.logout",
                "sessions.set_flash",
                "sessions.lock_flash",
                "sessions.clear_flash"
            ]
        );
        assert!(sessions.contains(&"sessions.touch"));
        assert!(!sessions.contains(&"jobs.claim"));
        assert_eq!(for_groups(&[]).count(), 0);
    }

    #[test]
    fn classifier_splits_schema_from_infrastructure() {
        for code in ["42P01", "42703", "42601", "42883", "42804", "42501"] {
            assert!(is_schema_error(&db_error(code)), "{code}");
        }
        for code in ["57014", "0A000", "08006", "53300"] {
            assert!(!is_schema_error(&db_error(code)), "{code}");
        }
        assert!(!is_schema_error(&sqlx::Error::PoolClosed));
        assert!(!is_schema_error(&sqlx::Error::PoolTimedOut));
        assert!(!is_schema_error(&sqlx::Error::Io(std::io::Error::other(
            "boom"
        ))));
    }

    #[test]
    fn matching_statement_is_clean() {
        let s = stmt("jobs.claim");
        let mut acc = Accumulator::default();
        assert!(acc.absorb(s, Ok(matching(s))));
        assert!(acc.finish().is_ok());
    }

    #[test]
    fn type_mismatch_is_reported_with_both_types() {
        let s = stmt("jobs.claim");
        let mut described = matching(s);
        described.columns[3].1 = Observed {
            oid: Some(TypeHint::Int8.oid()),
            name: "int8".into(),
        };
        let mut acc = Accumulator::default();
        acc.absorb(s, Ok(described));
        let Err(ContractError::Mismatch(problems)) = acc.finish() else {
            panic!("expected mismatch");
        };
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].statement, "jobs.claim");
        assert!(problems[0].problem.contains("priority"));
        assert!(problems[0].problem.contains("int4"));
        assert!(problems[0].problem.contains("int8"));
    }

    #[test]
    fn parameter_mismatch_names_position() {
        let s = stmt("sessions.touch");
        let mut described = matching(s);
        described.params.as_mut().unwrap()[0] = Observed {
            oid: Some(TypeHint::Text.oid()),
            name: "text".into(),
        };
        let mut acc = Accumulator::default();
        acc.absorb(s, Ok(described));
        let Err(ContractError::Mismatch(problems)) = acc.finish() else {
            panic!("expected mismatch");
        };
        assert!(problems[0].problem.starts_with("parameter $1"));
    }

    #[test]
    fn count_mismatches_do_not_hide_parameter_column_or_name_errors() {
        let wrong_type = Observed {
            oid: Some(TypeHint::Bool.oid()),
            name: "bool".into(),
        };
        let described = Described {
            params: Some(vec![wrong_type.clone()]),
            columns: vec![("wrong_name".into(), wrong_type)],
        };
        let problems = compare(stmt("jobs.claim"), &described);
        assert_eq!(problems.len(), 5, "{problems:?}");
        for detail in [
            "parameters",
            "parameter $1",
            "result columns",
            "expected name",
            "column 0 (wrong_name)",
        ] {
            assert!(
                problems.iter().any(|p| p.problem.contains(detail)),
                "{detail}: {problems:?}"
            );
        }
    }

    #[test]
    fn arity_mismatch_is_reported() {
        let s = stmt("crons.read_all");
        let mut described = matching(s);
        described.columns.pop();
        described.params = Some(vec![observed(TypeHint::Text)]);
        let mut acc = Accumulator::default();
        acc.absorb(s, Ok(described));
        let Err(ContractError::Mismatch(problems)) = acc.finish() else {
            panic!("expected mismatch");
        };
        assert_eq!(problems.len(), 2);
    }

    #[test]
    fn schema_errors_are_collected_across_statements() {
        let first = stmt("jobs.claim");
        let second = stmt("sessions.prune");
        let third = stmt("sessions.touch");
        let mut acc = Accumulator::default();
        assert!(acc.absorb(first, Err(db_error("42703"))));
        assert!(acc.absorb(second, Err(db_error("42P01"))));
        assert!(acc.absorb(third, Ok(matching(third))));
        let err = acc.finish().unwrap_err();
        let ContractError::Mismatch(problems) = &err else {
            panic!("expected mismatch");
        };
        assert_eq!(problems.len(), 2);
        let text = err.to_string();
        assert!(text.contains("jobs.claim"));
        assert!(text.contains("sessions.prune"));
        assert!(text.contains("`cja migrate run`"));
        assert!(!text.contains("sync-migrations"));
    }

    #[test]
    fn infrastructure_failure_first_is_unverified() {
        let mut acc = Accumulator::default();
        assert!(!acc.absorb(stmt("jobs.claim"), Err(sqlx::Error::PoolClosed)));
        assert!(matches!(
            acc.finish(),
            Err(ContractError::Unverified(sqlx::Error::PoolClosed))
        ));
    }

    #[test]
    fn infrastructure_failure_after_a_mismatch_keeps_the_mismatch() {
        let mut acc = Accumulator::default();
        assert!(acc.absorb(stmt("jobs.claim"), Err(db_error("42703"))));
        assert!(!acc.absorb(
            stmt("jobs.heartbeat"),
            Err(sqlx::Error::Io(std::io::Error::other("reset")))
        ));
        let err = acc.finish().unwrap_err();
        let ContractError::Mismatch(problems) = &err else {
            panic!("expected mismatch");
        };
        assert_eq!(problems.len(), 2);
        assert_eq!(problems[0].statement, "jobs.claim");
        assert_eq!(problems[1].statement, "jobs.heartbeat");
        assert!(problems[1].problem.contains("coverage incomplete"));
    }
}
