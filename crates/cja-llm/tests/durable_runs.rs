//! Durable agent-run integration tests.
//!
//! Each test gets an isolated database (cja migrations + cja-llm durable
//! migrations) and drives runs against `FakeGateway` — no network. The
//! manual two-migrator setup is deliberate: a bare `#[sqlx::test]` attribute
//! applies only one migrations directory and would miss cja's `jobs` table
//! (the cja-passport precedent).

#![allow(clippy::too_many_lines)]
// `#[rig_tool]` generates the async dispatch boundary itself: a tool fn
// without an interior await trips `unused_async`/`unnecessary_wraps` no
// matter which signature shape is chosen (sync fns trip the generated impl
// instead). These test tools mirror the README's documented shape.
#![allow(clippy::unused_async, clippy::unnecessary_wraps)]

use std::cell::Cell;
use std::error::Error as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use cja::app_state::AppState;
use cja::jobs::worker::job_worker;
use cja::jobs::{CancellationToken, Job, JobWorkerConfig};
use cja::server::cookies::CookieKey;
use cja_llm::config::RetryPolicy;
use cja_llm::durable::{
    self, AdvanceRunJob, AgentKind, Ask, Durable, FailReason, PendingAsk, RunError, RunId,
    RunLimits, RunStatus, ToolCallKey,
};
use cja_llm::rig::rig_agent::rig_tool;
use cja_llm::rig::rig_agent::run::UnhandledInvalidToolCall;
use cja_llm::testing::FakeGateway;
use cja_llm::{LlmConfig, models};

cja::impl_job_registry!(TestState, AdvanceRunJob);

// ---------------------------------------------------------------------------
// Shared fixtures
// ---------------------------------------------------------------------------

#[rig_tool(description = "Add two integers")]
async fn add(a: i32, b: i32) -> Result<i32, rig_core::tool::ToolExecutionError> {
    Ok(a + b)
}

/// Every `ToolCallKey` the `keyed_add` tool ever received, across attempts.
static SEEN_KEYS: Mutex<Vec<ToolCallKey>> = Mutex::new(Vec::new());

/// The keys recorded for ONE run: run ids are unique per test, so this is
/// race-free while the log itself stays process-global. Never clear
/// `SEEN_KEYS` — a `clear()` races every parallel test.
fn keys_for(run: RunId) -> Vec<ToolCallKey> {
    SEEN_KEYS
        .lock()
        .expect("key log lock")
        .iter()
        .filter(|key| key.run_id == run)
        .cloned()
        .collect()
}

#[rig_tool(description = "Record the durable tool call key, then add")]
async fn keyed_add(
    #[rig(context)] context: &mut rig_core::tool::ToolContext,
    a: i32,
    b: i32,
) -> Result<i32, rig_core::tool::ToolExecutionError> {
    let key = context
        .require::<ToolCallKey>()
        .map_err(|e| rig_core::tool::ToolExecutionError::other(e.to_string()))?;
    SEEN_KEYS.lock().expect("key log lock").push(key.clone());
    Ok(a + b)
}

static COUNTER: AgentKind = AgentKind {
    name: "counter",
    model: models::DEFAULT,
    limits: RunLimits {
        max_turns: 20,
        max_total_tokens: 200_000,
    },
    unhandled_invalid_tool_call: UnhandledInvalidToolCall::Fail,
    build: |llm, model| llm.agent(model).tool(Ask).tool(Add),
};

static KEYED: AgentKind = AgentKind {
    name: "keyed",
    model: models::DEFAULT,
    limits: RunLimits {
        max_turns: 20,
        max_total_tokens: 200_000,
    },
    unhandled_invalid_tool_call: UnhandledInvalidToolCall::Fail,
    build: |llm, model| llm.agent(model).tool(Ask).tool(KeyedAdd),
};

/// Every run whose `stall_add` tool started executing, across attempts —
/// the mid-batch shutdown fixture's progress probe. Process-global for
/// the same reason as `SEEN_KEYS`; run ids are unique per test.
static STALLS: Mutex<Vec<RunId>> = Mutex::new(Vec::new());

fn stalls_for(run: RunId) -> usize {
    STALLS
        .lock()
        .expect("stall log lock")
        .iter()
        .filter(|id| **id == run)
        .count()
}

/// Record the run, then stall long enough for the test to cancel the
/// attempt mid-tool — the fixture for the `with_lease_guards` shutdown arm.
#[rig_tool(description = "Record the run, stall, then add")]
async fn stall_add(
    #[rig(context)] context: &mut rig_core::tool::ToolContext,
    a: i32,
    b: i32,
) -> Result<i32, rig_core::tool::ToolExecutionError> {
    let key = context
        .require::<ToolCallKey>()
        .map_err(|e| rig_core::tool::ToolExecutionError::other(e.to_string()))?;
    STALLS.lock().expect("stall log lock").push(key.run_id);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    Ok(a + b)
}

static STALLS_KIND: AgentKind = AgentKind {
    name: "stalls",
    model: models::DEFAULT,
    limits: RunLimits {
        max_turns: 20,
        max_total_tokens: 200_000,
    },
    unhandled_invalid_tool_call: UnhandledInvalidToolCall::Fail,
    build: |llm, model| llm.agent(model).tool(Ask).tool(KeyedAdd).tool(StallAdd),
};

static TWO_TURNS: AgentKind = AgentKind {
    name: "two_turns",
    model: models::DEFAULT,
    limits: RunLimits {
        max_turns: 2,
        max_total_tokens: 200_000,
    },
    unhandled_invalid_tool_call: UnhandledInvalidToolCall::Fail,
    build: |llm, model| llm.agent(model).tool(Ask).tool(Add),
};

static TINY_TOKENS: AgentKind = AgentKind {
    name: "tiny_tokens",
    model: models::DEFAULT,
    limits: RunLimits {
        max_turns: 20,
        // The fake reports 3 input + 2 output tokens per reply: 5 > 4.
        max_total_tokens: 4,
    },
    unhandled_invalid_tool_call: UnhandledInvalidToolCall::Fail,
    build: |llm, model| llm.agent(model).tool(Ask).tool(Add),
};

static IGNORE_BAD_TOOLS: AgentKind = AgentKind {
    name: "ignore_bad_tools",
    model: models::DEFAULT,
    limits: RunLimits {
        max_turns: 20,
        max_total_tokens: 200_000,
    },
    unhandled_invalid_tool_call: UnhandledInvalidToolCall::Ignore,
    build: |llm, model| llm.agent(model).tool(Ask).tool(Add),
};

/// A tool whose output carries a U+0000 — Postgres cannot store it, so the
/// worker must sanitize it to U+FFFD before the result enters the run.
#[rig_tool(description = "Return a string containing a NUL byte")]
async fn nul_text() -> Result<String, rig_core::tool::ToolExecutionError> {
    Ok("a\0b".to_owned())
}

static NUL_TOOL: AgentKind = AgentKind {
    name: "nul_tool",
    model: models::DEFAULT,
    limits: RunLimits {
        max_turns: 20,
        max_total_tokens: 200_000,
    },
    unhandled_invalid_tool_call: UnhandledInvalidToolCall::Fail,
    build: |llm, model| llm.agent(model).tool(Ask).tool(NulText),
};

#[derive(Clone)]
struct TestState {
    db: sqlx::PgPool,
    cookie_key: Arc<CookieKey>,
    durable: Durable,
    wakes: Arc<AtomicUsize>,
    /// When set, `job_enqueued` signals arrival and then parks until the
    /// test releases it (test 20's ordering proof).
    park: Option<Arc<(Mutex<bool>, Condvar)>>,
}

impl AppState for TestState {
    fn db(&self) -> &sqlx::PgPool {
        &self.db
    }

    fn version(&self) -> &'static str {
        "test"
    }

    fn cookie_key(&self) -> &CookieKey {
        &self.cookie_key
    }

    fn job_enqueued(&self) {
        self.wakes.fetch_add(1, Ordering::SeqCst);
        if let Some(park) = &self.park {
            let mut arrived = park.0.lock().expect("park lock");
            *arrived = true;
            park.1.notify_all();
            while *arrived {
                arrived = park.1.wait(arrived).expect("parking interrupted");
            }
        }
    }
}

impl durable::HasDurable for TestState {
    fn durable(&self) -> &Durable {
        &self.durable
    }
}

struct Env {
    state: TestState,
    db: sqlx::PgPool,
    fake: FakeGateway,
    _guard: cja::testing::test_db::TestDatabaseGuard,
}

async fn setup_with(kinds: &[&'static AgentKind], takeover: Duration) -> Env {
    setup_full(kinds, takeover, |_| {}).await
}

async fn setup_full(
    kinds: &[&'static AgentKind],
    takeover: Duration,
    configure: impl FnOnce(&mut LlmConfig),
) -> Env {
    let (pool, guard) = cja::testing::test_db::create_test_database("cja_llm_durable_")
        .await
        .expect("create test database");
    sqlx::migrate!("../cja/migrations")
        .run(&pool)
        .await
        .expect("cja migrations");
    durable::run_migrations(&pool)
        .await
        .expect("durable migrations");

    let fake = FakeGateway::start().await;
    let mut config = LlmConfig::new(fake.url())
        .app_name("durable-test")
        .connect_timeout(Duration::from_millis(250))
        .request_timeout(Duration::from_secs(5))
        .retries(RetryPolicy {
            max_attempts: 1,
            initial_backoff: Duration::from_millis(10),
            ..RetryPolicy::default()
        })
        .dialer(Arc::new(setec::TcpDialer));
    configure(&mut config);

    let mut durable = Durable::new(&config)
        .expect("durable engine")
        .lease_takeover(takeover);
    for kind in kinds {
        durable = durable.kind(kind).expect("register kind");
    }

    let state = TestState {
        db: pool.clone(),
        cookie_key: Arc::new(CookieKey::generate()),
        durable,
        wakes: Arc::new(AtomicUsize::new(0)),
        park: None,
    };
    Env {
        state,
        db: pool,
        fake,
        _guard: guard,
    }
}

async fn setup(kinds: &[&'static AgentKind]) -> Env {
    setup_with(kinds, Duration::from_secs(90)).await
}

/// Drive one job attempt directly (no worker): the unit of "one retry".
/// An attempt advances exactly ONE step — a model call, a tool batch, or
/// an ask suspension — without locking or deleting a `jobs` row. The
/// `start()` row stays unlocked, and every handoff reuses it (the dedup
/// helper) instead of inserting.
async fn drive(state: &TestState, run: RunId) -> cja::color_eyre::Result<()> {
    AdvanceRunJob { run_id: run.0 }
        .run_with_cancellation(
            state.clone(),
            CancellationToken::new(),
            cja::jobs::ConcurrencySlot::untracked(),
        )
        .await
}

/// Drive attempts directly until the run is terminal or waiting. One
/// attempt = one step; the handoff releases the lease, so attempts chain
/// without sleeps (the 25ms pacing absorbs stale-lease takeovers after
/// Errs).
async fn drive_to_end(state: &TestState, run: RunId) -> RunStatus {
    for _ in 0..200 {
        let _ = drive(state, run).await;
        let status = status_of(&state.db, run).await;
        if matches!(
            status,
            RunStatus::Succeeded | RunStatus::Failed | RunStatus::Cancelled | RunStatus::Waiting
        ) {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("run did not reach a terminal/waiting status within 200 attempts");
}

/// Drive attempts directly until the run reaches `Waiting` (an ask
/// suspension is its own step — the model call that produced it is a
/// separate attempt).
async fn drive_until_waiting(state: &TestState, run: RunId) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(Instant::now() < deadline, "run did not reach waiting");
        let _ = drive(state, run).await;
        if status_of(&state.db, run).await == RunStatus::Waiting {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn spawn_worker(
    state: &TestState,
    sleep: Duration,
) -> (tokio::task::JoinHandle<cja::Result<()>>, CancellationToken) {
    let token = CancellationToken::new();
    let handle = tokio::spawn(job_worker(
        state.clone(),
        Jobs,
        sleep,
        20,
        token.clone(),
        JobWorkerConfig {
            heartbeat_interval: Duration::from_millis(50),
            // 20 heartbeats of slack, not cja's bare 3-heartbeat minimum:
            // under full-suite load a 150ms window lets the worker reclaim
            // its OWN in-flight job (charging an attempt and parking the
            // run behind `Leased` backoff) — harness noise the tests do
            // not intend to exercise, and in the retry-budget test an
            // actual false `error_count` violation. No assertion depends
            // on a short reclaim; nothing here recovers via reclaim.
            reclaim_window: Duration::from_secs(1),
            shutdown_drain_timeout: Duration::ZERO,
            idle_poll_gate: None,
            type_concurrency: cja::jobs::ConcurrencyTracker::isolated(),
        },
    ));
    (handle, token)
}

async fn wait_until<F, Fut, T>(mut check: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(value) = check().await {
            return value;
        }
        assert!(Instant::now() < deadline, "condition not met within 10s");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn status_of(db: &sqlx::PgPool, run: RunId) -> RunStatus {
    durable::get_run(db, run).await.expect("run row").status
}

async fn view_of(db: &sqlx::PgPool, run: RunId) -> durable::RunView {
    durable::get_run(db, run).await.expect("run row")
}

async fn jobs_for(db: &sqlx::PgPool, run: RunId) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM jobs WHERE name = 'AdvanceRunJob' AND payload->>'run_id' = $1",
    )
    .bind(run.0.to_string())
    .fetch_one(db)
    .await
    .expect("count jobs")
}

/// The run status commits before the handler deletes the job row. Cancelling
/// a zero-drain worker in that gap can leave the row behind (DEV-2304).
/// Return the highest `error_count` observed across polls so callers can
/// detect a scheduled retry even if it later completes as a no-op.
#[must_use]
async fn wait_terminal_and_row_gone(db: &sqlx::PgPool, run: RunId, status: RunStatus) -> i32 {
    let max_error_count = Cell::new(0);
    wait_until(|| async {
        let current = status_of(db, run).await;
        let counts: Vec<i32> = sqlx::query_scalar(
            "SELECT error_count FROM jobs WHERE name = 'AdvanceRunJob' AND payload->>'run_id' = $1",
        )
        .bind(run.0.to_string())
        .fetch_all(db)
        .await
        .expect("read job rows");
        if let Some(count) = counts.iter().max() {
            max_error_count.set(max_error_count.get().max(*count));
        }
        (current == status && counts.is_empty()).then_some(max_error_count.get())
    })
    .await
}

/// Number of UNLOCKED `AdvanceRunJob` rows for the run — the dedup
/// invariant's observable (the executing row is locked by cja and
/// excluded; steady state is at most one unlocked carrier).
async fn unlocked_jobs_for(db: &sqlx::PgPool, run: RunId) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM jobs WHERE name = 'AdvanceRunJob' \
         AND payload->>'run_id' = $1 AND locked_by IS NULL",
    )
    .bind(run.0.to_string())
    .fetch_one(db)
    .await
    .expect("count unlocked jobs")
}

async fn locked_by_of(db: &sqlx::PgPool, run: RunId) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>("SELECT locked_by FROM agent_runs WHERE id = $1")
        .bind(run.0)
        .fetch_one(db)
        .await
        .expect("locked_by")
}

/// (seq, role, message) transcript rows.
async fn transcript_rows(db: &sqlx::PgPool, run: RunId) -> Vec<(i64, String, serde_json::Value)> {
    sqlx::query_as::<_, (i64, String, serde_json::Value)>(
        "SELECT seq, role, message FROM agent_messages WHERE run_id = $1 ORDER BY seq",
    )
    .bind(run.0)
    .fetch_all(db)
    .await
    .expect("transcript rows")
}

/// Script the reference happy path: `add(2,3)` then `"5"`.
fn script_happy(fake: &FakeGateway) {
    fake.tool_call(
        models::DEFAULT,
        "call_1",
        "add",
        &serde_json::json!({"a": 2, "b": 3}),
    );
    fake.chat_completion(models::DEFAULT, "5");
}

/// The happy path against the `keyed` kind, whose tool is `keyed_add`.
fn script_keyed(fake: &FakeGateway) {
    fake.tool_call(
        models::DEFAULT,
        "call_1",
        "keyed_add",
        &serde_json::json!({"a": 2, "b": 3}),
    );
    fake.chat_completion(models::DEFAULT, "5");
}

// ---------------------------------------------------------------------------
// 1. Happy path round trip
// ---------------------------------------------------------------------------

#[tokio::test]
async fn happy_path_round_trip() {
    let env = setup(&[&COUNTER]).await;
    script_happy(&env.fake);

    let run = durable::start(&env.state, "counter", "add 2 and 3")
        .await
        .expect("start");
    drive_to_end(&env.state, run).await;

    let view = view_of(&env.db, run).await;
    assert_eq!(view.status, RunStatus::Succeeded);
    assert_eq!(view.output.as_deref(), Some("5"));
    assert_eq!(view.fail_reason, None);
    assert_eq!(view.error, None);
    assert_eq!(view.turns, 2, "two model calls");
    assert_eq!(view.input_tokens, 6, "3 prompt tokens x 2 replies");
    assert_eq!(view.output_tokens, 4, "2 completion tokens x 2 replies");
    assert_eq!(view.model, models::DEFAULT);
    assert_eq!(view.app, "durable-test");
    assert_eq!(view.kind, "counter");

    let rows = transcript_rows(&env.db, run).await;
    let roles: Vec<_> = rows.iter().map(|(_, role, _)| role.as_str()).collect();
    assert_eq!(roles, ["user", "assistant", "user", "assistant"]);
    assert_eq!(env.fake.requests().len(), 2, "exactly two model requests");
}

// ---------------------------------------------------------------------------
// 1b. One attempt advances exactly one step (the acceptance test)
// ---------------------------------------------------------------------------

/// The multi-turn run finishes through SEVERAL `AdvanceRunJob` executions,
/// each advancing exactly one step, asserted behaviorally: request counts,
/// statuses, lease state, and job-row identity/context — never pinned
/// step constants. Also pins both branches of the deduplicating
/// next-step enqueue: the reuse/pull-forward branch (a leftover unlocked
/// row is pulled forward with `error_count = 0` instead of duplicating)
/// and the insert branch (`jobs.context = agent-run-step:<kind>`).
#[tokio::test]
async fn one_attempt_advances_exactly_one_step() {
    let env = setup(&[&COUNTER]).await;
    script_happy(&env.fake);
    let run = durable::start(&env.state, "counter", "add 2 and 3")
        .await
        .expect("start");
    let start_job_id: uuid::Uuid = sqlx::query_scalar(
        "SELECT job_id FROM jobs WHERE name = 'AdvanceRunJob' AND payload->>'run_id' = $1",
    )
    .bind(run.0.to_string())
    .fetch_one(&env.db)
    .await
    .expect("start job row");

    // Leg A (one step per attempt + reuse/pull-forward): back the start
    // row off — the lost-cja-delete duplicate shape. One drive performs
    // exactly ONE model call (today's whole-run loop would have finished
    // the run with two) and hands off by reusing this very row.
    sqlx::query(
        "UPDATE jobs SET run_at = NOW() + interval '30 seconds', error_count = 3 \
         WHERE job_id = $1",
    )
    .bind(start_job_id)
    .execute(&env.db)
    .await
    .expect("back the start row off");

    drive(&env.state, run)
        .await
        .expect("drive 1: the t0 model step");
    assert_eq!(env.fake.requests().len(), 1, "one attempt = one model call");
    assert_eq!(status_of(&env.db, run).await, RunStatus::Running);
    assert_eq!(
        locked_by_of(&env.db, run).await,
        None,
        "the handoff released the lease"
    );
    let roles: Vec<String> = transcript_rows(&env.db, run)
        .await
        .iter()
        .map(|(_, role, _)| role.clone())
        .collect();
    assert_eq!(
        roles,
        ["user"],
        "the assistant message projects at the next next_step"
    );
    assert_eq!(jobs_for(&env.db, run).await, 1, "no duplicate row");
    let (reused_id, due, error_count): (uuid::Uuid, bool, i32) = sqlx::query_as(
        "SELECT job_id, run_at <= NOW(), error_count FROM jobs \
         WHERE name = 'AdvanceRunJob' AND payload->>'run_id' = $1",
    )
    .bind(run.0.to_string())
    .fetch_one(&env.db)
    .await
    .expect("carrier row");
    assert_eq!(
        reused_id, start_job_id,
        "the backed-off row was REUSED as the carrier, not duplicated"
    );
    assert!(due, "pulled forward: run_at is due now");
    assert_eq!(error_count, 0, "error_count reset on reuse");

    // Leg B (the insert path + its context string): delete the rows cja
    // would have deleted after the previous attempt's Ok, so the next
    // handoff must INSERT a fresh carrier.
    delete_jobs_for(&env.db, run).await;
    drive(&env.state, run)
        .await
        .expect("drive 2: the tool batch");
    assert_eq!(
        env.fake.requests().len(),
        1,
        "the tool batch made no model call"
    );
    let roles: Vec<String> = transcript_rows(&env.db, run)
        .await
        .iter()
        .map(|(_, role, _)| role.clone())
        .collect();
    assert_eq!(
        roles,
        ["user", "assistant", "user"],
        "assistant tool call + committed tool result"
    );
    assert_eq!(jobs_for(&env.db, run).await, 1);
    let context: String = sqlx::query_scalar(
        "SELECT context FROM jobs WHERE name = 'AdvanceRunJob' AND payload->>'run_id' = $1",
    )
    .bind(run.0.to_string())
    .fetch_one(&env.db)
    .await
    .expect("fresh carrier row");
    assert_eq!(
        context, "agent-run-step:counter",
        "the step handoff's insert path, pinned by context"
    );

    // Leg C (finish): the t1 model call, then Done — the Done step
    // enqueues nothing. The wake snapshot sits between legs B and C: the
    // delta is exactly leg C's one handoff wake, and total wakes across
    // the whole test stay observable above.
    let wakes_before_leg_c = env.state.wakes.load(Ordering::SeqCst);
    drive(&env.state, run)
        .await
        .expect("drive 3: the t1 model step");
    drive(&env.state, run).await.expect("drive 4: Done");
    let view = view_of(&env.db, run).await;
    assert_eq!(view.status, RunStatus::Succeeded);
    assert_eq!(view.output.as_deref(), Some("5"));
    assert_eq!(view.turns, 2);
    assert_eq!(
        env.fake.requests().len(),
        2,
        "exactly the two scripted model calls"
    );
    assert_eq!(
        transcript_rows(&env.db, run).await.len(),
        4,
        "the full reference transcript"
    );
    assert_eq!(
        jobs_for(&env.db, run).await,
        1,
        "the leg-B row, reused by the t1 handoff (direct drives never delete)"
    );
    // 1 wake for start + 3 handoff wakes (leg-A reuse, leg-B insert,
    // leg-C reuse): the Done step enqueues nothing.
    assert_eq!(env.state.wakes.load(Ordering::SeqCst), 4);
    assert_eq!(
        env.state.wakes.load(Ordering::SeqCst) - wakes_before_leg_c,
        1,
        "exactly one handoff wake in leg C, in the reuse branch too"
    );
}

// ---------------------------------------------------------------------------
// 2. Crash at every step resumes identically
// ---------------------------------------------------------------------------

/// The happy-path script for a crash injected at the ENTRY of persist call
/// `n` (so on disk is everything persist `n - 1` wrote). The fake is FIFO,
/// and a resume re-issues any model call whose reply straddled the death
/// window — so that reply must appear again, in position:
/// * `n == 2`: death between pre-call t0 (1) and post-response t0 (2) —
///   the tool-call reply is served twice.
/// * `n == 5`: death between pre-call t1 (4) and post-response t1 (5) —
///   the final completion is served twice.
fn script_crash(fake: &FakeGateway, n: usize) {
    let tool_call_reply = |fake: &FakeGateway| {
        fake.tool_call(
            models::DEFAULT,
            "call_1",
            "add",
            &serde_json::json!({"a": 2, "b": 3}),
        );
    };
    tool_call_reply(fake);
    if n == 2 {
        tool_call_reply(fake);
    }
    fake.chat_completion(models::DEFAULT, "5");
    if n == 5 {
        fake.chat_completion(models::DEFAULT, "5");
    }
}

#[tokio::test]
async fn crash_at_every_step_resumes_identically() {
    // Reference: one uninterrupted attempt.
    let reference_env = setup(&[&COUNTER]).await;
    script_happy(&reference_env.fake);
    let reference_run = durable::start(&reference_env.state, "counter", "add 2 and 3")
        .await
        .expect("start reference");
    drive_to_end(&reference_env.state, reference_run).await;
    let reference = transcript_rows(&reference_env.db, reference_run).await;
    let reference_requests = reference_env.fake.requests().len();
    let k = reference_env.state.durable.persist_count();
    // The reference flow's persist rhythm, in order (one attempt per step
    // now; persists 2/3/5 are the step-end handoff persists):
    //   1 pre-call t0, 2 post-response t0, 3 post-tool-result,
    //   4 pre-call t1, 5 post-response t1, 6 done-path.
    // `script_crash` below maps crash positions onto re-issued model calls
    // in terms of these exact boundaries, so pin the count: if rig's commit
    // rhythm ever changes, the mapping must be revisited with it.
    assert_eq!(k, 6, "reference persist rhythm changed");

    for n in 1..=k {
        let env = setup_with(&[&COUNTER], Duration::from_millis(1)).await;
        script_crash(&env.fake, n);
        env.state.durable.fail_after_persist(n);
        let run = durable::start(&env.state, "counter", "add 2 and 3")
            .await
            .expect("start");

        let mut attempts = 0;
        loop {
            attempts += 1;
            assert!(
                attempts <= 20,
                "run did not complete within 20 attempts (crash at persist {n})"
            );
            // The injected failure leaves the lease held (simulated process
            // death); the 1ms takeover window lets the next attempt re-claim.
            tokio::time::sleep(Duration::from_millis(2)).await;
            let result = drive(&env.state, run).await;
            if result.is_ok() {
                let status = status_of(&env.db, run).await;
                if status == RunStatus::Succeeded {
                    break;
                }
                assert!(
                    status == RunStatus::Running || status == RunStatus::Queued,
                    "crash-at-{n} left status {status:?}"
                );
            }
            // Err = injected failure surfaced (or a retryable); keep going.
        }

        let rows = transcript_rows(&env.db, run).await;
        assert_eq!(
            rows, reference,
            "crash at persist {n}: transcript must equal the uninterrupted run's"
        );
        assert!(
            env.fake.requests().len() >= reference_requests,
            "crash at persist {n}: model was re-called at least the reference number of times"
        );
    }
}

// ---------------------------------------------------------------------------
// 3. Two concurrent workers, one run: no duplicated transcript
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_workers_one_run_no_duplicate_transcript() {
    // Reference for transcript comparison.
    let reference_env = setup(&[&COUNTER]).await;
    script_happy(&reference_env.fake);
    let reference_run = durable::start(&reference_env.state, "counter", "add 2 and 3")
        .await
        .expect("start reference");
    drive_to_end(&reference_env.state, reference_run).await;
    let reference = transcript_rows(&reference_env.db, reference_run).await;

    let env = setup_with(&[&COUNTER], Duration::from_secs(1)).await;
    // A slow first model reply: the first worker's claim is protected by the
    // guard's heartbeat while the duplicate churns.
    env.fake.delay(Duration::from_secs(3));
    env.fake.tool_call(
        models::DEFAULT,
        "call_1",
        "add",
        &serde_json::json!({"a": 2, "b": 3}),
    );
    env.fake.chat_completion(models::DEFAULT, "5");
    let run = durable::start(&env.state, "counter", "add 2 and 3")
        .await
        .expect("start");

    // The one sanctioned raw-SQL jobs INSERT in the repo: a test fixture
    // simulating an ops mistake (a duplicate job row for the same run).
    // With the deduplicating next-step enqueue, the duplicate now
    // CONVERGES instead of churning: each handoff reuses an unlocked row
    // for the run, so the duplicate becomes the next carrier and the
    // steady-state invariant (at most one UNLOCKED row) holds throughout.
    sqlx::query(
        "INSERT INTO jobs (job_id, name, payload, priority, run_at, created_at, context)
         VALUES ($1, $2, $3, 0, NOW(), NOW(), 'duplicate-fixture')",
    )
    .bind(uuid::Uuid::new_v4())
    .bind(AdvanceRunJob::NAME)
    .bind(serde_json::json!({ "run_id": run.0 }))
    .execute(&env.db)
    .await
    .expect("insert duplicate job row");

    let (worker_a, token_a) = spawn_worker(&env.state, Duration::from_millis(10)).await;
    let (worker_b, token_b) = spawn_worker(&env.state, Duration::from_millis(10)).await;

    // While the run progresses, poll the dedup invariant: at most one
    // UNLOCKED AdvanceRunJob row for the run at any time (the executing
    // row is locked by cja and excluded). The watch starts at the FIRST
    // claim — the fixture itself is two unlocked rows before any worker
    // claims one, and the claim is where convergence begins. An assert
    // inside the watcher surfaces through the join below.
    wait_until(|| async { (unlocked_jobs_for(&env.db, run).await <= 1).then_some(()) }).await;
    let watch_db = env.db.clone();
    let watch_run = run;
    let watch = tokio::spawn(async move {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            let unlocked = unlocked_jobs_for(&watch_db, watch_run).await;
            assert!(
                unlocked <= 1,
                "at most one unlocked AdvanceRunJob row per run: {unlocked}"
            );
            if status_of(&watch_db, watch_run).await == RunStatus::Succeeded {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });

    let done = tokio::time::timeout(Duration::from_secs(30), async {
        wait_until(|| async {
            let status = status_of(&env.db, run).await;
            (status == RunStatus::Succeeded).then_some(status)
        })
        .await;
    })
    .await;
    assert!(done.is_ok(), "run did not succeed under two workers");
    tokio::time::timeout(Duration::from_secs(30), watch)
        .await
        .expect("watcher exited")
        .expect("dedup invariant held for the whole run");

    // The duplicate converges to nothing: it is reused and deleted by a
    // handoff, or it errors (backing off 2s/4s/8s on a foreign lease) and
    // no-ops Ok on the terminal run, which cja deletes. Bounded at 30s —
    // a duplicate that errored twice backs off 8s.
    let converge_deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let remaining = jobs_for(&env.db, run).await;
        if remaining == 0 {
            break;
        }
        assert!(
            Instant::now() < converge_deadline,
            "duplicate job row did not converge ({remaining} rows remain)"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    token_a.cancel();
    token_b.cancel();
    // Explicit handle awaits: a panicked worker would hang a silent join.
    tokio::time::timeout(Duration::from_secs(10), async {
        let _ = worker_a.await;
    })
    .await
    .expect("worker a exited");
    tokio::time::timeout(Duration::from_secs(10), async {
        let _ = worker_b.await;
    })
    .await
    .expect("worker b exited");

    let rows = transcript_rows(&env.db, run).await;
    assert_eq!(rows, reference, "no duplicated or lost transcript rows");
    // (run_id, seq) is the primary key, so uniqueness is structural; the
    // equality above is the stronger claim.
}

// ---------------------------------------------------------------------------
// 2b. Unstorable content (U+0000): sanitize tool output, fail model NULs
// ---------------------------------------------------------------------------

/// A tool output containing U+0000 is sanitized to U+FFFD BEFORE it enters
/// the run: the run succeeds, the stored tool-result row carries the
/// replacement, and a crash between the tool's execution and its persisted
/// result resumes to an IDENTICAL transcript (the re-executed tool gets
/// the same sanitized output — the in-memory run and the stored transcript
/// never diverge). On the pre-fix code the persist of the NUL payload
/// failed as retryable, the tool re-executed forever, and the job
/// dead-lettered, orphaning the run.
#[tokio::test]
async fn tool_output_nul_is_sanitized_and_crash_resume_identical() {
    // Reference: one uninterrupted run.
    let reference_env = setup(&[&NUL_TOOL]).await;
    reference_env.fake.tool_call(
        models::DEFAULT,
        "call_1",
        "nul_text",
        &serde_json::json!({}),
    );
    reference_env.fake.chat_completion(models::DEFAULT, "done");
    let reference_run = durable::start(&reference_env.state, "nul_tool", "give me a nul")
        .await
        .expect("start reference");
    drive_to_end(&reference_env.state, reference_run).await;
    assert_eq!(
        status_of(&reference_env.db, reference_run).await,
        RunStatus::Succeeded
    );
    let reference = transcript_rows(&reference_env.db, reference_run).await;

    // The stored tool-result row contains U+FFFD, never a NUL escape.
    let result_json = serde_json::to_string(&reference[2].2).expect("tool result json");
    assert!(result_json.contains('\u{FFFD}'), "sanitized: {result_json}");
    assert!(
        !result_json.contains("\\u0000"),
        "no NUL escape: {result_json}"
    );

    // Crash after the tool executed but before its result persisted (the
    // persist right after `run.answer` — persist 3 of the reference
    // rhythm), then resume: the tool re-executes and the final transcript
    // is identical to the reference.
    let env = setup_with(&[&NUL_TOOL], Duration::from_millis(1)).await;
    env.fake.tool_call(
        models::DEFAULT,
        "call_1",
        "nul_text",
        &serde_json::json!({}),
    );
    env.fake.chat_completion(models::DEFAULT, "done");
    let run = durable::start(&env.state, "nul_tool", "give me a nul")
        .await
        .expect("start");
    env.state.durable.fail_after_persist(3);
    let mut attempts = 0;
    loop {
        attempts += 1;
        assert!(attempts <= 20, "crash variant did not complete");
        tokio::time::sleep(Duration::from_millis(2)).await;
        if drive(&env.state, run).await.is_ok()
            && status_of(&env.db, run).await == RunStatus::Succeeded
        {
            break;
        }
    }
    assert_eq!(
        transcript_rows(&env.db, run).await,
        reference,
        "crash-resume transcript identical to the uninterrupted run's"
    );
}

/// Model-produced content containing a U+0000 cannot be sanitized (it IS
/// the conversation): the run fails permanently with
/// `unstorable_content`, keeping the last good `run_state` and transcript;
/// the job completes (row deleted, no retry), and the tool before the
/// poisoned reply is NOT re-executed. On the pre-fix code the persist
/// failure was classified retryable: every resume re-ran the tool and
/// re-committed the same NUL until dead-letter orphaned the run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_content_nul_fails_the_run_unstorable() {
    let env = setup(&[&KEYED]).await;
    // The tool call, then the model's reply carrying a NUL in its text.
    env.fake.tool_call(
        models::DEFAULT,
        "call_1",
        "keyed_add",
        &serde_json::json!({"a": 2, "b": 3}),
    );
    env.fake.chat_completion(models::DEFAULT, "a\u{0}b");
    let run = durable::start(&env.state, "keyed", "poison me")
        .await
        .expect("start");

    let (worker, token) = spawn_worker(&env.state, Duration::from_millis(10)).await;
    let max_error_count = wait_terminal_and_row_gone(&env.db, run, RunStatus::Failed).await;
    token.cancel();
    tokio::time::timeout(Duration::from_secs(10), async {
        let _ = worker.await;
    })
    .await
    .expect("worker exited");

    assert_eq!(
        max_error_count, 0,
        "no retry was ever scheduled for unstorable content"
    );

    let view = view_of(&env.db, run).await;
    assert_eq!(view.status, RunStatus::Failed);
    assert_eq!(view.fail_reason, Some(FailReason::UnstorableContent));
    assert_eq!(
        jobs_for(&env.db, run).await,
        0,
        "job completed, not retried"
    );
    assert_eq!(
        env.fake.requests().len(),
        2,
        "the poisoned reply was never re-requested"
    );
    assert_eq!(
        keys_for(run).len(),
        1,
        "the tool executed exactly once — never re-executed"
    );

    // Only the rows written before the failure: user prompt, assistant
    // tool call, user tool result — and none contains a NUL escape.
    let rows = transcript_rows(&env.db, run).await;
    assert_eq!(
        rows.len(),
        3,
        "no writes after the unstorable one: {rows:?}"
    );
    let roles: Vec<_> = rows.iter().map(|(_, role, _)| role.as_str()).collect();
    assert_eq!(roles, ["user", "assistant", "user"]);
    for (_, _, message) in &rows {
        let text = serde_json::to_string(message).unwrap_or_default();
        assert!(!text.contains("\\u0000"), "no NUL stored: {text}");
    }
}

// ---------------------------------------------------------------------------
// 4. Ask suspends; answer resumes as a tool result
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ask_suspends_and_answer_resumes_as_tool_result() {
    let env = setup(&[&COUNTER]).await;
    env.fake.tool_call(
        models::DEFAULT,
        "call_ask",
        "ask",
        &serde_json::json!({"question": "should I continue?"}),
    );
    env.fake.chat_completion(models::DEFAULT, "ok");

    let run = durable::start(&env.state, "counter", "go")
        .await
        .expect("start");

    // Drive via a real job worker so the job row's lifecycle is real: only
    // this path can honestly assert a waiting run holds no worker and no job.
    let (worker, token) = spawn_worker(&env.state, Duration::from_millis(10)).await;
    let max_error_count = wait_terminal_and_row_gone(&env.db, run, RunStatus::Waiting).await;
    token.cancel();
    tokio::time::timeout(Duration::from_secs(10), async {
        let _ = worker.await;
    })
    .await
    .expect("worker exited");

    assert_eq!(
        max_error_count, 0,
        "no retry was ever scheduled while suspending for an answer"
    );

    let view = view_of(&env.db, run).await;
    assert_eq!(
        view.pending_ask,
        Some(PendingAsk {
            call_id: "call_ask".to_owned(),
            question: "should I continue?".to_owned(),
        })
    );
    assert_eq!(
        locked_by_of(&env.db, run).await,
        None,
        "a waiting run holds no lease"
    );
    assert_eq!(
        jobs_for(&env.db, run).await,
        0,
        "a waiting run holds no job"
    );

    // The last committed assistant message carries the ask tool call.
    let rows = transcript_rows(&env.db, run).await;
    let last_assistant = rows
        .iter()
        .rev()
        .find(|(_, role, _)| role == "assistant")
        .expect("assistant message with the ask call");
    assert!(
        serde_json::to_string(&last_assistant.2)
            .expect("assistant json")
            .contains("call_ask"),
        "assistant message carries the ask call id"
    );

    durable::answer(&env.state, run, "yes")
        .await
        .expect("answer");
    assert_eq!(status_of(&env.db, run).await, RunStatus::Running);
    assert_eq!(drive_to_end(&env.state, run).await, RunStatus::Succeeded);

    // The message after the ask assistant message is a `user` message whose
    // content is the tool result for that call id.
    let rows = transcript_rows(&env.db, run).await;
    let ask_pos = rows
        .iter()
        .position(|(_, role, msg)| {
            role == "assistant"
                && serde_json::to_string(msg)
                    .unwrap_or_default()
                    .contains("call_ask")
        })
        .expect("ask assistant message");
    let result_msg = &rows[ask_pos + 1];
    assert_eq!(result_msg.1, "user");
    let call_json = serde_json::to_string(&result_msg.2["content"][0]["call"])
        .expect("tool result call id json");
    assert!(
        call_json.contains("call_ask"),
        "tool result answers the ask call: {call_json}"
    );
    let answer_text =
        serde_json::to_string(&result_msg.2["content"][0]["content"]).unwrap_or_default();
    assert!(
        answer_text.contains("yes"),
        "answer text in result: {answer_text}"
    );
}

// ---------------------------------------------------------------------------
// 5. Answer requires waiting
// ---------------------------------------------------------------------------

#[tokio::test]
async fn answer_requires_waiting() {
    let env = setup(&[&COUNTER, &TINY_TOKENS]).await;

    let queued = durable::start(&env.state, "counter", "x")
        .await
        .expect("start queued");
    let err = durable::answer(&env.state, queued, "no")
        .await
        .expect_err("queued is not waiting");
    assert!(matches!(err, RunError::NotWaiting(_, RunStatus::Queued)));

    // Suspend a run, then race two answers: exactly one Ok.
    let suspended = durable::start(&env.state, "counter", "y")
        .await
        .expect("start suspended");
    env.fake.tool_call(
        models::DEFAULT,
        "c1",
        "ask",
        &serde_json::json!({"question": "q"}),
    );
    env.fake.chat_completion(models::DEFAULT, "done");
    drive_until_waiting(&env.state, suspended).await;
    assert_eq!(status_of(&env.db, suspended).await, RunStatus::Waiting);

    let state_a = env.state.clone();
    let state_b = env.state.clone();
    let a = durable::answer(&state_a, suspended, "first");
    let b = durable::answer(&state_b, suspended, "second");
    let (a, b) = tokio::join!(a, b);
    let oks = [a.is_ok(), b.is_ok()].iter().filter(|x| **x).count();
    assert_eq!(oks, 1, "exactly one answer wins");
    let loser = if a.is_ok() { b } else { a };
    assert!(matches!(loser, Err(RunError::NotWaiting(..))));
    // Drive the winner to completion so its scripted reply is consumed and
    // the queue is clean for the next part.
    drive_to_end(&env.state, suspended).await;

    // Cancel a waiting run, then answer: NotWaiting.
    let cancelled = durable::start(&env.state, "counter", "z")
        .await
        .expect("start cancelled");
    env.fake.tool_call(
        models::DEFAULT,
        "c2",
        "ask",
        &serde_json::json!({"question": "q"}),
    );
    drive_until_waiting(&env.state, cancelled).await;
    durable::cancel(&env.state, cancelled)
        .await
        .expect("cancel waiting");
    let err = durable::answer(&env.state, cancelled, "no")
        .await
        .expect_err("cancelled run is not waiting");
    assert!(matches!(err, RunError::NotWaiting(_, RunStatus::Cancelled)));
}

// ---------------------------------------------------------------------------
// 6. Cancel paths
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cancel_paths() {
    let env = setup(&[&COUNTER, &TINY_TOKENS]).await;

    // queued -> cancelled; the job later no-ops (no model call).
    let queued = durable::start(&env.state, "counter", "x")
        .await
        .expect("start");
    durable::cancel(&env.state, queued)
        .await
        .expect("cancel queued");
    assert_eq!(status_of(&env.db, queued).await, RunStatus::Cancelled);
    assert_eq!(
        view_of(&env.db, queued).await.error.as_deref(),
        Some("cancelled by request"),
        "a direct cancel writes the same error text as the worker paths"
    );
    drive(&env.state, queued).await.expect("job no-ops Ok");
    assert_eq!(
        status_of(&env.db, queued).await,
        RunStatus::Cancelled,
        "run untouched"
    );

    // waiting -> cancelled, both pending columns cleared; answer then fails.
    let waiting = durable::start(&env.state, "counter", "y")
        .await
        .expect("start");
    env.fake.tool_call(
        models::DEFAULT,
        "c1",
        "ask",
        &serde_json::json!({"question": "q?"}),
    );
    drive_until_waiting(&env.state, waiting).await;
    durable::cancel(&env.state, waiting)
        .await
        .expect("cancel waiting");
    assert_eq!(status_of(&env.db, waiting).await, RunStatus::Cancelled);
    let (call_id, question): (Option<String>, Option<String>) =
        sqlx::query_as("SELECT pending_call_id, pending_question FROM agent_runs WHERE id = $1")
            .bind(waiting.0)
            .fetch_one(&env.db)
            .await
            .expect("row");
    assert_eq!(call_id, None, "pending_call_id cleared");
    assert_eq!(question, None, "pending_question cleared");
    assert_eq!(
        view_of(&env.db, waiting).await.error.as_deref(),
        Some("cancelled by request"),
        "a direct cancel writes the same error text as the worker paths"
    );
    assert!(matches!(
        durable::answer(&env.state, waiting, "no").await,
        Err(RunError::NotWaiting(..))
    ));

    // running with a live lease: flagged; owner marks cancelled at the next
    // boundary, transcript preserved.
    let live = durable::start(&env.state, "counter", "z")
        .await
        .expect("start");
    // Under the 5s request timeout, over a heartbeat period: the cancel
    // lands while the reply is genuinely in flight.
    env.fake.delay(Duration::from_secs(3));
    env.fake.chat_completion(models::DEFAULT, "late");
    let state = env.state.clone();
    let live_run = live;
    let driver = tokio::spawn(async move { drive(&state, live_run).await });
    // One request came from the `waiting` part; the live run's model call is
    // the second.
    wait_until(|| async { (env.fake.requests().len() == 2).then_some(()) }).await;
    durable::cancel(&env.state, live)
        .await
        .expect("request cancel");
    tokio::time::timeout(Duration::from_secs(15), driver)
        .await
        .expect("driver returned")
        .expect("join")
        .expect("job completes Ok after cancel");
    assert_eq!(status_of(&env.db, live).await, RunStatus::Cancelled);
    assert!(
        !transcript_rows(&env.db, live).await.is_empty(),
        "transcript preserved on cancel"
    );

    // running with a dead lease and no job: cancelled directly.
    let orphan = durable::start(&env.state, "counter", "o")
        .await
        .expect("start orphan");
    sqlx::query("DELETE FROM jobs WHERE name = 'AdvanceRunJob' AND payload->>'run_id' = $1")
        .bind(orphan.0.to_string())
        .execute(&env.db)
        .await
        .expect("delete job");
    sqlx::query(
        "UPDATE agent_runs SET status = 'running', locked_by = 'dead-worker', \
         locked_at = NOW() - interval '1 hour' WHERE id = $1",
    )
    .bind(orphan.0)
    .execute(&env.db)
    .await
    .expect("fake dead lease");
    durable::cancel(&env.state, orphan)
        .await
        .expect("cancel orphan");
    assert_eq!(status_of(&env.db, orphan).await, RunStatus::Cancelled);
    assert_eq!(
        view_of(&env.db, orphan).await.error.as_deref(),
        Some("cancelled by request"),
        "a direct cancel writes the same error text as the worker paths"
    );

    // Idempotent + terminal refusals + missing.
    durable::cancel(&env.state, orphan)
        .await
        .expect("already cancelled is Ok");
    let done = durable::start(&env.state, "counter", "d")
        .await
        .expect("start done");
    env.fake.chat_completion(models::DEFAULT, "done");
    drive_to_end(&env.state, done).await;
    assert!(matches!(
        durable::cancel(&env.state, done).await,
        Err(RunError::InvalidTransition { .. })
    ));
    let failed_env_run = durable::start(&env.state, "tiny_tokens", "f")
        .await
        .expect("start failed");
    env.fake.chat_completion(models::DEFAULT, "hi");
    drive(&env.state, failed_env_run)
        .await
        .expect("fail on budget");
    assert_eq!(status_of(&env.db, failed_env_run).await, RunStatus::Failed);
    assert!(matches!(
        durable::cancel(&env.state, failed_env_run).await,
        Err(RunError::InvalidTransition { .. })
    ));
    assert!(matches!(
        durable::cancel(&env.state, RunId(uuid::Uuid::new_v4())).await,
        Err(RunError::NotFound(_))
    ));
}

// ---------------------------------------------------------------------------
// 6b. Cancel during an in-flight ask reply (operator review round 3, item 3)
// ---------------------------------------------------------------------------

/// A `cancel()` that lands while the ask-returning model reply is in
/// flight must not be lost: the run ends `cancelled` (never parked in
/// `waiting` behind the question), both pending columns are NULL, the
/// transcript is kept, and no job remains. The review's requested
/// end-to-end scenario: usually the cancel is caught by the post-response
/// persist's `cancel_requested` RETURNING (one step earlier — the same
/// user-visible contract); the narrow window between that persist and the
/// suspension write is pinned deterministically by the in-module
/// `set_waiting_with_cancel_requested_finishes_cancelled` test.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_during_in_flight_ask_reply_cancels_the_run() {
    let env = setup(&[&COUNTER]).await;
    env.fake.delay(Duration::from_secs(3));
    env.fake.tool_call(
        models::DEFAULT,
        "call_ask",
        "ask",
        &serde_json::json!({"question": "continue?"}),
    );
    env.fake.chat_completion(models::DEFAULT, "never reached");
    let run = durable::start(&env.state, "counter", "go")
        .await
        .expect("start");

    // A real worker, but with a reclaim window comfortably larger than the
    // 3s in-flight reply: the shared `spawn_worker` helper's 1s reclaim
    // would re-claim (and charge) the job while its handler is legitimately
    // parked on the delayed reply.
    let token = CancellationToken::new();
    let worker = tokio::spawn(job_worker(
        env.state.clone(),
        Jobs,
        Duration::from_millis(10),
        20,
        token.clone(),
        JobWorkerConfig {
            heartbeat_interval: Duration::from_millis(100),
            reclaim_window: Duration::from_secs(10),
            shutdown_drain_timeout: Duration::from_secs(2),
            idle_poll_gate: None,
            type_concurrency: cja::jobs::ConcurrencyTracker::isolated(),
        },
    ));
    wait_until(|| async { (env.fake.requests().len() == 1).then_some(()) }).await;
    durable::cancel(&env.state, run)
        .await
        .expect("cancel while the ask reply is in flight returns Ok");
    let max_error_count = wait_terminal_and_row_gone(&env.db, run, RunStatus::Cancelled).await;
    token.cancel();
    tokio::time::timeout(Duration::from_secs(10), async {
        let _ = worker.await;
    })
    .await
    .expect("worker exited");

    assert_eq!(
        max_error_count, 0,
        "no retry was ever scheduled for the cancelled run"
    );

    let view = view_of(&env.db, run).await;
    assert_eq!(view.status, RunStatus::Cancelled);
    assert_eq!(view.error.as_deref(), Some("cancelled by request"));
    assert_eq!(view.pending_ask, None, "pending columns cleared");
    assert_eq!(jobs_for(&env.db, run).await, 0, "no job remains");
    // The transcript keeps everything committed before the cancel: rig
    // exposes the reply's assistant message to `messages()` only at the
    // next `next_step`, so the post-response persist boundary — where this
    // cancel is caught — has exactly the pre-call projection. The turn and
    // token counters DO carry the reply (it was processed), and the
    // suspended-ask columns stay empty: the run never parked.
    assert_eq!(view.turns, 1, "the reply was processed before cancelling");
    let rows = transcript_rows(&env.db, run).await;
    assert_eq!(rows.len(), 1, "committed transcript kept: {rows:?}");
    assert_eq!(rows[0].1, "user");
}

// ---------------------------------------------------------------------------
// 7. Limits
// ---------------------------------------------------------------------------

#[tokio::test]
async fn turn_budget_fails_the_run() {
    let env = setup(&[&TWO_TURNS]).await;
    // The model keeps calling tools; the third model call exceeds the budget.
    for _ in 0..2 {
        env.fake.tool_call(
            models::DEFAULT,
            "c",
            "add",
            &serde_json::json!({"a": 1, "b": 1}),
        );
    }

    let run = durable::start(&env.state, "two_turns", "x")
        .await
        .expect("start");
    // The turn budget is enforced by `next_step()` at attempt start, so
    // the run fails on a later attempt's claim — still exactly two model
    // requests.
    assert_eq!(drive_to_end(&env.state, run).await, RunStatus::Failed);

    let view = view_of(&env.db, run).await;
    assert_eq!(view.status, RunStatus::Failed);
    assert_eq!(view.fail_reason, Some(FailReason::TurnBudget));
    assert!(
        !transcript_rows(&env.db, run).await.is_empty(),
        "transcript preserved"
    );
}

#[tokio::test]
async fn token_budget_fails_the_run() {
    let env = setup(&[&TINY_TOKENS]).await;
    env.fake.chat_completion(models::DEFAULT, "hello");

    let run = durable::start(&env.state, "tiny_tokens", "x")
        .await
        .expect("start");
    drive(&env.state, run).await.expect("job completes Ok");

    let view = view_of(&env.db, run).await;
    assert_eq!(view.status, RunStatus::Failed);
    assert_eq!(view.fail_reason, Some(FailReason::TokenBudget));
    assert!(
        !transcript_rows(&env.db, run).await.is_empty(),
        "transcript preserved"
    );
}

// ---------------------------------------------------------------------------
// 8. Failure classification
// ---------------------------------------------------------------------------

#[tokio::test]
async fn retryable_gateway_errors_fail_the_attempt_not_the_run() {
    // 429: job attempt errors (retryable), lease released, run not failed.
    let env = setup(&[&COUNTER]).await;
    env.fake.status(429, r#"{"type":"rate_limit_exceeded"}"#);
    let run = durable::start(&env.state, "counter", "x")
        .await
        .expect("start");
    let result = drive(&env.state, run).await;
    assert!(result.is_err(), "429 is retryable: the attempt errors");
    assert_eq!(locked_by_of(&env.db, run).await, None, "lease released");
    assert_eq!(
        status_of(&env.db, run).await,
        RunStatus::Running,
        "not failed"
    );
}

#[tokio::test]
async fn budget_exceeded_fails_the_run_immediately() {
    let env = setup(&[&COUNTER]).await;
    env.fake.status(402, r#"{"type":"policy_budget_exceeded"}"#);
    let run = durable::start(&env.state, "counter", "x")
        .await
        .expect("start");
    drive(&env.state, run)
        .await
        .expect("job completes Ok: no retry storm");

    let view = view_of(&env.db, run).await;
    assert_eq!(view.status, RunStatus::Failed);
    assert_eq!(view.fail_reason, Some(FailReason::Gateway));
    assert_eq!(
        env.fake.requests().len(),
        1,
        "exactly one transport attempt"
    );
}

#[tokio::test]
async fn connect_failure_is_retryable_with_lease_released() {
    let dialer = cja_llm::testing::CountingDialer::refusing();
    let env = setup_full(&[&COUNTER], Duration::from_secs(90), |config| {
        *config = config.clone().dialer(dialer.clone());
    })
    .await;
    let run = durable::start(&env.state, "counter", "x")
        .await
        .expect("start");
    let result = drive(&env.state, run).await;
    assert!(result.is_err(), "connection failure is retryable");
    assert!(dialer.dials() >= 1);
    assert_eq!(locked_by_of(&env.db, run).await, None, "lease released");
    assert_eq!(status_of(&env.db, run).await, RunStatus::Running);
}

#[tokio::test]
async fn identity_rejection_fails_the_run_with_gateway_reason() {
    let env = setup(&[&COUNTER]).await;
    env.fake.status(
        403,
        r#"{"error":"forbidden: caller identity could not be determined"}"#,
    );
    let run = durable::start(&env.state, "counter", "x")
        .await
        .expect("start");
    drive(&env.state, run).await.expect("job completes Ok");

    let view = view_of(&env.db, run).await;
    assert_eq!(view.status, RunStatus::Failed);
    assert_eq!(view.fail_reason, Some(FailReason::Gateway));
    let error = view.error.unwrap_or_default();
    assert!(error.contains("identity"), "identity detail: {error}");
}

// ---------------------------------------------------------------------------
// 8b. Gateway Timeout fails the run (no retry — double-billing guard)
// ---------------------------------------------------------------------------

/// A gateway request that outlives `request_timeout` is classified
/// `Error::Timeout`, which is deliberately NON-retryable (the attempt may
/// have been billed upstream; re-calling would double-bill and fork the
/// transcript): the run fails immediately with the gateway reason and its
/// detail, the job completes (row deleted, exactly one request), and no
/// retry ever re-issues the call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_timeout_fails_the_run_without_retry() {
    let env = setup_full(&[&COUNTER], Duration::from_secs(90), |config| {
        *config = config
            .clone()
            .request_timeout(Duration::from_millis(300))
            .retries(RetryPolicy {
                max_attempts: 1,
                initial_backoff: Duration::from_millis(10),
                ..RetryPolicy::default()
            });
    })
    .await;
    // The reply would land at 2s — far past the 300ms request timeout.
    env.fake.delay(Duration::from_secs(2));
    env.fake.chat_completion(models::DEFAULT, "too late");
    let run = durable::start(&env.state, "counter", "x")
        .await
        .expect("start");

    let (worker, token) = spawn_worker(&env.state, Duration::from_millis(10)).await;
    let max_error_count = wait_terminal_and_row_gone(&env.db, run, RunStatus::Failed).await;
    token.cancel();
    tokio::time::timeout(Duration::from_secs(10), async {
        let _ = worker.await;
    })
    .await
    .expect("worker exited");

    assert_eq!(
        max_error_count, 0,
        "no retry was ever scheduled after the gateway timeout"
    );

    let view = view_of(&env.db, run).await;
    assert_eq!(view.status, RunStatus::Failed);
    assert_eq!(view.fail_reason, Some(FailReason::Gateway));
    assert!(
        view.error.as_deref().unwrap_or("").contains("timed out"),
        "the timeout detail is stored: {:?}",
        view.error
    );
    assert_eq!(jobs_for(&env.db, run).await, 0, "job row gone: no retry");
    assert_eq!(
        env.fake.requests().len(),
        1,
        "the call was issued exactly once — never re-issued"
    );
    assert!(
        !transcript_rows(&env.db, run).await.is_empty(),
        "transcript kept"
    );
}

// ---------------------------------------------------------------------------
// 9. Retryable error and shutdown release the lease (the regression test)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn retryable_error_releases_lease_and_retry_completes() {
    let env = setup_with(&[&COUNTER], Duration::from_secs(30)).await;
    // 503 past the transport's internal retries (max_attempts: 1).
    env.fake.status(503, r#"{"error":"upstream down"}"#);
    let run = durable::start(&env.state, "counter", "x")
        .await
        .expect("start");

    let result = drive(&env.state, run).await;
    assert!(result.is_err(), "503 is retryable");
    assert_eq!(
        locked_by_of(&env.db, run).await,
        None,
        "lease released before the Err return"
    );

    // Immediately (no sleep): a fresh attempt with a now-working fake.
    env.fake.tool_call(
        models::DEFAULT,
        "call_1",
        "add",
        &serde_json::json!({"a": 2, "b": 3}),
    );
    env.fake.chat_completion(models::DEFAULT, "5");
    assert_eq!(drive_to_end(&env.state, run).await, RunStatus::Succeeded);
}

#[tokio::test]
async fn shutdown_mid_model_call_aborts_promptly_and_releases_lease() {
    let env = setup_with(&[&COUNTER], Duration::from_secs(30)).await;
    env.fake.delay(Duration::from_secs(5));
    env.fake.chat_completion(models::DEFAULT, "5");
    let run = durable::start(&env.state, "counter", "x")
        .await
        .expect("start");

    // Drive with a token we cancel once the request is in flight.
    let token = CancellationToken::new();
    let state = env.state.clone();
    let run_for_task = run;
    let task = {
        let token = token.clone();
        tokio::spawn(async move {
            AdvanceRunJob {
                run_id: run_for_task.0,
            }
            .run_with_cancellation(state, token, cja::jobs::ConcurrencySlot::untracked())
            .await
        })
    };
    wait_until(|| async { (env.fake.requests().len() == 1).then_some(()) }).await;

    let started = Instant::now();
    token.cancel();
    let result = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("attempt returned")
        .expect("join");
    let elapsed = started.elapsed();
    assert!(result.is_err(), "shutdown mid-step errors the attempt");
    assert!(
        elapsed < Duration::from_secs(3),
        "guard's shutdown arm fired mid-call, not at a loop boundary ({elapsed:?})"
    );
    assert_eq!(locked_by_of(&env.db, run).await, None, "lease released");

    // A fresh attempt with a fresh token completes the run.
    drive_to_end(&env.state, run).await;
    assert_eq!(status_of(&env.db, run).await, RunStatus::Succeeded);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_through_real_worker_releases_lease_and_job_survives() {
    let env = setup_with(&[&COUNTER], Duration::from_secs(30)).await;
    env.fake.delay(Duration::from_secs(5));
    env.fake.tool_call(
        models::DEFAULT,
        "call_1",
        "add",
        &serde_json::json!({"a": 2, "b": 3}),
    );
    env.fake.chat_completion(models::DEFAULT, "5");
    let run = durable::start(&env.state, "counter", "x")
        .await
        .expect("start");

    // shutdown_drain_timeout: the cja default 2s, so the handler's bounded
    // (1s) release lands inside the drain.
    let token = CancellationToken::new();
    let worker = tokio::spawn(job_worker(
        env.state.clone(),
        Jobs,
        Duration::from_millis(10),
        20,
        token.clone(),
        JobWorkerConfig {
            heartbeat_interval: Duration::from_millis(50),
            reclaim_window: Duration::from_millis(150),
            shutdown_drain_timeout: Duration::from_secs(2),
            idle_poll_gate: None,
            type_concurrency: cja::jobs::ConcurrencyTracker::isolated(),
        },
    ));

    wait_until(|| async { (env.fake.requests().len() == 1).then_some(()) }).await;
    token.cancel();
    tokio::time::timeout(Duration::from_secs(10), async {
        let _ = worker.await;
    })
    .await
    .expect("worker exited");

    assert_eq!(
        locked_by_of(&env.db, run).await,
        None,
        "the handler returned Err inside the drain; the lease was released"
    );
    assert_eq!(
        jobs_for(&env.db, run).await,
        1,
        "the job row survives shutdown (released uncharged, not deleted)"
    );
    // The handler's shutdown arm is a `JobYield`: the row must be uncharged
    // and immediately claimable, not backed off.
    let (error_count, due): (i32, bool) = sqlx::query_as(
        "SELECT error_count, run_at <= NOW() FROM jobs
         WHERE name = 'AdvanceRunJob' AND payload->>'run_id' = $1",
    )
    .bind(run.0.to_string())
    .fetch_one(&env.db)
    .await
    .expect("job row");
    assert_eq!(
        (error_count, due),
        (0, true),
        "shutdown yield must leave error_count at 0 and run_at in the past"
    );

    // A fresh worker with a fresh token completes the run without any
    // takeover-scale wait.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = status_of(&env.db, run).await;
        if status == RunStatus::Succeeded {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "run did not complete after shutdown"
        );
        // The yield leaves the row claimable at once (run_at in the past,
        // error_count 0), so drive the attempt directly to keep the test
        // fast, exactly like a post-deploy worker does.
        let _ = drive(&env.state, run).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The retained progress-separated requeue path: an early tool answer in a
/// batch persisted WITH progress, then a shutdown mid-tool on a LATER
/// call in the same batch. `retry_or_requeue` must hand the run to a
/// fresh job row (`agent-run:<kind>` context — distinct from the step
/// handoff's `agent-run-step:<kind>`) instead of erroring, so the
/// shutdown cost is one released row, not a charged failure. On resume,
/// `call_1`'s persisted answer is NOT re-executed; the unanswered `call_2`
/// re-executes (the at-least-once boundary).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mid_batch_shutdown_requeues_on_a_fresh_job_row() {
    let env = setup(&[&STALLS_KIND]).await;
    // One reply with TWO calls — a fast keyed_add then a stalling
    // stall_add — then the final completion.
    let c1 = serde_json::json!({"a": 1, "b": 2});
    let c2 = serde_json::json!({"a": 3, "b": 4});
    env.fake.tool_calls(
        models::DEFAULT,
        &[("call_1", "keyed_add", &c1), ("call_2", "stall_add", &c2)],
    );
    env.fake.chat_completion(models::DEFAULT, "done");

    let run = durable::start(&env.state, "stalls", "two calls")
        .await
        .expect("start");
    drive(&env.state, run)
        .await
        .expect("t0 model step (handoff)");
    // Delete the row cja would have deleted after the previous attempt's
    // Ok — without this the dedup would reuse the never-deleted start row
    // and the requeue below would insert nothing (masking the fresh-row
    // behavior under test).
    delete_jobs_for(&env.db, run).await;

    let token = CancellationToken::new();
    let state = env.state.clone();
    let task = {
        let token = token.clone();
        tokio::spawn(async move {
            AdvanceRunJob { run_id: run.0 }
                .run_with_cancellation(state, token, cja::jobs::ConcurrencySlot::untracked())
                .await
        })
    };
    // call_1 has executed AND its answer persisted (that persist is the
    // progress); call_2 is stalling inside the tool future.
    wait_until(|| async { (stalls_for(run) >= 1).then_some(()) }).await;
    token.cancel();
    let result = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("attempt returned")
        .expect("join");
    assert!(
        result.is_ok(),
        "the mid-step shutdown was consumed by retry_or_requeue's requeue: {result:?}"
    );

    assert_eq!(jobs_for(&env.db, run).await, 1, "exactly the fresh row");
    let context: String = sqlx::query_scalar(
        "SELECT context FROM jobs \
         WHERE name = 'AdvanceRunJob' AND payload->>'run_id' = $1",
    )
    .bind(run.0.to_string())
    .fetch_one(&env.db)
    .await
    .expect("fresh row");
    assert_eq!(
        context, "agent-run:stalls",
        "the progress requeue's context, distinct from agent-run-step:%"
    );
    assert_eq!(
        locked_by_of(&env.db, run).await,
        None,
        "the run lease was released"
    );

    // Mid-batch progress state: rig commits the batch's user message only
    // when every call is answered, so call_1's answer lives in run_state
    // alone — exactly the shape the resume must pick up.
    let roles: Vec<String> = transcript_rows(&env.db, run)
        .await
        .iter()
        .map(|(_, role, _)| role.clone())
        .collect();
    assert_eq!(roles, ["user", "assistant"]);
    let run_state_text: String =
        sqlx::query_scalar("SELECT run_state::text FROM agent_runs WHERE id = $1")
            .bind(run.0)
            .fetch_one(&env.db)
            .await
            .expect("run_state");
    assert!(
        run_state_text.contains("call_1"),
        "call_1's persisted answer lives in run_state"
    );

    // Resume: the run completes; call_1 is NOT re-executed, call_2 IS.
    assert_eq!(drive_to_end(&env.state, run).await, RunStatus::Succeeded);
    assert_eq!(
        keys_for(run).len(),
        1,
        "call_1's answer was persisted — no re-execution"
    );
    assert_eq!(
        stalls_for(run),
        2,
        "call_2 re-executed across the resume (the at-least-once boundary)"
    );
}

// ---------------------------------------------------------------------------
// 9b. Retry-budget accounting (operator review round 3, item 1)
// ---------------------------------------------------------------------------

/// Errors separated by persisted progress must never add up on the run's
/// only job row. With one step per attempt, every 503 here hits a
/// ZERO-progress attempt (the pre-call checkpoint is not progress) on a
/// row the previous step's handoff already made fresh (`error_count = 0`,
/// pulled forward). Only consecutive failures on one row may escalate, so
/// no row ever carries `error_count > 1`.
/// `one_attempt_advances_exactly_one_step` exercises the handoff itself;
/// `mid_batch_shutdown_requeues_on_a_fresh_job_row` covers the
/// progress-separated requeue path (an early tool answer persisted, then a
/// retryable error later in the same batch). Driving through a real worker
/// makes `error_count` real; the test polls it after every attempt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn progress_separated_errors_requeue_on_a_fresh_job_row() {
    // Reference transcript for the identical-run assertion.
    let reference_env = setup(&[&COUNTER]).await;
    script_happy(&reference_env.fake);
    let reference_run = durable::start(&reference_env.state, "counter", "add 2 and 3")
        .await
        .expect("start reference");
    drive_to_end(&reference_env.state, reference_run).await;
    let reference = transcript_rows(&reference_env.db, reference_run).await;

    // Each model call succeeds only after one retryable failure: 503,
    // tool-call reply, 503, final completion. Each 503 hits an attempt
    // with NO completed step (only the pre-call checkpoint — not
    // progress), so it keeps the plain Err path on a row the previous
    // handoff already made fresh.
    let env = setup(&[&COUNTER]).await;
    env.fake.status(503, r#"{"error":"upstream down"}"#);
    env.fake.tool_call(
        models::DEFAULT,
        "call_1",
        "add",
        &serde_json::json!({"a": 2, "b": 3}),
    );
    env.fake.status(503, r#"{"error":"upstream down"}"#);
    env.fake.chat_completion(models::DEFAULT, "5");
    let run = durable::start(&env.state, "counter", "add 2 and 3")
        .await
        .expect("start");

    let (worker, token) = spawn_worker(&env.state, Duration::from_millis(10)).await;
    let mut max_error_count = 0;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        assert!(Instant::now() < deadline, "run did not succeed in time");
        let counts: Vec<i32> = sqlx::query_scalar(
            "SELECT error_count FROM jobs WHERE name = 'AdvanceRunJob' AND payload->>'run_id' = $1",
        )
        .bind(run.0.to_string())
        .fetch_all(&env.db)
        .await
        .expect("read job rows");
        max_error_count = max_error_count.max(counts.iter().copied().max().unwrap_or(0));
        if status_of(&env.db, run).await == RunStatus::Succeeded {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    // Wait for the row to be GONE before cancelling the worker: the
    // shutdown_drain_timeout is ZERO, so a cancel landing between the
    // terminal commit and the handler's row DELETE would leave the row
    // behind (the known DEV-2304 flake shape) and fail the final count.
    max_error_count =
        max_error_count.max(wait_terminal_and_row_gone(&env.db, run, RunStatus::Succeeded).await);
    token.cancel();
    tokio::time::timeout(Duration::from_secs(10), async {
        let _ = worker.await;
    })
    .await
    .expect("worker exited");

    assert!(
        max_error_count <= 1,
        "no job row may carry error_count > 1 when errors are separated by \
         progress (max observed: {max_error_count})"
    );
    assert_eq!(
        transcript_rows(&env.db, run).await,
        reference,
        "the run reaches the reference transcript"
    );
    assert_eq!(
        env.fake.requests().len(),
        4,
        "exactly the four scripted requests (no retry storm)"
    );
    assert_eq!(
        jobs_for(&env.db, run).await,
        0,
        "job row deleted on success"
    );
}

/// The complement: repeated failures with ZERO progress keep the plain
/// Err path, and cja's backoff charges the SAME row — consecutive
/// no-progress failures still escalate toward dead-letter.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zero_progress_failures_share_one_backing_off_row() {
    let env = setup(&[&COUNTER]).await;
    for _ in 0..5 {
        env.fake.status(503, r#"{"error":"upstream down"}"#);
    }
    let run = durable::start(&env.state, "counter", "x")
        .await
        .expect("start");

    let (worker, token) = spawn_worker(&env.state, Duration::from_millis(10)).await;
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut first_job_id: Option<uuid::Uuid> = None;
    loop {
        assert!(
            Instant::now() < deadline,
            "error_count never escalated on the same row"
        );
        let rows: Vec<(uuid::Uuid, i32)> = sqlx::query_as(
            "SELECT job_id, error_count FROM jobs WHERE name = 'AdvanceRunJob' AND payload->>'run_id' = $1",
        )
        .bind(run.0.to_string())
        .fetch_all(&env.db)
        .await
        .expect("read job rows");
        if let Some((job_id, _)) = rows.first() {
            if first_job_id.is_none() {
                first_job_id = Some(*job_id);
            }
            assert_eq!(
                rows.len(),
                1,
                "zero-progress failures never requeue: {rows:?}"
            );
            assert_eq!(Some(*job_id), first_job_id, "the same row is retried");
            if rows[0].1 >= 3 {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    token.cancel();
    tokio::time::timeout(Duration::from_secs(10), async {
        let _ = worker.await;
    })
    .await
    .expect("worker exited");

    assert_eq!(
        status_of(&env.db, run).await,
        RunStatus::Running,
        "not failed"
    );
    assert_eq!(locked_by_of(&env.db, run).await, None, "lease released");
}

// ---------------------------------------------------------------------------
// 10. Read API
// ---------------------------------------------------------------------------

#[tokio::test]
async fn read_api_and_parsing_round_trips() {
    let env = setup(&[&COUNTER]).await;
    script_happy(&env.fake);
    let run = durable::start(&env.state, "counter", "read me")
        .await
        .expect("start");
    drive_to_end(&env.state, run).await;

    let view = durable::get_run(&env.db, run).await.expect("view");
    assert!(view.created_at <= jiff::Timestamp::now());
    assert!(view.started_at.is_some());
    assert!(view.finished_at.is_some());

    let transcript = durable::transcript(&env.db, run).await.expect("transcript");
    let seqs: Vec<i64> = transcript.iter().map(|m| m.seq).collect();
    let mut sorted = seqs.clone();
    sorted.sort_unstable();
    assert_eq!(seqs, sorted, "ordered by seq");
    assert_eq!(transcript.len(), 4);

    assert!(matches!(
        durable::get_run(&env.db, RunId(uuid::Uuid::new_v4())).await,
        Err(RunError::NotFound(_))
    ));

    // FailReason round-trips every variant.
    for reason in [
        FailReason::TurnBudget,
        FailReason::TokenBudget,
        FailReason::UnknownKind,
        FailReason::CorruptState,
        FailReason::Gateway,
        FailReason::Protocol,
        FailReason::UnstorableContent,
    ] {
        let text = reason.as_str();
        assert_eq!(text.parse::<FailReason>().expect(text), reason);
    }
    for status in [
        RunStatus::Queued,
        RunStatus::Running,
        RunStatus::Waiting,
        RunStatus::Succeeded,
        RunStatus::Failed,
        RunStatus::Cancelled,
    ] {
        let text = status.as_str();
        assert_eq!(text.parse::<RunStatus>().expect(text), status);
    }
    assert!(
        "Running".parse::<RunStatus>().is_err(),
        "wrong case rejected"
    );
    assert!("nope".parse::<RunStatus>().is_err(), "unknown rejected");

    // A manually stored unknown status or fail_reason fails the read: the
    // manual FromRow's parse failure, one decoding path. The status CHECK
    // prevents this via ordinary writes, so drop it first — the case being
    // pinned is corruption / forward-version skew (a newer cja-llm wrote a
    // status this binary doesn't know).
    sqlx::query("ALTER TABLE agent_runs DROP CONSTRAINT agent_runs_status_check")
        .execute(&env.db)
        .await
        .expect("drop status check");
    sqlx::query("UPDATE agent_runs SET status = 'QUEUED' WHERE id = $1")
        .bind(run.0)
        .execute(&env.db)
        .await
        .expect("corrupt status");
    assert!(matches!(
        durable::get_run(&env.db, run).await,
        Err(RunError::Storage(_))
    ));
    sqlx::query(
        "UPDATE agent_runs SET status = 'failed', fail_reason = 'boom', finished_at = NOW() \
         WHERE id = $1",
    )
    .bind(run.0)
    .execute(&env.db)
    .await
    .expect("corrupt fail_reason");
    assert!(matches!(
        durable::get_run(&env.db, run).await,
        Err(RunError::Storage(_))
    ));
}

// ---------------------------------------------------------------------------
// 13. Stored errors are content-free
// ---------------------------------------------------------------------------

const PROMPT_SENTINEL: &str = "SENTINEL_PROMPT_9f2a";
const REPLY_SENTINEL: &str = "SENTINEL_REPLY_7c1b";

#[tokio::test]
async fn stored_errors_are_content_free() {
    // (a) turn budget with sentinels in the prompt and replies.
    let env = setup(&[&TWO_TURNS]).await;
    for _ in 0..2 {
        env.fake.tool_call(
            models::DEFAULT,
            "c",
            "add",
            &serde_json::json!({"a": 1, "b": 1}),
        );
    }
    let run = durable::start(&env.state, "two_turns", PROMPT_SENTINEL)
        .await
        .expect("start");
    drive_to_end(&env.state, run).await;
    let view = view_of(&env.db, run).await;
    assert_eq!(view.status, RunStatus::Failed);
    assert!(
        view.error
            .as_deref()
            .unwrap_or("")
            .find(PROMPT_SENTINEL)
            .is_none()
    );
    assert!(
        view.error
            .as_deref()
            .unwrap_or("")
            .find(REPLY_SENTINEL)
            .is_none()
    );

    // The stored run_state DOES contain the prompt (it must, to resume);
    // only the error/detail surfaces must be content-free.
    let state_text: String =
        sqlx::query_scalar("SELECT run_state::text FROM agent_runs WHERE id = $1")
            .bind(run.0)
            .fetch_one(&env.db)
            .await
            .expect("run_state");
    assert!(
        state_text.contains(PROMPT_SENTINEL),
        "run_state keeps the conversation"
    );

    // (b) a 402 whose body carries a sentinel.
    let env2 = setup(&[&COUNTER]).await;
    env2.fake
        .status(402, &format!("{{\"note\":\"{REPLY_SENTINEL}\"}}"));
    let run2 = durable::start(&env2.state, "counter", PROMPT_SENTINEL)
        .await
        .expect("start");
    drive(&env2.state, run2).await.expect("job Ok");
    let view2 = view_of(&env2.db, run2).await;
    assert_eq!(view2.status, RunStatus::Failed);
    let err_text = view2.error.unwrap_or_default();
    assert!(
        !err_text.contains(REPLY_SENTINEL),
        "error column: {err_text}"
    );
    assert!(
        !err_text.contains(PROMPT_SENTINEL),
        "error column: {err_text}"
    );

    // Walk the whole RunError chain: no link carries a sentinel.
    fn assert_chain_content_free(error: &(dyn std::error::Error + 'static)) {
        let mut cur: Option<&dyn std::error::Error> = Some(error);
        while let Some(e) = cur {
            let display = e.to_string();
            let debug = format!("{e:?}");
            assert!(
                !display.contains(REPLY_SENTINEL),
                "chain Display: {display}"
            );
            assert!(
                !display.contains(PROMPT_SENTINEL),
                "chain Display: {display}"
            );
            assert!(!debug.contains(REPLY_SENTINEL), "chain Debug: {debug}");
            cur = e.source();
        }
    }
    let corrupt_error = durable::answer(&env2.state, run2, "x")
        .await
        .expect_err("not waiting");
    assert_chain_content_free(&corrupt_error);
    let _ = &corrupt_error;

    // (c) corrupted run_state: the Corrupt variant renders only the serde
    // classification + position (no source that quotes the value). The
    // row was `failed` with `fail_reason = 'gateway'`; the new biconditional
    // CHECK requires clearing it on the way to `waiting`.
    sqlx::query(
        "UPDATE agent_runs SET status = 'waiting', pending_call_id = 'x', \
                 pending_question = 'y', fail_reason = NULL, run_state = '{\"format\": 999}' \
                 WHERE id = $1",
    )
    .bind(run2.0)
    .execute(&env2.db)
    .await
    .expect("corrupt run_state");
    env2.fake.chat_completion(models::DEFAULT, REPLY_SENTINEL);
    let bad = durable::answer(&env2.state, run2, "z").await;
    match bad {
        Err(err @ RunError::Corrupt(..)) => {
            let display = err.to_string();
            assert!(
                !display.contains(REPLY_SENTINEL),
                "Corrupt Display: {display}"
            );
            assert!(err.source().is_none(), "Corrupt carries no source");
        }
        other => panic!("expected Corrupt, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 14. ToolCallKey idempotency
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tool_call_key_idempotency() {
    // Reference: one tool call, key matches the scripted call id.
    let env = setup(&[&KEYED]).await;
    script_keyed(&env.fake);
    let run = durable::start(&env.state, "keyed", "add 2 and 3")
        .await
        .expect("start");
    drive_to_end(&env.state, run).await;
    let keys = keys_for(run);
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].run_id, run);
    assert_eq!(keys[0].call_id, "call_1");

    // Crash variant: crash after the tool executed but before its result
    // persisted (the persist right after run.answer). The reference run's
    // persist order: pre-call(1), post-response(2), post-answer(3) —
    // crashing at 3 leaves the tool executed with no result row.
    let env2 = setup_with(&[&KEYED], Duration::from_millis(1)).await;
    script_keyed(&env2.fake);
    let run2 = durable::start(&env2.state, "keyed", "add 2 and 3")
        .await
        .expect("start");
    env2.state.durable.fail_after_persist(3);
    let mut attempts = 0;
    loop {
        attempts += 1;
        assert!(attempts <= 20, "crash variant did not complete");
        tokio::time::sleep(Duration::from_millis(2)).await;
        if drive(&env2.state, run2).await.is_ok()
            && status_of(&env2.db, run2).await == RunStatus::Succeeded
        {
            break;
        }
    }
    let keys = keys_for(run2);
    assert!(
        keys.len() >= 2,
        "the tool re-executed after the crash (at-least-once): {keys:?}"
    );
    for key in &keys {
        assert_eq!(key.run_id, run2);
        assert_eq!(key.call_id, "call_1", "identical key on every execution");
        assert_eq!(
            key.turn, keys[0].turn,
            "same logical call, same turn across crash-resume"
        );
    }

    // Final transcript identical to the reference shape.
    let rows = transcript_rows(&env2.db, run2).await;
    let roles: Vec<_> = rows.iter().map(|(_, role, _)| role.as_str()).collect();
    assert_eq!(roles, ["user", "assistant", "user", "assistant"]);
}

/// A backend that reuses a call id (`call_0`) across turns must not make
/// the second call look like a replay of the first: `ToolCallKey` scopes
/// the provider call id by turn, so both tool calls execute and their
/// receipts differ. Without the turn in the key, an exactly-once tool
/// would hand turn 2's `call_0` the receipt persisted for turn 1's
/// `call_0` and skip its side effect.
#[tokio::test]
async fn reused_call_id_across_turns_gets_distinct_keys() {
    let env = setup(&[&KEYED]).await;
    // Two tool-call replies, BOTH with id "call_0", then a final reply.
    env.fake.tool_call(
        models::DEFAULT,
        "call_0",
        "keyed_add",
        &serde_json::json!({"a": 1, "b": 2}),
    );
    env.fake.tool_call(
        models::DEFAULT,
        "call_0",
        "keyed_add",
        &serde_json::json!({"a": 3, "b": 4}),
    );
    env.fake.chat_completion(models::DEFAULT, "done");

    let run = durable::start(&env.state, "keyed", "reuse the id")
        .await
        .expect("start");
    drive_to_end(&env.state, run).await;
    assert_eq!(status_of(&env.db, run).await, RunStatus::Succeeded);
    assert_eq!(env.fake.requests().len(), 3, "exactly three model requests");

    let keys = keys_for(run);
    assert_eq!(keys.len(), 2, "both tool calls executed: {keys:?}");
    for key in &keys {
        assert_eq!(key.run_id, run);
        assert_eq!(key.call_id, "call_0", "the reused provider id");
    }
    assert!(
        keys[0].turn < keys[1].turn,
        "the two calls belong to different turns: {keys:?}"
    );
    assert_ne!(
        keys[0], keys[1],
        "the turn makes the receipts distinct — the load-bearing assertion"
    );

    // Both calls actually executed: the two tool-result user messages (seq
    // 2 and 4) carry the DISTINCT results of the two calls (3 and 7).
    let rows = transcript_rows(&env.db, run).await;
    let roles: Vec<_> = rows.iter().map(|(_, role, _)| role.as_str()).collect();
    assert_eq!(
        roles,
        [
            "user",
            "assistant",
            "user",
            "assistant",
            "user",
            "assistant"
        ]
    );
    let result_at = |seq: i64| {
        let row = rows
            .iter()
            .find(|(s, role, _)| *s == seq && role == "user")
            .unwrap_or_else(|| panic!("tool result row at seq {seq}"))
            .2
            .clone();
        serde_json::to_string(&row["content"][0]["content"]).expect("result content json")
    };
    let first = result_at(2);
    let second = result_at(4);
    assert_ne!(first, second, "distinct tool results: {first} vs {second}");
    assert!(first.contains('3'), "first call added 1+2: {first}");
    assert!(second.contains('7'), "second call added 3+4: {second}");
}

// ---------------------------------------------------------------------------
// 15. Invalid tool call policy
// ---------------------------------------------------------------------------

#[tokio::test]
async fn invalid_tool_call_policy() {
    // Default (Fail): the run fails with protocol, transcript preserved.
    let env = setup(&[&COUNTER]).await;
    env.fake.tool_call(
        models::DEFAULT,
        "c1",
        "no_such_tool",
        &serde_json::json!({"x": 1}),
    );
    let run = durable::start(&env.state, "counter", "x")
        .await
        .expect("start");
    drive_to_end(&env.state, run).await;
    let view = view_of(&env.db, run).await;
    assert_eq!(view.status, RunStatus::Failed);
    assert_eq!(view.fail_reason, Some(FailReason::Protocol));
    assert!(
        !transcript_rows(&env.db, run).await.is_empty(),
        "transcript preserved"
    );

    // Ignore: the call is dropped, the run proceeds.
    let env2 = setup(&[&IGNORE_BAD_TOOLS]).await;
    env2.fake.tool_call(
        models::DEFAULT,
        "c1",
        "no_such_tool",
        &serde_json::json!({"x": 1}),
    );
    env2.fake.chat_completion(models::DEFAULT, "recovered");
    let run2 = durable::start(&env2.state, "ignore_bad_tools", "x")
        .await
        .expect("start");
    drive_to_end(&env2.state, run2).await;
    assert_eq!(status_of(&env2.db, run2).await, RunStatus::Succeeded);
}

// ---------------------------------------------------------------------------
// 16. Multiple asks suspend sequentially
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multiple_asks_suspend_sequentially() {
    let env = setup(&[&COUNTER]).await;
    let q1 = serde_json::json!({"question": "first question?"});
    let q2 = serde_json::json!({"question": "second question?"});
    env.fake.tool_calls(
        models::DEFAULT,
        &[("call_a", "ask", &q1), ("call_b", "ask", &q2)],
    );
    env.fake.chat_completion(models::DEFAULT, "done");

    let run = durable::start(&env.state, "counter", "two questions")
        .await
        .expect("start");
    let (worker, token) = spawn_worker(&env.state, Duration::from_millis(10)).await;

    wait_until(|| async {
        let view = view_of(&env.db, run).await;
        match view.status {
            RunStatus::Waiting => view.pending_ask,
            _ => None,
        }
    })
    .await;
    let view = view_of(&env.db, run).await;
    assert_eq!(
        view.pending_ask.as_ref().map(|a| a.call_id.as_str()),
        Some("call_a"),
        "first ask in call order suspends first"
    );
    assert_eq!(
        view.pending_ask.as_ref().map(|a| a.question.as_str()),
        Some("first question?")
    );

    durable::answer(&env.state, run, "first answer")
        .await
        .expect("answer first");
    wait_until(|| async {
        let view = view_of(&env.db, run).await;
        match view.status {
            RunStatus::Waiting => view.pending_ask,
            _ => None,
        }
    })
    .await;
    let view = view_of(&env.db, run).await;
    assert_eq!(
        view.pending_ask.as_ref().map(|a| a.call_id.as_str()),
        Some("call_b"),
        "the sibling ask re-suspends with its own columns"
    );
    assert_eq!(
        view.pending_ask.as_ref().map(|a| a.question.as_str()),
        Some("second question?")
    );

    durable::answer(&env.state, run, "second answer")
        .await
        .expect("answer second");
    let max_error_count = wait_terminal_and_row_gone(&env.db, run, RunStatus::Succeeded).await;
    token.cancel();
    tokio::time::timeout(Duration::from_secs(10), async {
        let _ = worker.await;
    })
    .await
    .expect("worker exited");

    assert_eq!(
        max_error_count, 0,
        "no retry was ever scheduled while completing the asks"
    );

    // Tool results for BOTH call ids, in call order. rig commits a whole
    // tool batch as ONE user message with one content item per result, so
    // flatten the content items rather than counting messages.
    let rows = transcript_rows(&env.db, run).await;
    let result_call_ids: Vec<String> = rows
        .iter()
        .filter(|(_, role, _)| role == "user")
        .flat_map(|(_, _, msg)| {
            msg["content"]
                .as_array()
                .expect("user message content array")
                .iter()
                .filter(|item| item["type"] == "toolresult")
                .map(|item| serde_json::to_string(&item["call"]).expect("call id json"))
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(result_call_ids.len(), 2, "{result_call_ids:?}");
    assert!(result_call_ids[0].contains("call_a"), "{result_call_ids:?}");
    assert!(result_call_ids[1].contains("call_b"), "{result_call_ids:?}");
}

// ---------------------------------------------------------------------------
// 19. Ask with invalid arguments never suspends
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ask_with_invalid_args_fails_and_continues() {
    let env = setup(&[&COUNTER]).await;
    env.fake
        .tool_call(models::DEFAULT, "call_bad", "ask", &serde_json::json!({}));
    env.fake.chat_completion(models::DEFAULT, "recovered");

    let run = durable::start(&env.state, "counter", "bad ask")
        .await
        .expect("start");
    drive_to_end(&env.state, run).await;

    assert_eq!(status_of(&env.db, run).await, RunStatus::Succeeded);
    let rows = transcript_rows(&env.db, run).await;
    let result_row = rows
        .iter()
        .find(|(_, role, msg)| {
            *role == "user"
                && serde_json::to_string(msg)
                    .unwrap_or_default()
                    .contains("call_bad")
        })
        .expect("corrective tool result for call_bad");
    let text = serde_json::to_string(&result_row.2).unwrap_or_default();
    assert!(
        text.contains("ask requires a string `question`"),
        "corrective failure text: {text}"
    );
    let result_pos = rows.iter().position(|(_, _, msg)| {
        serde_json::to_string(msg)
            .unwrap_or_default()
            .contains("call_bad")
    });
    let last_role = rows.last().map(|(_, role, _)| role.as_str());
    assert_eq!(
        last_role,
        Some("assistant"),
        "model recovered after the failure"
    );
    assert!(result_pos.is_some());
}

// ---------------------------------------------------------------------------
// 20. Enqueue wakes once, after commit
// ---------------------------------------------------------------------------

/// Run `op` (a `start`/`answer` call) with the parking hook installed, on a
/// dedicated OS thread with its own single-threaded runtime and a lazy
/// second pool into the same test DB. The hook signals arrival post-commit
/// and parks that thread; while it stays parked, `mid_park` runs on the
/// MAIN runtime and asserts what a fresh worker would see through its own
/// connection. A dedicated thread is required: blocking a worker of the
/// shared runtime stalls its I/O driver — the visibility checks (even a
/// `sleep`) would deadlock — while blocking the dedicated thread parks only
/// that thread's own runtime, which has nothing else to do.
async fn parked_op<O, F, Fut, M>(
    template: &TestState,
    park: Arc<(Mutex<bool>, Condvar)>,
    op: F,
    mid_park: M,
) -> O
where
    O: Send + 'static,
    F: FnOnce(TestState) -> Fut + Send + 'static,
    Fut: Future<Output = O> + Send + 'static,
    M: Future<Output = ()>,
{
    // The op's own pool: connections are established lazily on the dedicated
    // runtime, so they bind to it (sharing the main pool across runtimes
    // would leave socket readiness registered with the wrong reactor).
    let state = TestState {
        db: sqlx::postgres::PgPoolOptions::new()
            .connect_lazy_with((*template.db.connect_options().clone()).clone()),
        cookie_key: template.cookie_key.clone(),
        durable: template.durable.clone(),
        wakes: template.wakes.clone(),
        park: Some(park.clone()),
    };
    *park.0.lock().expect("park lock") = false;
    let thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("dedicated runtime");
        rt.block_on(op(state))
    });
    // Wait for the hook's arrival signal without blocking anything.
    loop {
        if *park.0.lock().expect("park lock") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    // Parked, and — if the wake-after-commit contract holds — committed:
    // this is the moment a worker would be woken into. Had `job_enqueued`
    // fired inside the transaction, the op would be parked holding it open
    // and neither row would be visible from this fresh connection.
    mid_park.await;
    {
        let mut guard = park.0.lock().expect("park lock");
        *guard = false;
        park.1.notify_all();
    }
    thread.join().expect("op thread join")
}

async fn count_rows(db: &sqlx::PgPool, what: &str) -> i64 {
    let sql = match what {
        "runs" => "SELECT count(*) FROM agent_runs",
        "jobs" => "SELECT count(*) FROM jobs WHERE name = 'AdvanceRunJob'",
        other => panic!("unknown count target {other}"),
    };
    sqlx::query_scalar(sql).fetch_one(db).await.expect("count")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enqueue_wakes_once_after_commit() {
    let env = setup(&[&COUNTER]).await;
    let park = Arc::new((Mutex::new(false), Condvar::new()));

    // start: while its wake hook is parked, the run row AND its
    // AdvanceRunJob row must already be committed and visible. This run is
    // never driven, so it needs no scripted replies (start never calls the
    // model).
    let db = env.db.clone();
    let run = parked_op(
        &env.state,
        park.clone(),
        |state| async move { durable::start(&state, "counter", "x").await },
        async {
            assert_eq!(
                count_rows(&db, "runs").await,
                1,
                "run row committed before wake"
            );
            assert_eq!(
                count_rows(&db, "jobs").await,
                1,
                "job row committed before wake"
            );
        },
    )
    .await
    .expect("start");
    let _ = run;
    assert_eq!(
        env.state.wakes.load(Ordering::SeqCst),
        1,
        "exactly one wake"
    );

    // answer: suspend a second run, then park through answer's wake and
    // check its enqueued job is committed before the wake too.
    env.state.wakes.store(0, Ordering::SeqCst);
    env.fake.tool_call(
        models::DEFAULT,
        "call_a",
        "ask",
        &serde_json::json!({"question": "q?"}),
    );
    let db = env.db.clone();
    let suspended = parked_op(
        &env.state,
        park.clone(),
        |state| async move { durable::start(&state, "counter", "y").await },
        async {
            assert_eq!(count_rows(&db, "runs").await, 2);
            assert_eq!(count_rows(&db, "jobs").await, 2);
        },
    )
    .await
    .expect("start suspended run");
    drive_until_waiting(&env.state, suspended).await;
    assert_eq!(status_of(&env.db, suspended).await, RunStatus::Waiting);

    env.state.wakes.store(0, Ordering::SeqCst);
    let db = env.db.clone();
    let suspended_answer = suspended;
    parked_op(
        &env.state,
        park.clone(),
        move |state| async move { durable::answer(&state, suspended_answer, "yes").await },
        async {
            assert_eq!(count_rows(&db, "runs").await, 2);
            assert_eq!(
                count_rows(&db, "jobs").await,
                3,
                "answer's fresh AdvanceRunJob committed before its wake"
            );
        },
    )
    .await
    .expect("answer");
    assert_eq!(env.state.wakes.load(Ordering::SeqCst), 1);

    // Negative cases with a plain (non-parking) state.
    let plain_env = setup(&[&COUNTER]).await;
    assert!(matches!(
        durable::start(&plain_env.state, "no_such_kind", "x").await,
        Err(RunError::UnknownKind(_))
    ));
    let run = durable::start(&plain_env.state, "counter", "x")
        .await
        .expect("start");
    assert!(matches!(
        durable::answer(&plain_env.state, run, "no").await,
        Err(RunError::NotWaiting(..))
    ));
    assert_eq!(
        plain_env.state.wakes.load(Ordering::SeqCst),
        1,
        "only the successful start woke the worker"
    );
}

// ---------------------------------------------------------------------------
// 11. Spans carry metadata, never content
// ---------------------------------------------------------------------------

mod span_capture {
    //! One global capture for this test binary. The subscriber deliberately
    //! CAPS rig's raw-wire TRACE targets (`rig::completions`, `rig::streaming`)
    //! at DEBUG and `rig_agent::agent::typed` at ERROR — the same stack cja's
    //! production setup ships — because those targets unconditionally dump
    //! whole request/reply JSON. Asserting only after capping would be vacuous
    //! in the other direction with an unfiltered TRACE capture: rig's wire
    //! dumps (not our spans) would trip the sentinel check. The capped stack
    //! is the honest production-equivalent surface.
    use std::io;
    use std::sync::Arc;
    use std::sync::Mutex;

    use tracing_subscriber::fmt::MakeWriter;
    use tracing_subscriber::fmt::format::FmtSpan;
    use tracing_subscriber::layer::SubscriberExt as _;

    #[derive(Clone, Default)]
    pub struct SharedWriter(Arc<Mutex<Vec<u8>>>);

    pub struct SharedWrite(Arc<Mutex<Vec<u8>>>);

    impl SharedWriter {
        pub fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().expect("capture buffer")).into_owned()
        }
    }

    impl<'a> MakeWriter<'a> for SharedWriter {
        type Writer = SharedWrite;

        fn make_writer(&'a self) -> Self::Writer {
            SharedWrite(self.0.clone())
        }
    }

    impl io::Write for SharedWrite {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .expect("capture buffer")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    static CAPTURE: std::sync::OnceLock<SharedWriter> = std::sync::OnceLock::new();

    pub fn capture() -> SharedWriter {
        let writer = CAPTURE.get_or_init(SharedWriter::default).clone();
        static INSTALL: std::sync::Once = std::sync::Once::new();
        INSTALL.call_once(|| {
            let filter = tracing_subscriber::filter::Targets::new()
                .with_default(tracing::Level::TRACE)
                // rig unconditionally dumps raw request/reply JSON on these
                // targets at TRACE (`providers::internal::trace_json`):
                // wire debugging, not GenAI telemetry, and not something a
                // library can gate from inside.
                .with_target("rig::completions", tracing::Level::DEBUG)
                .with_target("rig::streaming", tracing::Level::DEBUG)
                // The one WARN that prints raw model output.
                .with_target("rig_agent::agent::typed", tracing::Level::ERROR);
            let subscriber = tracing_subscriber::fmt()
                .with_writer(writer.clone())
                .with_span_events(FmtSpan::FULL)
                .with_ansi(false)
                .finish()
                .with(filter);
            tracing::subscriber::set_global_default(subscriber)
                .expect("no other global tracing subscriber in this binary");
        });
        writer
    }
}

#[tokio::test]
async fn spans_carry_metadata_never_content() {
    static TRACED: AgentKind = AgentKind {
        name: "traced",
        model: models::DEFAULT,
        limits: RunLimits {
            max_turns: 20,
            max_total_tokens: 200_000,
        },
        unhandled_invalid_tool_call: UnhandledInvalidToolCall::Fail,
        build: |llm, model| llm.agent(model).tool(Ask).tool(Add),
    };

    let writer = span_capture::capture();
    let env = setup(&[&TRACED]).await;

    const SPAN_PROMPT_SENTINEL: &str = "SPAN_SENTINEL_PROMPT_5f31";
    const SPAN_TOOL_SENTINEL: &str = "SPAN_SENTINEL_TOOL_9a77";
    const SPAN_REPLY_SENTINEL: &str = "SPAN_SENTINEL_REPLY_2c4e";

    // The sentinel rides in the tool arguments as an ignored extra field and
    // in the final reply text: any surface that echoes model I/O carries it.
    env.fake.tool_call(
        models::DEFAULT,
        "call_s",
        "add",
        &serde_json::json!({"a": 1, "b": 2, "note": SPAN_TOOL_SENTINEL}),
    );
    env.fake
        .chat_completion(models::DEFAULT, SPAN_REPLY_SENTINEL);

    let run = durable::start(&env.state, "traced", SPAN_PROMPT_SENTINEL)
        .await
        .expect("start");
    drive_to_end(&env.state, run).await;
    assert_eq!(status_of(&env.db, run).await, RunStatus::Succeeded);

    let text = writer.text();
    // Positive: the step span exists with its metadata fields, on one line.
    let step_lines: Vec<&str> = text
        .lines()
        .filter(|line| line.contains("agent_run.step") && line.contains("run.kind=traced"))
        .collect();
    assert!(!step_lines.is_empty(), "agent_run.step span lines captured");
    assert!(
        step_lines.iter().any(|l| l.contains("run.id=")
            && l.contains("run.turn=")
            && l.contains("run.input_tokens=")),
        "span carries run id, turn, and token fields: {}",
        step_lines.first().copied().unwrap_or_default()
    );
    // Negative: no content sentinel anywhere in the capture.
    for sentinel in [
        SPAN_PROMPT_SENTINEL,
        SPAN_TOOL_SENTINEL,
        SPAN_REPLY_SENTINEL,
    ] {
        assert!(
            !text.contains(sentinel),
            "content leaked into telemetry: {sentinel}"
        );
    }
}

// ---------------------------------------------------------------------------
// PR review pins (round 1)
// ---------------------------------------------------------------------------

/// `answer()` commits the ask's tool-result message into the run (a
/// single-ask batch completes on answer) and must project it into
/// `agent_messages` in the same transaction (plan step 7: "project any newly
/// committed messages"). If the projection uses the wrong `seq`, the row is
/// silently dropped by `ON CONFLICT DO NOTHING`; a `cancel()` before the
/// worker's next persist then loses the human's answer from the transcript
/// permanently.
#[tokio::test]
async fn answer_projects_tool_result_into_transcript() {
    let env = setup(&[&COUNTER]).await;
    env.fake.tool_call(
        models::DEFAULT,
        "call_ask",
        "ask",
        &serde_json::json!({"question": "continue?"}),
    );
    let run = durable::start(&env.state, "counter", "go")
        .await
        .expect("start");
    drive_until_waiting(&env.state, run).await;
    assert_eq!(status_of(&env.db, run).await, RunStatus::Waiting);
    let before = transcript_rows(&env.db, run).await;
    assert_eq!(before.len(), 2, "user prompt + assistant ask call");

    durable::answer(&env.state, run, "yes")
        .await
        .expect("answer");

    let after = transcript_rows(&env.db, run).await;
    assert_eq!(
        after.len(),
        3,
        "answer() must project the committed tool-result message: {after:?}"
    );
    assert_eq!(after[2].0, 2, "tool result lands at the next seq");
    assert_eq!(after[2].1, "user");
    assert!(
        serde_json::to_string(&after[2].2)
            .expect("json")
            .contains("call_ask"),
        "the projected message is the ask's tool result"
    );

    // Cancelling before any worker persists must keep the answer.
    durable::cancel(&env.state, run).await.expect("cancel");
    assert_eq!(status_of(&env.db, run).await, RunStatus::Cancelled);
    assert_eq!(
        transcript_rows(&env.db, run).await.len(),
        3,
        "a cancelled run's transcript keeps the human's answer"
    );
}

/// Plan Decision 4: every way an attempt can end leaves the run finished or
/// re-claimable by the next cja job attempt. A transient DB error on the
/// heartbeat is not proof of a lost lease; returning `Ok` there makes cja
/// delete the only job row while the run is still `running`, orphaning it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heartbeat_db_error_does_not_complete_the_job() {
    let env = setup_with(&[&COUNTER], Duration::from_millis(300)).await;
    env.fake.delay(Duration::from_secs(3));
    env.fake.chat_completion(models::DEFAULT, "5");
    let run = durable::start(&env.state, "counter", "x")
        .await
        .expect("start");

    let state = env.state.clone();
    let task = tokio::spawn(async move {
        AdvanceRunJob { run_id: run.0 }
            .run_with_cancellation(
                state,
                CancellationToken::new(),
                cja::jobs::ConcurrencySlot::untracked(),
            )
            .await
    });
    wait_until(|| async { (env.fake.requests().len() == 1).then_some(()) }).await;

    // Make the next heartbeat UPDATE fail with a DB error (not "zero rows").
    sqlx::query("ALTER TABLE agent_runs RENAME TO agent_runs_hidden")
        .execute(&env.db)
        .await
        .expect("hide table");
    let result = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("attempt returned")
        .expect("join");
    sqlx::query("ALTER TABLE agent_runs_hidden RENAME TO agent_runs")
        .execute(&env.db)
        .await
        .expect("restore table");

    let status = status_of(&env.db, run).await;
    assert!(
        result.is_err() || status != RunStatus::Running,
        "attempt returned Ok (cja deletes the job) while the run is still \
         `running` under our lease: orphaned run (status {status:?}, locked_by {:?})",
        locked_by_of(&env.db, run).await
    );
}

/// Round 3 pin: a heartbeat that TIMES OUT — here a real Postgres row
/// lock (`FOR UPDATE` from a second connection) pinning the heartbeat
/// UPDATE past the 5s lease-write bound — has not proven the lease lost.
/// Returning `Ok` there would make cja delete the only job row while the
/// run is still `running` under this worker's lease: the same orphan the
/// DB-error pin above prevents. The timeout must error the attempt
/// (`fail_retryable`: bounded release + cja backoff); only a provably
/// lost lease (zero rows) may complete the job.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heartbeat_timeout_does_not_complete_the_job() {
    // Reference: the uninterrupted transcript this run must reach after
    // recovery (plain completion, no delay).
    let reference_env = setup(&[&COUNTER]).await;
    reference_env.fake.chat_completion(models::DEFAULT, "5");
    let reference_run = durable::start(&reference_env.state, "counter", "x")
        .await
        .expect("start reference");
    drive_to_end(&reference_env.state, reference_run).await;
    let reference = transcript_rows(&reference_env.db, reference_run).await;

    // 3s takeover -> 1s heartbeat period. The delayed reply keeps the
    // model call in flight across several heartbeat ticks; the second
    // completion is for the retry (the first reply is consumed by the
    // interrupted call and its result dropped with it).
    let env = setup_with(&[&COUNTER], Duration::from_secs(3)).await;
    env.fake.delay(Duration::from_secs(3));
    env.fake.chat_completion(models::DEFAULT, "5");
    env.fake.chat_completion(models::DEFAULT, "5");
    let run = durable::start(&env.state, "counter", "x")
        .await
        .expect("start");

    let state = env.state.clone();
    let task = tokio::spawn(async move {
        AdvanceRunJob { run_id: run.0 }
            .run_with_cancellation(
                state,
                CancellationToken::new(),
                cja::jobs::ConcurrencySlot::untracked(),
            )
            .await
    });
    wait_until(|| async { (env.fake.requests().len() == 1).then_some(()) }).await;

    // Hold the run row FOR UPDATE from this (second) connection, past the
    // 5s WRITE_BOUND plus margin: the next heartbeat UPDATE blocks on the
    // row lock and times out without proving anything about ownership.
    let mut holder = env.db.begin().await.expect("begin lock holder");
    sqlx::query("SELECT id FROM agent_runs WHERE id = $1 FOR UPDATE")
        .bind(run.0)
        .fetch_one(&mut *holder)
        .await
        .expect("lock run row");
    tokio::time::sleep(Duration::from_secs(7)).await;
    holder.rollback().await.expect("release row lock");

    let result = tokio::time::timeout(Duration::from_secs(20), task)
        .await
        .expect("attempt returned")
        .expect("join");

    // The attempt errored, so cja keeps the job row and retries it. The run
    // is NOT terminal, and nothing was written after the timeout: the only
    // committed projection is still the pre-call user message, and no
    // finish/persist landed. (The bounded release could not commit under
    // the row lock; the lease is either still held-and-stale or cleared —
    // both re-claimable.)
    assert!(
        result.is_err(),
        "heartbeat timeout must error the attempt, not complete the job"
    );
    assert_eq!(jobs_for(&env.db, run).await, 1, "job row not deleted");
    assert_eq!(status_of(&env.db, run).await, RunStatus::Running);
    let rows = transcript_rows(&env.db, run).await;
    assert_eq!(rows.len(), 1, "no writes after the timeout: {rows:?}");
    assert_eq!(rows[0].1, "user", "only the pre-call user message");

    // With the lock released, a later attempt re-claims (cleared lease or
    // stale-lease takeover — both are past the 3s window) and drives the
    // run to `succeeded` with the reference transcript.
    drive_to_end(&env.state, run).await;
    assert_eq!(status_of(&env.db, run).await, RunStatus::Succeeded);
    assert_eq!(
        transcript_rows(&env.db, run).await,
        reference,
        "recovered transcript equals the uninterrupted run's"
    );
}

/// A concurrent queued -> running transition must not turn a valid run into
/// `NotFound`. The row remains present and cancellation is valid in both
/// states; `NotFound` is reserved for a missing run id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_racing_claim_never_reports_existing_run_as_not_found() {
    let env = setup(&[&COUNTER]).await;
    let run = durable::start(&env.state, "counter", "go")
        .await
        .expect("start");

    let mut tx = env.db.begin().await.expect("begin claim transaction");
    sqlx::query("SELECT id FROM agent_runs WHERE id = $1 FOR UPDATE")
        .bind(run.0)
        .fetch_one(&mut *tx)
        .await
        .expect("lock run row");

    let state = env.state.clone();
    let cancel_task = tokio::spawn(async move { durable::cancel(&state, run).await });
    wait_until(|| async {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
             WHERE datname = current_database() AND wait_event_type = 'Lock' \
             AND query LIKE '%WITH target AS%')",
        )
        .fetch_one(&env.db)
        .await
        .expect("inspect blocked cancellation")
        .then_some(())
    })
    .await;

    sqlx::query(
        "UPDATE agent_runs SET status = 'running', locked_by = 'other', locked_at = NOW() \
         WHERE id = $1",
    )
    .bind(run.0)
    .execute(&mut *tx)
    .await
    .expect("claim run");
    tx.commit().await.expect("commit claim");

    let result = cancel_task.await.expect("join cancellation");
    assert!(result.is_ok(), "cancel() lost a valid run: {result:?}");
    assert_eq!(status_of(&env.db, run).await, RunStatus::Running);
    let requested: bool =
        sqlx::query_scalar("SELECT cancel_requested FROM agent_runs WHERE id = $1")
            .bind(run.0)
            .fetch_one(&env.db)
            .await
            .expect("existing run");
    assert!(requested, "the live worker must receive the cancellation");
}

// ---------------------------------------------------------------------------
// 17. Orphan recovery (`durable::recover_orphans`)
// ---------------------------------------------------------------------------

/// Simulate cja dead-lettering every `AdvanceRunJob` row of one run,
/// mirroring `dead_letter_owned`'s INSERT column list exactly (a future
/// column addition here must fail loudly in this test, not silently in
/// prod): copy each row into `dead_letter_jobs`, then delete it.
async fn dead_letter_jobs_for(db: &sqlx::PgPool, run: RunId) {
    let mut tx = db.begin().await.expect("begin dead-letter simulation");
    sqlx::query(
        "INSERT INTO dead_letter_jobs (original_job_id, name, payload, context, priority, \
         error_count, last_error_message, created_at) \
         SELECT job_id, name, payload, context, priority, 20, 'simulated dead-letter', created_at \
         FROM jobs WHERE name = 'AdvanceRunJob' AND payload->>'run_id' = $1",
    )
    .bind(run.0.to_string())
    .execute(&mut *tx)
    .await
    .expect("insert dead-letter rows");
    sqlx::query("DELETE FROM jobs WHERE name = 'AdvanceRunJob' AND payload->>'run_id' = $1")
        .bind(run.0.to_string())
        .execute(&mut *tx)
        .await
        .expect("delete job rows");
    tx.commit().await.expect("commit dead-letter simulation");
}

/// A run whose every `AdvanceRunJob` row was dead-lettered sits `running`
/// with no job and a dead lease: `recover_orphans` re-enqueues it and the
/// run completes from its persisted progress — not from scratch.
#[tokio::test]
async fn recover_orphans_reenqueues_a_dead_lettered_run_and_completes() {
    let env = setup(&[&COUNTER]).await;
    // Two direct drives advance two steps (the t0 model call, then the
    // tool batch — each handoff REUSES the never-deleted start() row), so
    // the transcript reaches the committed tool turn; a retryable 503 then
    // hits the t1 model call on a ZERO-progress attempt (its `Err` is the
    // plain release + cja-backoff path, dropped here).
    env.fake.tool_call(
        models::DEFAULT,
        "call_1",
        "add",
        &serde_json::json!({"a": 2, "b": 3}),
    );
    env.fake.status(503, r#"{"error":"upstream down"}"#);
    let run = durable::start(&env.state, "counter", "add 2 and 3")
        .await
        .expect("start");
    drive(&env.state, run).await.expect("t0 model step");
    drive(&env.state, run).await.expect("tool batch step");
    let _ = drive(&env.state, run).await; // t1: the 503 (retryable Err)

    // Partial progress persisted: running, and the transcript carries the
    // committed tool turn — prompt, assistant tool call, tool result.
    assert_eq!(status_of(&env.db, run).await, RunStatus::Running);
    let rows = transcript_rows(&env.db, run).await;
    let roles: Vec<_> = rows.iter().map(|(_, role, _)| role.as_str()).collect();
    assert_eq!(roles, ["user", "assistant", "user"]);
    assert_eq!(
        jobs_for(&env.db, run).await,
        1,
        "the reused start() row (direct drives never insert or delete)"
    );

    // cja dead-letters the run's only job rows (20 zero-progress failures
    // is the real trigger; the simulation mirrors the row move exactly).
    dead_letter_jobs_for(&env.db, run).await;
    assert_eq!(jobs_for(&env.db, run).await, 0, "the orphan shape");

    let recovered = durable::recover_orphans(&env.state).await.expect("sweep");
    assert_eq!(recovered, vec![run], "exactly the orphaned run");
    assert_eq!(jobs_for(&env.db, run).await, 1, "one fresh job row");

    // The recovered run completes from its persisted progress: the tool
    // result is NOT re-executed, the 503 consumed no turn.
    env.fake.chat_completion(models::DEFAULT, "5");
    drive_to_end(&env.state, run).await;
    let view = view_of(&env.db, run).await;
    assert_eq!(view.status, RunStatus::Succeeded);
    assert_eq!(view.output.as_deref(), Some("5"));
    assert_eq!(view.turns, 2, "the 503 consumed no turn");
    let rows = transcript_rows(&env.db, run).await;
    let roles: Vec<_> = rows.iter().map(|(_, role, _)| role.as_str()).collect();
    assert_eq!(roles, ["user", "assistant", "user", "assistant"]);
    assert_eq!(
        env.fake.requests().len(),
        3,
        "two scripted replies + the 503 — the tool turn was never re-issued"
    );
}

/// Two concurrent sweeps on one orphan enqueue exactly ONE job: the row
/// lock is taken in one statement and the job check runs in a LATER
/// statement of the same transaction, so the second caller's check sees
/// the first caller's committed enqueue. (Inlining the check into the
/// locking statement evaluates it on the pre-wait snapshot — both callers
/// enqueue — and must turn this test red.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recover_orphans_enqueues_exactly_once_under_concurrency() {
    let env = setup(&[&COUNTER]).await;
    let run = durable::start(&env.state, "counter", "x")
        .await
        .expect("start");
    sqlx::query("DELETE FROM jobs WHERE name = 'AdvanceRunJob' AND payload->>'run_id' = $1")
        .bind(run.0.to_string())
        .execute(&env.db)
        .await
        .expect("delete job row");
    sqlx::query(
        "UPDATE agent_runs SET status = 'running', locked_by = NULL, locked_at = NULL \
         WHERE id = $1",
    )
    .bind(run.0)
    .execute(&env.db)
    .await
    .expect("orphan shape");

    // Hold the run row FOR UPDATE so both sweeps block on the lock AFTER
    // their candidate scans snapshotted (and before either can enqueue).
    let mut hold = env.db.begin().await.expect("begin hold");
    sqlx::query("SELECT id FROM agent_runs WHERE id = $1 FOR UPDATE")
        .bind(run.0)
        .fetch_one(&mut *hold)
        .await
        .expect("hold run row");

    let state_a = env.state.clone();
    let state_b = env.state.clone();
    let sweep_a = tokio::spawn(async move { durable::recover_orphans(&state_a).await });
    let sweep_b = tokio::spawn(async move { durable::recover_orphans(&state_b).await });

    // Deadline-bounded poll until BOTH sweeps are blocked on the lock: a
    // one-shot snapshot after a fixed sleep would prove only "not
    // finished", not "blocked on the lock". `pg_stat_activity` counts
    // queue-behind-waiters correctly (pg_blocking_pids undercounts: the
    // second waiter queues behind the first waiter, not the holder). The
    // probe's ILIKE match must hit within the first 1KB of the statement
    // (pg_stat_activity.query truncates there), so it matches
    // `agent_runs`, which sits at the front of the lock statement.
    let blocked = wait_until(|| async {
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
             WHERE datname = current_database() AND wait_event_type = 'Lock' \
             AND query ILIKE '%agent_runs%'",
        )
        .fetch_one(&env.db)
        .await
        .expect("count blocked");
        (count >= 2).then_some(count)
    })
    .await;
    assert_eq!(blocked, 2, "exactly both sweeps blocked, nothing else");

    hold.commit().await.expect("release hold");

    // Timeline: the poll observes both waiters within ~hundreds of ms;
    // after the commit each contender acquires in ms — a 10s join timeout
    // covers that window with orders of magnitude of margin.
    let a = tokio::time::timeout(Duration::from_secs(10), sweep_a)
        .await
        .expect("sweep a joined")
        .expect("sweep a task")
        .expect("sweep a ok");
    let b = tokio::time::timeout(Duration::from_secs(10), sweep_b)
        .await
        .expect("sweep b joined")
        .expect("sweep b task")
        .expect("sweep b ok");

    assert_eq!(jobs_for(&env.db, run).await, 1, "exactly one enqueue");
    let winners = usize::from(a == vec![run]) + usize::from(b == vec![run]);
    assert_eq!(
        winners, 1,
        "exactly one sweep recovered the run: {a:?} {b:?}"
    );
    assert!(a.is_empty() || b.is_empty(), "the loser skipped it");
}

/// Delete every `AdvanceRunJob` row for the run (the orphan half of a
/// fixture; `drive()` runs the job directly and never deletes rows).
async fn delete_jobs_for(db: &sqlx::PgPool, run: RunId) {
    sqlx::query("DELETE FROM jobs WHERE name = 'AdvanceRunJob' AND payload->>'run_id' = $1")
        .bind(run.0.to_string())
        .execute(db)
        .await
        .expect("delete job rows");
}

/// The run-half of every orphan fixture: `running` with the lease shaped
/// as requested (`None` = released/dead: both columns NULL).
async fn set_running(db: &sqlx::PgPool, run: RunId, lease: Option<(&str, &str)>) {
    let (locked_by, locked_at) = match lease {
        Some((by, age)) => (format!("'{by}'"), format!("NOW() - interval '{age}'")),
        None => ("NULL".to_owned(), "NULL".to_owned()),
    };
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE agent_runs SET status = 'running', locked_by = {locked_by}, \
         locked_at = {locked_at} WHERE id = $1"
    )))
    .bind(run.0)
    .execute(db)
    .await
    .expect("set running shape");
}

/// The sweep leaves job-backed and `waiting` runs alone, recovers exactly
/// the orphans, and never touches other job types' rows. Six legs:
///
/// - A: job row released and backing off (`run_at` in the future) — alive.
/// - B: job row locked by a dead worker (post-crash shape) — alive.
/// - C: `waiting` (no job row on purpose between suspension and answer).
/// - D: only an unrelated-name job with the same `run_id` payload — the
///   name scoping in both the prefilter and the check must not treat it
///   as an advancing job, so D IS an orphan and must be recovered.
/// - E: live run lease, no job row — the dead-lease predicate holds it
///   out of the candidate scan.
/// - F: expired run lease, no job row — the crash-then-dead-letter shape;
///   with `locked_by` set, only the `locked_at < NOW() - takeover`
///   disjunct makes F a candidate. The only leg covering it.
#[tokio::test]
async fn recover_orphans_leaves_job_backed_and_waiting_runs_alone() {
    let env = setup(&[&COUNTER]).await;

    // A: released job, genuinely backing off.
    let leg_a = durable::start(&env.state, "counter", "a")
        .await
        .expect("start a");
    set_running(&env.db, leg_a, None).await;
    sqlx::query(
        "UPDATE jobs SET run_at = NOW() + interval '30 seconds', error_count = 3 \
         WHERE name = 'AdvanceRunJob' AND payload->>'run_id' = $1",
    )
    .bind(leg_a.0.to_string())
    .execute(&env.db)
    .await
    .expect("backing-off job row");

    // B: job row locked by a dead worker (both leases died with the
    // process; `jobs_lock_pair_check` requires both lock columns or
    // neither).
    let leg_b = durable::start(&env.state, "counter", "b")
        .await
        .expect("start b");
    set_running(&env.db, leg_b, None).await;
    sqlx::query(
        "UPDATE jobs SET locked_by = 'dead-worker', locked_at = NOW() \
         WHERE name = 'AdvanceRunJob' AND payload->>'run_id' = $1",
    )
    .bind(leg_b.0.to_string())
    .execute(&env.db)
    .await
    .expect("dead-locked job row");

    // C: waiting — no job row on purpose. The DELETE is load-bearing:
    // `drive()` runs the job directly and never deletes the `start()` row
    // (its handoffs reuse it), and with that row present a
    // wrongly-inclusive status filter would be masked by the job check
    // returning true.
    let leg_c = durable::start(&env.state, "counter", "c")
        .await
        .expect("start c");
    env.fake.tool_call(
        models::DEFAULT,
        "c1",
        "ask",
        &serde_json::json!({"question": "q?"}),
    );
    drive_until_waiting(&env.state, leg_c).await;
    assert_eq!(status_of(&env.db, leg_c).await, RunStatus::Waiting);
    delete_jobs_for(&env.db, leg_c).await;

    // D: only an unrelated-name job carrying the run id in its payload.
    let leg_d = durable::start(&env.state, "counter", "d")
        .await
        .expect("start d");
    delete_jobs_for(&env.db, leg_d).await;
    sqlx::query(
        "INSERT INTO jobs (job_id, name, payload, context, priority) \
         VALUES (gen_random_uuid(), 'UnrelatedJob', jsonb_build_object('run_id', $1::text), \
         'test', 0)",
    )
    .bind(leg_d.0.to_string())
    .execute(&env.db)
    .await
    .expect("unrelated job row");

    // E: live run lease, no job row.
    let leg_e = durable::start(&env.state, "counter", "e")
        .await
        .expect("start e");
    delete_jobs_for(&env.db, leg_e).await;
    set_running(&env.db, leg_e, Some(("live-owner", "0 seconds"))).await;

    // F: expired lease, no job row — recovered through the third disjunct.
    let leg_f = durable::start(&env.state, "counter", "f")
        .await
        .expect("start f");
    delete_jobs_for(&env.db, leg_f).await;
    set_running(&env.db, leg_f, Some(("dead-worker", "1 hour"))).await;

    let recovered = durable::recover_orphans(&env.state).await.expect("sweep");

    // The recovered set is exactly {D, F}, compared as a SET (candidate
    // ordering is `created_at`-based and not part of the contract).
    let mut ids: Vec<uuid::Uuid> = recovered.iter().map(|r| r.0).collect();
    ids.sort_unstable();
    let mut expected = [leg_d.0, leg_f.0];
    expected.sort_unstable();
    assert_eq!(ids, expected, "exactly D and F recovered: {recovered:?}");

    // Job rows: A/B unchanged, C none, D/F one fresh each, E none.
    assert_eq!(
        jobs_for(&env.db, leg_a).await,
        1,
        "A's backing-off row untouched"
    );
    assert_eq!(
        jobs_for(&env.db, leg_b).await,
        1,
        "B's locked row untouched"
    );
    assert_eq!(jobs_for(&env.db, leg_c).await, 0, "C stays jobless");
    assert_eq!(jobs_for(&env.db, leg_d).await, 1, "D re-enqueued");
    assert_eq!(jobs_for(&env.db, leg_e).await, 0, "E untouched");
    assert_eq!(jobs_for(&env.db, leg_f).await, 1, "F re-enqueued");
    let unrelated: i64 =
        sqlx::query_scalar("SELECT count(*) FROM jobs WHERE name = 'UnrelatedJob'")
            .fetch_one(&env.db)
            .await
            .expect("unrelated count");
    assert_eq!(
        unrelated, 1,
        "the sweep never touches other job types' rows"
    );

    // Statuses: the sweep only enqueues — every run's state is its own.
    assert_eq!(status_of(&env.db, leg_a).await, RunStatus::Running);
    assert_eq!(status_of(&env.db, leg_b).await, RunStatus::Running);
    assert_eq!(status_of(&env.db, leg_c).await, RunStatus::Waiting);
    assert_eq!(status_of(&env.db, leg_d).await, RunStatus::Queued);
    assert_eq!(status_of(&env.db, leg_e).await, RunStatus::Running);
    assert_eq!(
        locked_by_of(&env.db, leg_e).await.as_deref(),
        Some("live-owner"),
        "E's live lease is untouched"
    );
    assert_eq!(status_of(&env.db, leg_f).await, RunStatus::Running);
}

/// Lifecycle pin: one run row held `FOR UPDATE` by another transaction must
/// not pin `recover_orphans` indefinitely. The sweep is a cron callback, and
/// the cron worker awaits callbacks in series with no timeout (`Worker::tick`,
/// `tick_claimed`), so an unbounded lock wait here stops every other cron in
/// the app and holds up shutdown. `worker.rs` treats this row lock as a real
/// hazard (`WRITE_BOUND`), and the cron claim bounds its own (`lock_timeout`,
/// `NOWAIT`). The assertion is only that the sweep returns, `Ok` or `Err`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recover_orphans_returns_while_one_run_row_is_locked() {
    let env = setup(&[&COUNTER]).await;
    let run = durable::start(&env.state, "counter", "x")
        .await
        .expect("start");
    delete_jobs_for(&env.db, run).await;
    set_running(&env.db, run, None).await;

    let mut hold = env.db.begin().await.expect("begin hold");
    sqlx::query("SELECT id FROM agent_runs WHERE id = $1 FOR UPDATE")
        .bind(run.0)
        .fetch_one(&mut *hold)
        .await
        .expect("hold run row");

    let swept = tokio::time::timeout(
        Duration::from_secs(10),
        durable::recover_orphans(&env.state),
    )
    .await;
    hold.rollback().await.expect("release hold");

    assert!(
        swept.is_ok(),
        "recover_orphans still blocked on one locked run row after 10s"
    );
}

/// The skip-and-continue half of the LC-1 fix, which the pin above cannot
/// tell from ending the sweep (it accepts `Ok` or `Err`): a run row held
/// `FOR UPDATE` past the lock budget must be SKIPPED — the sweep returns
/// `Ok` having reached every later candidate — and the next sweep after
/// the hold is released must recover it (the rustdoc's "the next tick
/// retries it" claim). Replacing the skip's `continue` with
/// `return Err` (starvation: the oldest held row ends every tick before
/// any later candidate is reached) must turn this test red.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recover_orphans_skips_a_held_row_and_reaches_later_candidates() {
    let env = setup(&[&COUNTER]).await;
    let older = durable::start(&env.state, "counter", "older")
        .await
        .expect("start older");
    let younger = durable::start(&env.state, "counter", "younger")
        .await
        .expect("start younger");
    delete_jobs_for(&env.db, older).await;
    delete_jobs_for(&env.db, younger).await;
    set_running(&env.db, older, None).await;
    set_running(&env.db, younger, None).await;
    // `orphan_candidates` orders by `created_at`; both runs were created
    // within this test, so age the held one to make the order (and thus
    // which row the sweep hits first) deterministic.
    sqlx::query("UPDATE agent_runs SET created_at = NOW() - interval '1 hour' WHERE id = $1")
        .bind(older.0)
        .execute(&env.db)
        .await
        .expect("age the older run");

    let mut hold = env.db.begin().await.expect("begin hold");
    sqlx::query("SELECT id FROM agent_runs WHERE id = $1 FOR UPDATE")
        .bind(older.0)
        .fetch_one(&mut *hold)
        .await
        .expect("hold older row");

    // 15s is comfortably over the 5s per-row lock budget: the sweep must
    // wait out the budget on `older`, skip it, and still finish the
    // younger candidate within the timeout.
    let swept = tokio::time::timeout(
        Duration::from_secs(15),
        durable::recover_orphans(&env.state),
    )
    .await
    .expect("sweep returned within 15s");
    assert_eq!(
        swept.expect("sweep ok despite the held row"),
        vec![younger],
        "the held orphan is skipped and the later candidate recovered"
    );
    assert_eq!(jobs_for(&env.db, younger).await, 1, "younger re-enqueued");
    assert_eq!(jobs_for(&env.db, older).await, 0, "held row not enqueued");

    hold.rollback().await.expect("release hold");
    let reswept = durable::recover_orphans(&env.state)
        .await
        .expect("resweep ok");
    assert_eq!(reswept, vec![older], "the next sweep recovers the held run");
    assert_eq!(jobs_for(&env.db, older).await, 1, "older re-enqueued");
}

/// The registration shown in the `recover_orphans` rustdoc and the
/// README's "Orphan recovery" bullet must compile exactly as documented:
/// it is copied code with no other compile coverage, so a `register`
/// signature change would otherwise break the docs silently. No database
/// is touched — `CronRegistry::register` only records the closure.
#[test]
fn documented_orphan_recovery_registration_compiles() {
    let interval = Duration::from_secs(300);
    let mut cron_registry = cja::cron::CronRegistry::<TestState>::new();
    cron_registry.register("recover_orphaned_agent_runs", None, interval, |state, _| {
        Box::pin(async move { cja_llm::durable::recover_orphans(&state).await.map(|_| ()) })
    });
}
