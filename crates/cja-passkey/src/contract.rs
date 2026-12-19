//! Every statement cja-passkey runs against its tables, defined once.
//! Runtime code and [`check_schema`] share these constants so the check cannot
//! drift.
//!
//! The checker below is a deliberate copy of the one in
//! `crates/cja/src/contract.rs` so this crate stays free of a cja dependency.
//! Keep in sync with crates/cja/src/contract.rs (classification, OID table,
//! collect-all accumulator); `tests` pins the shared behaviour.

use std::fmt;

use sqlx::{Column as _, Connection as _, Executor as _, Statement as _, TypeInfo as _};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TypeHint {
    Uuid,
    Text,
    Jsonb,
    Bool,
    Timestamptz,
}

impl TypeHint {
    fn oid(self) -> u32 {
        match self {
            Self::Uuid => 2950,
            Self::Text => 25,
            Self::Jsonb => 3802,
            Self::Bool => 16,
            Self::Timestamptz => 1184,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Uuid => "uuid",
            Self::Text => "text",
            Self::Jsonb => "jsonb",
            Self::Bool => "bool",
            Self::Timestamptz => "timestamptz",
        }
    }
}

use TypeHint::{Bool, Jsonb, Text, Timestamptz, Uuid};

struct ResultSpec {
    name: &'static str,
    expected: TypeHint,
}

const fn col(name: &'static str, expected: TypeHint) -> ResultSpec {
    ResultSpec { name, expected }
}

struct ContractStatement {
    name: &'static str,
    sql: &'static str,
    params: &'static [TypeHint],
    results: &'static [ResultSpec],
}

/// One definite way the database disagrees with a passkey statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContractProblem {
    pub statement: &'static str,
    pub problem: String,
}

/// Outcome of a failed passkey schema check.
#[derive(Debug)]
pub enum ContractError {
    /// The database definitely disagrees with the passkey statements.
    Mismatch(Vec<ContractProblem>),
    /// The check could not complete; says nothing about the schema.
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
                write!(
                    f,
                    "Apply the passkey schema (`cja_passkey::SCHEMA_SQL`) in your migrations."
                )
            }
            Self::Unverified(error) => {
                write!(f, "could not verify the passkey schema contract: {error}")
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

pub(crate) const CHALLENGES_STORE: &str = "INSERT INTO webauthn_challenges(session_id, user_id, state, kind, is_cli_auth, expires_at, created_at)
         VALUES ($1, $2, $3, $4, $5, clock_timestamp()+interval '300 seconds', clock_timestamp())
         ON CONFLICT(session_id) DO UPDATE
         SET user_id=excluded.user_id, state=excluded.state,
         kind=excluded.kind, is_cli_auth=excluded.is_cli_auth,
         expires_at=excluded.expires_at, created_at=excluded.created_at";

pub(crate) const CHALLENGES_CONSUME: &str = "DELETE FROM webauthn_challenges WHERE session_id=$1 AND kind=$2
         AND user_id IS NOT DISTINCT FROM $3 AND expires_at>clock_timestamp() RETURNING state,is_cli_auth";

pub(crate) const CREDENTIALS_EXCLUSIONS: &str = "SELECT credential_id
         FROM passkey_credentials
         WHERE user_id=$1
         ORDER BY created_at DESC, passkey_id LIMIT 20";

pub(crate) const CREDENTIALS_LIST: &str = "SELECT passkey_id, name, created_at, last_used_at
         FROM passkey_credentials
         WHERE user_id=$1
         ORDER BY created_at DESC, passkey_id";

pub(crate) const CREDENTIALS_LOCK: &str = "SELECT passkey_id, user_id, passkey
         FROM passkey_credentials
         WHERE credential_id=$1 FOR UPDATE";

pub(crate) const CREDENTIALS_UPDATE_ON_LOGIN: &str = "UPDATE passkey_credentials
         SET passkey=$1, last_used_at=clock_timestamp()
         WHERE passkey_id=$2 AND user_id=$3";

pub(crate) const CREDENTIALS_RENAME: &str =
    "UPDATE passkey_credentials SET name=$3 WHERE user_id=$1 AND passkey_id=$2";

pub(crate) const CREDENTIALS_REVOKE_LOCK: &str = "SELECT passkey_id
         FROM passkey_credentials
         WHERE user_id=$1
         ORDER BY passkey_id FOR UPDATE";

pub(crate) const CREDENTIALS_REVOKE_DELETE: &str =
    "DELETE FROM passkey_credentials WHERE user_id=$1 AND passkey_id=$2";

pub(crate) const CREDENTIALS_INSERT: &str =
    "INSERT INTO passkey_credentials(user_id, credential_id, passkey, name)
         VALUES($1, $2, $3, $4)
         RETURNING passkey_id";

static STATEMENTS: [ContractStatement; 10] = [
    ContractStatement {
        name: "passkey.challenges.store",
        sql: CHALLENGES_STORE,
        params: &[Uuid, Uuid, Text, Text, Bool],
        results: &[],
    },
    ContractStatement {
        name: "passkey.challenges.consume",
        sql: CHALLENGES_CONSUME,
        params: &[Uuid, Text, Uuid],
        results: &[col("state", Text), col("is_cli_auth", Bool)],
    },
    ContractStatement {
        name: "passkey.credentials.exclusions",
        sql: CREDENTIALS_EXCLUSIONS,
        params: &[Uuid],
        results: &[col("credential_id", Text)],
    },
    ContractStatement {
        name: "passkey.credentials.list",
        sql: CREDENTIALS_LIST,
        params: &[Uuid],
        results: &[
            col("passkey_id", Uuid),
            col("name", Text),
            col("created_at", Timestamptz),
            col("last_used_at", Timestamptz),
        ],
    },
    ContractStatement {
        name: "passkey.credentials.lock",
        sql: CREDENTIALS_LOCK,
        params: &[Text],
        results: &[
            col("passkey_id", Uuid),
            col("user_id", Uuid),
            col("passkey", Jsonb),
        ],
    },
    ContractStatement {
        name: "passkey.credentials.update_on_login",
        sql: CREDENTIALS_UPDATE_ON_LOGIN,
        params: &[Jsonb, Uuid, Uuid],
        results: &[],
    },
    ContractStatement {
        name: "passkey.credentials.rename",
        sql: CREDENTIALS_RENAME,
        params: &[Uuid, Uuid, Text],
        results: &[],
    },
    ContractStatement {
        name: "passkey.credentials.revoke_lock",
        sql: CREDENTIALS_REVOKE_LOCK,
        params: &[Uuid],
        results: &[col("passkey_id", Uuid)],
    },
    ContractStatement {
        name: "passkey.credentials.revoke_delete",
        sql: CREDENTIALS_REVOKE_DELETE,
        params: &[Uuid, Uuid],
        results: &[],
    },
    ContractStatement {
        name: "passkey.credentials.insert",
        sql: CREDENTIALS_INSERT,
        params: &[Uuid, Text, Jsonb, Text],
        results: &[col("passkey_id", Uuid)],
    },
];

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

#[derive(Clone, Debug)]
struct Described {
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

/// SQLSTATE class 42 is a definite schema problem; anything else says nothing
/// about the schema.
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

#[derive(Default)]
struct Accumulator {
    problems: Vec<ContractProblem>,
    interrupted: Option<(&'static str, sqlx::Error)>,
}

impl Accumulator {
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

/// Ask Postgres to prepare every passkey statement and compare parameter and
/// result types with what this crate binds and decodes.
///
/// Acquires ONE connection from `pool` (normal pool wait applies; release your
/// own leases first on a single-connection pool) and clears its prepared
/// statement cache before preparing. Strict: both a mismatch and an
/// unverifiable check are `Err`. Nothing is executed.
///
/// # Errors
///
/// [`ContractError::Mismatch`] lists every definite problem;
/// [`ContractError::Unverified`] means the check could not complete.
pub async fn check_schema(pool: &sqlx::PgPool) -> Result<(), ContractError> {
    let mut conn = pool.acquire().await.map_err(ContractError::Unverified)?;
    conn.clear_cached_statements()
        .await
        .map_err(ContractError::Unverified)?;

    let mut acc = Accumulator::default();
    for stmt in &STATEMENTS {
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

    fn stmt(name: &str) -> &'static ContractStatement {
        STATEMENTS.iter().find(|s| s.name == name).unwrap()
    }

    /// Same OID values as crates/cja/src/contract.rs (the subset passkey uses).
    #[test]
    fn type_oids_match_the_cja_table() {
        assert_eq!(TypeHint::Uuid.oid(), 2950);
        assert_eq!(TypeHint::Text.oid(), 25);
        assert_eq!(TypeHint::Jsonb.oid(), 3802);
        assert_eq!(TypeHint::Bool.oid(), 16);
        assert_eq!(TypeHint::Timestamptz.oid(), 1184);
    }

    #[test]
    fn names_and_sql_are_unique_and_params_match_placeholders() {
        let names: HashSet<_> = STATEMENTS.iter().map(|s| s.name).collect();
        let sqls: HashSet<_> = STATEMENTS.iter().map(|s| s.sql).collect();
        assert_eq!(names.len(), STATEMENTS.len());
        assert_eq!(sqls.len(), STATEMENTS.len());
        for s in &STATEMENTS {
            let mut highest = 0_usize;
            for (i, b) in s.sql.bytes().enumerate() {
                if b == b'$' {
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

    /// Same classification cases as crates/cja/src/contract.rs.
    #[test]
    fn classifier_matches_cja() {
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
    fn count_mismatches_do_not_hide_parameter_column_or_name_errors() {
        let wrong_type = Observed {
            oid: Some(TypeHint::Bool.oid()),
            name: "bool".into(),
        };
        let described = Described {
            params: Some(vec![wrong_type.clone()]),
            columns: vec![("wrong_name".into(), wrong_type)],
        };
        let problems = compare(stmt("passkey.challenges.consume"), &described);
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
    fn mixed_outcomes_follow_the_cja_accumulator_rules() {
        let mut acc = Accumulator::default();
        assert!(acc.absorb(stmt("passkey.credentials.list"), Err(db_error("42703"))));
        assert!(!acc.absorb(
            stmt("passkey.credentials.lock"),
            Err(sqlx::Error::Io(std::io::Error::other("reset")))
        ));
        let Err(ContractError::Mismatch(problems)) = acc.finish() else {
            panic!("expected mismatch");
        };
        assert_eq!(problems.len(), 2);
        assert_eq!(problems[0].statement, "passkey.credentials.list");
        assert_eq!(problems[1].statement, "passkey.credentials.lock");
        assert!(problems[1].problem.contains("coverage incomplete"));

        let mut acc = Accumulator::default();
        assert!(!acc.absorb(
            stmt("passkey.credentials.list"),
            Err(sqlx::Error::PoolClosed)
        ));
        assert!(matches!(
            acc.finish(),
            Err(ContractError::Unverified(sqlx::Error::PoolClosed))
        ));
    }
}
