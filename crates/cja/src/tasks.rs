use std::{collections::HashMap, future::Future, time::Duration};

use color_eyre::eyre::{WrapErr as _, eyre};
use tokio::task::{Id, JoinError, JoinSet};
use tokio_util::sync::CancellationToken;

/// A named wrapper around a tokio `JoinHandle`, used to track which
/// long-running task completed (or failed) first.
pub struct NamedTask {
    name: &'static str,
    handle: tokio::task::JoinHandle<crate::Result<()>>,
}

impl NamedTask {
    /// Spawn a named async task on the tokio runtime.
    pub fn spawn<F>(name: &'static str, future: F) -> Self
    where
        F: Future<Output = crate::Result<()>> + Send + 'static,
    {
        Self {
            name,
            handle: tokio::spawn(future),
        }
    }

    /// Returns the name of this task.
    pub fn name(&self) -> &'static str {
        self.name
    }
}

/// Wait for the first task in the set to complete and return its name alongside
/// the join result.
///
/// For long-running services (server, job worker, cron) any task exiting is
/// typically an error — use this to detect which one stopped.
pub async fn wait_for_first_task(
    tasks: Vec<NamedTask>,
) -> (
    &'static str,
    Result<crate::Result<()>, tokio::task::JoinError>,
) {
    let (handles, names): (Vec<_>, Vec<_>) = tasks.into_iter().map(|t| (t.handle, t.name)).unzip();

    let (result, index, _remaining) = futures::future::select_all(handles).await;
    (names[index], result)
}

/// Wait for the first task to complete and convert the outcome into a
/// single `Result`.
///
/// All three exit conditions (clean exit, error, panic) are treated as
/// errors because long-running tasks are not expected to return.
pub async fn wait_for_first_error(tasks: Vec<NamedTask>) -> crate::Result<()> {
    if tasks.is_empty() {
        return Ok(());
    }

    let (name, result) = wait_for_first_task(tasks).await;

    match result {
        Ok(Ok(())) => {
            tracing::error!(task = name, "Task exited unexpectedly");
            Err(eyre!("Task '{}' exited unexpectedly", name))
        }
        Ok(Err(e)) => {
            tracing::error!(task = name, error = ?e, "Task failed with error");
            Err(e)
        }
        Err(join_error) => {
            tracing::error!(task = name, error = ?join_error, "Task panicked");
            Err(eyre!("Task '{}' panicked: {}", name, join_error))
        }
    }
}

/// How long a process may spend shutting down, split into the two phases a
/// [`Supervisor`] runs.
///
/// The sum has to fit inside the platform's kill window, which is short and
/// mostly out of the app's hands: Cloud Run sends `SIGKILL` a fixed 10 seconds
/// after `SIGTERM`; Fly waits `kill_timeout`, 5 seconds unless `fly.toml` says
/// otherwise. Whatever is still running when the platform kills the process
/// keeps its job locks until the lock timeout, so the defaults (1s + 0.5s + up to 3s telemetry flush) are
/// sized for the smallest of those windows. Raise them where there is room.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShutdownBudget {
    /// How long an in-flight job may keep running after shutdown starts
    /// before it is dropped and its lock released. Hand this to
    /// `jobs::worker::job_worker` via `jobs::JobWorkerConfig::shutdown_drain_timeout`
    /// when the `jobs` feature is enabled.
    pub job_drain: Duration,
    /// Extra time for every task to exit once the job drain is over: workers
    /// release their locks, the HTTP server closes connections.
    pub exit_grace: Duration,
}

impl Default for ShutdownBudget {
    fn default() -> Self {
        Self {
            job_drain: Duration::from_secs(1),
            exit_grace: Duration::from_millis(500),
        }
    }
}

impl ShutdownBudget {
    /// Read `CJA_SHUTDOWN_JOB_DRAIN_SECS` and `CJA_SHUTDOWN_EXIT_GRACE_SECS`,
    /// falling back to the defaults for anything unset or unparseable. An
    /// invalid override emits a warning naming the variable.
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_env_with(|name| std::env::var(name).ok())
    }

    fn from_env_with(read: impl Fn(&str) -> Option<String>) -> Self {
        let defaults = Self::default();
        let parse = |name: &'static str, fallback| {
            read(name).map_or(fallback, |raw| {
                if let Ok(seconds) = raw.trim().parse::<u64>() {
                    Duration::from_secs(seconds)
                } else {
                    tracing::warn!(
                        variable = name,
                        "Invalid shutdown budget override; using default"
                    );
                    fallback
                }
            })
        };
        Self {
            job_drain: parse("CJA_SHUTDOWN_JOB_DRAIN_SECS", defaults.job_drain),
            exit_grace: parse("CJA_SHUTDOWN_EXIT_GRACE_SECS", defaults.exit_grace),
        }
    }

    /// Supervisor drain and grace time; telemetry flush runs afterward.
    #[must_use]
    pub fn deadline(&self) -> Duration {
        self.job_drain.saturating_add(self.exit_grace)
    }

    /// Warn when the budget cannot fit a kill window cja can detect. Only
    /// Cloud Run qualifies: its window is fixed, while Fly's is configurable
    /// and not visible to the process.
    fn warn_if_over_platform_window(&self) {
        self.warn_if_over_platform_window_for(std::env::var_os("K_SERVICE").is_some());
    }

    fn warn_if_over_platform_window_for(&self, cloud_run: bool) {
        const CLOUD_RUN_WINDOW: Duration = Duration::from_secs(10);

        let total = self
            .deadline()
            .saturating_add(crate::setup::TELEMETRY_SHUTDOWN_BUDGET);
        if cloud_run && total >= CLOUD_RUN_WINDOW {
            tracing::warn!(
                total_secs = total.as_secs_f64(),
                window_secs = CLOUD_RUN_WINDOW.as_secs(),
                "Shutdown budget does not fit Cloud Run's termination window; \
                 in-flight job locks will be stranded on every deploy"
            );
        }
    }
}

/// Runs an app's long-lived tasks and owns their shutdown.
///
/// Spawn the server, job workers and cron through it, handing each one
/// [`Supervisor::shutdown_token`], then await [`Supervisor::run`]. It returns
/// when the process should exit:
///
/// 1. `SIGTERM` or `SIGINT` arrives (handlers are registered in
///    [`Supervisor::new`], so a signal during startup is not lost), or any
///    task exits on its own.
/// 2. The token is cancelled: workers stop claiming jobs, in-flight jobs get
///    [`ShutdownBudget::job_drain`] to finish, and whatever is left is
///    dropped with its lock released so another instance re-runs it at once
///    instead of after the lock timeout.
/// 3. Tasks still running at [`ShutdownBudget::deadline`] are aborted. The
///    telemetry handle then needs up to 3 more seconds to flush. The default
///    total is 4.5 seconds, within Fly's default 5-second kill window. With
///    websockets or other long-lived connections that is routine, since they
///    hold axum's graceful shutdown open indefinitely.
///
/// A signal is a clean exit. A task exiting by itself is an error, because
/// every task is meant to run for the life of the process; its peers are
/// still drained first.
///
/// Most apps get a supervisor from [`cja::run`](crate::run) and use the
/// `spawn_*` helpers, which honor `SERVER_DISABLED`, `JOBS_DISABLED` and
/// `CRON_DISABLED`:
///
/// ```ignore
/// cja::run(TracingConfig::new("my-app"), |mut supervisor| async move {
///     let app_state = AppState::from_env().await?;
///     supervisor.spawn_server(|| Ok(routes(app_state.clone())))?;
///     supervisor.spawn_jobs(
///         app_state.clone(),
///         Jobs,
///         Duration::from_secs(60),
///         cja::jobs::DEFAULT_MAX_RETRIES,
///     );
///     supervisor.run().await
/// })
/// .await
/// ```
///
/// Anything else goes through [`Supervisor::spawn`] with
/// [`Supervisor::shutdown_token`].
pub struct Supervisor {
    tasks: JoinSet<crate::Result<()>>,
    names: HashMap<Id, &'static str>,
    shutdown: CancellationToken,
    budget: ShutdownBudget,
    signals: ShutdownSignals,
    flags: fn(&str) -> bool,
}

impl Supervisor {
    /// Register the signal handlers and create the shared shutdown token.
    /// Must be called from within a tokio runtime.
    ///
    /// # Errors
    ///
    /// Fails if a signal handler cannot be registered.
    pub fn new(budget: ShutdownBudget) -> crate::Result<Self> {
        budget.warn_if_over_platform_window();
        Ok(Self {
            tasks: JoinSet::new(),
            names: HashMap::new(),
            shutdown: CancellationToken::new(),
            budget,
            signals: ShutdownSignals::register()?,
            flags: crate::boot::feature_enabled,
        })
    }

    /// Replace the feature-flag reader so tests need not touch process env.
    #[cfg(test)]
    pub(crate) fn with_flags(mut self, flags: fn(&str) -> bool) -> Self {
        self.flags = flags;
        self
    }

    /// The token every supervised task should watch. Cancelled once, when
    /// shutdown starts.
    #[must_use]
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    /// The shutdown budget this supervisor enforces.
    #[must_use]
    pub fn budget(&self) -> ShutdownBudget {
        self.budget
    }

    /// Spawn a named task on the tokio runtime.
    pub fn spawn<F>(&mut self, name: &'static str, future: F)
    where
        F: Future<Output = crate::Result<()>> + Send + 'static,
    {
        let handle = self.tasks.spawn(future);
        self.names.insert(handle.id(), name);
    }

    /// Spawn the HTTP server unless `SERVER_DISABLED=true`. `build` runs only
    /// when the server is enabled, so a disabled role never builds the router.
    ///
    /// Returns `Ok(true)` if spawned, `Ok(false)` if skipped.
    ///
    /// # Errors
    ///
    /// Returns the error from `build`; nothing is spawned.
    pub fn spawn_server<A, F>(&mut self, build: F) -> crate::Result<bool>
    where
        F: FnOnce() -> crate::Result<A>,
        A: Into<crate::server::App>,
    {
        if !(self.flags)("SERVER") {
            tracing::info!("Server Disabled");
            return Ok(false);
        }
        tracing::info!("Server Enabled");
        let app: crate::server::App = build()?.into();
        let shutdown = self.shutdown.clone();
        self.spawn(
            "server",
            crate::server::run_server_until(app, shutdown.cancelled_owned()),
        );
        Ok(true)
    }

    /// Spawn the job worker unless `JOBS_DISABLED=true`. The worker's
    /// `shutdown_drain_timeout` is this supervisor's [`ShutdownBudget::job_drain`].
    ///
    /// Returns `true` if spawned, `false` if skipped.
    #[cfg(feature = "jobs")]
    pub fn spawn_jobs<AS, J>(
        &mut self,
        app_state: AS,
        registry: J,
        poll_interval: Duration,
        max_retries: i32,
    ) -> bool
    where
        AS: crate::app_state::AppState,
        J: crate::jobs::registry::JobRegistry<AS> + Send + Sync + 'static,
    {
        let config = crate::jobs::worker::JobWorkerConfig {
            shutdown_drain_timeout: self.budget.job_drain,
            ..Default::default()
        };
        self.spawn_jobs_with_config(app_state, registry, poll_interval, max_retries, config)
    }

    /// Like [`Supervisor::spawn_jobs`], with a caller-controlled
    /// [`JobWorkerConfig`](crate::jobs::worker::JobWorkerConfig).
    ///
    /// `config.shutdown_drain_timeout` must match `self.budget().job_drain`:
    /// a longer drain outlives the supervisor's deadline and the worker is
    /// aborted before it releases its lock.
    #[cfg(feature = "jobs")]
    pub fn spawn_jobs_with_config<AS, J>(
        &mut self,
        app_state: AS,
        registry: J,
        poll_interval: Duration,
        max_retries: i32,
        config: crate::jobs::worker::JobWorkerConfig,
    ) -> bool
    where
        AS: crate::app_state::AppState,
        J: crate::jobs::registry::JobRegistry<AS> + Send + Sync + 'static,
    {
        if !(self.flags)("JOBS") {
            tracing::info!("Jobs Disabled");
            return false;
        }
        tracing::info!("Jobs Enabled");
        self.spawn(
            "jobs",
            crate::jobs::worker::job_worker(
                app_state,
                registry,
                poll_interval,
                max_retries,
                self.shutdown.clone(),
                config,
            ),
        );
        true
    }

    /// Spawn the cron worker unless `CRON_DISABLED=true`. `build` runs only
    /// when cron is enabled, so a disabled role skips fallible registry
    /// construction.
    ///
    /// Returns `Ok(true)` if spawned, `Ok(false)` if skipped.
    ///
    /// # Errors
    ///
    /// Returns the error from `build`; nothing is spawned.
    #[cfg(feature = "cron")]
    pub fn spawn_cron<AS, F>(&mut self, build: F) -> crate::Result<bool>
    where
        AS: crate::app_state::AppState,
        F: FnOnce() -> crate::Result<crate::cron::Worker<AS>>,
    {
        if !(self.flags)("CRON") {
            tracing::info!("Cron Disabled");
            return Ok(false);
        }
        tracing::info!("Cron Enabled");
        let worker = build()?;
        let token = self.shutdown.clone();
        self.spawn("cron", async move {
            worker.run(token).await;
            Ok(())
        });
        Ok(true)
    }

    /// Spawn a cancellable periodic task. The first tick fires immediately,
    /// missed ticks are skipped (no burst replay), an `Err` from `task` is
    /// logged with `task = name` and the loop continues, and shutdown ends
    /// the loop cleanly.
    ///
    /// Not gated by a feature flag: callers gate it on another helper's
    /// return value. Because the first tick is immediate, a destructive or
    /// bursty task runs seconds after every deploy; guard it or delay it
    /// inside `task`. A panic is not caught: the task ends and the supervisor
    /// fails the process, draining its peers.
    pub fn spawn_periodic<F, Fut>(&mut self, name: &'static str, every: Duration, mut task: F)
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = crate::Result<()>> + Send + 'static,
    {
        let shutdown = self.shutdown.clone();
        self.spawn(name, async move {
            let mut timer = tokio::time::interval(every);
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => return Ok(()),
                    _ = timer.tick() => {
                        if let Err(error) = task().await {
                            tracing::error!(
                                task = name,
                                error = %format!("{error:#}"),
                                "Periodic task failed; continuing"
                            );
                        }
                    }
                }
            }
        });
    }

    /// Run until a shutdown signal or a task exit, then stop everything
    /// within the budget.
    ///
    /// # Errors
    ///
    /// Returns the failure of the task that ended the process. A
    /// signal-initiated stop is `Ok`, even when stragglers had to be aborted.
    pub async fn run(mut self) -> crate::Result<()> {
        let signals = std::mem::take(&mut self.signals);
        self.run_until(signals.recv()).await
    }

    async fn run_until(mut self, signal: impl Future<Output = &'static str>) -> crate::Result<()> {
        if self.tasks.is_empty() {
            return Ok(());
        }

        let result = tokio::select! {
            signal = signal => {
                tracing::info!(
                    signal,
                    deadline_secs = self.budget.deadline().as_secs_f64(),
                    "Shutdown signal received; draining"
                );
                Ok(())
            }
            Some(outcome) = self.tasks.join_next_with_id() => {
                let (name, result) = self.outcome(outcome);
                let error = match result {
                    Ok(()) => eyre!("Task '{name}' exited unexpectedly"),
                    Err(error) => error,
                };
                tracing::error!(task = name, error = %format!("{error:#}"), "Task ended the process");
                Err(error)
            }
        };

        self.shutdown.cancel();
        let drained = tokio::time::timeout(self.budget.deadline(), async {
            while let Some(outcome) = self.tasks.join_next_with_id().await {
                match self.outcome(outcome) {
                    (name, Ok(())) => tracing::debug!(task = name, "Task stopped"),
                    (name, Err(error)) => {
                        tracing::warn!(task = name, error = %format!("{error:#}"), "Task failed while stopping");
                    }
                }
            }
        })
        .await;

        if drained.is_ok() {
            tracing::info!("All tasks stopped");
        } else {
            let mut stragglers: Vec<_> = self.names.values().copied().collect();
            stragglers.sort_unstable();
            tracing::warn!(
                ?stragglers,
                "Shutdown deadline reached; aborting remaining tasks"
            );
            self.tasks.shutdown().await;
        }

        result
    }

    /// Resolve a finished task to its name, folding a panic into the error.
    fn outcome(
        &mut self,
        outcome: Result<(Id, crate::Result<()>), JoinError>,
    ) -> (&'static str, crate::Result<()>) {
        match outcome {
            Ok((id, result)) => {
                let name = self.names.remove(&id).unwrap_or("unknown");
                (
                    name,
                    result.wrap_err_with(|| format!("Task '{name}' failed")),
                )
            }
            Err(error) => {
                let name = self.names.remove(&error.id()).unwrap_or("unknown");
                (name, Err(eyre!("Task '{name}' panicked: {error}")))
            }
        }
    }
}

/// `SIGTERM` (Cloud Run, Kubernetes, systemd) and `SIGINT` (Fly's default,
/// Ctrl-C). Off unix only Ctrl-C exists.
#[derive(Default)]
struct ShutdownSignals {
    #[cfg(unix)]
    unix: Option<(tokio::signal::unix::Signal, tokio::signal::unix::Signal)>,
}

impl ShutdownSignals {
    #[cfg(unix)]
    fn register() -> crate::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};

        let sigterm = signal(SignalKind::terminate()).wrap_err("Failed to register SIGTERM")?;
        let sigint = signal(SignalKind::interrupt()).wrap_err("Failed to register SIGINT")?;
        Ok(Self {
            unix: Some((sigterm, sigint)),
        })
    }

    #[cfg(not(unix))]
    #[allow(clippy::unnecessary_wraps)]
    fn register() -> crate::Result<Self> {
        Ok(Self {})
    }

    #[cfg(unix)]
    async fn recv(self) -> &'static str {
        let Some((mut sigterm, mut sigint)) = self.unix else {
            return std::future::pending().await;
        };
        tokio::select! {
            _ = sigterm.recv() => "SIGTERM",
            _ = sigint.recv() => "SIGINT",
        }
    }

    #[cfg(not(unix))]
    async fn recv(self) -> &'static str {
        match tokio::signal::ctrl_c().await {
            Ok(()) => "Ctrl-C",
            Err(_) => std::future::pending().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use super::*;

    const BUDGET: ShutdownBudget = ShutdownBudget {
        job_drain: Duration::from_secs(5),
        exit_grace: Duration::from_secs(3),
    };

    /// A task that stops as soon as it is asked to, like the real workers.
    fn spawn_cooperative(supervisor: &mut Supervisor, name: &'static str) -> Arc<AtomicBool> {
        let stopped = Arc::new(AtomicBool::new(false));
        let flag = stopped.clone();
        let shutdown = supervisor.shutdown_token();
        supervisor.spawn(name, async move {
            shutdown.cancelled().await;
            flag.store(true, Ordering::SeqCst);
            Ok(())
        });
        stopped
    }

    #[tokio::test(start_paused = true)]
    async fn signal_stops_every_task_and_exits_cleanly() {
        let mut supervisor = Supervisor::new(BUDGET).unwrap();
        let shutdown = supervisor.shutdown_token();
        let jobs = spawn_cooperative(&mut supervisor, "jobs");
        let cron = spawn_cooperative(&mut supervisor, "cron");

        let started = tokio::time::Instant::now();
        let result = supervisor.run_until(async { "SIGTERM" }).await;

        assert!(result.is_ok(), "a signal is a clean exit: {result:?}");
        assert!(started.elapsed() < BUDGET.deadline());
        assert!(shutdown.is_cancelled());
        assert!(jobs.load(Ordering::SeqCst) && cron.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn task_ignoring_shutdown_is_aborted_at_the_deadline() {
        let mut supervisor = Supervisor::new(BUDGET).unwrap();
        spawn_cooperative(&mut supervisor, "jobs");
        let finished = Arc::new(AtomicBool::new(false));
        let flag = finished.clone();
        supervisor.spawn("server", async move {
            tokio::time::sleep(Duration::from_hours(1)).await;
            flag.store(true, Ordering::SeqCst);
            Ok(())
        });

        let started = tokio::time::Instant::now();
        let result = supervisor.run_until(async { "SIGTERM" }).await;

        assert!(
            result.is_ok(),
            "stragglers do not turn a signal into a failure"
        );
        assert_eq!(started.elapsed(), BUDGET.deadline());
        tokio::time::sleep(Duration::from_hours(2)).await;
        assert!(
            !finished.load(Ordering::SeqCst),
            "the straggler must be aborted, not left running"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn task_ending_on_its_own_fails_the_process_but_still_drains_its_peers() {
        for mode in ["error", "exit", "panic"] {
            let mut supervisor = Supervisor::new(BUDGET).unwrap();
            let peer = spawn_cooperative(&mut supervisor, "jobs");
            supervisor.spawn("cron", async move {
                match mode {
                    "error" => Err(eyre!("database went away")),
                    "panic" => panic!("cron blew up"),
                    _ => Ok(()),
                }
            });

            let error = supervisor
                .run_until(std::future::pending())
                .await
                .expect_err("a task ending by itself is a failure");

            let rendered = format!("{error:#}");
            let expected = match mode {
                "error" => "database went away",
                "panic" => "cron blew up",
                _ => "exited unexpectedly",
            };
            assert!(rendered.contains("'cron'"), "{mode}: {rendered}");
            assert!(rendered.contains(expected), "{mode}: {rendered}");
            assert!(
                peer.load(Ordering::SeqCst),
                "{mode}: surviving workers must get the chance to release their locks"
            );
        }
    }

    fn counter() -> Arc<std::sync::atomic::AtomicUsize> {
        Arc::new(std::sync::atomic::AtomicUsize::new(0))
    }

    #[tokio::test(start_paused = true)]
    async fn periodic_first_tick_fires_immediately() {
        let mut supervisor = Supervisor::new(BUDGET).unwrap();
        let ticks = counter();
        let seen = ticks.clone();
        supervisor.spawn_periodic("tick", Duration::from_secs(10), move || {
            let seen = seen.clone();
            async move {
                seen.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(ticks.load(Ordering::SeqCst), 1);
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(ticks.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn periodic_skips_missed_ticks_instead_of_replaying_them() {
        let mut supervisor = Supervisor::new(BUDGET).unwrap();
        let calls = counter();
        let seen = calls.clone();
        supervisor.spawn_periodic("slow", Duration::from_secs(10), move || {
            let call = seen.fetch_add(1, Ordering::SeqCst);
            async move {
                if call == 0 {
                    // Misses the ticks due at 10s, 20s and 30s.
                    tokio::time::sleep(Duration::from_secs(35)).await;
                }
                Ok(())
            }
        });
        tokio::time::sleep(Duration::from_secs(36)).await;
        // First call, plus at most one overdue tick delivered at once. A
        // burst replay would have run the three missed ticks as well.
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn periodic_errors_are_logged_and_the_loop_continues() {
        let mut supervisor = Supervisor::new(BUDGET).unwrap();
        let calls = counter();
        let seen = calls.clone();
        supervisor.spawn_periodic("flaky", Duration::from_secs(10), move || {
            let call = seen.fetch_add(1, Ordering::SeqCst);
            async move {
                if call < 3 {
                    Err(eyre!("attempt {call} failed"))
                } else {
                    Ok(())
                }
            }
        });
        tokio::time::sleep(Duration::from_secs(45)).await;
        // Ticks at 0, 10, 20 fail; 30 and 40 succeed.
        assert_eq!(calls.load(Ordering::SeqCst), 5);
        let result = supervisor.run_until(async { "SIGTERM" }).await;
        assert!(
            result.is_ok(),
            "task errors never end the process: {result:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn periodic_stops_on_shutdown_and_ticks_no_more() {
        let mut supervisor = Supervisor::new(BUDGET).unwrap();
        let shutdown = supervisor.shutdown_token();
        let ticks = counter();
        let seen = ticks.clone();
        supervisor.spawn_periodic("tick", Duration::from_secs(10), move || {
            let seen = seen.clone();
            async move {
                seen.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        });
        // Observe the first tick, then sit idle inside the interval.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(ticks.load(Ordering::SeqCst), 1);

        let started = tokio::time::Instant::now();
        let result = supervisor.run_until(async { "SIGTERM" }).await;

        assert!(result.is_ok(), "cancellation is a clean exit: {result:?}");
        assert!(started.elapsed() < BUDGET.deadline());
        assert!(shutdown.is_cancelled());
        tokio::time::sleep(Duration::from_hours(1)).await;
        assert_eq!(ticks.load(Ordering::SeqCst), 1, "no ticks after cancel");
    }

    #[tokio::test(start_paused = true)]
    async fn periodic_panic_fails_the_process_and_drains_peers() {
        let mut supervisor = Supervisor::new(BUDGET).unwrap();
        let peer = spawn_cooperative(&mut supervisor, "jobs");
        supervisor.spawn_periodic("boom", Duration::from_secs(10), || async {
            panic!("periodic blew up");
        });
        let error = supervisor
            .run_until(std::future::pending())
            .await
            .expect_err("a panicking periodic task fails the process");
        let rendered = format!("{error:#}");
        assert!(rendered.contains("'boom'"), "{rendered}");
        assert!(rendered.contains("periodic blew up"), "{rendered}");
        assert!(peer.load(Ordering::SeqCst));
    }

    /// An `AppState` over a pool that is never queried.
    #[cfg(feature = "jobs")]
    #[derive(Clone)]
    struct StubState {
        db: sqlx::PgPool,
        cookie_key: crate::server::cookies::CookieKey,
    }

    #[cfg(feature = "jobs")]
    impl StubState {
        fn new(db: sqlx::PgPool) -> Self {
            Self {
                db,
                cookie_key: crate::server::cookies::CookieKey::generate(),
            }
        }

        fn unconnected() -> Self {
            Self::new(sqlx::PgPool::connect_lazy("postgres://127.0.0.1:1/unused").unwrap())
        }
    }

    #[cfg(feature = "jobs")]
    impl crate::app_state::AppState for StubState {
        fn version(&self) -> &'static str {
            "test"
        }

        fn db(&self) -> &sqlx::PgPool {
            &self.db
        }

        fn cookie_key(&self) -> &crate::server::cookies::CookieKey {
            &self.cookie_key
        }
    }

    #[cfg(feature = "jobs")]
    static DRAIN_JOB_STARTED: AtomicBool = AtomicBool::new(false);
    #[cfg(feature = "jobs")]
    static DRAIN_JOB_DROPPED: AtomicBool = AtomicBool::new(false);

    /// Announces it started, then ignores cancellation for far longer than
    /// any drain, flipping a flag if its future is dropped.
    #[cfg(feature = "jobs")]
    #[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
    struct StubbornJob;

    #[cfg(feature = "jobs")]
    #[async_trait::async_trait]
    impl crate::jobs::Job<StubState> for StubbornJob {
        const NAME: &'static str = "StubbornJob";

        async fn run(&self, _app_state: StubState) -> crate::Result<()> {
            struct OnDrop;
            impl Drop for OnDrop {
                fn drop(&mut self) {
                    DRAIN_JOB_DROPPED.store(true, Ordering::SeqCst);
                }
            }
            let _guard = OnDrop;
            DRAIN_JOB_STARTED.store(true, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(())
        }
    }

    #[cfg(feature = "jobs")]
    crate::impl_job_registry!(StubState, StubbornJob);

    #[cfg(feature = "jobs")]
    struct EmptyJobs;

    #[cfg(feature = "jobs")]
    #[async_trait::async_trait]
    impl crate::jobs::registry::JobRegistry<StubState> for EmptyJobs {
        async fn run_job(
            &self,
            _job: &crate::jobs::worker::JobFromDB,
            _app_state: StubState,
            _cancellation_token: crate::jobs::CancellationToken,
            _slot: crate::jobs::worker::ConcurrencySlot,
        ) -> crate::Result<()> {
            Ok(())
        }

        fn job_names() -> &'static [&'static str] {
            &[]
        }

        fn max_runtime(&self, _name: &str) -> Duration {
            crate::jobs::DEFAULT_MAX_RUNTIME
        }

        fn concurrency(&self, _name: &str) -> crate::jobs::Concurrency {
            crate::jobs::Concurrency::Unlimited
        }
    }

    #[tokio::test]
    async fn disabled_server_skips_the_builder_and_spawns_nothing() {
        let mut supervisor = Supervisor::new(BUDGET)
            .unwrap()
            .with_flags(|feature| feature != "SERVER");
        let spawned = supervisor
            .spawn_server(|| -> crate::Result<axum::Router> {
                unreachable!("a disabled server never builds its router")
            })
            .unwrap();
        assert!(!spawned);
        assert!(supervisor.tasks.is_empty());
    }

    #[tokio::test]
    async fn enabled_server_propagates_builder_errors_without_spawning() {
        let mut supervisor = Supervisor::new(BUDGET).unwrap().with_flags(|_| true);
        let error = supervisor
            .spawn_server(|| -> crate::Result<axum::Router> { Err(eyre!("assets missing")) })
            .unwrap_err();
        assert!(format!("{error:#}").contains("assets missing"));
        assert!(supervisor.tasks.is_empty());
    }

    #[tokio::test]
    async fn enabled_server_spawns_a_named_task() {
        let mut supervisor = Supervisor::new(BUDGET).unwrap().with_flags(|_| true);
        let spawned = supervisor.spawn_server(|| Ok(axum::Router::new())).unwrap();
        assert!(spawned);
        assert_eq!(supervisor.tasks.len(), 1);
        assert_eq!(
            supervisor.names.values().copied().collect::<Vec<_>>(),
            ["server"]
        );
        // Dropping the supervisor aborts the task before it binds a port.
        drop(supervisor);
    }

    #[cfg(feature = "jobs")]
    #[tokio::test]
    async fn disabled_jobs_spawn_nothing() {
        let mut supervisor = Supervisor::new(BUDGET)
            .unwrap()
            .with_flags(|feature| feature != "JOBS");
        let spawned = supervisor.spawn_jobs(
            StubState::unconnected(),
            EmptyJobs,
            Duration::from_secs(1),
            crate::jobs::DEFAULT_MAX_RETRIES,
        );
        assert!(!spawned);
        assert!(supervisor.tasks.is_empty());
    }

    #[cfg(feature = "cron")]
    #[tokio::test]
    async fn disabled_cron_skips_the_builder_and_spawns_nothing() {
        let mut supervisor = Supervisor::new(BUDGET)
            .unwrap()
            .with_flags(|feature| feature != "CRON");
        let spawned = supervisor
            .spawn_cron::<StubState, _>(|| unreachable!("a disabled cron never builds"))
            .unwrap();
        assert!(!spawned);
        assert!(supervisor.tasks.is_empty());
    }

    #[cfg(feature = "cron")]
    #[tokio::test]
    async fn enabled_cron_propagates_builder_errors_without_spawning() {
        let mut supervisor = Supervisor::new(BUDGET).unwrap().with_flags(|_| true);
        let error = supervisor
            .spawn_cron::<StubState, _>(|| Err(eyre!("bad cron expression")))
            .unwrap_err();
        assert!(format!("{error:#}").contains("bad cron expression"));
        assert!(supervisor.tasks.is_empty());
    }

    #[cfg(feature = "cron")]
    #[sqlx::test]
    async fn enabled_cron_spawns_a_named_task(db: sqlx::PgPool) {
        let mut supervisor = Supervisor::new(BUDGET).unwrap().with_flags(|_| true);
        let spawned = supervisor
            .spawn_cron(|| {
                Ok(crate::cron::Worker::new(
                    StubState::new(db),
                    crate::cron::CronRegistry::new(),
                ))
            })
            .unwrap();
        assert!(spawned);
        assert_eq!(
            supervisor.names.values().copied().collect::<Vec<_>>(),
            ["cron"]
        );
        let result = supervisor.run_until(async { "SIGTERM" }).await;
        assert!(result.is_ok(), "{result:?}");
    }

    /// The jobs helper hands the worker the supervisor's own `job_drain`, not
    /// the env default (1 second): a stubborn job is dropped, and its lock
    /// released uncharged, only after roughly the custom drain.
    #[cfg(feature = "jobs")]
    #[sqlx::test]
    async fn spawn_jobs_uses_the_supervisors_job_drain(db: sqlx::PgPool) {
        use crate::jobs::Job as _;

        let budget = ShutdownBudget {
            job_drain: Duration::from_secs(3),
            exit_grace: Duration::from_secs(5),
        };
        let state = StubState::new(db.clone());
        StubbornJob
            .enqueue(state.clone(), "drain-wiring".to_owned(), None)
            .await
            .unwrap();

        let mut supervisor = Supervisor::new(budget).unwrap().with_flags(|_| true);
        assert!(supervisor.spawn_jobs(
            state,
            Jobs,
            Duration::from_millis(10),
            crate::jobs::DEFAULT_MAX_RETRIES,
        ));
        assert_eq!(
            supervisor.names.values().copied().collect::<Vec<_>>(),
            ["jobs"]
        );

        tokio::time::timeout(Duration::from_secs(10), async {
            while !DRAIN_JOB_STARTED.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("the job body never started");

        let started = std::time::Instant::now();
        let result = supervisor.run_until(async { "SIGTERM" }).await;
        let elapsed = started.elapsed();

        assert!(result.is_ok(), "{result:?}");
        assert!(
            elapsed >= Duration::from_millis(2500),
            "job dropped after {elapsed:?}; the 3s supervisor drain was not wired in"
        );
        assert!(elapsed < budget.deadline(), "drained in {elapsed:?}");
        assert!(
            DRAIN_JOB_DROPPED.load(Ordering::SeqCst),
            "job must be dropped"
        );

        let (locked_by, error_count): (Option<String>, i32) =
            sqlx::query_as("SELECT locked_by, error_count FROM jobs WHERE name = $1")
                .bind(StubbornJob::NAME)
                .fetch_one(&db)
                .await
                .unwrap();
        assert!(locked_by.is_none(), "the dropped job's lock is released");
        assert_eq!(error_count, 0, "a drain release is uncharged");
    }

    #[tokio::test]
    async fn no_tasks_returns_immediately() {
        let supervisor = Supervisor::new(BUDGET).unwrap();
        assert!(supervisor.run_until(std::future::pending()).await.is_ok());
    }

    #[test]
    fn default_budget_fits_the_smallest_platform_window() {
        // Fly's default `kill_timeout` is 5 seconds.
        assert!(
            ShutdownBudget::default().deadline() + crate::setup::TELEMETRY_SHUTDOWN_BUDGET
                < Duration::from_secs(5)
        );
    }

    #[test]
    fn invalid_shutdown_overrides_warn_and_use_defaults() {
        use std::sync::{Arc, Mutex};
        use tracing_subscriber::{Layer, layer::Context, prelude::*};

        struct Capture(Arc<Mutex<Vec<String>>>);
        struct Fields<'a>(&'a mut Vec<String>);
        impl tracing::field::Visit for Fields<'_> {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.push(format!("{}={value:?}", field.name()));
            }
        }
        impl<S: tracing::Subscriber> Layer<S> for Capture {
            fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
                assert_eq!(*event.metadata().level(), tracing::Level::WARN);
                event.record(&mut Fields(&mut self.0.lock().unwrap()));
            }
        }

        let fields = Arc::new(Mutex::new(Vec::new()));
        let actual = tracing::subscriber::with_default(
            tracing_subscriber::registry().with(Capture(fields.clone())),
            || {
                ShutdownBudget::from_env_with(|key| match key {
                    "CJA_SHUTDOWN_JOB_DRAIN_SECS" | "CJA_SHUTDOWN_EXIT_GRACE_SECS" => {
                        Some("1.5".into())
                    }
                    _ => None,
                })
            },
        );
        assert_eq!(actual, ShutdownBudget::default());
        let fields = fields.lock().unwrap().join(" ");
        assert!(fields.contains("CJA_SHUTDOWN_JOB_DRAIN_SECS"));
        assert!(fields.contains("CJA_SHUTDOWN_EXIT_GRACE_SECS"));
        assert_eq!(
            fields.matches("Invalid shutdown budget override").count(),
            2
        );
    }

    #[test]
    fn cloud_run_override_budget_includes_flush() {
        let override_budget = ShutdownBudget::from_env_with(|key| match key {
            "CJA_SHUTDOWN_JOB_DRAIN_SECS" => Some("4".into()),
            "CJA_SHUTDOWN_EXIT_GRACE_SECS" => Some("2".into()),
            _ => None,
        });
        assert_eq!(
            override_budget.deadline() + crate::setup::TELEMETRY_SHUTDOWN_BUDGET,
            Duration::from_secs(9)
        );
        assert!(
            override_budget.deadline() + crate::setup::TELEMETRY_SHUTDOWN_BUDGET
                < Duration::from_secs(10)
        );
        let over = ShutdownBudget {
            job_drain: Duration::from_secs(5),
            exit_grace: Duration::from_secs(2),
        };
        assert_eq!(
            over.deadline() + crate::setup::TELEMETRY_SHUTDOWN_BUDGET,
            Duration::from_secs(10)
        );
        use std::sync::atomic::{AtomicBool, Ordering};
        use tracing_subscriber::{Layer, layer::Context, prelude::*};
        struct Warnings(std::sync::Arc<AtomicBool>);
        impl<S: tracing::Subscriber> Layer<S> for Warnings {
            fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
                if *event.metadata().level() == tracing::Level::WARN {
                    self.0.store(true, Ordering::SeqCst);
                }
            }
        }
        let warned = std::sync::Arc::new(AtomicBool::new(false));
        tracing::subscriber::with_default(
            tracing_subscriber::registry().with(Warnings(warned.clone())),
            || {
                override_budget.warn_if_over_platform_window_for(true);
                assert!(!warned.load(Ordering::SeqCst), "9s should not warn");
                over.warn_if_over_platform_window_for(false);
                assert!(
                    !warned.load(Ordering::SeqCst),
                    "non-Cloud-Run should not warn"
                );
                over.warn_if_over_platform_window_for(true);
                assert!(warned.load(Ordering::SeqCst), "10s must warn");
            },
        );
    }
}
