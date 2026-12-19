use std::{
    any::Any,
    collections::{HashMap, HashSet},
    future::Future,
    num::NonZeroUsize,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures::FutureExt;
use jiff_sqlx::ToSqlx as _;
use thiserror::Error;
use tokio::sync::{Notify, Semaphore, SemaphorePermit};
use tokio_util::sync::CancellationToken;
use tracing::Span;

use crate::app_state::AppState as AS;

use super::registry::JobRegistry;
use super::{Concurrency, InvalidJobPayload, JobMaxRuntimeExceeded, JobYield, UnknownJobType};

/// Default maximum number of retry attempts before a job is moved to the dead letter queue.
///
/// With exponential backoff (`2^(error_count+1)` seconds), 20 retries means:
/// - First retry after 2 seconds
/// - Last retry after ~6 days
/// - Total retry window of ~12 days
pub const DEFAULT_MAX_RETRIES: i32 = 20;

/// Default heartbeat interval for an active job.
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
/// Default reclaim window after the last successful heartbeat.
pub const DEFAULT_RECLAIM_WINDOW: Duration = Duration::from_mins(2);

/// Process-local admission for idle job claims. Clone one instance into every
/// worker that should share the same periodic claim limit. The permits do not
/// limit running jobs or heartbeats.
#[derive(Clone, Debug)]
pub struct IdlePollGate(Arc<IdlePollGateInner>);

#[derive(Debug)]
struct IdlePollGateInner {
    periodic_claims: Semaphore,
    wake: Notify,
    #[cfg(test)]
    probe: ClaimProbe,
}

impl IdlePollGate {
    /// Create a gate that allows up to `periodic_claimers` concurrent periodic
    /// idle claims. This does not limit running jobs or their heartbeats.
    pub fn new(periodic_claimers: NonZeroUsize) -> Self {
        Self(Arc::new(IdlePollGateInner {
            periodic_claims: Semaphore::new(periodic_claimers.get()),
            wake: Notify::new(),
            #[cfg(test)]
            probe: ClaimProbe::default(),
        }))
    }

    /// Wake one parked worker for one immediate claim. Wakes may coalesce or
    /// be lost; periodic claims remain necessary for durable discovery.
    pub fn wake_one(&self) {
        self.0.wake.notify_one();
    }
}

#[derive(Clone, Copy)]
enum ClaimKind {
    Periodic,
    Notified,
    AfterJob,
}

#[cfg(test)]
#[derive(Debug, Default)]
struct ClaimProbe {
    attempts: std::sync::atomic::AtomicUsize,
    empty_periodic: std::sync::atomic::AtomicUsize,
    in_flight_periodic: std::sync::atomic::AtomicUsize,
    max_in_flight_periodic: std::sync::atomic::AtomicUsize,
    notified: std::sync::atomic::AtomicUsize,
    waiting: std::sync::atomic::AtomicUsize,
    errors: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
impl ClaimProbe {
    fn claim(&self, kind: ClaimKind) -> ClaimGuard<'_> {
        use std::sync::atomic::Ordering::SeqCst;
        self.attempts.fetch_add(1, SeqCst);
        if matches!(kind, ClaimKind::Notified) {
            self.notified.fetch_add(1, SeqCst);
        }
        if matches!(kind, ClaimKind::Periodic) {
            let current = self.in_flight_periodic.fetch_add(1, SeqCst) + 1;
            self.max_in_flight_periodic.fetch_max(current, SeqCst);
        }
        ClaimGuard { probe: self, kind }
    }

    fn waiting(&self) -> WaitingGuard<'_> {
        self.waiting
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        WaitingGuard(self)
    }
}

#[cfg(test)]
struct ClaimGuard<'a> {
    probe: &'a ClaimProbe,
    kind: ClaimKind,
}

#[cfg(test)]
impl Drop for ClaimGuard<'_> {
    fn drop(&mut self) {
        if matches!(self.kind, ClaimKind::Periodic) {
            self.probe
                .in_flight_periodic
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
struct WaitingGuard<'a>(&'a ClaimProbe);

#[cfg(test)]
impl Drop for WaitingGuard<'_> {
    fn drop(&mut self) {
        self.0
            .waiting
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// One in-process concurrency budget that attempts count against — the map
/// key of [`ConcurrencyTracker`]. The two variants are separate namespaces:
/// a shared key spelled like a job type name is a distinct budget from that
/// type's implicit per-type scope.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ConcurrencyScope {
    /// The implicit per-type budget of [`Concurrency::PerProcess`], keyed
    /// by the job type's name.
    Type(String),
    /// The named budget of [`Concurrency::PerProcessShared`], shared by
    /// every job type declaring the same key.
    Shared(String),
}

/// Process-local running counts per [`ConcurrencyScope`], backing
/// [`Concurrency::PerProcess`] caps and
/// [`Concurrency::PerProcessShared`] budgets. Clone one instance into
/// every worker that should share counts — [`JobWorkerConfig::default`]
/// wires the process-shared instance for you.
///
/// This bounds in-process resources only. Each worker process counts its
/// own attempts; the effective fleet-wide limit is cap x processes.
#[derive(Clone, Debug)]
pub struct ConcurrencyTracker(Arc<ConcurrencyTrackerInner>);

#[derive(Debug, Default)]
struct ConcurrencyTrackerInner(Mutex<HashMap<ConcurrencyScope, usize>>);

impl ConcurrencyTrackerInner {
    /// Lock the counts, recovering from poisoning instead of panicking.
    /// Critical sections only insert or decrement `usize`s, so a
    /// poisoned mutex still holds a structurally valid map, and
    /// `unwrap()` inside `Drop` during an unwind would double-panic and
    /// abort the process.
    fn counts(&self) -> std::sync::MutexGuard<'_, HashMap<ConcurrencyScope, usize>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl ConcurrencyTracker {
    /// An unshared tracker. For tests that embed several independent
    /// worker fleets in one process. **Never construct one per worker
    /// in production**: that turns a per-process cap into a per-worker
    /// cap (the exact outage shape this feature prevents). Production
    /// code wants [`Self::process_shared`] — or just `Default`, which is
    /// the same.
    pub fn isolated() -> Self {
        Self(Arc::new(ConcurrencyTrackerInner::default()))
    }

    /// The tracker `JobWorkerConfig::default()` uses: one instance per
    /// process, so every worker task spawned with a defaulted config shares
    /// the same counts.
    pub fn process_shared() -> Self {
        static SHARED: std::sync::LazyLock<Arc<ConcurrencyTrackerInner>> =
            std::sync::LazyLock::new(|| Arc::new(ConcurrencyTrackerInner::default()));
        Self(Arc::clone(&SHARED))
    }

    /// How many attempts this process counts as running against `scope`.
    pub fn running(&self, scope: &ConcurrencyScope) -> usize {
        self.0.counts().get(scope).copied().unwrap_or(0)
    }

    /// Reserve one of the `limit` slots for `scope`, or return `None` if the
    /// scope is saturated. The guard releases the count when its LAST handle
    /// drops (clones share the counted unit), so a body can move one into
    /// `spawn_blocking` and hold the budget until that work ends.
    pub fn try_acquire(
        &self,
        scope: ConcurrencyScope,
        limit: NonZeroUsize,
    ) -> Option<ConcurrencySlot> {
        let mut counts = self.0.counts();
        let running = counts.get(&scope).copied().unwrap_or(0);
        if running >= limit.get() {
            return None;
        }
        counts.insert(scope.clone(), running + 1);
        Some(ConcurrencySlot(Some(Arc::new(ConcurrencySlotInner {
            tracker: Arc::clone(&self.0),
            scope,
            held_past_attempt: std::sync::atomic::AtomicBool::new(false),
        }))))
    }
}

impl Default for ConcurrencyTracker {
    /// The process-shared tracker ([`Self::process_shared`]) — deliberately
    /// NOT isolated, so `Default::default()` keeps every worker in a process
    /// on one counter. Tests needing isolation pass
    /// [`ConcurrencyTracker::isolated`] explicitly.
    fn default() -> Self {
        Self::process_shared()
    }
}

/// The RAII reservation returned by [`ConcurrencyTracker::try_acquire`].
/// `Clone` yields another handle on the SAME counted unit, not a new
/// reservation; dropping the last handle decrements the count and
/// releases the slot. To hold a budget across blocking work that
/// outlives the attempt, override `run_with_cancellation` and move its
/// `slot` parameter (already the body's own handle) into the
/// `spawn_blocking` closure with `let _held = slot;` bound at the TOP of
/// the closure (NOT `let _ = slot;`, which drops it immediately and
/// releases the budget).
/// The worker keeps its own handle across body + finalization, leaving
/// every existing release path (success, failure, `MAX_RUNTIME` expiry,
/// yield, lease loss, shutdown drain) unchanged while keeping the budget
/// held until the closure exits.
///
/// Extended holds are fail-closed: a blocking closure that never returns
/// saturates its scope until the process exits, skipping claims of every
/// type on the key rather than running over-budget. Because of this,
/// blocking work holding a slot must enforce its own timeout. To make a
/// wedge visible, the worker logs an info event when a body keeps handles
/// past its attempt and another when the last handle releases.
/// Releasing an extended hold wakes no idle worker: rows excluded on that
/// scope wait for the next claim (a periodic idle claim, an enqueue
/// notification, or a busy worker finishing its job).
///
/// `untracked()` guards hold nothing (inert for
/// [`Concurrency::Unlimited`] types); pass one when calling
/// `run_with_cancellation` outside the worker (tests, direct dispatch).
#[must_use = "dropping the slot releases the concurrency permit immediately"]
#[derive(Clone)]
pub struct ConcurrencySlot(Option<Arc<ConcurrencySlotInner>>);

struct ConcurrencySlotInner {
    tracker: Arc<ConcurrencyTrackerInner>,
    scope: ConcurrencyScope,
    // Set when the worker noticed handles surviving past the attempt's
    // body; makes the final release loggable as an extended hold.
    held_past_attempt: std::sync::atomic::AtomicBool,
}

impl Drop for ConcurrencySlotInner {
    fn drop(&mut self) {
        if self
            .held_past_attempt
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            tracing::info!(scope = ?self.scope,
                "extended concurrency hold released; budget available again");
        }
        let mut counts = self.tracker.counts();
        if let Some(count) = counts.get_mut(&self.scope) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&self.scope);
            }
        } else {
            tracing::warn!(scope = ?self.scope,
                "concurrency slot released without a running count");
        }
    }
}

// Manual Debug on purpose: prints the scope only. A derived Debug would
// dump the tracker's whole count map (under its mutex) into any log or
// assert that formats a slot.
impl std::fmt::Debug for ConcurrencySlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Some(inner) => write!(f, "ConcurrencySlot({:?})", inner.scope),
            None => write!(f, "ConcurrencySlot::untracked()"),
        }
    }
}

impl ConcurrencySlot {
    /// A slot that holds nothing: inert for [`Concurrency::Unlimited`]
    /// types, and the argument to pass when calling
    /// `run_with_cancellation` outside the worker (tests, direct
    /// dispatch).
    pub fn untracked() -> Self {
        Self(None)
    }

    /// Whether other handles still hold the slot — the body moved its
    /// clone into work that outlives the attempt. Marks the inner so its
    /// final release is logged; returns the scope for the caller's log
    /// line. `None` for untracked / fully-released slots.
    pub(crate) fn note_held_past_attempt(&self) -> Option<&ConcurrencyScope> {
        let inner = self.0.as_ref()?;
        if Arc::strong_count(inner) > 1 {
            inner
                .held_past_attempt
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Some(&inner.scope)
        } else {
            None
        }
    }
}

/// Settings for the sole job worker. The reclaim window must be at least three
/// heartbeat intervals; a larger window allows more transient DB failures.
#[derive(Clone, Debug)]
pub struct JobWorkerConfig {
    /// Time between heartbeat attempts while a job runs (30 seconds by default).
    pub heartbeat_interval: Duration,
    /// Time since the last successful heartbeat before another worker may
    /// reclaim and charge the attempt (120 seconds by default).
    pub reclaim_window: Duration,
    /// Time allowed for the running job body after cancellation. Defaults to
    /// `ShutdownBudget::from_env().job_drain` (1 second when unset). This should
    /// match the `job_drain` of the `ShutdownBudget` given to the `Supervisor`;
    /// apps constructing a custom budget must set this field to the same value.
    pub shutdown_drain_timeout: Duration,
    /// Optional shared admission for idle claims. `None` keeps independent polling.
    pub idle_poll_gate: Option<IdlePollGate>,
    /// Shared per-process running counts backing
    /// [`crate::jobs::Concurrency::PerProcess`] caps and
    /// [`crate::jobs::Concurrency::PerProcessShared`] budgets. Defaults to
    /// the process-shared tracker ([`ConcurrencyTracker::process_shared`],
    /// also `ConcurrencyTracker::default`): one tracker per process, so
    /// every worker spawned with a defaulted config shares counts.
    /// Production full literals must pass `process_shared()` (or
    /// `Default::default()`); tests embedding independent worker fleets in
    /// one process should pass [`ConcurrencyTracker::isolated`].
    pub type_concurrency: ConcurrencyTracker,
}

impl Default for JobWorkerConfig {
    fn default() -> Self {
        Self {
            heartbeat_interval: DEFAULT_HEARTBEAT_INTERVAL,
            reclaim_window: DEFAULT_RECLAIM_WINDOW,
            shutdown_drain_timeout: crate::tasks::ShutdownBudget::from_env().job_drain,
            idle_poll_gate: None,
            type_concurrency: ConcurrencyTracker::process_shared(),
        }
    }
}

impl JobWorkerConfig {
    fn validate(&self) -> color_eyre::Result<i64> {
        use color_eyre::eyre::eyre;
        if self.heartbeat_interval.is_zero() {
            return Err(eyre!(
                "heartbeat interval must be positive: {:?}",
                self.heartbeat_interval
            ));
        }
        if self
            .heartbeat_interval
            .checked_mul(3)
            .is_none_or(|minimum| self.reclaim_window < minimum)
        {
            return Err(eyre!(
                "reclaim window {:?} must be at least three heartbeat intervals ({:?})",
                self.reclaim_window,
                self.heartbeat_interval
            ));
        }
        let heartbeat = i64::try_from(self.heartbeat_interval.as_micros())
            .map_err(|_| eyre!("heartbeat interval exceeds PostgreSQL microsecond range"))?;
        let window = i64::try_from(self.reclaim_window.as_micros())
            .map_err(|_| eyre!("reclaim window exceeds PostgreSQL microsecond range"))?;
        if heartbeat == 0 || window == 0 || self.heartbeat_interval / 3 == Duration::ZERO {
            return Err(eyre!(
                "heartbeat interval must allow a positive query timeout"
            ));
        }
        Ok(window)
    }
}

/// Initial backoff duration after a worker tick fails (e.g. the database was
/// unreachable while trying to claim a job). Doubles on each consecutive
/// failure, capped at [`TICK_ERROR_BACKOFF_MAX`], and resets after a
/// successful tick.
const TICK_ERROR_BACKOFF_BASE: Duration = Duration::from_secs(1);

/// Maximum backoff duration between retries after consecutive tick failures.
const TICK_ERROR_BACKOFF_MAX: Duration = Duration::from_secs(30);

/// Delay before a fresh job row whose name this binary does not know becomes
/// claimable again. Long enough to keep claim churn trivial during a rolling
/// deploy, short enough that a binary which knows the name picks it up
/// promptly. Rows older than [`UNKNOWN_JOB_SLOW_AFTER`] use
/// [`UNKNOWN_JOB_SLOW_RELEASE_DELAY`] instead.
const UNKNOWN_JOB_RELEASE_DELAY: Duration = Duration::from_secs(30);

/// Row age at which an unknown-name release slows from
/// [`UNKNOWN_JOB_RELEASE_DELAY`] to [`UNKNOWN_JOB_SLOW_RELEASE_DELAY`], so
/// rows a rolling deploy cannot pick up stop cycling every 30 seconds.
const UNKNOWN_JOB_SLOW_AFTER: Duration = Duration::from_hours(1);

/// Release delay for an unknown-name row at least [`UNKNOWN_JOB_SLOW_AFTER`]
/// old. Bounds aggregate claim churn from long-lived unknown rows to roughly
/// one claim per row per hour.
const UNKNOWN_JOB_SLOW_RELEASE_DELAY: Duration = Duration::from_hours(1);

/// Row age past which an unknown-name row is dead-lettered on its next
/// dispatch. `created_at` is row age, not time spent unknown, so the limit is
/// generous — the same order as the ~12-day ladder a permanent dispatch
/// error used to climb.
const UNKNOWN_JOB_MAX_AGE: Duration = Duration::from_hours(24 * 14);

pub(super) type RunJobResult = Result<RunJobSuccess, JobError>;

#[derive(Debug)]
pub(super) struct RunJobSuccess(JobFromDB);

enum RunJobOutcome {
    Completed(Box<RunJobResult>),
    LeaseLost(uuid::Uuid),
    /// The row was released without charging a failure: cooperative yield or
    /// unknown job type.
    Released(uuid::Uuid),
}

struct ClaimedJob {
    job: JobFromDB,
    claim_sent_at: tokio::time::Instant,
    previous_locked_by: Option<String>,
    previous_error_count: i32,
}

struct LeaseTracker {
    last_refresh_sent: tokio::time::Instant,
    heartbeat_interval: Duration,
    reclaim_window: Duration,
}

impl LeaseTracker {
    fn deadline(&self) -> tokio::time::Instant {
        self.last_refresh_sent + self.reclaim_window - self.heartbeat_interval / 2
    }
}

#[derive(Debug)]
pub struct JobFromDB {
    pub job_id: uuid::Uuid,
    pub name: String,
    pub payload: serde_json::Value,
    pub priority: i32,
    pub run_at: jiff::Timestamp,
    pub created_at: jiff::Timestamp,
    pub context: String,
    pub error_count: i32,
    pub last_error_message: Option<String>,
    pub last_failed_at: Option<jiff::Timestamp>,
}

#[derive(Debug, Error)]
#[error("JobError(id:${}) ${}", self.0.job_id, self.1)]
pub(crate) struct JobError(JobFromDB, color_eyre::Report);

struct Worker<AppState: AS, R: JobRegistry<AppState>> {
    id: uuid::Uuid,
    // Cached SQL-bind form of id; jobs.locked_by stores this exact UUID string.
    owner_token: String,
    state: AppState,
    registry: R,
    sleep_duration: Duration,
    max_retries: i32,
    cancellation_token: CancellationToken,
    config: JobWorkerConfig,
    reclaim_window_micros: i64,
    // A watchdog-abandoned row must expire and be charged, even if this worker
    // subsequently shuts down gracefully.
    abandoned_jobs: Mutex<HashSet<uuid::Uuid>>,
    #[cfg(test)]
    fail_heartbeats: std::sync::atomic::AtomicU32,
}

impl<AppState: AS, R: JobRegistry<AppState>> Worker<AppState, R> {
    fn new(
        state: AppState,
        registry: R,
        sleep_duration: Duration,
        max_retries: i32,
        cancellation_token: CancellationToken,
        config: JobWorkerConfig,
    ) -> color_eyre::Result<Self> {
        let reclaim_window_micros = config.validate()?;
        Self::validate_shared_limits(&registry)?;
        let id = uuid::Uuid::new_v4();
        Ok(Self {
            id,
            owner_token: id.to_string(),
            state,
            registry,
            sleep_duration,
            max_retries,
            cancellation_token,
            config,
            reclaim_window_micros,
            abandoned_jobs: Mutex::new(HashSet::new()),
            #[cfg(test)]
            fail_heartbeats: std::sync::atomic::AtomicU32::new(0),
        })
    }

    /// Reject job types that declare the same shared concurrency key with
    /// conflicting limits (same key + same limit is legal). Per registry
    /// only: conflicting limits across two registries in one process
    /// sharing the process-shared tracker are not detected — a documented
    /// limitation of [`Concurrency::PerProcessShared`].
    fn validate_shared_limits(registry: &R) -> color_eyre::Result<()> {
        // key -> (first declaring type name, its limit)
        let mut declared: std::collections::HashMap<&'static str, (&'static str, NonZeroUsize)> =
            std::collections::HashMap::new();
        for &name in R::job_names() {
            let Concurrency::PerProcessShared { key, limit } = registry.concurrency(name) else {
                continue;
            };
            match declared.get(key) {
                Some(&(_, seen)) if seen == limit => {}
                Some(&(first, seen)) => {
                    return Err(color_eyre::eyre::eyre!(
                        "job types {first} and {name} both declare shared concurrency \
                         key '{key}' with conflicting limits ({seen} vs {limit}); \
                         declare the same limit on every type sharing a key"
                    ));
                }
                None => {
                    declared.insert(key, (name, limit));
                }
            }
        }
        Ok(())
    }

    // Eyes contract: these fields must exist when the span is created. Eyes
    // treats a run as cron-triggered when `job.context` starts with `Cron@`
    // (its `cron_job_failed` monitors) and reads the timing fields for queue
    // delay. Don't drop or rename them without coordinating Eyes.
    #[tracing::instrument(
        name = "worker.run_job",
        skip(self, job, slot),
        fields(
            job.id = %job.job_id,
            job.name = job.name,
            job.priority = job.priority,
            job.run_at = %job.run_at,
            job.created_at = %job.created_at,
            job.context = job.context,
            job.error_count = job.error_count,
            job.max_runtime = ?self.registry.max_runtime(&job.name),
            worker.id = %self.id,
        ),
        err,
    )]
    async fn run_job(&self, job: &JobFromDB, slot: ConcurrencySlot) -> color_eyre::Result<()> {
        let limit = self.registry.max_runtime(&job.name);
        let body = std::panic::AssertUnwindSafe(self.registry.run_job(
            job,
            self.state.clone(),
            self.cancellation_token.clone(),
            slot,
        ))
        .catch_unwind();
        let result = match tokio::time::timeout(limit, body).await {
            Ok(caught) => caught,
            // Wrap as a CAUGHT result (inner Err), never as the panic
            // payload: the outer match's Err arm is reserved for real
            // panics, and `panic_message` would render a non-string
            // payload as "non-string payload", losing the limit.
            Err(_expired) => Ok(Err(JobMaxRuntimeExceeded { limit }.into())),
        };
        match result {
            Ok(result) => result,
            Err(payload) => Err(color_eyre::eyre::eyre!(
                "Job panicked: {}",
                panic_message(payload.as_ref())
            )),
        }
    }

    #[allow(clippy::too_many_lines)] // scoped heartbeat race and ownership-safe finalization belong together
    async fn run_next_job(&self, claimed: ClaimedJob) -> color_eyre::Result<RunJobOutcome> {
        let job = claimed.job;
        let mut tracker = LeaseTracker {
            last_refresh_sent: claimed.claim_sent_at,
            heartbeat_interval: self.config.heartbeat_interval,
            reclaim_window: self.config.reclaim_window,
        };
        if tokio::time::Instant::now() >= tracker.deadline() {
            tracing::warn!(job_id = %job.job_id, "Claim response exceeded lease deadline");
            self.abandoned_jobs.lock().unwrap().insert(job.job_id);
            return Ok(RunJobOutcome::LeaseLost(job.job_id));
        }

        // Per-process concurrency admission (DEV-2424). The claim already
        // excluded saturated types; try_acquire closes the local race where
        // another worker in this process took the last slot between our
        // claim and here. A refusal is a JobYield: the row releases
        // uncharged (existing branch below) and this worker moves on —
        // never waiting on a slot while holding a claim. Scopes generalize
        // per-type caps and shared keys alike (DEV-2431): admission stays
        // at claim time — never move the acquire into the body (a slot
        // wait inside the body counts toward the attempt's MAX_RUNTIME
        // clock).
        let concurrency = self.registry.concurrency(&job.name);
        let admitted = match concurrency.scope_and_limit(&job.name) {
            None => Ok(ConcurrencySlot::untracked()),
            Some((scope, limit)) => self
                .config
                .type_concurrency
                .try_acquire(scope, limit)
                .ok_or_else(|| {
                    let what = match concurrency {
                        Concurrency::PerProcessShared { key, .. } => {
                            format!("shared concurrency key '{key}'")
                        }
                        _ => job.name.clone(),
                    };
                    JobYield::new(format!(
                        "{what} is at its per-process concurrency limit of {limit}"
                    ))
                }),
        };
        // `admitted` is matched BY VALUE with a `ref` Ok arm deliberately:
        // `admitted` keeps owning the slot until `run_next_job` returns, so
        // the guard is held across the body AND the finalization cascade
        // below, released by Drop on every exit — success, failure,
        // MAX_RUNTIME expiry (which drops only the body future inside
        // run_job), yield, post-admission lease loss, and shutdown drain
        // (which drops this whole future). Do NOT "simplify" `Ok(ref slot)`
        // to `Ok(slot)`: a by-value binding's scope ends with this arm's
        // block, dropping the guard BEFORE finalization. A CLONE is
        // threaded into the body; the worker keeps this handle, and the
        // body may move its clone into `spawn_blocking` to hold the budget
        // past the attempt.
        let job_result = match admitted {
            Ok(ref slot) => {
                let mut body = std::pin::pin!(self.run_job(&job, slot.clone()));
                let mut next_tick = claimed.claim_sent_at + self.config.heartbeat_interval;
                type HeartbeatResult = Result<
                    Result<sqlx::postgres::PgQueryResult, sqlx::Error>,
                    tokio::time::error::Elapsed,
                >;
                let mut heartbeat: Option<
                    Pin<Box<dyn Future<Output = HeartbeatResult> + Send + '_>>,
                > = None;
                let mut heartbeat_sent_at = claimed.claim_sent_at;
                let result = loop {
                    let deadline = tracker.deadline();
                    tokio::select! {
                        biased;
                        result = &mut body => break result,
                        () = tokio::time::sleep_until(deadline) => {
                            tracing::warn!(job_id = %job.job_id, "Job lease watchdog expired");
                            self.abandoned_jobs.lock().unwrap().insert(job.job_id);
                            return Ok(RunJobOutcome::LeaseLost(job.job_id));
                        }
                        result = async { heartbeat.as_mut().expect("guarded heartbeat").await }, if heartbeat.is_some() => {
                            heartbeat = None;
                            match result {
                                Ok(Ok(result)) if result.rows_affected() == 1 => {
                                    tracker.last_refresh_sent = heartbeat_sent_at;
                                }
                                Ok(Ok(_)) => {
                                    tracing::warn!(job_id = %job.job_id, owner = %self.owner_token, "Job lease ownership lost");
                                    return Ok(RunJobOutcome::LeaseLost(job.job_id));
                                }
                                Ok(Err(error)) => tracing::warn!(job_id = %job.job_id, %error, "Job heartbeat failed"),
                                Err(_) => tracing::warn!(job_id = %job.job_id, "Job heartbeat timed out"),
                            }
                        }
                        () = tokio::time::sleep_until(next_tick), if heartbeat.is_none() => {
                            let sent_at = tokio::time::Instant::now();
                            next_tick = sent_at + self.config.heartbeat_interval;
                            #[cfg(test)]
                            if self.fail_heartbeats.try_update(
                                std::sync::atomic::Ordering::SeqCst,
                                std::sync::atomic::Ordering::SeqCst,
                                |n| n.checked_sub(1),
                            ).is_ok() {
                                tracing::warn!(job_id = %job.job_id, "Synthetic heartbeat failure");
                                continue;
                            }
                            let update = sqlx::query(
                                "UPDATE jobs SET locked_at = NOW() WHERE job_id = $1 AND locked_by = $2"
                            )
                            .bind(job.job_id)
                            .bind(&self.owner_token)
                            .execute(self.state.db());
                            heartbeat_sent_at = sent_at;
                            heartbeat = Some(Box::pin(tokio::time::timeout(self.config.heartbeat_interval / 3, update)));
                        }
                    }
                };
                // The body has ended; if its handles haven't, the budget is
                // held by work that outlives the attempt (spawn_blocking
                // etc.) — say so. The early returns above (watchdog,
                // lease loss) drop the whole future and skip this check.
                if let Some(scope) = slot.note_held_past_attempt() {
                    tracing::info!(scope = ?scope,
                        "concurrency slot held past the attempt by the job body; \
                         the budget stays held until that work ends");
                }
                result
            }
            Err(yielded) => Err(yielded.into()),
        };
        // The body and all heartbeat futures have ended before finalization.
        if let Err(error) = job_result {
            let error_message = format!("{error:#}");
            // Ordered before the max-retries check so a cooperative shutdown
            // or an unknown-name release never escalates toward dead-letter.
            if error.downcast_ref::<JobYield>().is_some() {
                let result = sqlx::query(
                    "UPDATE jobs SET locked_by = NULL, locked_at = NULL
                     WHERE job_id = $1 AND locked_by = $2",
                )
                .bind(job.job_id)
                .bind(&self.owner_token)
                .execute(self.state.db())
                .await?;
                if result.rows_affected() != 1 {
                    tracing::warn!(job_id = %job.job_id, "Job yield release lost ownership");
                    return Ok(RunJobOutcome::LeaseLost(job.job_id));
                }
                tracing::info!(job_id = %job.job_id, reason = %error,
                    "Job yielded; released without charging an attempt");
                return Ok(RunJobOutcome::Released(job.job_id));
            }
            if error.downcast_ref::<UnknownJobType>().is_some() {
                // Age-scaled release, evaluated on the DB clock in the same
                // UPDATE as the release: 30s while the row is under
                // UNKNOWN_JOB_SLOW_AFTER old, hourly after that, and no match
                // (dead-letter below) past UNKNOWN_JOB_MAX_AGE.
                let result = sqlx::query(
                    "UPDATE jobs SET locked_by = NULL, locked_at = NULL,
                     run_at = NOW() + CASE
                       WHEN created_at > NOW() - $4::double precision * interval '1 second'
                       THEN $3::double precision * interval '1 second'
                       ELSE $5::double precision * interval '1 second' END
                     WHERE job_id = $1 AND locked_by = $2
                       AND created_at > NOW() - $6::double precision * interval '1 second'",
                )
                .bind(job.job_id)
                .bind(&self.owner_token)
                .bind(UNKNOWN_JOB_RELEASE_DELAY.as_secs_f64())
                .bind(UNKNOWN_JOB_SLOW_AFTER.as_secs_f64())
                .bind(UNKNOWN_JOB_SLOW_RELEASE_DELAY.as_secs_f64())
                .bind(UNKNOWN_JOB_MAX_AGE.as_secs_f64())
                .execute(self.state.db())
                .await?;
                if result.rows_affected() != 1 {
                    // Zero rows: ownership was lost, or the row is past
                    // UNKNOWN_JOB_MAX_AGE. dead_letter_owned re-checks
                    // ownership under FOR UPDATE, so a lost lease stays a
                    // LeaseLost and cannot dead-letter the new owner's row.
                    let count = job
                        .error_count
                        .checked_add(1)
                        .ok_or_else(|| color_eyre::eyre::eyre!("job error_count overflow"))?;
                    if !self.dead_letter_owned(&job, count, &error_message).await? {
                        tracing::warn!(job_id = %job.job_id, "Unknown-job release lost ownership");
                        return Ok(RunJobOutcome::LeaseLost(job.job_id));
                    }
                    tracing::error!(job_id = %job.job_id, job.name = %job.name, job.context = %job.context, error_count = count, error = %error_message,
                        "Job permanently failed - unknown job type past its age limit, moved to dead letter queue");
                    return Ok(RunJobOutcome::Completed(Box::new(Err(JobError(
                        job, error,
                    )))));
                }
                tracing::warn!(job_id = %job.job_id, name = %job.name,
                    "Unknown job type for this binary; released uncharged with an age-scaled delay");
                return Ok(RunJobOutcome::Released(job.job_id));
            }
            if error.downcast_ref::<InvalidJobPayload>().is_some() {
                let count = job
                    .error_count
                    .checked_add(1)
                    .ok_or_else(|| color_eyre::eyre::eyre!("job error_count overflow"))?;
                if !self.dead_letter_owned(&job, count, &error_message).await? {
                    return Ok(RunJobOutcome::LeaseLost(job.job_id));
                }
                tracing::error!(job_id = %job.job_id, job.name = %job.name, job.context = %job.context, error_count = count,
                    error = %error, error.detail = %error_message,
                    "Job permanently failed - payload is not deserializable, moved to dead letter queue without retries");
                return Ok(RunJobOutcome::Completed(Box::new(Err(JobError(
                    job, error,
                )))));
            }
            if job.error_count >= self.max_retries {
                let count = job
                    .error_count
                    .checked_add(1)
                    .ok_or_else(|| color_eyre::eyre::eyre!("job error_count overflow"))?;
                if !self.dead_letter_owned(&job, count, &error_message).await? {
                    return Ok(RunJobOutcome::LeaseLost(job.job_id));
                }
                tracing::error!(job_id = %job.job_id, job.name = %job.name, job.context = %job.context, error_count = count, error = %error_message,
                    "Job permanently failed - moved to dead letter queue");
            } else {
                let result = sqlx::query(
                    "UPDATE jobs SET locked_by = NULL, locked_at = NULL,
                     error_count = error_count + 1, last_error_message = $3,
                     last_failed_at = NOW(),
                     run_at = NOW() + POWER(2, error_count + 1) * interval '1 second'
                     WHERE job_id = $1 AND locked_by = $2 AND error_count < 2147483647",
                )
                .bind(job.job_id)
                .bind(&self.owner_token)
                .bind(&error_message)
                .execute(self.state.db())
                .await?;
                if result.rows_affected() != 1 {
                    tracing::warn!(job_id = %job.job_id, "Job failure finalization lost ownership");
                    return Ok(RunJobOutcome::LeaseLost(job.job_id));
                }
                tracing::warn!(job_id = %job.job_id, job.name = %job.name, job.context = %job.context, retry = job.error_count + 1, error = %error_message,
                    "Job failed, retry scheduled");
            }
            return Ok(RunJobOutcome::Completed(Box::new(Err(JobError(
                job, error,
            )))));
        }

        let result = sqlx::query("DELETE FROM jobs WHERE job_id = $1 AND locked_by = $2")
            .bind(job.job_id)
            .bind(&self.owner_token)
            .execute(self.state.db())
            .await?;
        if result.rows_affected() != 1 {
            tracing::warn!(job_id = %job.job_id, "Job completion lost ownership");
            return Ok(RunJobOutcome::LeaseLost(job.job_id));
        }
        Ok(RunJobOutcome::Completed(Box::new(Ok(RunJobSuccess(job)))))
    }

    async fn dead_letter_owned(
        &self,
        job: &JobFromDB,
        count: i32,
        message: &str,
    ) -> color_eyre::Result<bool> {
        let mut tx = self.state.db().begin().await?;
        let owned: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE job_id = $1 AND locked_by = $2 FOR UPDATE)",
        )
        .bind(job.job_id)
        .bind(&self.owner_token)
        .fetch_one(&mut *tx)
        .await?;
        if !owned {
            tracing::warn!(job_id = %job.job_id, "Dead-letter finalization lost ownership");
            return Ok(false);
        }
        sqlx::query(
            "INSERT INTO dead_letter_jobs (original_job_id, name, payload, context, priority,
              error_count, last_error_message, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(job.job_id)
        .bind(&job.name)
        .bind(&job.payload)
        .bind(&job.context)
        .bind(job.priority)
        .bind(count)
        .bind(message)
        .bind(job.created_at.to_sqlx())
        .execute(&mut *tx)
        .await?;
        let deleted = sqlx::query("DELETE FROM jobs WHERE job_id = $1 AND locked_by = $2")
            .bind(job.job_id)
            .bind(&self.owner_token)
            .execute(&mut *tx)
            .await?;
        if deleted.rows_affected() != 1 {
            return Err(color_eyre::eyre::eyre!(
                "owned dead-letter delete affected no rows"
            ));
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Job-type names whose per-process concurrency scope is saturated —
    /// their own `PerProcess` cap or `PerProcessShared` key's budget —
    /// for the claim query's exclusion list. In-memory only: one registry
    /// scan per claim, no DB work.
    fn saturated_job_types(&self) -> Vec<String> {
        R::job_names()
            .iter()
            .filter_map(|name| {
                let (scope, limit) = self.registry.concurrency(name).scope_and_limit(name)?;
                (self.config.type_concurrency.running(&scope) >= limit.get())
                    .then(|| (*name).to_owned())
            })
            .collect()
    }

    #[tracing::instrument(name = "worker.fetch_next_job", level = "trace", skip(self),
        fields(worker.id = %self.id, job.id = tracing::field::Empty,
            job.name = tracing::field::Empty, reclaim_window_secs = self.config.reclaim_window.as_secs()), err)]
    async fn fetch_next_job(&self) -> color_eyre::Result<Option<ClaimedJob>> {
        use sqlx::Row;
        let claim_sent_at = tokio::time::Instant::now();
        let saturated = self.saturated_job_types();
        let row = sqlx::query(
            "WITH candidate AS MATERIALIZED (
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
             JOIN candidate c ON u.job_id = c.job_id"
        )
        .bind(&self.owner_token)
        .bind(self.reclaim_window_micros)
        .bind(&saturated)
        .fetch_optional(self.state.db())
        .await?;
        let Some(row) = row else { return Ok(None) };
        let claimed = ClaimedJob {
            job: JobFromDB {
                job_id: row.try_get("job_id")?,
                name: row.try_get("name")?,
                payload: row.try_get("payload")?,
                priority: row.try_get("priority")?,
                run_at: row.try_get::<jiff_sqlx::Timestamp, _>("run_at")?.to_jiff(),
                created_at: row
                    .try_get::<jiff_sqlx::Timestamp, _>("created_at")?
                    .to_jiff(),
                context: row.try_get("context")?,
                error_count: row.try_get("error_count")?,
                last_error_message: row.try_get("last_error_message")?,
                last_failed_at: row
                    .try_get::<Option<jiff_sqlx::Timestamp>, _>("last_failed_at")?
                    .map(jiff_sqlx::Timestamp::to_jiff),
            },
            claim_sent_at,
            previous_locked_by: row.try_get("previous_locked_by")?,
            previous_error_count: row.try_get("previous_error_count")?,
        };
        let span = Span::current();
        span.record("job.id", claimed.job.job_id.to_string());
        span.record("job.name", &claimed.job.name);
        self.abandoned_jobs
            .lock()
            .unwrap()
            .remove(&claimed.job.job_id);
        if claimed.previous_locked_by.is_some() && claimed.previous_error_count >= self.max_retries
        {
            let message = claimed
                .job
                .last_error_message
                .as_deref()
                .unwrap_or("Job lease expired");
            if self
                .dead_letter_owned(&claimed.job, claimed.job.error_count, message)
                .await?
            {
                tracing::error!(job_id = %claimed.job.job_id,
                    job.name = %claimed.job.name,
                    job.context = %claimed.job.context,
                    previous_owner = ?claimed.previous_locked_by,
                    error_count = claimed.job.error_count,
                    "Job lease expired - moved to dead letter queue");
            }
            return Ok(None);
        }
        Ok(Some(claimed))
    }
}

fn panic_message(payload: &(dyn Any + Send)) -> &str {
    if let Some(message) = payload.downcast_ref::<String>() {
        message
    } else if let Some(message) = payload.downcast_ref::<&str>() {
        message
    } else {
        "non-string payload"
    }
}

/// Confirm the database has the schema this worker's SQL relies on.
///
/// The worker's queries are not checked at compile time against the app's
/// database, so an app that is missing cja migrations builds and boots
/// normally, then fails every `fetch_next_job` forever while cron keeps
/// enqueueing. Catching that here turns a silently dead worker into a failed
/// start.
///
/// Only a definite schema mismatch is an error. Anything else (database
/// unreachable, pool timeout) is left to the worker loop, which already
/// retries transient failures with backoff.
async fn verify_jobs_schema(db: &sqlx::PgPool) -> color_eyre::Result<()> {
    const UNDEFINED_COLUMN: &str = "42703";
    const UNDEFINED_TABLE: &str = "42P01";

    let checks = [
        "SELECT job_id, name, payload, priority, run_at, created_at, context, locked_by, \
         locked_at, error_count, last_error_message, last_failed_at FROM jobs LIMIT 0",
        "SELECT original_job_id, name, payload, context, priority, error_count, \
         last_error_message, created_at FROM dead_letter_jobs LIMIT 0",
    ];

    for check in checks {
        let Err(error) = sqlx::query(check).execute(db).await else {
            continue;
        };
        let schema_mismatch = error
            .as_database_error()
            .and_then(sqlx::error::DatabaseError::code)
            .is_some_and(|code| code == UNDEFINED_COLUMN || code == UNDEFINED_TABLE);
        if schema_mismatch {
            return Err(color_eyre::eyre::eyre!(
                "The jobs schema is missing cja migrations ({error}). The job worker cannot \
                 claim jobs until they are applied. If this app keeps its own copies of \
                 cja's migrations, copy the missing files (`cja sync-migrations`) and run \
                 them. If you are switching to `cja::db::run_migrations(&pool)` at \
                 startup, set `set_ignore_missing(true)` on your own migrator and keep any \
                 copies byte-identical to cja's; a database created by an older `cja new` \
                 scaffold has a divergent `AddJobErrorTracking` checksum and needs its \
                 `_sqlx_migrations` rows fixed by hand or a fresh database."
            ));
        }
        tracing::warn!(
            %error,
            "Could not verify the jobs schema at startup; continuing, the worker loop will retry"
        );
        return Ok(());
    }

    Ok(())
}

/// Release database locks held by a worker.
///
/// This should be called during graceful shutdown to immediately release any job locks
/// held by this worker, rather than waiting for lease expiry. Watchdog-abandoned
/// rows stay locked so a later claim records their failed attempt.
async fn cleanup_worker_locks<AppState: AS, R: JobRegistry<AppState>>(
    worker: &Worker<AppState, R>,
) -> color_eyre::Result<()> {
    tracing::info!(worker_id = %worker.id, "Releasing database locks");
    let abandoned: Vec<_> = worker
        .abandoned_jobs
        .lock()
        .unwrap()
        .iter()
        .copied()
        .collect();

    let result = sqlx::query(
        "UPDATE jobs
         SET locked_by = NULL, locked_at = NULL
         WHERE locked_by = $1 AND NOT (job_id = ANY($2::uuid[]))",
    )
    .bind(&worker.owner_token)
    .bind(&abandoned)
    .execute(worker.state.db())
    .await?;

    tracing::info!(
        worker_id = %worker.id,
        locks_released = result.rows_affected(),
        "Database locks released"
    );

    Ok(())
}

/// Start a job worker that processes jobs from the queue.
///
/// The worker will continuously poll for jobs and execute them using the provided registry.
/// Jobs are executed with automatic retry logic on failure.
///
/// # Arguments
///
/// * `app_state` - The application state containing database connection and configuration
/// * `registry` - The job registry that maps job names to their implementations
/// * `sleep_duration` - How long to sleep when no jobs are available. With an
///   idle poll gate, only permit holders sleep on this interval; permitless
///   workers park at admission.
/// * `max_retries` - Maximum number of times to retry a failed job before moving to the dead letter queue (default: 20)
/// * `shutdown_token` - Cancellation token for graceful shutdown. When cancelled, the worker
///   will stop accepting new jobs and release database locks before exiting.
/// * `config` - Heartbeat interval, reclaim window, local shutdown drain budget,
///   and optional shared idle poll gate
///
/// # Retry Behavior
///
/// When a job fails:
/// - The error count is incremented
/// - The error message and timestamp are recorded
/// - The job is requeued with exponential backoff: delay = `2^(error_count + 1)` seconds
///   (first retry: 2s, second: 4s, third: 8s, fourth: 16s, etc.)
/// - If `error_count` >= `max_retries`, the job is moved to the dead letter queue
///
/// # Maximum Runtime
///
/// Every job attempt runs under [`Job::MAX_RUNTIME`](crate::jobs::Job::MAX_RUNTIME) — a per-job-type
/// wall-clock limit defaulting to 15 minutes. Job types whose healthy attempts
/// run longer override it with a larger `Duration`. On expiry, the worker
/// drops the body future, stops heartbeating, releases the lease, and charges
/// the attempt as a normal retryable failure whose error message names the
/// limit. Each retry gets a fresh budget. The timeout cancels **async**
/// work only — work already inside `spawn_blocking` keeps running after the
/// drop, so jobs that hand work to blocking threads must bound it themselves.
///
/// # Per-Process Concurrency
///
/// A job type can declare [`Job::CONCURRENCY`](crate::jobs::Job::CONCURRENCY) =
/// `Concurrency::PerProcess(n)` to cap concurrent attempts per worker
/// process, or `Concurrency::PerProcessShared { key, limit }` to share a
/// named budget across job types (every type on a key must declare the same
/// `limit`; conflicts fail worker startup). Both are enforced at claim:
/// saturated scopes are excluded from the claim query, so a worker claims
/// the next runnable job of another type instead of parking behind the cap.
/// A claim that raced a same-process worker for the last slot is released
/// uncharged via `JobYield`. The slot is released when the attempt finalizes
/// (success, failure, `MAX_RUNTIME` expiry, yield, lease loss, shutdown
/// drain) — or, if the body moved a clone of its slot into `spawn_blocking`,
/// when that blocking work ends (the worker's handle covers standard paths;
/// the closure's handle extends the hold). Counts live in memory per process,
/// shared across worker tasks via `JobWorkerConfig::type_concurrency` —
/// process-shared by default (`ConcurrencyTracker::process_shared()`, also
/// `Default`); pass `ConcurrencyTracker::isolated()` to isolate embedded test
/// fleets. The cap bounds in-process resources only: with M processes, the
/// effective limit on an outside resource (API, quota) is cap x M.
///
/// # Graceful Shutdown
///
/// When the `shutdown_token` is cancelled:
/// - The worker stops polling for new jobs
/// - Any currently executing job gets a bounded drain to complete
/// - A cooperative body may return `Err(JobYield::new(...).into())` inside
///   that drain to have its row released uncharged
/// - Rows whose `name` this binary does not know are released uncharged on
///   an age-scaled delay (30s for the first hour of the row's life, hourly
///   after that, dead-letter past 14 days) instead of being charged and
///   retried
/// - Remaining owned locks are released after the drain without charging an attempt
///
/// # Transient Error Resilience
///
/// Errors from the worker loop itself (e.g. the database being unreachable while
/// trying to claim the next job, such as a pool acquire timeout during a brief
/// database stall) are NOT fatal. They are logged at ERROR level and the worker
/// retries with exponential backoff (starting at 1 second, doubling up to a
/// 30 second cap, resetting after the next successful tick). This keeps a
/// transient database hiccup from killing the worker task — and with it, apps
/// that join on all worker tasks. Job execution failures are unaffected by this:
/// they continue to use the per-job retry machinery described above.
///
/// # Schema Check
///
/// Before polling, the worker confirms the `jobs` and `dead_letter_jobs`
/// tables have the columns its queries use, and returns an error if the
/// database is missing cja migrations. Without this an out-of-date schema
/// boots fine and then fails every claim silently. A database that is merely
/// unreachable at startup is not an error; see transient error resilience
/// above.
///
/// # Lease Timing
///
/// If a worker crashes or becomes unresponsive while processing a job, the job will remain
/// locked in the database. `JobWorkerConfig` defaults to a 30-second heartbeat,
/// a 120-second reclaim window, and the shutdown budget's job drain (1 second
/// when unset). An expired lock is charged as a failed attempt.
///
/// # Example
///
/// ```ignore
/// use std::time::Duration;
/// use tokio_util::sync::CancellationToken;
///
/// let shutdown_token = CancellationToken::new();
/// let worker_token = shutdown_token.clone();
///
/// // Start worker with the default heartbeat, reclaim, and drain settings
/// tokio::spawn(async move {
///     cja::jobs::worker::job_worker(
///         app_state,
///         registry,
///         Duration::from_secs(60),      // poll every 60s when idle
///         20,                            // max 20 retries
///         worker_token,                  // for graceful shutdown
///         Default::default(),
///     ).await.unwrap();
/// });
///
/// // Later, trigger shutdown
/// shutdown_token.cancel();
/// ```
pub async fn job_worker<AppState: AS>(
    app_state: AppState,
    registry: impl JobRegistry<AppState>,
    sleep_duration: Duration,
    max_retries: i32,
    shutdown_token: CancellationToken,
    config: JobWorkerConfig,
) -> color_eyre::Result<()> {
    if max_retries < 0 {
        return Err(color_eyre::eyre::eyre!("max_retries must be nonnegative"));
    }
    let worker = Worker::new(
        app_state,
        registry,
        sleep_duration,
        max_retries,
        shutdown_token.clone(),
        config,
    )?;

    verify_jobs_schema(worker.state.db()).await?;

    let mut tick_error_backoff = TICK_ERROR_BACKOFF_BASE;
    let gate = worker.config.idle_poll_gate.clone();
    let mut permit: Option<SemaphorePermit<'_>> = None;
    let mut after_job = false;

    loop {
        let claim_kind = if let Some(gate) = &gate {
            match admit_claim(gate, &mut permit, after_job, &shutdown_token).await {
                Some(kind) => kind,
                None => break,
            }
        } else {
            ClaimKind::Periodic
        };
        #[cfg(test)]
        let claim_guard = gate.as_ref().map(|gate| gate.0.probe.claim(claim_kind));
        #[cfg(not(test))]
        let _ = claim_kind;
        let fetched = tokio::select! {
            result = worker.fetch_next_job() => result,
            () = shutdown_token.cancelled() => break,
        };
        #[cfg(test)]
        if let Some(gate) = &gate {
            use std::sync::atomic::Ordering::SeqCst;
            if matches!(claim_kind, ClaimKind::Periodic) && matches!(fetched.as_ref(), Ok(None)) {
                gate.0.probe.empty_periodic.fetch_add(1, SeqCst);
            }
            if fetched.is_err() {
                gate.0.probe.errors.fetch_add(1, SeqCst);
            }
        }
        #[cfg(test)]
        drop(claim_guard);
        let result = match fetched {
            Ok(Some(job)) => {
                drop(permit.take());
                after_job = gate.is_some();
                match run_claimed_job(&worker, job, &shutdown_token).await {
                    Some(result) => result,
                    None => break,
                }
            }
            Ok(None) => {
                after_job = false;
                if gate.is_some() && permit.is_none() {
                    Ok(())
                } else {
                    tokio::select! {
                        () = tokio::time::sleep(worker.sleep_duration) => Ok(()),
                        () = shutdown_token.cancelled() => break,
                    }
                }
            }
            Err(error) => Err(error),
        };
        match result {
            Ok(()) => {
                tick_error_backoff = TICK_ERROR_BACKOFF_BASE;
            }
            Err(error) => {
                drop(permit.take());
                after_job = false;
                // A tick error here is a transient infrastructure failure
                // (e.g. couldn't reach the database to claim a job), not a
                // job failure — jobs have their own retry machinery. Log it
                // and retry with backoff instead of killing the worker,
                // which would take down apps that join on all worker tasks.
                tracing::error!(
                    worker_id = %worker.id,
                    error = %format!("{error:#}"),
                    backoff_secs = tick_error_backoff.as_secs(),
                    "Worker tick failed; backing off before retrying"
                );

                tokio::select! {
                    () = tokio::time::sleep(tick_error_backoff) => {}
                    () = shutdown_token.cancelled() => {
                        tracing::info!(worker_id = %worker.id, "Job worker shutdown requested");
                        break;
                    }
                }

                tick_error_backoff = (tick_error_backoff * 2).min(TICK_ERROR_BACKOFF_MAX);
            }
        }
    }

    drop(permit);
    cleanup_worker_locks(&worker).await?;
    tracing::info!(worker_id = %worker.id, "Job worker shutdown complete");
    Ok(())
}

async fn admit_claim<'a>(
    gate: &'a IdlePollGate,
    permit: &mut Option<SemaphorePermit<'a>>,
    after_job: bool,
    shutdown_token: &CancellationToken,
) -> Option<ClaimKind> {
    if after_job {
        return Some(ClaimKind::AfterJob);
    }
    if permit.is_some() {
        return Some(ClaimKind::Periodic);
    }
    #[cfg(test)]
    let _waiting = gate.0.probe.waiting();
    tokio::select! {
        biased;
        () = shutdown_token.cancelled() => None,
        acquired = gate.0.periodic_claims.acquire() => {
            *permit = Some(acquired.expect("idle poll semaphore is never closed"));
            Some(ClaimKind::Periodic)
        }
        () = gate.0.wake.notified() => Some(ClaimKind::Notified),
    }
}

async fn run_claimed_job<AppState: AS, R: JobRegistry<AppState>>(
    worker: &Worker<AppState, R>,
    job: ClaimedJob,
    shutdown_token: &CancellationToken,
) -> Option<color_eyre::Result<()>> {
    let mut running = std::pin::pin!(worker.run_next_job(job));
    let run_result = tokio::select! {
        result = &mut running => result,
        () = shutdown_token.cancelled() => {
            match tokio::time::timeout(worker.config.shutdown_drain_timeout, &mut running).await {
                Ok(result) => result,
                Err(_) => return None,
            }
        }
    };
    // Fold the infrastructure error into `result` instead of
    // `?`-ing out: a transient failure while running/finalizing a
    // job (e.g. a DB blip during completion bookkeeping) must hit
    // the same backoff-and-retry arm as a fetch failure — never
    // kill the worker, which would take down apps that join on
    // all worker tasks.
    Some(match run_result {
        Ok(RunJobOutcome::Completed(result)) => {
            match *result {
                Ok(RunJobSuccess(job)) => {
                    tracing::info!(worker.id = %worker.id, job_id = %job.job_id, job.name = %job.name, job.context = %job.context, "Job Ran");
                }
                Err(job_error) => {
                    tracing::error!(worker.id = %worker.id, job_id = %job_error.0.job_id, job.name = %job_error.0.name, job.context = %job_error.0.context, error_count = %job_error.0.error_count, error_msg = %job_error.1, "Job Errored");
                }
            }
            Ok(())
        }
        Ok(RunJobOutcome::LeaseLost(job_id)) => {
            tracing::warn!(worker.id = %worker.id, %job_id, "Job lease lost; body stopped");
            Ok(())
        }
        Ok(RunJobOutcome::Released(job_id)) => {
            tracing::info!(worker.id = %worker.id, %job_id,
                "Job released without charge (yield or unknown job type)");
            Ok(())
        }
        Err(error) => Err(error),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_state::AppState;
    use crate::impl_job_registry;
    use crate::jobs::Job;
    use crate::server::cookies::CookieKey;
    use prost::Message as _;
    use tracing_subscriber::{Layer, layer::Context, prelude::*};

    #[derive(Clone)]
    struct RawFields(Arc<Mutex<Vec<String>>>);

    struct FieldVisitor<'a>(&'a mut Vec<String>);

    impl tracing::field::Visit for FieldVisitor<'_> {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.push(format!("{}={value:?}", field.name()));
        }
    }

    impl<S: tracing::Subscriber> Layer<S> for RawFields {
        fn on_new_span(
            &self,
            attrs: &tracing::span::Attributes<'_>,
            _id: &tracing::span::Id,
            _ctx: Context<'_, S>,
        ) {
            attrs.record(&mut FieldVisitor(&mut self.0.lock().unwrap()));
        }

        fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
            event.record(&mut FieldVisitor(&mut self.0.lock().unwrap()));
        }
    }

    #[derive(Clone)]
    struct TestAppState {
        db: sqlx::PgPool,
        cookie_key: CookieKey,
    }

    impl AppState for TestAppState {
        fn db(&self) -> &sqlx::PgPool {
            &self.db
        }

        fn version(&self) -> &'static str {
            "test"
        }

        fn cookie_key(&self) -> &CookieKey {
            &self.cookie_key
        }
    }

    #[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
    struct TestJob {
        id: String,
    }

    #[async_trait::async_trait]
    impl Job<TestAppState> for TestJob {
        const NAME: &'static str = "TestJob";

        async fn run(&self, _app_state: TestAppState) -> color_eyre::Result<()> {
            Ok(())
        }
    }

    #[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
    struct SuccessJob;

    #[async_trait::async_trait]
    impl Job<TestAppState> for SuccessJob {
        const NAME: &'static str = "SuccessJob";

        async fn run(&self, _app_state: TestAppState) -> color_eyre::Result<()> {
            Ok(())
        }
    }

    #[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
    struct FailureJob;

    #[async_trait::async_trait]
    impl Job<TestAppState> for FailureJob {
        const NAME: &'static str = "FailureJob";

        async fn run(&self, _app_state: TestAppState) -> color_eyre::Result<()> {
            Err(color_eyre::eyre::eyre!("synthetic job failure"))
        }
    }

    #[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
    struct PanicJob;

    #[async_trait::async_trait]
    impl Job<TestAppState> for PanicJob {
        const NAME: &'static str = "PanicJob";

        async fn run(&self, app_state: TestAppState) -> color_eyre::Result<()> {
            sqlx::query("UPDATE jobs SET context = 'started' WHERE name = $1")
                .bind(Self::NAME)
                .execute(app_state.db())
                .await?;
            panic!("fixture panic payload");
        }
    }

    #[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
    struct NormalProbeJob;

    #[async_trait::async_trait]
    impl Job<TestAppState> for NormalProbeJob {
        const NAME: &'static str = "NormalProbeJob";

        async fn run(&self, app_state: TestAppState) -> color_eyre::Result<()> {
            sqlx::query("INSERT INTO job_probe (marker) VALUES ('ran')")
                .execute(app_state.db())
                .await?;
            Ok(())
        }
    }

    #[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
    struct LongJob;

    #[async_trait::async_trait]
    impl Job<TestAppState> for LongJob {
        const NAME: &'static str = "LongJob";

        async fn run(&self, app_state: TestAppState) -> color_eyre::Result<()> {
            sqlx::query("UPDATE jobs SET context = 'started' WHERE name = $1")
                .bind(Self::NAME)
                .execute(app_state.db())
                .await?;
            // 60s: the boundary test's durable heartbeat waits must finish
            // observing their refreshes before the body completes (body
            // completion DELETEs the row). The other two LongJob users — the
            // watchdog test and the lost-ownership test — never reach body
            // completion: each ends via LeaseLost or abort.
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(())
        }
    }

    /// A job that treats shutdown as work to finish: on cancellation it
    /// performs a durable database write, THEN returns Ok. Used to prove the
    /// bounded drain lets a cooperative job complete its cleanup instead of
    /// being dropped mid-flight.
    #[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
    struct DrainCooperativeJob;

    #[async_trait::async_trait]
    impl Job<TestAppState> for DrainCooperativeJob {
        const NAME: &'static str = "DrainCooperativeJob";

        async fn run(&self, _app_state: TestAppState) -> color_eyre::Result<()> {
            Ok(())
        }

        async fn run_with_cancellation(
            &self,
            app_state: TestAppState,
            cancellation_token: CancellationToken,
            _slot: ConcurrencySlot,
        ) -> color_eyre::Result<()> {
            // Announce that the job body is running. A locked row only proves
            // the claim committed, not that the worker has the job yet.
            sqlx::query("UPDATE jobs SET context = 'started' WHERE name = $1")
                .bind(Self::NAME)
                .execute(app_state.db())
                .await?;
            // Park until shutdown is requested, then do the durable cleanup
            // that a dropped future would never get to run.
            cancellation_token.cancelled().await;
            sqlx::query("UPDATE jobs SET context = 'cooperatively-drained' WHERE name = $1")
                .bind(Self::NAME)
                .execute(app_state.db())
                .await?;
            Ok(())
        }
    }

    /// A job that ignores cancellation entirely and sleeps far longer than any
    /// drain. Used to prove the bounded drain expires and drops the future.
    #[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
    struct DrainStubbornJob;

    #[async_trait::async_trait]
    impl Job<TestAppState> for DrainStubbornJob {
        const NAME: &'static str = "DrainStubbornJob";

        async fn run(&self, app_state: TestAppState) -> color_eyre::Result<()> {
            sqlx::query("UPDATE jobs SET context = 'started' WHERE name = $1")
                .bind(Self::NAME)
                .execute(app_state.db())
                .await?;
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(())
        }
    }

    /// Announces start, then yields ([`JobYield`]) when shutdown is requested.
    #[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
    struct YieldingJob;

    #[async_trait::async_trait]
    impl Job<TestAppState> for YieldingJob {
        const NAME: &'static str = "YieldingJob";

        async fn run(&self, _app_state: TestAppState) -> color_eyre::Result<()> {
            Ok(())
        }

        async fn run_with_cancellation(
            &self,
            app_state: TestAppState,
            cancellation_token: CancellationToken,
            _slot: ConcurrencySlot,
        ) -> color_eyre::Result<()> {
            sqlx::query("UPDATE jobs SET context = 'started' WHERE name = $1")
                .bind(Self::NAME)
                .execute(app_state.db())
                .await?;
            cancellation_token.cancelled().await;
            Err(JobYield::new("test shutdown").into())
        }
    }

    /// Announces start, then returns a plain `Err` when shutdown is requested —
    /// the pre-yield behavior, kept as the charged contrast.
    #[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
    struct ChargedOnShutdownJob;

    #[async_trait::async_trait]
    impl Job<TestAppState> for ChargedOnShutdownJob {
        const NAME: &'static str = "ChargedOnShutdownJob";

        async fn run(&self, _app_state: TestAppState) -> color_eyre::Result<()> {
            Ok(())
        }

        async fn run_with_cancellation(
            &self,
            app_state: TestAppState,
            cancellation_token: CancellationToken,
            _slot: ConcurrencySlot,
        ) -> color_eyre::Result<()> {
            sqlx::query("UPDATE jobs SET context = 'started' WHERE name = $1")
                .bind(Self::NAME)
                .execute(app_state.db())
                .await?;
            cancellation_token.cancelled().await;
            Err(color_eyre::eyre::eyre!("simulated failure during shutdown"))
        }
    }

    /// A job whose body awaits forever but carries a short `MAX_RUNTIME`: the
    /// worker must drop it at the limit and charge the attempt.
    #[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
    struct HungJob;

    #[async_trait::async_trait]
    impl Job<TestAppState> for HungJob {
        const NAME: &'static str = "HungJob";
        const MAX_RUNTIME: Duration = Duration::from_secs(2);

        async fn run(&self, app_state: TestAppState) -> color_eyre::Result<()> {
            sqlx::query("UPDATE jobs SET context = 'started' WHERE name = $1")
                .bind(Self::NAME)
                .execute(app_state.db())
                .await?;
            std::future::pending::<()>().await;
            Ok(())
        }
    }

    /// A job whose body runs longer than a neighbour type's short limit
    /// (`HungJob`'s 2s) but under its own larger `MAX_RUNTIME`: the limit is
    /// per type, so this body must complete normally.
    #[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
    struct SlowJob;

    #[async_trait::async_trait]
    impl Job<TestAppState> for SlowJob {
        const NAME: &'static str = "SlowJob";
        const MAX_RUNTIME: Duration = Duration::from_secs(10);

        async fn run(&self, app_state: TestAppState) -> color_eyre::Result<()> {
            let error_count: i32 =
                sqlx::query_scalar("SELECT error_count FROM jobs WHERE name = $1")
                    .bind(Self::NAME)
                    .fetch_one(app_state.db())
                    .await?;
            sqlx::query("INSERT INTO job_probe (marker) VALUES ($1)")
                .bind(format!("error_count={error_count}"))
                .execute(app_state.db())
                .await?;
            tokio::time::sleep(Duration::from_secs(3)).await;
            Ok(())
        }
    }

    /// A job type capped at one concurrent attempt per process. `hang`
    /// bodies park on the cancellation token (yielding on shutdown) so a
    /// test can hold the single slot indefinitely; quick bodies finish at
    /// once. The `id` matches the enqueue context ("capped-<id>") so tests
    /// can observe exactly which row ran: the body rewrites the context to
    /// "started-<id>".
    #[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
    struct CappedJob {
        id: String,
        hang: bool,
    }

    #[async_trait::async_trait]
    impl Job<TestAppState> for CappedJob {
        const NAME: &'static str = "CappedJob";
        const CONCURRENCY: Concurrency = Concurrency::PerProcess(NonZeroUsize::new(1).unwrap());

        async fn run(&self, _app_state: TestAppState) -> color_eyre::Result<()> {
            Ok(())
        }

        async fn run_with_cancellation(
            &self,
            app_state: TestAppState,
            cancellation_token: CancellationToken,
            _slot: ConcurrencySlot,
        ) -> color_eyre::Result<()> {
            sqlx::query(
                "UPDATE jobs SET context = 'started-' || $1
                 WHERE name = $2 AND context = 'capped-' || $1",
            )
            .bind(&self.id)
            .bind(Self::NAME)
            .execute(app_state.db())
            .await?;
            if self.hang {
                cancellation_token.cancelled().await;
                return Err(JobYield::new("test shutdown").into());
            }
            Ok(())
        }
    }

    /// A capped type whose hung rows await forever past a short
    /// `MAX_RUNTIME`. The worker must drop the body at the limit, and that
    /// drop must release the single per-process slot so a second row of
    /// the same type can run (the arena `BACKUP_SLOT` wedge shape). Quick
    /// rows insert a probe marker and finish.
    #[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
    struct CappedHungJob {
        hang: bool,
    }

    #[async_trait::async_trait]
    impl Job<TestAppState> for CappedHungJob {
        const NAME: &'static str = "CappedHungJob";
        const CONCURRENCY: Concurrency = Concurrency::PerProcess(NonZeroUsize::new(1).unwrap());
        const MAX_RUNTIME: Duration = Duration::from_secs(1);

        async fn run(&self, app_state: TestAppState) -> color_eyre::Result<()> {
            if self.hang {
                sqlx::query(
                    "UPDATE jobs SET context = 'started-hung'
                     WHERE name = $1 AND context = 'capped-hung'",
                )
                .bind(Self::NAME)
                .execute(app_state.db())
                .await?;
                std::future::pending::<()>().await;
                Ok(())
            } else {
                sqlx::query("INSERT INTO job_probe (marker) VALUES ('capped-expiry-released')")
                    .execute(app_state.db())
                    .await?;
                Ok(())
            }
        }
    }

    /// A shared-key type on "archive": `hang` bodies park on the
    /// cancellation token (yielding on shutdown) so a test can hold the
    /// single shared slot indefinitely. The `id` matches the enqueue
    /// context ("shared-<id>") so tests can see which row ran: the body
    /// rewrites the context to "started-shared-<id>".
    #[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
    struct SharedArchiveJob {
        id: String,
        hang: bool,
    }

    #[async_trait::async_trait]
    impl Job<TestAppState> for SharedArchiveJob {
        const NAME: &'static str = "SharedArchiveJob";
        const CONCURRENCY: Concurrency = Concurrency::PerProcessShared {
            key: "archive",
            limit: NonZeroUsize::new(1).unwrap(),
        };

        async fn run(&self, _app_state: TestAppState) -> color_eyre::Result<()> {
            Ok(())
        }

        async fn run_with_cancellation(
            &self,
            app_state: TestAppState,
            cancellation_token: CancellationToken,
            _slot: ConcurrencySlot,
        ) -> color_eyre::Result<()> {
            sqlx::query(
                "UPDATE jobs SET context = 'started-shared-' || $1
                 WHERE name = $2 AND context = 'shared-' || $1",
            )
            .bind(&self.id)
            .bind(Self::NAME)
            .execute(app_state.db())
            .await?;
            if self.hang {
                cancellation_token.cancelled().await;
                return Err(JobYield::new("test shutdown").into());
            }
            Ok(())
        }
    }

    /// A shared-key type on "archive" whose body awaits forever past a
    /// 2s `MAX_RUNTIME` (2s, not `CappedHungJob`'s 1s: cross-type
    /// absence-window tests need margin). The worker must drop the body
    /// at the limit, and that drop must free the SHARED slot so a row of
    /// a DIFFERENT type on the same key can run.
    #[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
    struct SharedHungJob;

    #[async_trait::async_trait]
    impl Job<TestAppState> for SharedHungJob {
        const NAME: &'static str = "SharedHungJob";
        const CONCURRENCY: Concurrency = Concurrency::PerProcessShared {
            key: "archive",
            limit: NonZeroUsize::new(1).unwrap(),
        };
        const MAX_RUNTIME: Duration = Duration::from_secs(2);

        async fn run(&self, app_state: TestAppState) -> color_eyre::Result<()> {
            sqlx::query(
                "UPDATE jobs SET context = 'started-shared-hung'
                 WHERE name = $1 AND context = 'shared-hung'",
            )
            .bind(Self::NAME)
            .execute(app_state.db())
            .await?;
            std::future::pending::<()>().await;
            Ok(())
        }
    }

    /// A shared-key type on "archive" that finishes immediately, rewriting
    /// its context and leaving a probe marker so tests can observe exactly
    /// when the shared budget admitted it.
    #[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
    struct SharedQuickJob;

    #[async_trait::async_trait]
    impl Job<TestAppState> for SharedQuickJob {
        const NAME: &'static str = "SharedQuickJob";
        const CONCURRENCY: Concurrency = Concurrency::PerProcessShared {
            key: "archive",
            limit: NonZeroUsize::new(1).unwrap(),
        };

        async fn run(&self, app_state: TestAppState) -> color_eyre::Result<()> {
            sqlx::query(
                "UPDATE jobs SET context = 'started-quick'
                 WHERE name = $1 AND context = 'shared-quick'",
            )
            .bind(Self::NAME)
            .execute(app_state.db())
            .await?;
            sqlx::query("INSERT INTO job_probe (marker) VALUES ('shared-quick-ran')")
                .execute(app_state.db())
                .await?;
            Ok(())
        }
    }

    /// A shared-key type on "archive" that detaches `spawn_blocking` work
    /// holding its slot: the attempt returns at once, but the shared
    /// budget stays held until the blocking closure (3s) ends — the
    /// permit-lifetime semantics arena hand-rolls today. The detached
    /// `JoinHandle` is the mechanism, not a bug: awaiting it would
    /// re-couple the hold to the attempt. sqlx is async, so the closure
    /// captures the runtime handle before `spawn_blocking` and drives its
    /// marker inserts with `block_on`.
    #[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
    struct BlockingHoldJob;

    #[async_trait::async_trait]
    impl Job<TestAppState> for BlockingHoldJob {
        const NAME: &'static str = "BlockingHoldJob";
        const CONCURRENCY: Concurrency = Concurrency::PerProcessShared {
            key: "archive",
            limit: NonZeroUsize::new(1).unwrap(),
        };

        async fn run(&self, _app_state: TestAppState) -> color_eyre::Result<()> {
            Ok(())
        }

        async fn run_with_cancellation(
            &self,
            state: TestAppState,
            _cancellation_token: CancellationToken,
            slot: ConcurrencySlot,
        ) -> color_eyre::Result<()> {
            let handle = tokio::runtime::Handle::current();
            let pool = state.db().clone();
            tokio::task::spawn_blocking(move || {
                let _held = slot; // keep-alive: holds the shared budget for the closure
                handle
                    .block_on(
                        sqlx::query("INSERT INTO job_probe (marker) VALUES ('blocking-started')")
                            .execute(&pool),
                    )
                    .unwrap();
                std::thread::sleep(Duration::from_secs(3));
                handle
                    .block_on(
                        sqlx::query("INSERT INTO job_probe (marker) VALUES ('blocking-finished')")
                            .execute(&pool),
                    )
                    .unwrap();
            });
            Ok(())
        }
    }

    /// Conflict fixtures: same shared key, different limits — registered
    /// only in [`shared_conflict_jobs`]' registry below, never the main
    /// tests registry (a limit-2 declaration on "archive" would fail every
    /// other test's worker build).
    #[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
    struct ConflictAJob;

    #[async_trait::async_trait]
    impl Job<TestAppState> for ConflictAJob {
        const NAME: &'static str = "ConflictAJob";
        const CONCURRENCY: Concurrency = Concurrency::PerProcessShared {
            key: "archive",
            limit: NonZeroUsize::new(1).unwrap(),
        };

        async fn run(&self, _app_state: TestAppState) -> color_eyre::Result<()> {
            Ok(())
        }
    }

    #[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
    struct ConflictBJob;

    #[async_trait::async_trait]
    impl Job<TestAppState> for ConflictBJob {
        const NAME: &'static str = "ConflictBJob";
        const CONCURRENCY: Concurrency = Concurrency::PerProcessShared {
            key: "archive",
            limit: NonZeroUsize::new(2).unwrap(),
        };

        async fn run(&self, _app_state: TestAppState) -> color_eyre::Result<()> {
            Ok(())
        }
    }

    mod shared_conflict_jobs {
        use super::{ConflictAJob, ConflictBJob, TestAppState};
        crate::impl_job_registry!(TestAppState, ConflictAJob, ConflictBJob);
    }

    impl_job_registry!(
        TestAppState,
        TestJob,
        SuccessJob,
        FailureJob,
        PanicJob,
        NormalProbeJob,
        LongJob,
        DrainCooperativeJob,
        DrainStubbornJob,
        YieldingJob,
        ChargedOnShutdownJob,
        HungJob,
        SlowJob,
        CappedJob,
        CappedHungJob,
        SharedArchiveJob,
        SharedHungJob,
        SharedQuickJob,
        BlockingHoldJob
    );

    fn test_state(db: sqlx::PgPool) -> TestAppState {
        TestAppState {
            db,
            cookie_key: CookieKey::generate(),
        }
    }

    #[test]
    fn test_worker_config_defaults_and_validation() {
        let config = JobWorkerConfig::default();
        assert_eq!(config.heartbeat_interval, Duration::from_secs(30));
        assert_eq!(config.reclaim_window, Duration::from_mins(2));
        assert_eq!(
            config.shutdown_drain_timeout,
            crate::tasks::ShutdownBudget::from_env().job_drain
        );
        assert_eq!(config.validate().unwrap(), 120_000_000);

        let invalid = JobWorkerConfig {
            heartbeat_interval: Duration::ZERO,
            ..config.clone()
        };
        assert!(format!("{:#}", invalid.validate().unwrap_err()).contains("positive"));

        let invalid = JobWorkerConfig {
            heartbeat_interval: Duration::from_secs(2),
            reclaim_window: Duration::from_secs(5),
            ..config.clone()
        };
        let message = format!("{:#}", invalid.validate().unwrap_err());
        assert!(
            message.contains("2s") && message.contains("5s"),
            "{message}"
        );

        let invalid = JobWorkerConfig {
            heartbeat_interval: Duration::MAX,
            reclaim_window: Duration::MAX,
            ..config.clone()
        };
        assert!(format!("{:#}", invalid.validate().unwrap_err()).contains("three"));

        let beyond_pg = Duration::from_micros(i64::MAX as u64 + 1);
        let invalid = JobWorkerConfig {
            heartbeat_interval: beyond_pg,
            reclaim_window: beyond_pg * 3,
            ..config.clone()
        };
        assert!(
            format!("{:#}", invalid.validate().unwrap_err()).contains("heartbeat interval exceeds")
        );

        let invalid = JobWorkerConfig {
            reclaim_window: beyond_pg,
            ..config.clone()
        };
        assert!(
            format!("{:#}", invalid.validate().unwrap_err()).contains("reclaim window exceeds")
        );

        let invalid = JobWorkerConfig {
            heartbeat_interval: Duration::from_nanos(2),
            reclaim_window: Duration::from_nanos(6),
            ..config.clone()
        };
        assert!(
            format!("{:#}", invalid.validate().unwrap_err()).contains("positive query timeout")
        );

        let tiny_valid = JobWorkerConfig {
            heartbeat_interval: Duration::from_micros(3),
            reclaim_window: Duration::from_micros(9),
            ..config.clone()
        };
        assert_eq!(tiny_valid.validate().unwrap(), 9);
    }

    #[sqlx::test]
    async fn test_invalid_worker_config_fails_before_schema_access(db: sqlx::PgPool) {
        db.close().await;
        let error = job_worker(
            test_state(db),
            Jobs,
            Duration::from_millis(20),
            20,
            CancellationToken::new(),
            JobWorkerConfig {
                heartbeat_interval: Duration::from_secs(2),
                reclaim_window: Duration::from_secs(5),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(format!("{error:#}").contains("reclaim window"));
    }

    async fn wait_for<T, F, Fut>(check: F) -> T
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Option<T>>,
    {
        wait_for_up_to(Duration::from_secs(10), check).await
    }

    async fn wait_for_up_to<T, F, Fut>(limit: Duration, mut check: F) -> T
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Option<T>>,
    {
        tokio::time::timeout(limit, async {
            loop {
                if let Some(value) = check().await {
                    return value;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("expected durable job state within {limit:?}"))
    }

    /// Wait until the job body is executing. Cancelling as soon as the row is
    /// locked races the worker: the claim can be committed while the worker is
    /// still awaiting the response, and a cancel in that window correctly
    /// drops the fetch and releases the lock without ever running the job.
    async fn wait_until_started(db: &sqlx::PgPool, name: &str) {
        for _ in 0..200 {
            let context: Option<String> =
                sqlx::query_scalar("SELECT context FROM jobs WHERE name = $1")
                    .bind(name)
                    .fetch_optional(db)
                    .await
                    .unwrap();
            if context.as_deref() == Some("started") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("job {name} never started running");
    }

    /// DEV-2424 regression: with cap 1 and one `CappedJob` attempt running
    /// (hung), a second `CappedJob` row is not claimed even at higher
    /// priority, while a lower-priority job of another type is.
    #[sqlx::test]
    async fn test_capped_type_saturated_skips_to_other_types(db: sqlx::PgPool) {
        sqlx::query("CREATE TABLE job_probe (marker text NOT NULL)")
            .execute(&db)
            .await
            .unwrap();
        let state = test_state(db.clone());
        let tracker = ConcurrencyTracker::isolated();
        let config = JobWorkerConfig {
            heartbeat_interval: Duration::from_millis(300),
            reclaim_window: Duration::from_millis(1200),
            // Nonzero drain: the hung body yields on cancel, and the drain
            // window lets that release complete before the worker exits
            // (mirrors test_shutdown_yield_releases_uncharged).
            shutdown_drain_timeout: Duration::from_secs(5),
            idle_poll_gate: None,
            type_concurrency: tracker.clone(),
        };
        // Phase 1: only capped-a exists. Whichever worker wins the claim
        // hangs inside the body holding the single slot; the loser idles.
        CappedJob {
            id: "a".into(),
            hang: true,
        }
        .enqueue(state.clone(), "capped-a".into(), Some(10))
        .await
        .unwrap();
        let token = CancellationToken::new();
        let handles: Vec<_> = (0..2)
            .map(|_| {
                tokio::spawn(job_worker(
                    state.clone(),
                    Jobs,
                    Duration::from_millis(20),
                    20,
                    token.clone(),
                    config.clone(),
                ))
            })
            .collect();
        // started-a is written inside the body, after admission: once seen,
        // the slot is provably held for as long as this test runs.
        wait_for(|| async {
            let started: Option<String> = sqlx::query_scalar(
                "SELECT context FROM jobs WHERE name = 'CappedJob' AND context = 'started-a'",
            )
            .fetch_optional(&db)
            .await
            .unwrap();
            started.is_some().then_some(())
        })
        .await;
        // Phase 2: capped-b outranks the probe. The free worker must skip
        // capped-b (type saturated) and claim the probe instead.
        CappedJob {
            id: "b".into(),
            hang: true,
        }
        .enqueue(state.clone(), "capped-b".into(), Some(10))
        .await
        .unwrap();
        NormalProbeJob
            .enqueue(state.clone(), "normal".into(), None)
            .await
            .unwrap();
        wait_for(|| async {
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM job_probe")
                .fetch_one(&db)
                .await
                .unwrap();
            (count == 1).then_some(())
        })
        .await;
        let (error_count, locked_by, context): (i32, Option<String>, String) = sqlx::query_as(
            "SELECT error_count, locked_by, context FROM jobs WHERE context = 'capped-b'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(error_count, 0, "capped-b must never be charged");
        assert!(locked_by.is_none(), "capped-b must never be claimed");
        assert_eq!(context, "capped-b", "capped-b must never be dispatched");
        token.cancel();
        for handle in handles {
            handle.await.unwrap().unwrap();
        }
    }

    /// DEV-2424 regression: a claim that raced a same-process worker for
    /// the last slot (unsaturated at claim time, saturated by admission
    /// time) must be released uncharged without dispatching the body.
    /// Deterministic by construction: claim with an empty tracker, hold
    /// the slot from the test, then `run_next_job`.
    #[sqlx::test]
    async fn test_capped_claim_race_loser_releases_uncharged(db: sqlx::PgPool) {
        let state = test_state(db.clone());
        let tracker = ConcurrencyTracker::isolated();
        let worker = Worker::new(
            state,
            Jobs,
            Duration::from_millis(20),
            20,
            CancellationToken::new(),
            JobWorkerConfig {
                heartbeat_interval: Duration::from_millis(300),
                reclaim_window: Duration::from_millis(1200),
                shutdown_drain_timeout: Duration::ZERO,
                idle_poll_gate: None,
                type_concurrency: tracker.clone(),
            },
        )
        .unwrap();
        CappedJob {
            id: "a".into(),
            hang: false,
        }
        .enqueue(test_state(db.clone()), "capped-a".into(), None)
        .await
        .unwrap();
        let claimed = worker.fetch_next_job().await.unwrap().expect("claim");
        // The racing winner takes the last slot between our claim and our
        // admission.
        let _winner = tracker
            .try_acquire(
                ConcurrencyScope::Type(CappedJob::NAME.to_owned()),
                NonZeroUsize::new(1).unwrap(),
            )
            .expect("slot free");
        let outcome = worker.run_next_job(claimed).await.unwrap();
        assert!(matches!(outcome, RunJobOutcome::Released(_)));
        let (error_count, locked_by, locked_at, context): (
            i32,
            Option<String>,
            Option<jiff_sqlx::Timestamp>,
            String,
        ) = sqlx::query_as(
            "SELECT error_count, locked_by, locked_at, context FROM jobs WHERE name = 'CappedJob'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(error_count, 0, "a refused claim is never charged");
        assert!(locked_by.is_none() && locked_at.is_none(), "row released");
        assert_eq!(context, "capped-a", "body never dispatched");
    }

    /// DEV-2424: the slot must release when an attempt completes, or a
    /// cap-1 type deadlocks behind its own success. Two quick `CappedJob`s
    /// run sequentially under one worker.
    #[sqlx::test]
    async fn test_capped_slot_releases_on_completion(db: sqlx::PgPool) {
        let state = test_state(db.clone());
        CappedJob {
            id: "a".into(),
            hang: false,
        }
        .enqueue(state.clone(), "capped-a".into(), None)
        .await
        .unwrap();
        CappedJob {
            id: "b".into(),
            hang: false,
        }
        .enqueue(state.clone(), "capped-b".into(), None)
        .await
        .unwrap();
        let token = CancellationToken::new();
        let handle = tokio::spawn(job_worker(
            state,
            Jobs,
            Duration::from_millis(20),
            20,
            token.clone(),
            JobWorkerConfig {
                heartbeat_interval: Duration::from_millis(300),
                reclaim_window: Duration::from_millis(1200),
                shutdown_drain_timeout: Duration::ZERO,
                idle_poll_gate: None,
                type_concurrency: ConcurrencyTracker::isolated(),
            },
        ));
        // Both rows gone == both bodies ran AND both finalizations deleted
        // their rows, so the cancel below cannot race a finalization.
        wait_for(|| async {
            let remaining: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE name = 'CappedJob'")
                    .fetch_one(&db)
                    .await
                    .unwrap();
            (remaining == 0).then_some(())
        })
        .await;
        token.cancel();
        handle.await.unwrap().unwrap();
    }

    /// DEV-2424 regression: a hung capped attempt must free its per-process
    /// slot when `MAX_RUNTIME` expires — the arena `BACKUP_SLOT` wedge was a
    /// hung capped attempt starving every other row of its type. One worker,
    /// cap 1: the hung row takes the slot and is dropped at its 1s limit;
    /// the second row of the SAME type (which a leaked slot excludes from
    /// claims) must then run and leave its probe marker.
    #[sqlx::test]
    async fn test_capped_hung_job_releases_slot_on_max_runtime_expiry(db: sqlx::PgPool) {
        sqlx::query("CREATE TABLE job_probe (marker text NOT NULL)")
            .execute(&db)
            .await
            .unwrap();
        let state = test_state(db.clone());
        // Same priority: the hung row (enqueued first) claims first by
        // created_at, so the ordering is deterministic.
        CappedHungJob { hang: true }
            .enqueue(state.clone(), "capped-hung".into(), None)
            .await
            .unwrap();
        CappedHungJob { hang: false }
            .enqueue(state.clone(), "capped-quick".into(), None)
            .await
            .unwrap();
        let token = CancellationToken::new();
        let handle = tokio::spawn(job_worker(
            state,
            Jobs,
            Duration::from_millis(20),
            20,
            token.clone(),
            JobWorkerConfig {
                heartbeat_interval: Duration::from_millis(300),
                reclaim_window: Duration::from_millis(1200),
                // Nonzero drain: on cancel the worker may be mid re-hang on
                // the backed-off hung row; its 1s MAX_RUNTIME resolves
                // inside the drain window (mirrors the saturated test).
                shutdown_drain_timeout: Duration::from_secs(5),
                idle_poll_gate: None,
                type_concurrency: ConcurrencyTracker::isolated(),
            },
        ));
        // The quick row only becomes claimable once the expired attempt
        // released the single slot: with a leaked slot the claim exclusion
        // keeps every CappedHungJob row queued and this wait times out at
        // its 10s cap.
        wait_for(|| async {
            let count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM job_probe WHERE marker = 'capped-expiry-released'",
            )
            .fetch_one(&db)
            .await
            .unwrap();
            (count == 1).then_some(())
        })
        .await;
        // The hung attempt was charged through the MAX_RUNTIME expiry path
        // (not a plain failure): the message names the runtime limit.
        // error_count >= 1 rather than == 1: a slow machine can reclaim the
        // backed-off row (4s delay) and charge it again before this poll —
        // the message check still ties the charge to the expiry arm.
        wait_for(|| async {
            let row: Option<(i32, Option<String>, Option<String>)> = sqlx::query_as(
                "SELECT error_count, locked_by, last_error_message
                 FROM jobs WHERE name = 'CappedHungJob' AND context = 'started-hung'",
            )
            .fetch_optional(&db)
            .await
            .unwrap();
            let (count, owner, message) = row?;
            (count >= 1
                && owner.is_none()
                && message
                    .as_deref()
                    .is_some_and(|m| m.contains("max runtime")))
            .then_some(())
        })
        .await;
        token.cancel();
        handle.await.unwrap().unwrap();
    }

    /// The standard two-worker test config: fast heartbeat/reclaim, an
    /// isolated tracker (embedded fleets must not share counts with other
    /// tests' workers), and a caller-chosen drain.
    fn test_config(tracker: ConcurrencyTracker, drain: Duration) -> JobWorkerConfig {
        JobWorkerConfig {
            heartbeat_interval: Duration::from_millis(300),
            reclaim_window: Duration::from_millis(1200),
            shutdown_drain_timeout: drain,
            idle_poll_gate: None,
            type_concurrency: tracker,
        }
    }

    /// DEV-2431: types sharing a `PerProcessShared` key share ONE budget.
    /// With the holder hung, another type on the same key is excluded from
    /// claims (never claimed, never charged) while an unrelated type still
    /// flows. Under per-type scoping, the free worker would claim the quick
    /// row immediately and the context assertion would fail.
    #[sqlx::test]
    async fn test_shared_key_saturated_skips_to_other_types(db: sqlx::PgPool) {
        sqlx::query("CREATE TABLE job_probe (marker text NOT NULL)")
            .execute(&db)
            .await
            .unwrap();
        let state = test_state(db.clone());
        let tracker = ConcurrencyTracker::isolated();
        let config = test_config(tracker, Duration::from_secs(5));
        // Phase 1: only the holder exists. Whichever worker wins the claim
        // hangs inside the body holding the single shared slot; the loser
        // idles.
        SharedArchiveJob {
            id: "a".into(),
            hang: true,
        }
        .enqueue(state.clone(), "shared-a".into(), Some(10))
        .await
        .unwrap();
        let token = CancellationToken::new();
        let handles: Vec<_> = (0..2)
            .map(|_| {
                tokio::spawn(job_worker(
                    state.clone(),
                    Jobs,
                    Duration::from_millis(20),
                    20,
                    token.clone(),
                    config.clone(),
                ))
            })
            .collect();
        // started-shared-a is written inside the body, after admission:
        // once seen, the shared slot is provably held for as long as this
        // test runs.
        wait_for(|| async {
            let started: Option<String> = sqlx::query_scalar(
                "SELECT context FROM jobs WHERE name = 'SharedArchiveJob' \
                 AND context = 'started-shared-a'",
            )
            .fetch_optional(&db)
            .await
            .unwrap();
            started.is_some().then_some(())
        })
        .await;
        // Phase 2: a DIFFERENT type on the same key outranks the probe, but
        // the shared budget is held — the free worker must skip it and
        // claim the probe instead.
        SharedQuickJob
            .enqueue(state.clone(), "shared-quick".into(), Some(10))
            .await
            .unwrap();
        NormalProbeJob
            .enqueue(state.clone(), "normal".into(), None)
            .await
            .unwrap();
        wait_for(|| async {
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM job_probe")
                .fetch_one(&db)
                .await
                .unwrap();
            (count == 1).then_some(())
        })
        .await;
        let (error_count, locked_by, context): (i32, Option<String>, String) = sqlx::query_as(
            "SELECT error_count, locked_by, context FROM jobs WHERE context = 'shared-quick'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(error_count, 0, "the quick row must never be charged");
        assert!(locked_by.is_none(), "the quick row must never be claimed");
        assert_eq!(
            context, "shared-quick",
            "the quick row must never be dispatched"
        );
        token.cancel();
        for handle in handles {
            handle.await.unwrap().unwrap();
        }
    }

    /// DEV-2431: a hung holder on a shared key must free the SHARED slot at
    /// `MAX_RUNTIME` expiry so a different type on the key can run. Two
    /// workers (a single worker serializes attempts, making the test
    /// vacuous); the quick row is enqueued only after the holder provably
    /// starts.
    #[sqlx::test]
    async fn test_shared_key_hung_holder_frees_slot_on_max_runtime_expiry(db: sqlx::PgPool) {
        sqlx::query("CREATE TABLE job_probe (marker text NOT NULL)")
            .execute(&db)
            .await
            .unwrap();
        let state = test_state(db.clone());
        let config = test_config(
            ConcurrencyTracker::isolated(),
            // Nonzero drain: on cancel a worker may be mid re-hang on the
            // backed-off hung row; its 2s MAX_RUNTIME resolves inside the
            // drain window (mirrors the capped test).
            Duration::from_secs(5),
        );
        SharedHungJob
            .enqueue(state.clone(), "shared-hung".into(), None)
            .await
            .unwrap();
        let token = CancellationToken::new();
        let handles: Vec<_> = (0..2)
            .map(|_| {
                tokio::spawn(job_worker(
                    state.clone(),
                    Jobs,
                    Duration::from_millis(20),
                    20,
                    token.clone(),
                    config.clone(),
                ))
            })
            .collect();
        // If the quick row were claimable before the holder started, the
        // test would prove nothing — wait for the holder's marker first.
        wait_for(|| async {
            let started: Option<String> = sqlx::query_scalar(
                "SELECT context FROM jobs WHERE name = 'SharedHungJob' \
                 AND context = 'started-shared-hung'",
            )
            .fetch_optional(&db)
            .await
            .unwrap();
            started.is_some().then_some(())
        })
        .await;
        SharedQuickJob
            .enqueue(state.clone(), "shared-quick".into(), None)
            .await
            .unwrap();
        // Absence window: the 2s MAX_RUNTIME means the quick marker cannot
        // legitimately appear inside 1s of its enqueue (~1s of margin even
        // if a loaded runner observed the start a few hundred ms late);
        // under per-type scoping the free worker claims the quick row
        // within ~100ms and this assert fires.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while tokio::time::Instant::now() < deadline {
            let count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM job_probe WHERE marker = 'shared-quick-ran'",
            )
            .fetch_one(&db)
            .await
            .unwrap();
            assert_eq!(
                count, 0,
                "the shared budget must stay held through the window"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        // The expiry frees the shared slot; the quick row now runs.
        wait_for(|| async {
            let count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM job_probe WHERE marker = 'shared-quick-ran'",
            )
            .fetch_one(&db)
            .await
            .unwrap();
            (count == 1).then_some(())
        })
        .await;
        // The hung attempt was charged through the MAX_RUNTIME expiry path:
        // the message names the runtime limit. error_count >= 1 rather than
        // == 1: a slow machine can reclaim the backed-off row and charge it
        // again before this poll.
        wait_for(|| async {
            let row: Option<(i32, Option<String>, Option<String>)> = sqlx::query_as(
                "SELECT error_count, locked_by, last_error_message
                 FROM jobs WHERE name = 'SharedHungJob' AND context = 'started-shared-hung'",
            )
            .fetch_optional(&db)
            .await
            .unwrap();
            let (count, owner, message) = row?;
            (count >= 1
                && owner.is_none()
                && message
                    .as_deref()
                    .is_some_and(|m| m.contains("max runtime")))
            .then_some(())
        })
        .await;
        token.cancel();
        for handle in handles {
            handle.await.unwrap().unwrap();
        }
    }

    /// DEV-2431: a claim that raced a same-process worker for the last slot
    /// of a SHARED key (unsaturated at claim time, saturated by admission
    /// time) must be released uncharged without dispatching the body.
    /// Deterministic by construction: claim with an empty tracker, hold the
    /// shared scope from the test, then `run_next_job`.
    #[sqlx::test]
    async fn test_shared_key_claim_race_loser_releases_uncharged(db: sqlx::PgPool) {
        let state = test_state(db.clone());
        let tracker = ConcurrencyTracker::isolated();
        let worker = Worker::new(
            state,
            Jobs,
            Duration::from_millis(20),
            20,
            CancellationToken::new(),
            test_config(tracker.clone(), Duration::ZERO),
        )
        .unwrap();
        SharedQuickJob
            .enqueue(test_state(db.clone()), "shared-quick".into(), None)
            .await
            .unwrap();
        let claimed = worker.fetch_next_job().await.unwrap().expect("claim");
        // The racing winner takes the last shared slot between our claim
        // and our admission.
        let _winner = tracker
            .try_acquire(
                ConcurrencyScope::Shared("archive".to_owned()),
                NonZeroUsize::new(1).unwrap(),
            )
            .expect("shared slot free");
        let outcome = worker.run_next_job(claimed).await.unwrap();
        assert!(matches!(outcome, RunJobOutcome::Released(_)));
        let (error_count, locked_by, locked_at, context): (
            i32,
            Option<String>,
            Option<jiff_sqlx::Timestamp>,
            String,
        ) = sqlx::query_as(
            "SELECT error_count, locked_by, locked_at, context \
             FROM jobs WHERE name = 'SharedQuickJob'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(error_count, 0, "a refused claim is never charged");
        assert!(locked_by.is_none() && locked_at.is_none(), "row released");
        assert_eq!(context, "shared-quick", "body never dispatched");
    }

    /// DEV-2431: job types declaring the same shared key with conflicting
    /// limits fail worker build. `Worker` does not derive `Debug`, so
    /// `unwrap_err` does not compile — use let-else. Same key + same limit
    /// is legal: the main tests registry (four types on "archive", all
    /// limit 1) must still build.
    #[sqlx::test]
    async fn test_shared_key_conflicting_limits_fail_worker_build(db: sqlx::PgPool) {
        let state = test_state(db.clone());
        let Err(error) = Worker::new(
            state.clone(),
            shared_conflict_jobs::Jobs,
            Duration::from_millis(20),
            20,
            CancellationToken::new(),
            JobWorkerConfig::default(),
        ) else {
            panic!("conflicting shared-key limits must fail worker build");
        };
        let message = format!("{error:#}");
        assert!(message.contains("conflicting limits"), "{message}");
        assert!(
            message.contains("ConflictAJob") && message.contains("ConflictBJob"),
            "{message}"
        );
        assert!(message.contains('1') && message.contains('2'), "{message}");
        Worker::new(
            state,
            Jobs,
            Duration::from_millis(20),
            20,
            CancellationToken::new(),
            JobWorkerConfig::default(),
        )
        .unwrap();
    }

    /// DEV-2431: a body that moves its slot into `spawn_blocking` holds the
    /// shared budget until that blocking work ENDS, past its own attempt
    /// (row already deleted). The detached `JoinHandle` is the mechanism,
    /// not a bug — awaiting it would re-couple the hold to the attempt.
    #[sqlx::test]
    async fn test_slot_extension_holds_shared_slot_for_blocking_work(db: sqlx::PgPool) {
        sqlx::query("CREATE TABLE job_probe (marker text NOT NULL)")
            .execute(&db)
            .await
            .unwrap();
        let state = test_state(db.clone());
        let config = test_config(ConcurrencyTracker::isolated(), Duration::ZERO);
        BlockingHoldJob
            .enqueue(state.clone(), "blocking".into(), None)
            .await
            .unwrap();
        let token = CancellationToken::new();
        let handle = tokio::spawn(job_worker(
            state,
            Jobs,
            Duration::from_millis(20),
            20,
            token.clone(),
            config,
        ));
        // By the time this marker is visible the attempt may still be
        // finalizing, but the closure is provably holding its clone — the
        // only remaining handle once the worker's own drops.
        wait_for(|| async {
            let count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM job_probe WHERE marker = 'blocking-started'",
            )
            .fetch_one(&db)
            .await
            .unwrap();
            (count == 1).then_some(())
        })
        .await;
        SharedQuickJob
            .enqueue(test_state(db.clone()), "shared-quick".into(), None)
            .await
            .unwrap();
        // 1.5s is half the closure's 3s sleep — margin both ways on a
        // loaded runner — while a claim-poll cycle is tens of ms.
        let deadline = tokio::time::Instant::now() + Duration::from_millis(1500);
        while tokio::time::Instant::now() < deadline {
            let (locked_by, context): (Option<String>, String) =
                sqlx::query_as("SELECT locked_by, context FROM jobs WHERE name = 'SharedQuickJob'")
                    .fetch_one(&db)
                    .await
                    .unwrap();
            let markers: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM job_probe WHERE marker = 'shared-quick-ran'",
            )
            .fetch_one(&db)
            .await
            .unwrap();
            assert!(
                locked_by.is_none() && context == "shared-quick" && markers == 0,
                "the extended hold must keep the shared budget saturated"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        // The closure ends, the hold releases, and the quick row claims and
        // runs — proving the hold outlives the attempt AND releases when
        // the blocking work ends.
        wait_for(|| async {
            let count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM job_probe WHERE marker = 'blocking-finished'",
            )
            .fetch_one(&db)
            .await
            .unwrap();
            (count == 1).then_some(())
        })
        .await;
        wait_for(|| async {
            let count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM job_probe WHERE marker = 'shared-quick-ran'",
            )
            .fetch_one(&db)
            .await
            .unwrap();
            (count == 1).then_some(())
        })
        .await;
        token.cancel();
        handle.await.unwrap().unwrap();
    }

    #[test]
    fn test_concurrency_tracker_counts_and_releases() {
        let tracker = ConcurrencyTracker::isolated();
        let cap = NonZeroUsize::new(1).unwrap();
        // The two scope kinds are separate namespaces: a shared key spelled
        // like a job type name is a different budget from that type's
        // implicit per-type scope.
        let type_scope = ConcurrencyScope::Type("X".to_owned());
        let shared_scope = ConcurrencyScope::Shared("X".to_owned());
        assert_eq!(tracker.running(&type_scope), 0);
        let first = tracker
            .try_acquire(type_scope.clone(), cap)
            .expect("first slot");
        assert_eq!(tracker.running(&type_scope), 1);
        assert!(
            tracker.try_acquire(type_scope.clone(), cap).is_none(),
            "saturated"
        );
        let shared = tracker
            .try_acquire(shared_scope.clone(), cap)
            .expect("a shared scope spelled like a type name is a different budget");
        assert_eq!(tracker.running(&type_scope), 1);
        assert_eq!(tracker.running(&shared_scope), 1);
        drop(shared);
        assert_eq!(tracker.running(&shared_scope), 0, "guard releases on drop");
        drop(first);
        assert_eq!(tracker.running(&type_scope), 0, "guard releases on drop");
        // Bind, don't inline in assert!: a temporary guard drops at the end
        // of the assert statement, releasing the slot early.
        let second = tracker
            .try_acquire(type_scope.clone(), cap)
            .expect("reusable");
        // A clone is another handle on the SAME counted unit: the count
        // releases only when the last handle drops.
        let clone = second.clone();
        drop(second);
        assert_eq!(
            tracker.running(&type_scope),
            1,
            "a surviving clone keeps the slot held"
        );
        assert!(
            tracker.try_acquire(type_scope.clone(), cap).is_none(),
            "still saturated while a clone holds the slot"
        );
        // An untracked guard is inert — nothing counted, nothing released.
        drop(ConcurrencySlot::untracked());
        assert_eq!(
            tracker.running(&type_scope),
            1,
            "untracked guard must not touch counts; clone still held"
        );
        drop(clone);
        assert_eq!(tracker.running(&type_scope), 0);
    }

    #[sqlx::test]
    async fn test_panicking_job_is_charged_and_worker_continues(db: sqlx::PgPool) {
        sqlx::query("CREATE TABLE job_probe (marker text NOT NULL)")
            .execute(&db)
            .await
            .unwrap();
        let state = test_state(db.clone());
        PanicJob
            .enqueue(state.clone(), "panic".into(), None)
            .await
            .unwrap();
        let token = CancellationToken::new();
        let handle = tokio::spawn(job_worker(
            state.clone(),
            Jobs,
            Duration::from_millis(20),
            20,
            token.clone(),
            JobWorkerConfig {
                heartbeat_interval: Duration::from_millis(300),
                reclaim_window: Duration::from_millis(1200),
                shutdown_drain_timeout: Duration::ZERO,
                idle_poll_gate: None,
                type_concurrency: ConcurrencyTracker::isolated(),
            },
        ));
        wait_for(|| async {
            let row: Option<(i32, Option<String>, Option<String>)> = sqlx::query_as(
                "SELECT error_count, locked_by, last_error_message FROM jobs WHERE name = 'PanicJob'"
            ).fetch_optional(&db).await.unwrap();
            row.filter(|(count, owner, message)| *count == 1 && owner.is_none() && message.as_deref().is_some_and(|m| m.contains("fixture panic payload")))
        }).await;
        assert!(
            !handle.is_finished(),
            "handler panic must not stop the worker"
        );
        NormalProbeJob
            .enqueue(state, "normal".into(), None)
            .await
            .unwrap();
        wait_for(|| async {
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM job_probe")
                .fetch_one(&db)
                .await
                .unwrap();
            (count == 1).then_some(())
        })
        .await;
        token.cancel();
        handle.await.unwrap().unwrap();
    }

    /// DEV-2423 regression: a body that awaits forever must be dropped at its
    /// `MAX_RUNTIME`, charged as a retryable failure with the limit in the
    /// error message, and released (no lingering lock); the same worker must
    /// then claim a second job. Without enforcement, heartbeats keep the lease
    /// forever and this test times out in `wait_for`.
    #[sqlx::test]
    async fn test_max_runtime_drops_hung_job_and_worker_continues(db: sqlx::PgPool) {
        sqlx::query("CREATE TABLE job_probe (marker text NOT NULL)")
            .execute(&db)
            .await
            .unwrap();
        let state = test_state(db.clone());
        HungJob
            .enqueue(state.clone(), "hung".into(), None)
            .await
            .unwrap();
        NormalProbeJob
            .enqueue(state.clone(), "normal".into(), None)
            .await
            .unwrap();
        let token = CancellationToken::new();
        let handle = tokio::spawn(job_worker(
            state,
            Jobs,
            Duration::from_millis(20),
            20,
            token.clone(),
            JobWorkerConfig {
                heartbeat_interval: Duration::from_millis(300),
                reclaim_window: Duration::from_millis(1200),
                shutdown_drain_timeout: Duration::ZERO,
                idle_poll_gate: None,
                type_concurrency: ConcurrencyTracker::isolated(),
            },
        ));
        wait_until_started(&db, HungJob::NAME).await;
        // 2s limit + finalization, well inside the 10s wait_for cap.
        type Row = (
            i32,
            Option<String>,
            Option<String>,
            Option<jiff_sqlx::Timestamp>,
            f64,
        );
        let row: Row = wait_for(|| async {
            let row: Option<Row> = sqlx::query_as(
                "SELECT error_count, locked_by, last_error_message, locked_at,
                        EXTRACT(EPOCH FROM run_at - NOW())::double precision
                 FROM jobs WHERE name = 'HungJob'",
            )
            .fetch_optional(&db)
            .await
            .unwrap();
            row.filter(|(count, owner, message, locked_at, _)| {
                *count == 1
                    && owner.is_none()
                    && locked_at.is_none()
                    && message
                        .as_deref()
                        .is_some_and(|m| m.contains("max runtime") && m.contains("2s"))
            })
        })
        .await;
        assert!(
            row.4 > 0.0,
            "a timed-out attempt must be retried later (run_at in the future), got {}s",
            row.4
        );
        // The freed worker claims the second job.
        wait_for(|| async {
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM job_probe")
                .fetch_one(&db)
                .await
                .unwrap();
            (count == 1).then_some(())
        })
        .await;
        token.cancel();
        handle.await.unwrap().unwrap();
    }

    /// DEV-2423: the limit is per job TYPE. A body that outlives a
    /// neighbour type's short limit (2s) but stays under its own larger
    /// `MAX_RUNTIME` (10s) completes normally: the row is deleted after one
    /// uncharged attempt (`error_count` 0 at body time, nothing in
    /// `dead_letter_jobs`).
    #[sqlx::test]
    async fn test_max_runtime_body_past_neighbour_limit_completes(db: sqlx::PgPool) {
        sqlx::query("CREATE TABLE job_probe (marker text NOT NULL)")
            .execute(&db)
            .await
            .unwrap();
        let state = test_state(db.clone());
        SlowJob
            .enqueue(state.clone(), "slow".into(), None)
            .await
            .unwrap();
        let token = CancellationToken::new();
        let handle = tokio::spawn(job_worker(
            state,
            Jobs,
            Duration::from_millis(20),
            20,
            token.clone(),
            JobWorkerConfig {
                heartbeat_interval: Duration::from_millis(300),
                reclaim_window: Duration::from_millis(1200),
                shutdown_drain_timeout: Duration::ZERO,
                idle_poll_gate: None,
                type_concurrency: ConcurrencyTracker::isolated(),
            },
        ));
        // 3s body + finalization, well inside the 10s wait_for cap.
        wait_for(|| async {
            let remaining: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE name = 'SlowJob'")
                    .fetch_one(&db)
                    .await
                    .unwrap();
            (remaining == 0).then_some(())
        })
        .await;
        let marker: String = sqlx::query_scalar("SELECT marker FROM job_probe")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(marker, "error_count=0");
        let dead_lettered: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM dead_letter_jobs WHERE name = 'SlowJob'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(
            dead_lettered, 0,
            "a successful attempt must not dead-letter"
        );
        token.cancel();
        handle.await.unwrap().unwrap();
    }

    #[sqlx::test]
    async fn test_panics_dead_letter_with_final_count(db: sqlx::PgPool) {
        for max_retries in [0, 1] {
            let state = test_state(db.clone());
            PanicJob
                .enqueue(state.clone(), "terminal panic".into(), None)
                .await
                .unwrap();
            let id: uuid::Uuid =
                sqlx::query_scalar("SELECT job_id FROM jobs WHERE name = 'PanicJob'")
                    .fetch_one(&db)
                    .await
                    .unwrap();
            let token = CancellationToken::new();
            let handle = tokio::spawn(job_worker(
                state,
                Jobs,
                Duration::from_millis(20),
                max_retries,
                token.clone(),
                JobWorkerConfig {
                    heartbeat_interval: Duration::from_millis(300),
                    reclaim_window: Duration::from_millis(1200),
                    shutdown_drain_timeout: Duration::ZERO,
                    idle_poll_gate: None,
                    type_concurrency: ConcurrencyTracker::isolated(),
                },
            ));
            let count: i32 = wait_for(|| async {
                sqlx::query_scalar::<_, i32>(
                    "SELECT error_count FROM dead_letter_jobs WHERE original_job_id = $1",
                )
                .bind(id)
                .fetch_optional(&db)
                .await
                .unwrap()
            })
            .await;
            assert_eq!(count, max_retries + 1);
            let message: String = sqlx::query_scalar(
                "SELECT last_error_message FROM dead_letter_jobs WHERE original_job_id = $1",
            )
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
            assert!(message.contains("fixture panic payload"));
            token.cancel();
            handle.await.unwrap().unwrap();
        }
    }

    /// A cancellation-aware job must be allowed to finish its durable cleanup
    /// inside the bounded drain: the job observes cancellation, writes to the
    /// database, returns Ok, and the worker's normal completion bookkeeping
    /// (DELETE of the job row) runs — all before the worker exits. Without the
    /// drain, the future is dropped at the job's first cancellation checkpoint
    /// and the row survives (locked, then merely unlocked by cleanup).
    async fn run_worker_briefly(db: sqlx::PgPool) -> color_eyre::Result<()> {
        let app_state = TestAppState {
            db,
            cookie_key: CookieKey::generate(),
        };
        tokio::time::timeout(
            Duration::from_secs(5),
            job_worker(
                app_state,
                Jobs,
                Duration::from_millis(50),
                DEFAULT_MAX_RETRIES,
                CancellationToken::new(),
                JobWorkerConfig::default(),
            ),
        )
        .await
        .expect("a schema mismatch must end the worker at startup, not leave it polling")
    }

    /// The eyes incident: `AddJobErrorTracking` was never applied.
    #[sqlx::test]
    async fn test_worker_refuses_to_start_without_error_tracking_columns(db: sqlx::PgPool) {
        sqlx::query("ALTER TABLE jobs DROP COLUMN error_count")
            .execute(&db)
            .await
            .unwrap();

        let error = run_worker_briefly(db).await.unwrap_err();

        let message = format!("{error:#}");
        assert!(message.contains("error_count"), "{message}");
        assert!(message.contains("missing cja migrations"), "{message}");
    }

    #[sqlx::test]
    async fn test_worker_refuses_to_start_without_dead_letter_table(db: sqlx::PgPool) {
        sqlx::query("DROP TABLE dead_letter_jobs")
            .execute(&db)
            .await
            .unwrap();

        let error = run_worker_briefly(db).await.unwrap_err();

        let message = format!("{error:#}");
        assert!(message.contains("dead_letter_jobs"), "{message}");
        assert!(message.contains("missing cja migrations"), "{message}");
    }

    /// An unreachable database is the worker loop's problem, not a reason to
    /// refuse to start.
    #[sqlx::test]
    async fn test_schema_check_ignores_transient_database_errors(db: sqlx::PgPool) {
        db.close().await;

        verify_jobs_schema(&db)
            .await
            .expect("a closed pool is not a schema mismatch");
    }

    #[sqlx::test]
    async fn test_schema_check_passes_on_current_migrations(db: sqlx::PgPool) {
        verify_jobs_schema(&db).await.unwrap();
    }

    #[sqlx::test]
    async fn test_shutdown_drain_lets_a_cooperative_job_finish(db: sqlx::PgPool) {
        let app_state = TestAppState {
            db: db.clone(),
            cookie_key: CookieKey::generate(),
        };

        DrainCooperativeJob
            .clone()
            .enqueue(app_state.clone(), "drain-cooperative-test".to_owned(), None)
            .await
            .unwrap();

        let shutdown_token = CancellationToken::new();
        let worker_token = shutdown_token.clone();
        let handle = tokio::spawn(job_worker(
            app_state,
            Jobs,
            Duration::from_millis(10),
            20,
            worker_token,
            JobWorkerConfig {
                shutdown_drain_timeout: Duration::from_secs(10),
                ..Default::default()
            },
        ));

        wait_until_started(&db, DrainCooperativeJob::NAME).await;
        shutdown_token.cancel();

        tokio::time::timeout(Duration::from_secs(15), handle)
            .await
            .expect("worker must exit inside the drain window")
            .unwrap()
            .expect("worker must not error");

        // The job completed INSIDE the drain, so the success path's durable
        // bookkeeping (DELETE FROM jobs) ran. A row remaining here means the
        // future was dropped before the job could finish.
        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(
            remaining, 0,
            "cooperative job must complete (row deleted) inside the drain"
        );
    }

    /// A cancellation-ignoring job must be dropped at the drain deadline, not
    /// run to completion: the worker returns promptly after the drain expires
    /// and `cleanup_worker_locks` has released the row, so another worker (or
    /// a post-restart daemon) can take the job over instead of waiting out the
    /// full reclaim window.
    #[sqlx::test]
    async fn test_shutdown_drain_drops_a_non_cooperative_job(db: sqlx::PgPool) {
        let app_state = TestAppState {
            db: db.clone(),
            cookie_key: CookieKey::generate(),
        };

        DrainStubbornJob
            .clone()
            .enqueue(app_state.clone(), "drain-stubborn-test".to_owned(), None)
            .await
            .unwrap();

        let shutdown_token = CancellationToken::new();
        let worker_token = shutdown_token.clone();
        let handle = tokio::spawn(job_worker(
            app_state,
            Jobs,
            Duration::from_millis(10),
            20,
            worker_token,
            JobWorkerConfig {
                shutdown_drain_timeout: Duration::from_secs(2),
                ..Default::default()
            },
        ));

        wait_until_started(&db, DrainStubbornJob::NAME).await;
        let started = std::time::Instant::now();
        shutdown_token.cancel();

        // The job sleeps for 30 seconds ignoring cancellation; the worker must
        // give up after its 2-second drain instead of waiting that out.
        tokio::time::timeout(Duration::from_secs(15), handle)
            .await
            .expect("worker must return after the drain expires, not after the job finishes")
            .unwrap()
            .expect("worker must not error");
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "worker ran {:?}, longer than its 2s drain — the job future was not dropped",
            started.elapsed()
        );

        // cleanup_worker_locks must have run after the drop: the row stays
        // (unlike the cooperative case) but must be unlocked.
        let (locked_by,): (Option<String>,) =
            sqlx::query_as("SELECT locked_by FROM jobs WHERE name = $1")
                .bind(DrainStubbornJob::NAME)
                .fetch_one(&db)
                .await
                .unwrap();
        assert!(
            locked_by.is_none(),
            "dropped job's lock must be released by cleanup_worker_locks"
        );
        let count: i32 = sqlx::query_scalar("SELECT error_count FROM jobs WHERE name = $1")
            .bind(DrainStubbornJob::NAME)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(count, 0, "graceful drain does not charge a failed attempt");
        let dead_letters: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dead_letter_jobs")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(dead_letters, 0);
    }

    async fn assert_stubborn_drain(db: sqlx::PgPool, config: JobWorkerConfig) -> Duration {
        let app_state = TestAppState {
            db: db.clone(),
            cookie_key: CookieKey::generate(),
        };

        DrainStubbornJob
            .clone()
            .enqueue(app_state.clone(), "default-drain-test".to_owned(), None)
            .await
            .unwrap();

        let shutdown_token = CancellationToken::new();
        let worker_token = shutdown_token.clone();
        let handle = tokio::spawn(job_worker(
            app_state,
            Jobs,
            Duration::from_millis(10),
            20,
            worker_token,
            config,
        ));

        wait_until_started(&db, DrainStubbornJob::NAME).await;
        let started = std::time::Instant::now();
        shutdown_token.cancel();

        tokio::time::timeout(Duration::from_secs(10), handle)
            .await
            .expect("drain must be bounded")
            .unwrap()
            .expect("worker must not error");
        let elapsed = started.elapsed();

        let (locked_by,): (Option<String>,) =
            sqlx::query_as("SELECT locked_by FROM jobs WHERE name = $1")
                .bind(DrainStubbornJob::NAME)
                .fetch_one(&db)
                .await
                .unwrap();
        assert!(locked_by.is_none(), "lock must be released after drain");
        let count: i32 = sqlx::query_scalar("SELECT error_count FROM jobs WHERE name = $1")
            .bind(DrainStubbornJob::NAME)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(count, 0);
        let dead_letters: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dead_letter_jobs")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(dead_letters, 0);
        elapsed
    }

    /// Default worker config gives a running body a bounded, nonzero drain.
    #[sqlx::test]
    async fn test_job_worker_default_drains_for_bounded_time(db: sqlx::PgPool) {
        let config = JobWorkerConfig::default();
        let drain = config.shutdown_drain_timeout;
        let elapsed = assert_stubborn_drain(db, config).await;
        assert!(
            elapsed >= drain && elapsed < drain + Duration::from_secs(8),
            "elapsed {elapsed:?}, configured drain {drain:?}"
        );
    }

    #[sqlx::test]
    async fn test_job_worker_zero_drain_releases_uncharged(db: sqlx::PgPool) {
        let elapsed = assert_stubborn_drain(
            db,
            JobWorkerConfig {
                shutdown_drain_timeout: Duration::ZERO,
                ..Default::default()
            },
        )
        .await;
        assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    }

    /// A cooperative body that returns `JobYield` on shutdown must have its
    /// row released with `error_count`, the error columns, and `run_at`
    /// untouched — uncharged and immediately claimable again.
    #[sqlx::test]
    async fn test_shutdown_yield_releases_uncharged(db: sqlx::PgPool) {
        let state = test_state(db.clone());
        YieldingJob
            .enqueue(state.clone(), "yield-shutdown-test".into(), None)
            .await
            .unwrap();

        let shutdown_token = CancellationToken::new();
        let worker_token = shutdown_token.clone();
        let handle = tokio::spawn(job_worker(
            state,
            Jobs,
            Duration::from_millis(10),
            20,
            worker_token,
            JobWorkerConfig {
                shutdown_drain_timeout: Duration::from_secs(10),
                ..Default::default()
            },
        ));

        wait_until_started(&db, YieldingJob::NAME).await;
        shutdown_token.cancel();
        tokio::time::timeout(Duration::from_secs(15), handle)
            .await
            .expect("worker must exit inside the drain window")
            .unwrap()
            .expect("worker must not error");

        let locks: (Option<String>, Option<jiff_sqlx::Timestamp>) =
            sqlx::query_as("SELECT locked_by, locked_at FROM jobs WHERE name = $1")
                .bind(YieldingJob::NAME)
                .fetch_one(&db)
                .await
                .unwrap();
        assert!(locks.0.is_none(), "yield must unlock the row");
        assert!(locks.1.is_none(), "yield must clear locked_at");
        let charges: (i32, Option<String>, jiff_sqlx::Timestamp) = sqlx::query_as(
            "SELECT error_count, last_error_message, run_at FROM jobs WHERE name = $1",
        )
        .bind(YieldingJob::NAME)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(charges.0, 0, "yield must not charge an attempt");
        assert!(
            charges.1.is_none(),
            "yield must not record an error message"
        );
        assert!(
            charges.2.to_jiff() <= jiff::Timestamp::now(),
            "yield leaves run_at immediately claimable, not backed off"
        );
        let dead_letters: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dead_letter_jobs")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(dead_letters, 0);
    }

    /// The pre-yield behavior, kept as the charged contrast: a plain `Err`
    /// from a cancellation-aware body on shutdown charges a failed attempt.
    #[sqlx::test]
    async fn test_shutdown_plain_error_is_charged(db: sqlx::PgPool) {
        let state = test_state(db.clone());
        ChargedOnShutdownJob
            .enqueue(state.clone(), "charged-shutdown-test".into(), None)
            .await
            .unwrap();

        let shutdown_token = CancellationToken::new();
        let worker_token = shutdown_token.clone();
        let handle = tokio::spawn(job_worker(
            state,
            Jobs,
            Duration::from_millis(10),
            20,
            worker_token,
            JobWorkerConfig {
                shutdown_drain_timeout: Duration::from_secs(10),
                ..Default::default()
            },
        ));

        wait_until_started(&db, ChargedOnShutdownJob::NAME).await;
        shutdown_token.cancel();
        tokio::time::timeout(Duration::from_secs(15), handle)
            .await
            .expect("worker must exit inside the drain window")
            .unwrap()
            .expect("worker must not error");

        let row: (Option<String>, i32, Option<String>) = sqlx::query_as(
            "SELECT locked_by, error_count, last_error_message FROM jobs WHERE name = $1",
        )
        .bind(ChargedOnShutdownJob::NAME)
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(row.0.is_none());
        assert_eq!(row.1, 1, "a plain error on shutdown is charged");
        assert!(
            row.2
                .as_deref()
                .is_some_and(|m| m.contains("simulated failure during shutdown")),
            "last_error_message: {:?}",
            row.2
        );
    }

    /// Direct path (no worker loop): a cooperative yield whose lock was
    /// stolen by another owner must not unlock the new owner's row.
    #[sqlx::test]
    async fn test_yield_release_is_owner_guarded(db: sqlx::PgPool) {
        let state = test_state(db.clone());
        YieldingJob
            .enqueue(state.clone(), "yield-owner-guard-test".into(), None)
            .await
            .unwrap();

        let token = CancellationToken::new();
        let worker = std::sync::Arc::new(
            Worker::new(
                state,
                Jobs,
                Duration::from_millis(20),
                20,
                token.clone(),
                JobWorkerConfig::default(),
            )
            .unwrap(),
        );
        let claimed = worker.fetch_next_job().await.unwrap().unwrap();
        let job_id = claimed.job.job_id;
        let runner = tokio::spawn({
            let worker = std::sync::Arc::clone(&worker);
            async move { worker.run_next_job(claimed).await }
        });
        wait_until_started(&db, YieldingJob::NAME).await;
        // Steal the lease: the yield's release must not touch the new
        // owner's row.
        sqlx::query("UPDATE jobs SET locked_by = 'new-owner' WHERE job_id = $1")
            .bind(job_id)
            .execute(&db)
            .await
            .unwrap();
        token.cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(5), runner)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(outcome, RunJobOutcome::LeaseLost(id) if id == job_id));
        let row: (Option<String>, i32) =
            sqlx::query_as("SELECT locked_by, error_count FROM jobs WHERE job_id = $1")
                .bind(job_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(
            row.0.as_deref(),
            Some("new-owner"),
            "the new owner keeps the row"
        );
        assert_eq!(row.1, 0);
        let dead_letters: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dead_letter_jobs")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(dead_letters, 0);
    }

    /// Direct path (no worker loop, so `cleanup_worker_locks` never runs):
    /// the row's unlock can only have come from the yield intercept itself.
    #[sqlx::test]
    async fn test_yield_release_unlocks_via_the_yield_branch(db: sqlx::PgPool) {
        let state = test_state(db.clone());
        YieldingJob
            .enqueue(state.clone(), "yield-unlock-test".into(), None)
            .await
            .unwrap();

        let token = CancellationToken::new();
        let worker = std::sync::Arc::new(
            Worker::new(
                state,
                Jobs,
                Duration::from_millis(20),
                20,
                token.clone(),
                JobWorkerConfig::default(),
            )
            .unwrap(),
        );
        let claimed = worker.fetch_next_job().await.unwrap().unwrap();
        let job_id = claimed.job.job_id;
        let runner = tokio::spawn({
            let worker = std::sync::Arc::clone(&worker);
            async move { worker.run_next_job(claimed).await }
        });
        wait_until_started(&db, YieldingJob::NAME).await;
        token.cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(5), runner)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(outcome, RunJobOutcome::Released(id) if id == job_id));
        let row: (Option<String>, i32) =
            sqlx::query_as("SELECT locked_by, error_count FROM jobs WHERE job_id = $1")
                .bind(job_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert!(
            row.0.is_none(),
            "the unlock must come from the yield branch"
        );
        assert_eq!(row.1, 0);
    }

    /// Pin the intercept ordering: a yielding row already at `max_retries`
    /// is released uncharged, never dead-lettered.
    #[sqlx::test]
    async fn test_yield_at_max_retries_releases_without_dead_lettering(db: sqlx::PgPool) {
        let state = test_state(db.clone());
        YieldingJob
            .enqueue(state.clone(), "yield-max-retries-test".into(), None)
            .await
            .unwrap();
        sqlx::query("UPDATE jobs SET error_count = 20 WHERE name = $1")
            .bind(YieldingJob::NAME)
            .execute(&db)
            .await
            .unwrap();

        let token = CancellationToken::new();
        let worker = std::sync::Arc::new(
            Worker::new(
                state,
                Jobs,
                Duration::from_millis(20),
                20,
                token.clone(),
                JobWorkerConfig::default(),
            )
            .unwrap(),
        );
        let claimed = worker.fetch_next_job().await.unwrap().unwrap();
        let job_id = claimed.job.job_id;
        let runner = tokio::spawn({
            let worker = std::sync::Arc::clone(&worker);
            async move { worker.run_next_job(claimed).await }
        });
        wait_until_started(&db, YieldingJob::NAME).await;
        token.cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(5), runner)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(outcome, RunJobOutcome::Released(id) if id == job_id));
        let error_count: i32 = sqlx::query_scalar("SELECT error_count FROM jobs WHERE job_id = $1")
            .bind(job_id)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(error_count, 20, "the yield must not change error_count");
        let dead_letters: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dead_letter_jobs")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(dead_letters, 0, "a yield never dead-letters");
    }

    /// An unknown job name (rolling deploy: a newer binary enqueued a type
    /// this one predates) is released uncharged with a short delay instead of
    /// climbing the retry ladder toward a dead-letter. The delay is asserted
    /// against the DB clock: a 1s delay would fail the 20s lower bound.
    #[sqlx::test]
    async fn test_unknown_job_name_releases_uncharged_with_delay(db: sqlx::PgPool) {
        let job_id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO jobs (job_id, name, payload, priority, run_at, created_at, context)
             VALUES ($1, 'NoSuchJob', '{}', 0, NOW(), NOW(), 'unknown-type-test')",
        )
        .bind(job_id)
        .execute(&db)
        .await
        .unwrap();

        let worker = Worker::new(
            test_state(db.clone()),
            Jobs,
            Duration::from_millis(20),
            20,
            CancellationToken::new(),
            JobWorkerConfig::default(),
        )
        .unwrap();
        let claimed = worker.fetch_next_job().await.unwrap().unwrap();
        assert_eq!(claimed.job.job_id, job_id);
        assert!(claimed.previous_locked_by.is_none());

        let outcome = worker.run_next_job(claimed).await.unwrap();
        assert!(matches!(outcome, RunJobOutcome::Released(id) if id == job_id));

        let row: (Option<String>, i32, Option<String>, f64) = sqlx::query_as(
            "SELECT locked_by, error_count, last_error_message,
                    EXTRACT(EPOCH FROM run_at - NOW())::double precision
             FROM jobs WHERE job_id = $1",
        )
        .bind(job_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(row.0.is_none(), "unknown name must be released uncharged");
        assert_eq!(row.1, 0, "unknown name must not charge an attempt");
        assert!(row.2.is_none());
        assert!(
            (20.0..=31.0).contains(&row.3),
            "a fresh unknown row must back off ~30s, got {}s",
            row.3
        );
        let dead_letters: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dead_letter_jobs")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(dead_letters, 0);
    }

    /// An unknown-name row older than an hour is released on the hourly
    /// delay, still uncharged: rows a rolling deploy cannot pick up stop
    /// cycling every 30 seconds.
    #[sqlx::test]
    async fn test_unknown_job_name_old_row_releases_hourly(db: sqlx::PgPool) {
        let job_id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO jobs (job_id, name, payload, priority, run_at, created_at, context)
             VALUES ($1, 'NoSuchJob', '{}', 0, NOW(), NOW() - interval '2 hours', 'unknown-old-test')",
        )
        .bind(job_id)
        .execute(&db)
        .await
        .unwrap();

        let worker = Worker::new(
            test_state(db.clone()),
            Jobs,
            Duration::from_millis(20),
            20,
            CancellationToken::new(),
            JobWorkerConfig::default(),
        )
        .unwrap();
        let claimed = worker.fetch_next_job().await.unwrap().unwrap();
        assert_eq!(claimed.job.job_id, job_id);

        let outcome = worker.run_next_job(claimed).await.unwrap();
        assert!(matches!(outcome, RunJobOutcome::Released(id) if id == job_id));

        let row: (Option<String>, i32, Option<String>, f64) = sqlx::query_as(
            "SELECT locked_by, error_count, last_error_message,
                    EXTRACT(EPOCH FROM run_at - NOW())::double precision
             FROM jobs WHERE job_id = $1",
        )
        .bind(job_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(row.0.is_none());
        assert_eq!(row.1, 0, "an old unknown row is still not charged");
        assert!(row.2.is_none());
        assert!(
            (59.0 * 60.0..=61.0 * 60.0).contains(&row.3),
            "an unknown row older than 1h must back off ~1h, got {}s",
            row.3
        );
        let dead_letters: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dead_letter_jobs")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(dead_letters, 0);
    }

    /// An unknown-name row past the 14-day age limit dead-letters on its
    /// first sighting instead of cycling forever.
    #[sqlx::test]
    async fn test_unknown_job_name_past_age_limit_dead_letters(db: sqlx::PgPool) {
        let job_id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO jobs (job_id, name, payload, priority, run_at, created_at, context)
             VALUES ($1, 'NoSuchJob', '{}', 0, NOW(), NOW() - interval '15 days', 'unknown-aged-test')",
        )
        .bind(job_id)
        .execute(&db)
        .await
        .unwrap();

        let worker = Worker::new(
            test_state(db.clone()),
            Jobs,
            Duration::from_millis(20),
            20,
            CancellationToken::new(),
            JobWorkerConfig::default(),
        )
        .unwrap();
        let claimed = worker.fetch_next_job().await.unwrap().unwrap();
        assert_eq!(claimed.job.job_id, job_id);

        let outcome = worker.run_next_job(claimed).await.unwrap();
        assert!(
            matches!(&outcome, RunJobOutcome::Completed(result) if result.is_err()),
            "an unknown row past its age limit must dead-letter"
        );

        let row: (i32, String) = sqlx::query_as(
            "SELECT error_count, last_error_message FROM dead_letter_jobs
             WHERE original_job_id = $1",
        )
        .bind(job_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(
            row.0, 1,
            "an unknown row past its age limit dead-letters on the first sighting"
        );
        assert!(row.1.contains("Unknown job type"), "{}", row.1);
        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE job_id = $1")
            .bind(job_id)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(remaining, 0, "job row must be deleted after dead-lettering");
    }

    /// The age-limit dead-letter is owner-guarded: with the lease stolen
    /// before dispatch, the zero-row release must stay a `LeaseLost` and
    /// must not dead-letter the new owner's row.
    #[sqlx::test]
    async fn test_unknown_job_name_age_dead_letter_is_owner_guarded(db: sqlx::PgPool) {
        let job_id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO jobs (job_id, name, payload, priority, run_at, created_at, context)
             VALUES ($1, 'NoSuchJob', '{}', 0, NOW(), NOW() - interval '15 days', 'unknown-aged-steal-test')",
        )
        .bind(job_id)
        .execute(&db)
        .await
        .unwrap();

        let worker = Worker::new(
            test_state(db.clone()),
            Jobs,
            Duration::from_millis(20),
            20,
            CancellationToken::new(),
            JobWorkerConfig::default(),
        )
        .unwrap();
        let claimed = worker.fetch_next_job().await.unwrap().unwrap();
        assert_eq!(claimed.job.job_id, job_id);
        sqlx::query("UPDATE jobs SET locked_by = 'new-owner' WHERE job_id = $1")
            .bind(job_id)
            .execute(&db)
            .await
            .unwrap();

        let outcome = worker.run_next_job(claimed).await.unwrap();
        assert!(matches!(outcome, RunJobOutcome::LeaseLost(id) if id == job_id));

        let row: (Option<String>, i32) =
            sqlx::query_as("SELECT locked_by, error_count FROM jobs WHERE job_id = $1")
                .bind(job_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(
            row.0.as_deref(),
            Some("new-owner"),
            "the new owner keeps the row"
        );
        assert_eq!(row.1, 0);
        let dead_letters: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dead_letter_jobs")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(dead_letters, 0, "a stolen row must not be dead-lettered");
    }

    /// Fresh-row unknown-name release is owner-guarded: with the lease stolen
    /// between claim and dispatch, the release must not touch the new
    /// owner's row.
    #[sqlx::test]
    async fn test_unknown_job_release_is_owner_guarded(db: sqlx::PgPool) {
        let job_id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO jobs (job_id, name, payload, priority, run_at, created_at, context)
             VALUES ($1, 'NoSuchJob', '{}', 0, NOW(), NOW(), 'unknown-steal-test')",
        )
        .bind(job_id)
        .execute(&db)
        .await
        .unwrap();

        let worker = Worker::new(
            test_state(db.clone()),
            Jobs,
            Duration::from_millis(20),
            20,
            CancellationToken::new(),
            JobWorkerConfig::default(),
        )
        .unwrap();
        let claimed = worker.fetch_next_job().await.unwrap().unwrap();
        assert_eq!(claimed.job.job_id, job_id);
        sqlx::query("UPDATE jobs SET locked_by = 'new-owner' WHERE job_id = $1")
            .bind(job_id)
            .execute(&db)
            .await
            .unwrap();

        let outcome = worker.run_next_job(claimed).await.unwrap();
        assert!(matches!(outcome, RunJobOutcome::LeaseLost(id) if id == job_id));

        let row: (Option<String>, i32) =
            sqlx::query_as("SELECT locked_by, error_count FROM jobs WHERE job_id = $1")
                .bind(job_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(
            row.0.as_deref(),
            Some("new-owner"),
            "the release must not touch the new owner's row"
        );
        assert_eq!(row.1, 0);
        let dead_letters: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dead_letter_jobs")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(dead_letters, 0);
    }

    /// Pin the intercept ordering: an unknown-name row already at
    /// `max_retries` is released uncharged, never dead-lettered by the
    /// ordinary max-retries check.
    #[sqlx::test]
    async fn test_unknown_name_at_max_retries_releases_without_dead_lettering(db: sqlx::PgPool) {
        let job_id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO jobs (job_id, name, payload, priority, run_at, created_at, context, error_count)
             VALUES ($1, 'NoSuchJob', '{}', 0, NOW(), NOW(), 'unknown-max-retries-test', 20)",
        )
        .bind(job_id)
        .execute(&db)
        .await
        .unwrap();

        let worker = Worker::new(
            test_state(db.clone()),
            Jobs,
            Duration::from_millis(20),
            20,
            CancellationToken::new(),
            JobWorkerConfig::default(),
        )
        .unwrap();
        let claimed = worker.fetch_next_job().await.unwrap().unwrap();
        assert_eq!(claimed.job.job_id, job_id);

        let outcome = worker.run_next_job(claimed).await.unwrap();
        assert!(matches!(outcome, RunJobOutcome::Released(id) if id == job_id));

        let row: (i32, f64) = sqlx::query_as(
            "SELECT error_count, EXTRACT(EPOCH FROM run_at - NOW())::double precision
             FROM jobs WHERE job_id = $1",
        )
        .bind(job_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(row.0, 20, "the release must not change error_count");
        assert!(
            (20.0..=31.0).contains(&row.1),
            "a fresh unknown row still gets the 30s delay, got {}s",
            row.1
        );
        let dead_letters: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dead_letter_jobs")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(dead_letters, 0);
    }

    /// A payload that cannot be deserialized will never deserialize: it must
    /// dead-letter on the first attempt instead of retrying for ~12 days.
    #[sqlx::test]
    async fn test_undeserializable_payload_dead_letters_immediately(db: sqlx::PgPool) {
        let job_id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO jobs (job_id, name, payload, priority, run_at, created_at, context)
             VALUES ($1, 'TestJob', $2, 0, NOW(), NOW(), 'poison-payload-test')",
        )
        .bind(job_id)
        .bind(serde_json::json!({"unexpected": true}))
        .execute(&db)
        .await
        .unwrap();

        let token = CancellationToken::new();
        let handle = tokio::spawn(job_worker(
            test_state(db.clone()),
            Jobs,
            Duration::from_millis(20),
            20,
            token.clone(),
            JobWorkerConfig::default(),
        ));

        let row: (i32, String) = wait_for(|| async {
            sqlx::query_as(
                "SELECT error_count, last_error_message FROM dead_letter_jobs
                 WHERE original_job_id = $1",
            )
            .bind(job_id)
            .fetch_optional(&db)
            .await
            .unwrap()
        })
        .await;
        assert_eq!(
            row.0, 1,
            "poison payload must dead-letter on the first attempt"
        );
        assert!(row.1.contains("not deserializable"), "{}", row.1);
        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE job_id = $1")
            .bind(job_id)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(remaining, 0, "job row must be deleted after dead-lettering");
        token.cancel();
        handle.await.unwrap().unwrap();
    }

    type CapturedLog = (String, opentelemetry_proto::tonic::logs::v1::LogRecord);
    type ExpectedOutcome = (
        &'static str,
        opentelemetry_proto::tonic::logs::v1::SeverityNumber,
        Vec<(
            &'static str,
            opentelemetry_proto::tonic::common::v1::any_value::Value,
        )>,
    );

    async fn capture_job_outcome(
        db: sqlx::PgPool,
        name: &str,
        context: &str,
        max_retries: i32,
    ) -> (uuid::Uuid, uuid::Uuid, Vec<CapturedLog>) {
        use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;

        let captures = Arc::new(Mutex::new(Vec::<(String, Vec<u8>)>::new()));
        let requests = captures.clone();
        let app =
            axum::Router::new().fallback(move |uri: axum::http::Uri, body: axum::body::Bytes| {
                let requests = requests.clone();
                async move {
                    requests
                        .lock()
                        .unwrap()
                        .push((uri.path().into(), body.to_vec()));
                    axum::http::StatusCode::OK
                }
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let sink = crate::setup::posthog_test_support::PostHogSink::build(
            &crate::setup::posthog_test_support::PostHogConfig::new_for_tests(
                host,
                "phc_test",
                tracing_subscriber::filter::LevelFilter::TRACE,
                1.0,
            ),
            "worker-outcome-test",
            None,
            None,
            8192,
        )
        .unwrap();
        let subscriber =
            tracing_subscriber::registry().with(sink.log_bridge().with_filter(sink.filter()));

        let job_id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO jobs (job_id, name, payload, priority, run_at, created_at, context, error_count)
             VALUES ($1, $2, $3, 0, NOW(), NOW(), $4, 0)",
        )
        .bind(job_id)
        .bind(name)
        .bind(serde_json::Value::Null)
        .bind(context)
        .execute(&db)
        .await
        .unwrap();
        let worker = Worker::new(
            test_state(db),
            Jobs,
            Duration::from_millis(20),
            max_retries,
            CancellationToken::new(),
            JobWorkerConfig::default(),
        )
        .unwrap();
        {
            let _guard = tracing::subscriber::set_default(subscriber);
            let claimed = worker.fetch_next_job().await.unwrap().unwrap();
            assert_eq!(claimed.job.job_id, job_id);
            assert!(matches!(
                run_claimed_job(&worker, claimed, &CancellationToken::new()).await,
                Some(Ok(()))
            ));
        }
        sink.shutdown_handle().shutdown().await;
        let logs = captures
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| path == "/i/v1/logs")
            .flat_map(|(_, body)| {
                ExportLogsServiceRequest::decode(body.as_slice())
                    .unwrap()
                    .resource_logs
            })
            .flat_map(|resource| resource.scope_logs)
            .flat_map(|scope| {
                let name = scope.scope.expect("instrumentation scope").name;
                scope
                    .log_records
                    .into_iter()
                    .map(move |record| (name.clone(), record))
            })
            .collect();
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        (worker.id, job_id, logs)
    }

    fn assert_job_outcome_logs(
        logs: &[CapturedLog],
        job_id: uuid::Uuid,
        name: &str,
        context: &str,
        expected: &[ExpectedOutcome],
    ) {
        use opentelemetry_proto::tonic::common::v1::any_value::Value;

        let mut missing_identity = Vec::new();
        let mut previous_index = None;
        for (body, severity, fields) in expected {
            let matches = logs
                .iter()
                .enumerate()
                .filter(|(_, (_, record))| {
                    record.body.as_ref().and_then(|body| body.value.as_ref())
                        == Some(&Value::StringValue((*body).into()))
                        && record.attributes.iter().any(|attribute| {
                            attribute.key == "job_id"
                                && attribute
                                    .value
                                    .as_ref()
                                    .and_then(|value| value.value.as_ref())
                                    == Some(&Value::StringValue(job_id.to_string()))
                        })
                })
                .collect::<Vec<_>>();
            assert_eq!(matches.len(), 1, "expected one {body} record for {job_id}");
            let (index, (scope, record)) = matches[0];
            if let Some(previous_index) = previous_index {
                assert!(previous_index < index, "{body} was exported out of order");
            }
            previous_index = Some(index);
            assert_eq!(scope, "cja::jobs::worker", "{body} scope");
            assert_eq!(record.severity_number, *severity as i32, "{body} severity");
            let severity_text = match severity {
                opentelemetry_proto::tonic::logs::v1::SeverityNumber::Info => "INFO",
                opentelemetry_proto::tonic::logs::v1::SeverityNumber::Warn => "WARN",
                opentelemetry_proto::tonic::logs::v1::SeverityNumber::Error => "ERROR",
                _ => panic!("unexpected test severity: {severity:?}"),
            };
            assert_eq!(record.severity_text, severity_text, "{body} severity text");
            for (key, value) in [
                ("job.name", Value::StringValue(name.into())),
                ("job.context", Value::StringValue(context.into())),
            ] {
                if !record.attributes.iter().any(|attribute| {
                    attribute.key == key
                        && attribute
                            .value
                            .as_ref()
                            .and_then(|value| value.value.as_ref())
                            == Some(&value)
                }) {
                    missing_identity.push(format!("{body}: missing {key}={value:?}"));
                }
            }
            for (key, value) in fields {
                assert!(
                    record.attributes.iter().any(|attribute| {
                        attribute.key == *key
                            && attribute
                                .value
                                .as_ref()
                                .and_then(|value| value.value.as_ref())
                                == Some(value)
                    }),
                    "{body}: missing {key}={value:?}"
                );
            }
        }
        assert!(
            missing_identity.is_empty(),
            "{}",
            missing_identity.join("\n")
        );
    }

    #[sqlx::test]
    async fn job_outcome_success_has_identity(db: sqlx::PgPool) {
        use opentelemetry_proto::tonic::{common::v1::any_value::Value, logs::v1::SeverityNumber};
        let context = "manual-success";
        let (worker_id, job_id, logs) =
            capture_job_outcome(db, <SuccessJob as Job<TestAppState>>::NAME, context, 20).await;
        assert_job_outcome_logs(
            &logs,
            job_id,
            SuccessJob::NAME,
            context,
            &[(
                "Job Ran",
                SeverityNumber::Info,
                vec![
                    ("worker.id", Value::StringValue(worker_id.to_string())),
                    ("job_id", Value::StringValue(job_id.to_string())),
                ],
            )],
        );
    }

    #[sqlx::test]
    async fn job_outcome_retry_has_identity(db: sqlx::PgPool) {
        use opentelemetry_proto::tonic::{common::v1::any_value::Value, logs::v1::SeverityNumber};
        let context = "Cron@outcome-retry";
        let (worker_id, job_id, logs) =
            capture_job_outcome(db, <FailureJob as Job<TestAppState>>::NAME, context, 20).await;
        assert_job_outcome_logs(
            &logs,
            job_id,
            FailureJob::NAME,
            context,
            &[
                (
                    "Job failed, retry scheduled",
                    SeverityNumber::Warn,
                    vec![
                        ("job_id", Value::StringValue(job_id.to_string())),
                        ("retry", Value::IntValue(1)),
                        ("error", Value::StringValue("synthetic job failure".into())),
                    ],
                ),
                (
                    "Job Errored",
                    SeverityNumber::Error,
                    vec![
                        ("worker.id", Value::StringValue(worker_id.to_string())),
                        ("job_id", Value::StringValue(job_id.to_string())),
                        ("error_count", Value::StringValue("0".into())),
                        (
                            "error_msg",
                            Value::StringValue("synthetic job failure".into()),
                        ),
                    ],
                ),
            ],
        );
    }

    #[sqlx::test]
    async fn job_outcome_dead_letter_has_identity(db: sqlx::PgPool) {
        use opentelemetry_proto::tonic::{common::v1::any_value::Value, logs::v1::SeverityNumber};
        let context = "manual-dead-letter";
        let (worker_id, job_id, logs) =
            capture_job_outcome(db, <FailureJob as Job<TestAppState>>::NAME, context, 0).await;
        assert_job_outcome_logs(
            &logs,
            job_id,
            FailureJob::NAME,
            context,
            &[
                (
                    "Job permanently failed - moved to dead letter queue",
                    SeverityNumber::Error,
                    vec![
                        ("job_id", Value::StringValue(job_id.to_string())),
                        ("error_count", Value::IntValue(1)),
                        ("error", Value::StringValue("synthetic job failure".into())),
                    ],
                ),
                (
                    "Job Errored",
                    SeverityNumber::Error,
                    vec![
                        ("worker.id", Value::StringValue(worker_id.to_string())),
                        ("job_id", Value::StringValue(job_id.to_string())),
                        ("error_count", Value::StringValue("0".into())),
                        (
                            "error_msg",
                            Value::StringValue("synthetic job failure".into()),
                        ),
                    ],
                ),
            ],
        );
    }

    #[sqlx::test]
    async fn invalid_payload_detail_reaches_eyes_posthog_and_dead_letter(db: sqlx::PgPool) {
        use opentelemetry_proto::tonic::collector::{
            logs::v1::ExportLogsServiceRequest, trace::v1::ExportTraceServiceRequest,
        };
        use opentelemetry_proto::tonic::common::v1::any_value::Value;

        const EMAIL: &str = "synthetic-worker@example.test";
        let captures = Arc::new(Mutex::new(Vec::<(String, Vec<u8>)>::new()));
        let requests = captures.clone();
        let app =
            axum::Router::new().fallback(move |uri: axum::http::Uri, body: axum::body::Bytes| {
                let requests = requests.clone();
                async move {
                    requests
                        .lock()
                        .unwrap()
                        .push((uri.path().into(), body.to_vec()));
                    axum::http::StatusCode::OK
                }
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let sink = crate::setup::posthog_test_support::PostHogSink::build(
            &crate::setup::posthog_test_support::PostHogConfig::new_for_tests(
                host,
                "phc_test",
                tracing_subscriber::filter::LevelFilter::TRACE,
                1.0,
            ),
            "worker-privacy-test",
            None,
            None,
            8192,
        )
        .unwrap();
        let raw = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry()
            .with(
                tracing_opentelemetry::layer()
                    .with_tracer(sink.tracer())
                    .with_filter(sink.filter()),
            )
            .with(sink.log_bridge().with_filter(sink.filter()))
            .with(RawFields(raw.clone()));

        let job_id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO jobs (job_id, name, payload, priority, run_at, created_at, context)
             VALUES ($1, 'TestJob', $2, 0, NOW(), NOW(), 'privacy-test')",
        )
        .bind(job_id)
        .bind(serde_json::json!(EMAIL))
        .execute(&db)
        .await
        .unwrap();
        let worker = Worker::new(
            test_state(db.clone()),
            Jobs,
            Duration::from_millis(20),
            20,
            CancellationToken::new(),
            JobWorkerConfig::default(),
        )
        .unwrap();
        let claimed = worker.fetch_next_job().await.unwrap().unwrap();
        assert_eq!(claimed.job.job_id, job_id);
        {
            let _guard = tracing::subscriber::set_default(subscriber);
            run_claimed_job(&worker, claimed, &CancellationToken::new())
                .await
                .unwrap()
                .unwrap();
        }
        sink.shutdown_handle().shutdown().await;

        let dead_letter: String = sqlx::query_scalar(
            "SELECT last_error_message FROM dead_letter_jobs WHERE original_job_id = $1",
        )
        .bind(job_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(dead_letter.contains(EMAIL), "dead letter lost serde detail");
        let raw = raw.lock().unwrap().join(" ");
        assert!(raw.contains(EMAIL), "raw sibling lost serde detail");

        let captures = captures.lock().unwrap();
        assert!(captures.iter().any(|(path, _)| path == "/i/v1/traces"));
        assert!(captures.iter().any(|(path, _)| path == "/i/v1/logs"));
        for (path, body) in captures.iter() {
            if path == "/i/v1/traces" {
                ExportTraceServiceRequest::decode(body.as_slice()).unwrap();
            } else if path == "/i/v1/logs" {
                ExportLogsServiceRequest::decode(body.as_slice()).unwrap();
            }
        }
        for path in ["/i/v1/traces", "/i/v1/logs"] {
            assert!(
                captures.iter().any(|(captured_path, body)| {
                    captured_path == path
                        && body
                            .windows(EMAIL.len())
                            .any(|window| window == EMAIL.as_bytes())
                }),
                "PostHog {path} lost payload detail"
            );
        }
        let logs = captures
            .iter()
            .filter(|(path, _)| path == "/i/v1/logs")
            .flat_map(|(_, body)| {
                ExportLogsServiceRequest::decode(body.as_slice())
                    .unwrap()
                    .resource_logs
            })
            .flat_map(|resource| resource.scope_logs)
            .flat_map(|scope| scope.log_records)
            .collect::<Vec<_>>();
        let failure = logs
            .iter()
            .find(|record| {
                record.body.as_ref().is_some_and(|body| {
                    format!("{body:?}")
                        .contains("payload is not deserializable, moved to dead letter")
                })
            })
            .expect("worker failure log exported");
        assert!(failure.attributes.iter().any(|attribute| {
            attribute.key == "error"
                && matches!(
                    attribute.value.as_ref().and_then(|value| value.value.as_ref()),
                    Some(Value::StringValue(value)) if value == "job payload is not deserializable"
                )
        }));
        for (key, expected) in [("job.name", "TestJob"), ("job.context", "privacy-test")] {
            assert!(
                failure.attributes.iter().any(|attribute| {
                    attribute.key == key
                        && matches!(
                            attribute.value.as_ref().and_then(|value| value.value.as_ref()),
                            Some(Value::StringValue(value)) if value == expected
                        )
                }),
                "payload dead-letter record missing {key}={expected}"
            );
        }
        assert!(failure.attributes.iter().any(|attribute| {
            attribute.key == "error.detail"
                && matches!(
                    attribute.value.as_ref().and_then(|value| value.value.as_ref()),
                    Some(Value::StringValue(value)) if value.contains(EMAIL) && value.contains("invalid type")
                )
        }));
        let folded = logs
            .iter()
            .find(|record| {
                record
                    .body
                    .as_ref()
                    .is_some_and(|body| format!("{body:?}").contains("Job Errored"))
            })
            .expect("worker completion log exported");
        assert!(folded.attributes.iter().any(|attribute| {
            attribute.key == "error_msg"
                && matches!(
                    attribute.value.as_ref().and_then(|value| value.value.as_ref()),
                    Some(Value::StringValue(value)) if value == "job payload is not deserializable"
                )
        }));

        let spans = captures
            .iter()
            .filter(|(path, _)| path == "/i/v1/traces")
            .flat_map(|(_, body)| {
                ExportTraceServiceRequest::decode(body.as_slice())
                    .unwrap()
                    .resource_spans
            })
            .flat_map(|resource| resource.scope_spans)
            .flat_map(|scope| scope.spans)
            .collect::<Vec<_>>();
        let run_span = spans
            .iter()
            .find(|span| span.name == "jobs.run_from_value")
            .expect("run_from_value span exported");
        assert!(run_span.attributes.iter().any(|attribute| {
            attribute.key == "value"
                && matches!(
                    attribute.value.as_ref().and_then(|value| value.value.as_ref()),
                    Some(Value::StringValue(value)) if value.contains(EMAIL)
                )
        }));
        assert!(run_span.events.iter().flat_map(|event| &event.attributes).any(|attribute| {
            attribute.key == "exception.message"
                && matches!(
                    attribute.value.as_ref().and_then(|value| value.value.as_ref()),
                    Some(Value::StringValue(value)) if value == "job payload is not deserializable"
                )
        }), "instrument error event must contain only the top-level message: {:?}", run_span.events);
        server.abort();
    }

    /// The `jobs_lock_pair_check` CHECK constraint pairs the lock columns: a
    /// row must carry both `locked_by` and `locked_at` or neither.
    #[sqlx::test]
    async fn test_jobs_lock_columns_are_paired(db: sqlx::PgPool) {
        let error = sqlx::query(
            "INSERT INTO jobs (job_id, name, payload, priority, run_at, created_at, context, locked_by)
             VALUES ($1, 'TestJob', '{}', 0, NOW(), NOW(), 'lock-pair-test', 'x')",
        )
        .bind(uuid::Uuid::new_v4())
        .execute(&db)
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("jobs_lock_pair_check"),
            "{error}"
        );

        let error = sqlx::query(
            "INSERT INTO jobs (job_id, name, payload, priority, run_at, created_at, context, locked_at)
             VALUES ($1, 'TestJob', '{}', 0, NOW(), NOW(), 'lock-pair-test', NOW())",
        )
        .bind(uuid::Uuid::new_v4())
        .execute(&db)
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("jobs_lock_pair_check"),
            "{error}"
        );

        // Both NULL is the normal unlocked state: the enqueue path is unaffected.
        sqlx::query(
            "INSERT INTO jobs (job_id, name, payload, priority, run_at, created_at, context)
             VALUES ($1, 'TestJob', '{}', 0, NOW(), NOW(), 'lock-pair-test')",
        )
        .bind(uuid::Uuid::new_v4())
        .execute(&db)
        .await
        .unwrap();
    }

    /// Test that `fetch_next_job` picks up a stale lock with an unprefixed owner.
    #[sqlx::test]
    async fn test_fetch_next_job_picks_up_stale_locked_job(db: sqlx::PgPool) {
        let app_state = TestAppState {
            db: db.clone(),
            cookie_key: CookieKey::generate(),
        };

        let job_id = uuid::Uuid::new_v4();
        let stale_worker_id = "crashed-worker";

        // Insert a job locked 120 seconds ago
        sqlx::query(
            "INSERT INTO jobs (job_id, name, payload, priority, run_at, created_at, context, error_count, locked_by, locked_at)
             VALUES ($1, $2, $3, $4, NOW(), NOW(), $5, $6, $7, NOW() - interval '120 seconds')",
        )
        .bind(job_id)
        .bind("TestJob")
        .bind(serde_json::json!({"id": "stale-lock-test"}))
        .bind(0)
        .bind("test-stale-lock")
        .bind(0)
        .bind(stale_worker_id)
        .execute(&db)
        .await
        .unwrap();

        // Create a worker with a 60-second reclaim window.
        let worker = Worker::new(
            app_state,
            Jobs,
            Duration::from_secs(1),
            20,
            CancellationToken::new(),
            JobWorkerConfig {
                heartbeat_interval: Duration::from_secs(15),
                reclaim_window: Duration::from_mins(1),
                ..Default::default()
            },
        )
        .unwrap();

        // fetch_next_job should pick up the stale locked job
        let fetched = worker.fetch_next_job().await.unwrap();
        assert!(fetched.is_some());
        let claimed = fetched.unwrap();
        assert_eq!(claimed.job.job_id, job_id);
        assert_eq!(claimed.job.error_count, 1);
        assert_eq!(claimed.previous_locked_by.as_deref(), Some(stale_worker_id));
        let stored_count: i32 =
            sqlx::query_scalar("SELECT error_count FROM jobs WHERE job_id = $1")
                .bind(job_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(stored_count, 1);
        assert!(
            claimed
                .job
                .last_error_message
                .unwrap()
                .contains(stale_worker_id)
        );
    }

    #[sqlx::test]
    async fn test_terminal_expired_lease_dead_letters_without_dispatch(db: sqlx::PgPool) {
        let job_id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO jobs (job_id, name, payload, priority, run_at, created_at, context,
               error_count, locked_by, locked_at)
             VALUES ($1, 'PanicJob', '{}', 0, NOW(), NOW(), 'never-dispatched', 1,
               'dead-worker', NOW() - interval '5 seconds')",
        )
        .bind(job_id)
        .execute(&db)
        .await
        .unwrap();
        let worker = Worker::new(
            test_state(db.clone()),
            Jobs,
            Duration::from_millis(20),
            1,
            CancellationToken::new(),
            JobWorkerConfig {
                heartbeat_interval: Duration::from_millis(300),
                reclaim_window: Duration::from_millis(1200),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(worker.fetch_next_job().await.unwrap().is_none());
        let row: (i32, String) = sqlx::query_as(
            "SELECT error_count, last_error_message FROM dead_letter_jobs WHERE original_job_id = $1"
        ).bind(job_id).fetch_one(&db).await.unwrap();
        assert_eq!(row.0, 2);
        assert!(row.1.contains("dead-worker"));
        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE job_id = $1")
            .bind(job_id)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(remaining, 0);
    }

    #[sqlx::test]
    #[allow(clippy::too_many_lines)] // scoped: the four phases of one boundary property belong together
    async fn test_live_job_heartbeat_survives_boundary_failed_ticks(db: sqlx::PgPool) {
        use std::sync::{Arc, atomic::Ordering};
        // 15s / 3s = 5 intervals: k-2 = 3 failed ticks are the tolerated boundary —
        // the same 5:1 window:interval ratio as the pre-rewrite 4s/800ms test
        // (production defaults are 4:1 — 30s interval / 120s window, worker.rs:32-34 —
        // and validate() only demands >= 3 intervals, worker.rs:383-396).
        // Under healthy scheduling the recovery tick fires at 4x3s = 12s: the
        // first tick sleeps a full interval from the claim send (worker.rs:672)
        // and each later tick a full interval from its actual send (worker.rs:707),
        // so tick delays accumulate rather than heal. Two independent budgets
        // keep recovery inside the watchdog deadline at claim + 13.5s (window -
        // interval/2 from the claim, the tracker's last refresh before recovery;
        // worker.rs:469-471): the per-query round-trip timeout of interval/3 = 1s
        // (worker.rs:724) and a 1.5s cumulative scheduling margin — a runner whose
        // ticks slip past 13.5s abandons the lease (production-correct backstop)
        // and phase 2's fail-fast reports it. Every boundary assertion below is
        // DB time (NOW() on both sides), so a slow client or slow DB cannot flip
        // it; the first observed refresh must ALSO clear the claim plus three
        // intervals (phase 2's stale_advance assert), so a heartbeat writing a
        // backdated locked_at cannot pass.
        let heartbeat_interval = Duration::from_secs(3);
        let reclaim_window = Duration::from_secs(15);
        let limit = Duration::from_secs(60);
        let interval_us: i64 = heartbeat_interval.as_micros().try_into().unwrap();
        let window_us: i64 = reclaim_window.as_micros().try_into().unwrap();

        // Phase 1 — claim and start. wait_until_started is the synchronization
        // primitive: a locked row proves only that the claim committed.
        let state = test_state(db.clone());
        LongJob
            .enqueue(state.clone(), "long".into(), None)
            .await
            .unwrap();
        let lease = JobWorkerConfig {
            heartbeat_interval,
            reclaim_window,
            ..Default::default()
        };
        let worker = Arc::new(
            Worker::new(
                state.clone(),
                Jobs,
                Duration::from_millis(20),
                20,
                CancellationToken::new(),
                lease.clone(),
            )
            .unwrap(),
        );
        let claimed = worker.fetch_next_job().await.unwrap().unwrap();
        let job_id = claimed.job.job_id;
        let initial: jiff_sqlx::Timestamp =
            sqlx::query_scalar("SELECT locked_at FROM jobs WHERE job_id = $1")
                .bind(job_id)
                .fetch_one(&db)
                .await
                .unwrap();
        // 3 failed ticks (of 5) are the tolerated boundary; tick 4 recovers.
        worker.fail_heartbeats.store(3, Ordering::SeqCst);
        let runner = tokio::spawn({
            let worker = Arc::clone(&worker);
            async move { worker.run_next_job(claimed).await }
        });
        wait_until_started(&db, LongJob::NAME).await;

        // Phase 2 — recovery and cadence, durable waits (no competitor
        // running). The live phase deliberately asserts `locked_at` advancing
        // — the property under test — unlike the DEV-1694 (cja#71) flake fix,
        // which asserted `started_at`: do not "fix" this phase to `started_at`;
        // that would stop pinning that the heartbeat loop keeps `locked_at`
        // fresh. No reclaim can fire mid-test: exactly 3 of 5 intervals are
        // silenced, with recovery by tick 4.
        let first_refresh: jiff_sqlx::Timestamp = wait_for_up_to(limit, || async {
            assert!(
                !runner.is_finished(),
                "runner abandoned the lease before boundary recovery (the recovery heartbeat missed its 1s round-trip budget or slipped past the watchdog)"
            );
            let row: Option<(jiff_sqlx::Timestamp, bool, Option<String>, i32)> =
                sqlx::query_as(
                    "SELECT locked_at,
                            (locked_at > $1 AND locked_at < $1 + $2::bigint * interval '1 microsecond') AS stale_advance,
                            locked_by, error_count
                     FROM jobs WHERE name = 'LongJob'",
                )
                .bind(initial)
                .bind(3 * interval_us)
                .fetch_optional(&db)
                .await
                .unwrap();
            assert!(
                !row.as_ref().is_some_and(|(_, stale_advance, _, _)| *stale_advance),
                "heartbeat advanced locked_at to a stale value: the first live advance is below the claim plus three intervals — a heartbeat writing a backdated locked_at (e.g. NOW() - 4 intervals) leaves a live lease reclaimable while its job still runs"
            );
            row.filter(|(locked_at, _, locked_by, error_count)| {
                *locked_at > initial
                    && locked_by.as_deref() == Some(worker.owner_token.as_str())
                    && *error_count == 0
                    && worker.fail_heartbeats.load(Ordering::SeqCst) == 0
            })
            .map(|(locked_at, _, _, _)| locked_at)
        })
        .await;
        // The heartbeat loop keeps running after the first success: a second
        // refresh must land beyond the first.
        wait_for_up_to(limit, || async {
            assert!(
                !runner.is_finished(),
                "runner abandoned the lease after boundary recovery (sustained heartbeats missed their 1s round-trip budget or slipped past the watchdog)"
            );
            let current: Option<jiff_sqlx::Timestamp> = sqlx::query_scalar(
                "SELECT locked_at FROM jobs WHERE name = 'LongJob'",
            )
            .fetch_optional(&db)
            .await
            .unwrap();
            current.filter(|t| *t > first_refresh)
        })
        .await;
        assert!(!runner.is_finished());

        // Phase 3 — freeze the row: dropping the run future stops the
        // heartbeat loop, the body, and finalization; the row stays locked by
        // the worker. Do NOT use fail_heartbeats = u32::MAX instead of the
        // abort: the runner would stay alive, so body completion DELETEs the
        // row (DELETE FROM jobs WHERE job_id = $1 AND locked_by = $2) or
        // LeaseLost completes the runner mid-probe.
        runner.abort();
        let _ = runner.await;
        let frozen: (i32, Option<String>) =
            sqlx::query_as("SELECT error_count, locked_by FROM jobs WHERE job_id = $1")
                .bind(job_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(frozen.0, 0);
        assert_eq!(frozen.1.as_deref(), Some(worker.owner_token.as_str()));

        // Phase 4 — DB-time boundary probes with a real competitor. A None
        // claim does not mutate the row, so both probes share it.
        let competitor = Worker::new(
            state,
            Jobs,
            Duration::from_millis(20),
            20,
            CancellationToken::new(),
            lease,
        )
        .unwrap();
        // Probe A: the tolerated boundary (aged to window - interval) must
        // NOT be reclaimed.
        let aged = sqlx::query(
            "UPDATE jobs SET locked_at = NOW() - $2::bigint * interval '1 microsecond'
             WHERE job_id = $1 AND locked_by = $3",
        )
        .bind(job_id)
        .bind(window_us - interval_us)
        .bind(&worker.owner_token)
        .execute(&db)
        .await
        .unwrap();
        assert_eq!(aged.rows_affected(), 1);
        assert!(competitor.fetch_next_job().await.unwrap().is_none());
        // Probe B: one more failure than the window allows (aged to window +
        // interval/8) must be reclaimed and charged.
        let aged = sqlx::query(
            "UPDATE jobs SET locked_at = NOW() - $2::bigint * interval '1 microsecond'
             WHERE job_id = $1 AND locked_by = $3",
        )
        .bind(job_id)
        .bind(window_us + interval_us / 8)
        .bind(&worker.owner_token)
        .execute(&db)
        .await
        .unwrap();
        assert_eq!(aged.rows_affected(), 1);
        let stolen = competitor
            .fetch_next_job()
            .await
            .unwrap()
            .expect("a lease one interval past the reclaim window must be reclaimable");
        assert_eq!(stolen.job.job_id, job_id);
        assert_eq!(stolen.job.error_count, 1);
        assert_eq!(
            stolen.previous_locked_by.as_deref(),
            Some(worker.owner_token.as_str())
        );
        assert!(
            stolen
                .job
                .last_error_message
                .unwrap()
                .contains(&worker.owner_token)
        );
        let final_row: (i32, Option<String>) =
            sqlx::query_as("SELECT error_count, locked_by FROM jobs WHERE job_id = $1")
                .bind(job_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(final_row.0, 1);
        assert_eq!(
            final_row.1.as_deref(),
            Some(competitor.owner_token.as_str())
        );
        cleanup_worker_locks(&worker).await.unwrap();
        cleanup_worker_locks(&competitor).await.unwrap();
    }

    #[sqlx::test]
    async fn test_watchdog_stops_body_before_expiry_and_reclaim_charges_once(db: sqlx::PgPool) {
        use std::sync::{Arc, atomic::Ordering};
        let state = test_state(db.clone());
        LongJob
            .enqueue(state.clone(), "watchdog".into(), None)
            .await
            .unwrap();
        let lease = JobWorkerConfig {
            heartbeat_interval: Duration::from_millis(300),
            reclaim_window: Duration::from_millis(1200),
            ..Default::default()
        };
        let worker = Arc::new(
            Worker::new(
                state.clone(),
                Jobs,
                Duration::from_millis(20),
                20,
                CancellationToken::new(),
                lease.clone(),
            )
            .unwrap(),
        );
        let claimed = worker.fetch_next_job().await.unwrap().unwrap();
        let id = claimed.job.job_id;
        worker.fail_heartbeats.store(3, Ordering::SeqCst);
        let runner = tokio::spawn({
            let worker = Arc::clone(&worker);
            async move { worker.run_next_job(claimed).await }
        });
        wait_until_started(&db, LongJob::NAME).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), runner)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(outcome, RunJobOutcome::LeaseLost(found) if found == id));
        assert_eq!(worker.fail_heartbeats.load(Ordering::SeqCst), 0);
        let row: (i32, Option<String>) =
            sqlx::query_as("SELECT error_count, locked_by FROM jobs WHERE job_id = $1")
                .bind(id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(row.0, 0);
        assert_eq!(row.1.as_deref(), Some(worker.owner_token.as_str()));
        cleanup_worker_locks(&worker).await.unwrap();
        let still_owned: Option<String> =
            sqlx::query_scalar("SELECT locked_by FROM jobs WHERE job_id = $1")
                .bind(id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(still_owned.as_deref(), Some(worker.owner_token.as_str()));
        let competitor = Worker::new(
            state,
            Jobs,
            Duration::from_millis(20),
            20,
            CancellationToken::new(),
            lease,
        )
        .unwrap();
        let reclaimed = wait_for(|| async { competitor.fetch_next_job().await.unwrap() }).await;
        assert_eq!(reclaimed.job.job_id, id);
        assert_eq!(reclaimed.job.error_count, 1);
        assert!(
            reclaimed
                .job
                .last_error_message
                .unwrap()
                .contains(&worker.owner_token)
        );
    }

    #[sqlx::test]
    async fn test_lost_ownership_stops_body_without_touching_new_owner(db: sqlx::PgPool) {
        let state = test_state(db.clone());
        LongJob
            .enqueue(state.clone(), "lost".into(), None)
            .await
            .unwrap();
        let lease = JobWorkerConfig {
            heartbeat_interval: Duration::from_millis(300),
            reclaim_window: Duration::from_millis(1200),
            ..Default::default()
        };
        let worker = Worker::new(
            state,
            Jobs,
            Duration::from_millis(20),
            20,
            CancellationToken::new(),
            lease,
        )
        .unwrap();
        let claimed = worker.fetch_next_job().await.unwrap().unwrap();
        let id = claimed.job.job_id;
        let runner = tokio::spawn(async move { worker.run_next_job(claimed).await });
        wait_until_started(&db, LongJob::NAME).await;
        sqlx::query("UPDATE jobs SET locked_by = 'new-owner' WHERE job_id = $1")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(5), runner)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(outcome, RunJobOutcome::LeaseLost(found) if found == id));
        let row: (String, i32) =
            sqlx::query_as("SELECT locked_by, error_count FROM jobs WHERE job_id = $1")
                .bind(id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(row, ("new-owner".into(), 0));
    }

    #[tokio::test(start_paused = true)]
    async fn test_lease_tracker_uses_conservative_deadline() {
        let sent = tokio::time::Instant::now();
        let tracker = LeaseTracker {
            last_refresh_sent: sent,
            heartbeat_interval: Duration::from_millis(300),
            reclaim_window: Duration::from_millis(1200),
        };
        assert_eq!(tracker.deadline(), sent + Duration::from_millis(1050));
        tokio::time::advance(Duration::from_millis(1049)).await;
        assert!(tokio::time::Instant::now() < tracker.deadline());
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(tokio::time::Instant::now() >= tracker.deadline());
    }

    /// Test that `fetch_next_job` does NOT pick up a job with a fresh lock
    #[sqlx::test]
    async fn test_fetch_next_job_skips_recently_locked_job(db: sqlx::PgPool) {
        let app_state = TestAppState {
            db: db.clone(),
            cookie_key: CookieKey::generate(),
        };

        let job_id = uuid::Uuid::new_v4();
        let active_worker_id = "active-worker";

        // Insert a job locked only 10 seconds ago
        sqlx::query(
            "INSERT INTO jobs (job_id, name, payload, priority, run_at, created_at, context, error_count, locked_by, locked_at)
             VALUES ($1, $2, $3, $4, NOW(), NOW(), $5, $6, $7, NOW() - interval '10 seconds')",
        )
        .bind(job_id)
        .bind("TestJob")
        .bind(serde_json::json!({"id": "recent-lock-test"}))
        .bind(0)
        .bind("test-recent-lock")
        .bind(0)
        .bind(active_worker_id)
        .execute(&db)
        .await
        .unwrap();

        // Create a worker with one-hour reclaim window
        let worker = Worker::new(
            app_state,
            Jobs,
            Duration::from_secs(1),
            20,
            CancellationToken::new(),
            JobWorkerConfig {
                reclaim_window: Duration::from_hours(1),
                ..Default::default()
            },
        )
        .unwrap();

        // fetch_next_job should NOT pick up the recently locked job
        let fetched = worker.fetch_next_job().await.unwrap();
        assert!(fetched.is_none());
    }

    /// Test that unlocked jobs are picked up before stale locked jobs (by priority)
    #[sqlx::test]
    async fn test_fetch_next_job_prefers_unlocked_by_priority(db: sqlx::PgPool) {
        let app_state = TestAppState {
            db: db.clone(),
            cookie_key: CookieKey::generate(),
        };

        let unlocked_job_id = uuid::Uuid::new_v4();
        let stale_locked_job_id = uuid::Uuid::new_v4();

        // Insert unlocked job with higher priority
        sqlx::query(
            "INSERT INTO jobs (job_id, name, payload, priority, run_at, created_at, context, error_count)
             VALUES ($1, $2, $3, $4, NOW(), NOW(), $5, $6)",
        )
        .bind(unlocked_job_id)
        .bind("TestJob")
        .bind(serde_json::json!({"id": "unlocked"}))
        .bind(10) // Higher priority
        .bind("test-unlocked")
        .bind(0)
        .execute(&db)
        .await
        .unwrap();

        // Insert stale locked job with lower priority
        sqlx::query(
            "INSERT INTO jobs (job_id, name, payload, priority, run_at, created_at, context, error_count, locked_by, locked_at)
             VALUES ($1, $2, $3, $4, NOW(), NOW(), $5, $6, $7, NOW() - interval '120 seconds')",
        )
        .bind(stale_locked_job_id)
        .bind("TestJob")
        .bind(serde_json::json!({"id": "stale-locked"}))
        .bind(5) // Lower priority
        .bind("test-stale")
        .bind(0)
        .bind("crashed-worker")
        .execute(&db)
        .await
        .unwrap();

        // Create a worker with 60-second reclaim window
        let worker = Worker::new(
            app_state,
            Jobs,
            Duration::from_secs(1),
            20,
            CancellationToken::new(),
            JobWorkerConfig {
                heartbeat_interval: Duration::from_secs(15),
                reclaim_window: Duration::from_mins(1),
                ..Default::default()
            },
        )
        .unwrap();

        // Should pick the higher priority unlocked job first
        let fetched = worker.fetch_next_job().await.unwrap();
        assert!(fetched.is_some());
        let claimed = fetched.unwrap();
        assert_eq!(claimed.job.job_id, unlocked_job_id);
        assert_eq!(claimed.job.error_count, 0);
    }

    /// Test that among same-priority jobs, the one that became eligible earliest
    /// (smaller `run_at`) is picked first — even when a competing job has an older
    /// `created_at`. This guards the readiness-ordering contract: a job whose
    /// `run_at` was pushed into the future by retry backoff must not cut in front
    /// of a job that has been due longer, just because it was enqueued earlier.
    #[sqlx::test]
    async fn test_fetch_next_job_orders_by_run_at_over_created_at(db: sqlx::PgPool) {
        let app_state = TestAppState {
            db: db.clone(),
            cookie_key: CookieKey::generate(),
        };

        let older_created_later_run_id = uuid::Uuid::new_v4();
        let newer_created_earlier_run_id = uuid::Uuid::new_v4();

        // Job A: created earliest, but only became due 30 seconds ago (e.g. a
        // job that failed and had its run_at pushed out by backoff).
        sqlx::query(
            "INSERT INTO jobs (job_id, name, payload, priority, run_at, created_at, context, error_count)
             VALUES ($1, $2, $3, $4, NOW() - interval '30 seconds', NOW() - interval '300 seconds', $5, $6)",
        )
        .bind(older_created_later_run_id)
        .bind("TestJob")
        .bind(serde_json::json!({"id": "older-created-later-run"}))
        .bind(0)
        .bind("test-older-created")
        .bind(0)
        .execute(&db)
        .await
        .unwrap();

        // Job B: created more recently, but has been due longer (smaller run_at).
        sqlx::query(
            "INSERT INTO jobs (job_id, name, payload, priority, run_at, created_at, context, error_count)
             VALUES ($1, $2, $3, $4, NOW() - interval '120 seconds', NOW() - interval '60 seconds', $5, $6)",
        )
        .bind(newer_created_earlier_run_id)
        .bind("TestJob")
        .bind(serde_json::json!({"id": "newer-created-earlier-run"}))
        .bind(0)
        .bind("test-newer-created")
        .bind(0)
        .execute(&db)
        .await
        .unwrap();

        let worker = Worker::new(
            app_state,
            Jobs,
            Duration::from_secs(1),
            20,
            CancellationToken::new(),
            JobWorkerConfig {
                heartbeat_interval: Duration::from_secs(15),
                reclaim_window: Duration::from_mins(1),
                ..Default::default()
            },
        )
        .unwrap();

        // Both jobs share a priority; the one due longest (smaller run_at) wins,
        // regardless of which was created first.
        let fetched = worker.fetch_next_job().await.unwrap();
        assert!(fetched.is_some());
        assert_eq!(fetched.unwrap().job.job_id, newer_created_earlier_run_id);
    }

    /// Test that the worker loop survives transient database errors instead of
    /// exiting. Before the tick-error backoff was added, a single failed
    /// `fetch_next_job` (e.g. a pool acquire timeout during a database stall)
    /// propagated out of `job_worker` and killed the worker task — and with it,
    /// apps that join on all worker tasks.
    #[sqlx::test]
    async fn test_job_worker_survives_transient_db_errors(db: sqlx::PgPool) {
        let app_state = TestAppState {
            db: db.clone(),
            cookie_key: CookieKey::generate(),
        };

        let shutdown_token = CancellationToken::new();
        let worker_token = shutdown_token.clone();

        // Close the pool so every query the worker makes fails, simulating the
        // database being unreachable.
        db.close().await;

        let handle = tokio::spawn(async move {
            job_worker(
                app_state,
                Jobs,
                Duration::from_millis(10),
                20,
                worker_token,
                JobWorkerConfig::default(),
            )
            .await
        });

        // Give the worker time to hit at least one failing tick. Before the
        // fix, job_worker returned Err almost immediately; with the fix it
        // keeps looping (sleeping in error backoff).
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            !handle.is_finished(),
            "worker exited after a transient DB error instead of retrying"
        );

        // The worker must still respond promptly to shutdown, even while
        // sitting in an error-backoff sleep.
        shutdown_token.cancel();
        let joined = tokio::time::timeout(Duration::from_secs(5), handle).await;
        assert!(
            joined.is_ok(),
            "worker did not shut down promptly after cancellation"
        );
    }

    /// PR review pin (DEV-1537 round 1): the heartbeat must run alongside the
    /// job body, not instead of it. A slow heartbeat UPDATE (row lock held,
    /// pool contention, DB stall) must not freeze the running job for up to
    /// `heartbeat_interval / 3`.
    mod heartbeat_does_not_stall_body {
        use super::*;
        use std::sync::atomic::{AtomicU64, Ordering};

        static MAX_GAP_MS: AtomicU64 = AtomicU64::new(0);

        #[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
        struct TickingJob;

        #[async_trait::async_trait]
        impl Job<TestAppState> for TickingJob {
            const NAME: &'static str = "TickingJob";

            async fn run(&self, app_state: TestAppState) -> color_eyre::Result<()> {
                sqlx::query("UPDATE jobs SET context = 'started' WHERE name = $1")
                    .bind(Self::NAME)
                    .execute(app_state.db())
                    .await?;
                let mut last = std::time::Instant::now();
                loop {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let now = std::time::Instant::now();
                    let gap = u64::try_from((now - last).as_millis()).unwrap();
                    MAX_GAP_MS.fetch_max(gap, Ordering::SeqCst);
                    last = now;
                }
            }
        }

        impl_job_registry!(TestAppState, TickingJob);

        #[sqlx::test]
        async fn test_slow_heartbeat_does_not_stall_job_body(db: sqlx::PgPool) {
            let state = test_state(db.clone());
            TickingJob
                .enqueue(state.clone(), "ticking".into(), None)
                .await
                .unwrap();
            // Per-attempt heartbeat budget is interval / 3 = 1s.
            let lease = JobWorkerConfig {
                heartbeat_interval: Duration::from_secs(3),
                reclaim_window: Duration::from_secs(12),
                ..Default::default()
            };
            let worker = std::sync::Arc::new(
                Worker::new(
                    state,
                    Jobs,
                    Duration::from_millis(20),
                    20,
                    CancellationToken::new(),
                    lease,
                )
                .unwrap(),
            );
            let claimed = worker.fetch_next_job().await.unwrap().unwrap();
            let id = claimed.job.job_id;
            let runner = tokio::spawn({
                let worker = std::sync::Arc::clone(&worker);
                async move { worker.run_next_job(claimed).await }
            });
            wait_until_started(&db, TickingJob::NAME).await;
            MAX_GAP_MS.store(0, Ordering::SeqCst);

            // Hold the row lock across the first heartbeat tick (~3s after
            // claim) so that heartbeat UPDATE blocks for its full 1s budget.
            let mut tx = db.begin().await.unwrap();
            sqlx::query("SELECT 1 FROM jobs WHERE job_id = $1 FOR UPDATE")
                .bind(id)
                .execute(&mut *tx)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
            tx.rollback().await.unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;

            let max_gap = MAX_GAP_MS.load(Ordering::SeqCst);
            runner.abort();
            let _ = runner.await;
            cleanup_worker_locks(&worker).await.unwrap();
            assert!(
                max_gap < 400,
                "job body was not polled for {max_gap}ms while a heartbeat UPDATE was in flight"
            );
        }
    }
}

#[cfg(test)]
mod idle_gate_tests {
    use super::*;
    use crate::{app_state::AppState, impl_job_registry, jobs::Job, server::cookies::CookieKey};
    use serde::{Deserialize, Serialize};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    use tokio::task::JoinHandle;

    #[derive(Clone)]
    struct State {
        db: sqlx::PgPool,
        key: CookieKey,
        gate: IdlePollGate,
        hooks: Arc<AtomicUsize>,
        park: Arc<AtomicBool>,
        release: Arc<Notify>,
        in_body: Arc<AtomicUsize>,
        max_in_body: Arc<AtomicUsize>,
    }

    impl AppState for State {
        fn version(&self) -> &'static str {
            "gate-test"
        }
        fn db(&self) -> &sqlx::PgPool {
            &self.db
        }
        fn cookie_key(&self) -> &CookieKey {
            &self.key
        }
        fn job_enqueued(&self) {
            self.hooks.fetch_add(1, SeqCst);
            self.gate.wake_one();
        }
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
    struct GateJob {
        id: String,
    }

    #[async_trait::async_trait]
    impl Job<State> for GateJob {
        const NAME: &'static str = "GateJob";
        async fn run(&self, state: State) -> color_eyre::Result<()> {
            sqlx::query("INSERT INTO gate_job_starts (id) VALUES ($1)")
                .bind(&self.id)
                .execute(&state.db)
                .await?;
            let current = state.in_body.fetch_add(1, SeqCst) + 1;
            state.max_in_body.fetch_max(current, SeqCst);
            if state.park.load(SeqCst) {
                state.release.notified().await;
            }
            state.in_body.fetch_sub(1, SeqCst);
            Ok(())
        }
    }
    impl_job_registry!(State, GateJob);

    #[derive(Clone, Debug, Deserialize)]
    struct BadJob;

    impl Serialize for BadJob {
        fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("fixture serialization failure"))
        }
    }

    #[async_trait::async_trait]
    impl Job<State> for BadJob {
        const NAME: &'static str = "BadJob";
        async fn run(&self, _: State) -> color_eyre::Result<()> {
            Ok(())
        }
    }

    fn make_state(db: sqlx::PgPool, gate: IdlePollGate) -> State {
        State {
            db,
            key: CookieKey::generate(),
            gate,
            hooks: Arc::new(AtomicUsize::new(0)),
            park: Arc::new(AtomicBool::new(false)),
            release: Arc::new(Notify::new()),
            in_body: Arc::new(AtomicUsize::new(0)),
            max_in_body: Arc::new(AtomicUsize::new(0)),
        }
    }

    async fn setup(db: &sqlx::PgPool) {
        sqlx::query(concat!(
            "CREATE TABLE gate_job_starts (id TEXT PRIMARY KEY, ",
            "started_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp())"
        ))
        .execute(db)
        .await
        .unwrap();
    }

    struct Workers {
        token: CancellationToken,
        handles: Vec<JoinHandle<color_eyre::Result<()>>>,
    }
    impl Workers {
        fn start(state: &State, count: usize, interval: Duration, enabled: bool) -> Self {
            let token = CancellationToken::new();
            let handles = (0..count)
                .map(|_| {
                    tokio::spawn(job_worker(
                        state.clone(),
                        Jobs,
                        interval,
                        20,
                        token.clone(),
                        JobWorkerConfig {
                            idle_poll_gate: enabled.then(|| state.gate.clone()),
                            ..Default::default()
                        },
                    ))
                })
                .collect();
            Self { token, handles }
        }
        async fn stop(self) {
            self.token.cancel();
            let mut failures = Vec::new();
            for (index, mut handle) in self.handles.into_iter().enumerate() {
                match tokio::time::timeout(Duration::from_secs(10), &mut handle).await {
                    Ok(Ok(Ok(()))) => {}
                    Ok(Ok(Err(error))) => failures.push(format!("worker {index}: {error:#}")),
                    Ok(Err(join_error)) => failures.push(format!("worker {index}: {join_error}")),
                    Err(_) => {
                        handle.abort();
                        let _ = handle.await;
                        failures.push(format!("worker {index}: still running after 10s"));
                    }
                }
            }
            assert!(
                failures.is_empty(),
                "worker shutdown failed ({} of them): {}",
                failures.len(),
                failures.join("; ")
            );
        }
    }

    async fn with_workers<T>(workers: Workers, body: impl Future<Output = T>) -> T {
        let result = std::panic::AssertUnwindSafe(body).catch_unwind().await;
        workers.stop().await;
        match result {
            Ok(value) => value,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    async fn until(mut condition: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(30), async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("gate condition timeout");
    }

    async fn started(db: &sqlx::PgPool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM gate_job_starts")
            .fetch_one(db)
            .await
            .unwrap()
    }

    async fn insert_sql(
        db: &sqlx::PgPool,
        id: &str,
        delay: &str,
        owner: Option<&str>,
    ) -> uuid::Uuid {
        let job_id = uuid::Uuid::new_v4();
        sqlx::query(concat!(
            "INSERT INTO jobs (job_id, name, payload, priority, run_at, created_at, ",
            "context, locked_by, locked_at) VALUES ($1, $2, $3, 0, ",
            "NOW() + $4::interval, NOW(), $5, $6, ",
            "CASE WHEN $6::text IS NULL THEN NULL ELSE NOW() END)"
        ))
        .bind(job_id)
        .bind(GateJob::NAME)
        .bind(serde_json::json!({"id": id}))
        .bind(delay)
        .bind(id)
        .bind(owner)
        .execute(db)
        .await
        .unwrap();
        job_id
    }

    #[sqlx::test]
    async fn quiet_gate_limits_claim_rate_and_in_flight(db: sqlx::PgPool) {
        setup(&db).await;
        let gate = IdlePollGate::new(NonZeroUsize::new(2).unwrap());
        let state = make_state(db, gate.clone());
        let workers = Workers::start(&state, 100, Duration::from_millis(200), true);
        with_workers(workers, async {
            until(|| {
                gate.0.probe.waiting.load(SeqCst) == 98
                    && gate.0.probe.empty_periodic.load(SeqCst) >= 2
            })
            .await;
            gate.0.probe.attempts.store(0, SeqCst);
            gate.0.probe.max_in_flight_periodic.store(0, SeqCst);
            tokio::time::sleep(Duration::from_secs(2)).await;
            let attempts = gate.0.probe.attempts.load(SeqCst);
            let max = gate.0.probe.max_in_flight_periodic.load(SeqCst);
            assert!((1..=24).contains(&attempts), "{attempts} attempts");
            assert!(max <= 2, "{max} periodic claims in flight");
        })
        .await;
    }

    #[sqlx::test]
    async fn direct_sql_burst_releases_permits_before_bodies(db: sqlx::PgPool) {
        setup(&db).await;
        let gate = IdlePollGate::new(NonZeroUsize::new(2).unwrap());
        let state = make_state(db.clone(), gate.clone());
        state.park.store(true, SeqCst);
        // A one-second idle interval keeps the deadline meaningful on slow CI
        // runners: immediate permit handoff needs at most one interval plus 16
        // serial claims per permit, while waiting an interval per handoff needs
        // about 16 seconds and holding permits through bodies never gets past 2.
        let workers = Workers::start(&state, 100, Duration::from_secs(1), true);
        with_workers(workers, async {
            until(|| {
                gate.0.probe.waiting.load(SeqCst) == 98
                    && gate.0.probe.empty_periodic.load(SeqCst) >= 2
            })
            .await;
            let burst_started = tokio::time::Instant::now();
            for id in 0..32 {
                insert_sql(&db, &format!("burst-{id}"), "0 seconds", None).await;
            }
            // Wait on the overlap counter itself. Bodies record their start row
            // before counting themselves in, so polling the start rows can see
            // 32 starts before the last body is counted as overlapping.
            let result = tokio::time::timeout_at(burst_started + Duration::from_secs(8), async {
                while state.in_body.load(SeqCst) < 32 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            let max = state.max_in_body.load(SeqCst);
            state.release.notify_waiters();
            assert!(
                result.is_ok(),
                "only {max} of 32 bodies overlapped within eight seconds"
            );
            assert_eq!(started(&db).await, 32);
        })
        .await;
    }

    #[sqlx::test]
    async fn enqueue_wakes_parked_worker_and_sql_still_polls(db: sqlx::PgPool) {
        setup(&db).await;
        let gate = IdlePollGate::new(NonZeroUsize::new(1).unwrap());
        let state = make_state(db.clone(), gate.clone());
        let workers = Workers::start(&state, 3, Duration::from_secs(5), true);
        with_workers(workers, async {
            until(|| {
                gate.0.probe.waiting.load(SeqCst) == 2
                    && gate.0.probe.empty_periodic.load(SeqCst) >= 1
            })
            .await;
            GateJob { id: "wake".into() }
                .enqueue(state.clone(), "wake".into(), None)
                .await
                .unwrap();
            let fast = tokio::time::timeout(Duration::from_secs(1), async {
                while started(&db).await < 1 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            let hooks = state.hooks.load(SeqCst);
            fast.expect("local wake should start body before periodic tick");
            assert_eq!(hooks, 1);
        })
        .await;
    }

    #[sqlx::test]
    async fn failed_enqueue_does_not_wake_and_wakes_coalesce(db: sqlx::PgPool) {
        setup(&db).await;
        let gate = IdlePollGate::new(NonZeroUsize::new(1).unwrap());
        let state = make_state(db.clone(), gate.clone());
        let workers = Workers::start(&state, 3, Duration::from_secs(5), true);
        with_workers(workers, async {
            until(|| {
                gate.0.probe.waiting.load(SeqCst) == 2
                    && gate.0.probe.empty_periodic.load(SeqCst) >= 1
            })
            .await;
            let before = gate.0.probe.notified.load(SeqCst);
            let error = BadJob
                .enqueue(state.clone(), "bad".into(), None)
                .await
                .unwrap_err();
            tokio::time::sleep(Duration::from_millis(100)).await;
            let after = gate.0.probe.notified.load(SeqCst);
            let hooks = state.hooks.load(SeqCst);
            assert!(matches!(
                error,
                super::super::EnqueueError::SerdeJsonError(_)
            ));
            assert_eq!(hooks, 0);
            assert_eq!(after, before);
        })
        .await;

        for _ in 0..20 {
            gate.wake_one();
        }
        let state = make_state(db.clone(), gate.clone());
        let before = gate.0.probe.notified.load(SeqCst);
        let workers = Workers::start(&state, 3, Duration::from_millis(100), true);
        with_workers(workers, async {
            until(|| {
                gate.0.probe.waiting.load(SeqCst) == 2
                    && gate.0.probe.empty_periodic.load(SeqCst) >= 2
            })
            .await;
            let notified = gate.0.probe.notified.load(SeqCst) - before;
            insert_sql(&db, "coalesced", "0 seconds", None).await;
            let found = tokio::time::timeout(Duration::from_secs(1), async {
                while started(&db).await == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            assert!(notified <= 1, "{notified} stored notifications consumed");
            found.expect("periodic claim discovers SQL job after coalesced wakes");
        })
        .await;
    }

    #[sqlx::test]
    async fn cancellation_releases_held_and_waiting_permits(db: sqlx::PgPool) {
        setup(&db).await;
        let gate = IdlePollGate::new(NonZeroUsize::new(1).unwrap());
        let state = make_state(db, gate.clone());
        let config = JobWorkerConfig {
            idle_poll_gate: Some(gate.clone()),
            ..Default::default()
        };
        let first_token = CancellationToken::new();
        let mut first = Some(tokio::spawn(job_worker(
            state.clone(),
            Jobs,
            Duration::from_secs(5),
            20,
            first_token.clone(),
            config.clone(),
        )));
        let second_token = CancellationToken::new();
        let mut second = None;
        let result = std::panic::AssertUnwindSafe(async {
            until(|| gate.0.probe.empty_periodic.load(SeqCst) >= 1).await;
            second = Some(tokio::spawn(job_worker(
                state,
                Jobs,
                Duration::from_secs(5),
                20,
                second_token.clone(),
                config,
            )));
            until(|| gate.0.probe.waiting.load(SeqCst) == 1).await;
            second_token.cancel();
            tokio::time::timeout(Duration::from_secs(1), second.as_mut().unwrap())
                .await
                .expect("waiter exits promptly")
                .unwrap()
                .unwrap();
            second.take();
            assert_eq!(gate.0.probe.waiting.load(SeqCst), 0);
            assert_eq!(gate.0.periodic_claims.available_permits(), 0);
            first_token.cancel();
            tokio::time::timeout(Duration::from_secs(1), first.as_mut().unwrap())
                .await
                .expect("holder exits promptly")
                .unwrap()
                .unwrap();
            first.take();
            assert_eq!(gate.0.periodic_claims.available_permits(), 1);
            assert_eq!(gate.0.probe.in_flight_periodic.load(SeqCst), 0);
        })
        .catch_unwind()
        .await;
        first_token.cancel();
        second_token.cancel();
        Workers {
            token: first_token,
            handles: first.into_iter().chain(second).collect(),
        }
        .stop()
        .await;
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }

    #[sqlx::test]
    async fn pool_failure_releases_permits_before_backoff(db: sqlx::PgPool) {
        use sqlx::postgres::PgPoolOptions;
        setup(&db).await;
        // The 100ms acquire timeout is for waiting on a busy pool, not for
        // opening connections: a loaded CI runner can take longer than that
        // to connect. Open both connections up front, then start the workers.
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .acquire_timeout(Duration::from_millis(100))
            .connect_lazy_with((*db.connect_options()).clone());
        tokio::time::timeout(Duration::from_secs(30), async {
            let mut opened = Vec::new();
            while opened.len() < 2 {
                if let Ok(conn) = pool.acquire().await {
                    opened.push(conn);
                }
            }
        })
        .await
        .expect("pool opens both connections");
        let gate = IdlePollGate::new(NonZeroUsize::new(2).unwrap());
        let state = make_state(pool.clone(), gate.clone());
        let workers = Workers::start(&state, 100, Duration::from_millis(200), true);
        with_workers(workers, async {
            until(|| {
                gate.0.probe.waiting.load(SeqCst) == 98
                    && gate.0.probe.empty_periodic.load(SeqCst) >= 2
            })
            .await;
            let mut held = Vec::new();
            for _ in 0..2 {
                held.push(pool.acquire().await.unwrap());
            }
            until(|| gate.0.probe.errors.load(SeqCst) >= 2).await;
            let errors = gate.0.probe.errors.load(SeqCst);
            let released = tokio::time::timeout(Duration::from_millis(500), async {
                while gate.0.probe.errors.load(SeqCst) <= errors {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .is_ok();
            drop(held);
            until(|| {
                gate.0.probe.waiting.load(SeqCst) == 98
                    && gate.0.probe.empty_periodic.load(SeqCst) >= 4
            })
            .await;
            gate.0.probe.attempts.store(0, SeqCst);
            gate.0.probe.max_in_flight_periodic.store(0, SeqCst);
            tokio::time::sleep(Duration::from_secs(2)).await;
            let attempts = gate.0.probe.attempts.load(SeqCst);
            let max = gate.0.probe.max_in_flight_periodic.load(SeqCst);
            assert!(released, "permits remained held during backoff");
            assert!(
                (1..=24).contains(&attempts),
                "{attempts} claims after recovery"
            );
            assert!(max <= 2, "{max} periodic claims in flight");
        })
        .await;
    }

    #[sqlx::test]
    async fn cancelling_blocked_claim_drops_probe_and_permit(db: sqlx::PgPool) {
        use sqlx::postgres::PgPoolOptions;
        setup(&db).await;
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with((*db.connect_options()).clone())
            .await
            .unwrap();
        let gate = IdlePollGate::new(NonZeroUsize::new(1).unwrap());
        let state = make_state(pool.clone(), gate.clone());
        let token = CancellationToken::new();
        let worker = tokio::spawn(job_worker(
            state,
            Jobs,
            Duration::from_millis(100),
            20,
            token.clone(),
            JobWorkerConfig {
                idle_poll_gate: Some(gate.clone()),
                ..Default::default()
            },
        ));
        let workers = Workers {
            token: token.clone(),
            handles: vec![worker],
        };
        with_workers(workers, async {
            until(|| gate.0.probe.empty_periodic.load(SeqCst) >= 1).await;
            let held = pool.acquire().await.unwrap();
            until(|| gate.0.probe.in_flight_periodic.load(SeqCst) == 1).await;
            token.cancel();
            drop(held);
            tokio::time::timeout(Duration::from_secs(1), async {
                while gate.0.periodic_claims.available_permits() != 1 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("blocked claim releases permit promptly");
            assert_eq!(gate.0.probe.in_flight_periodic.load(SeqCst), 0);
            assert_eq!(gate.0.periodic_claims.available_permits(), 1);
        })
        .await;
    }

    #[sqlx::test]
    async fn periodic_discovers_due_retry_and_expired_lease(db: sqlx::PgPool) {
        setup(&db).await;
        let gate = IdlePollGate::new(NonZeroUsize::new(1).unwrap());
        let state = make_state(db.clone(), gate.clone());
        state.park.store(true, SeqCst);
        let retry_delay = "0.5 seconds";
        let reclaim_window = Duration::from_millis(1200);
        let config = JobWorkerConfig {
            heartbeat_interval: Duration::from_millis(300),
            reclaim_window,
            idle_poll_gate: Some(gate),
            ..Default::default()
        };
        let token = CancellationToken::new();
        let first = tokio::spawn(job_worker(
            state.clone(),
            Jobs,
            Duration::from_millis(100),
            20,
            token.clone(),
            config.clone(),
        ));
        let second = tokio::spawn(job_worker(
            state.clone(),
            Jobs,
            Duration::from_millis(100),
            20,
            token.clone(),
            config,
        ));
        let workers = Workers {
            token,
            handles: vec![first, second],
        };
        with_workers(workers, async {
            let retry_id = insert_sql(&db, "retry", retry_delay, None).await;
            sqlx::query(concat!(
                "UPDATE jobs SET error_count = 1, ",
                "last_error_message = 'previous attempt failed' WHERE job_id = $1"
            ))
            .bind(retry_id)
            .execute(&db)
            .await
            .unwrap();
            let lease_id = insert_sql(&db, "lease", "0 seconds", Some("dead-worker")).await;
            // Liveness. Correct code claims the retry at run_at (+0.5s) and the
            // lease at created_at + reclaim_window (+1.2s), each within one
            // 100ms poll. A gate that never polls while idle claims neither, so
            // a 10s deadline separates the two by a wide ratio, even on a
            // starved runner.
            let result = tokio::time::timeout(Duration::from_secs(10), async {
                while started(&db).await < 2 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            // Safety, in database time: no job may start before it became
            // claimable. insert_sql sets run_at and locked_at from the same
            // NOW() as created_at; both columns can move later (a new owner
            // overwrites locked_at, a failed attempt pushes run_at), so
            // created_at plus the delay is the stable reference. The old
            // check, "nothing started within 200ms of the inserts", timed the
            // runner instead: under load the inserts alone outlast the retry's
            // 0.5s delay, and the retry is then claimed correctly.
            let early: Vec<String> = sqlx::query_scalar(concat!(
                "SELECT s.id FROM gate_job_starts s JOIN jobs j ON j.context = s.id ",
                "WHERE s.started_at < j.created_at + CASE s.id ",
                "WHEN 'lease' THEN $1::bigint * interval '1 microsecond' ",
                "ELSE $2::interval END ORDER BY s.id"
            ))
            .bind(i64::try_from(reclaim_window.as_micros()).unwrap())
            .bind(retry_delay)
            .fetch_all(&db)
            .await
            .unwrap();
            let row: (i32, String) = sqlx::query_as(
                "SELECT error_count, last_error_message FROM jobs WHERE job_id = $1",
            )
            .bind(lease_id)
            .fetch_one(&db)
            .await
            .unwrap();
            state.release.notify_waiters();
            result.expect("periodic discovery of retry and lease");
            assert!(early.is_empty(), "started before claimable: {early:?}");
            assert_eq!(row.0, 1);
            assert!(row.1.starts_with("Job lease expired"));
        })
        .await;
    }

    #[sqlx::test]
    async fn disabled_gate_keeps_independent_polling(db: sqlx::PgPool) {
        setup(&db).await;
        let state = make_state(db.clone(), IdlePollGate::new(NonZeroUsize::new(1).unwrap()));
        let workers = Workers::start(&state, 1, Duration::from_millis(100), false);
        with_workers(workers, async {
            insert_sql(&db, "none", "0 seconds", None).await;
            let result = tokio::time::timeout(Duration::from_secs(1), async {
                while started(&db).await == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            result.expect("ungated polling should discover direct SQL");
        })
        .await;
    }
}
