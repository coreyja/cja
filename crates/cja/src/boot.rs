//! The cja boot runner: telemetry-flushed startup and spawn helpers.
//!
//! [`run`] replaces the `run_application` / `run_tasks` / `is_feature_enabled`
//! trio that apps used to copy into `main.rs`. [`feature_enabled`] is the one
//! public `{FEATURE}_DISABLED` reader; the spawn helpers on
//! [`Supervisor`](crate::tasks::Supervisor) use it.

use std::future::Future;

use crate::setup::TracingConfig;
use crate::tasks::{ShutdownBudget, Supervisor};

/// Whether `feature` is enabled: the `{FEATURE}_DISABLED` environment variable
/// disables it only when it is exactly `"true"`. Unset, empty, `"false"` and
/// anything else (including `"TRUE"`) leave it enabled.
///
/// ```
/// // SERVER_DISABLED=true in the environment would make this false.
/// let _ = cja::feature_enabled("SERVER");
/// ```
#[must_use]
pub fn feature_enabled(feature: &str) -> bool {
    feature_enabled_with(|name| std::env::var(name).ok(), feature)
}

fn feature_enabled_with(read: impl Fn(&str) -> Option<String>, feature: &str) -> bool {
    read(&format!("{feature}_DISABLED")).as_deref() != Some("true")
}

/// Boot an app: initialize telemetry, create the [`Supervisor`], hand it to
/// `build`, then flush telemetry on every exit path.
///
/// `build` owns the rest of startup (connect and migrate the database, build
/// `AppState`, emit manifests) and the spawn calls, and must finish by
/// awaiting [`Supervisor::run`], which consumes the supervisor. Its error, a
/// boot failure included, is logged, held across the telemetry flush, and
/// returned. A flush error is returned only when the application result was
/// `Ok`. The flush itself is bounded (see
/// [`TelemetryShutdownHandle::shutdown`](crate::setup::TelemetryShutdownHandle::shutdown))
/// and runs exactly once.
///
/// Signal handlers are registered before `build` runs, but the shutdown token
/// is only observed once `supervisor.run().await` is reached. A `SIGTERM` or
/// `SIGINT` during boot (database connect, migrations, manifest emission) is
/// therefore not acted on until boot completes; if boot hangs, the platform's
/// `SIGKILL` ends it. Previously such a signal hit the default disposition and
/// killed the process at once.
///
/// In a `panic = "abort"` build, a dependency panic during exporter
/// construction aborts the process; returned construction errors only skip
/// that sink.
///
/// ```rust,ignore
/// fn main() -> cja::Result<()> {
///     tokio::runtime::Builder::new_multi_thread()
///         .enable_all()
///         .build()?
///         .block_on(cja::run(
///             cja::setup::TracingConfig::new("my-app").version(env!("CARGO_PKG_VERSION")),
///             |mut supervisor| async move {
///                 let app_state = AppState::from_env().await?;
///                 supervisor.spawn_server(|| Ok(routes(app_state.clone())))?;
///                 supervisor.spawn_jobs(
///                     app_state.clone(),
///                     Jobs,
///                     std::time::Duration::from_secs(60),
///                     cja::jobs::DEFAULT_MAX_RETRIES,
///                 );
///                 supervisor.run().await
///             },
///         ))
/// }
/// ```
///
/// # Errors
///
/// Returns telemetry initialization errors, supervisor creation errors, and
/// whatever `build` returns.
pub async fn run<F, Fut>(config: TracingConfig<'_>, build: F) -> crate::Result<()>
where
    F: FnOnce(Supervisor) -> Fut,
    Fut: Future<Output = crate::Result<()>>,
{
    let telemetry = config.init()?;
    run_flushed(
        async {
            let supervisor = Supervisor::new(ShutdownBudget::from_env())?;
            build(supervisor).await
        },
        || telemetry.shutdown(),
    )
    .await
}

/// Await the application, log its failure, flush exactly once, and return the
/// application result (or the flush error when the application succeeded).
async fn run_flushed<Fut, S, SFut>(application: Fut, shutdown: S) -> crate::Result<()>
where
    Fut: Future<Output = crate::Result<()>>,
    S: FnOnce() -> SFut,
    SFut: Future<Output = crate::Result<()>>,
{
    let result = application.await;
    if let Err(error) = &result {
        tracing::error!(error = %format_args!("{error:#}"), "application tasks failed");
    }
    let flush = shutdown().await;
    if result.is_ok() {
        flush?;
    }
    result
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use color_eyre::eyre::eyre;

    use super::*;

    #[test]
    fn feature_enabled_with_only_exact_true_disables() {
        let with = |value: Option<&'static str>| {
            move |name: &str| {
                assert_eq!(name, "SERVER_DISABLED");
                value.map(str::to_owned)
            }
        };
        assert!(!feature_enabled_with(with(Some("true")), "SERVER"));
        assert!(feature_enabled_with(with(Some("false")), "SERVER"));
        assert!(feature_enabled_with(with(None), "SERVER"));
        assert!(feature_enabled_with(with(Some("TRUE")), "SERVER"));
        assert!(feature_enabled_with(with(Some("")), "SERVER"));
    }

    fn counting_flush(
        count: &Arc<AtomicUsize>,
        outcome: crate::Result<()>,
    ) -> impl FnOnce() -> std::future::Ready<crate::Result<()>> {
        let count = count.clone();
        move || {
            count.fetch_add(1, Ordering::SeqCst);
            std::future::ready(outcome)
        }
    }

    #[tokio::test]
    async fn flushes_once_after_success() {
        let flushes = Arc::new(AtomicUsize::new(0));
        let result = run_flushed(async { Ok(()) }, counting_flush(&flushes, Ok(()))).await;
        assert!(result.is_ok());
        assert_eq!(flushes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn flushes_once_after_boot_failure_and_returns_the_error() {
        let flushes = Arc::new(AtomicUsize::new(0));
        let result = run_flushed(
            async {
                Err::<(), _>(eyre!("database went away"))?;
                Ok(())
            },
            counting_flush(&flushes, Ok(())),
        )
        .await;
        assert!(format!("{:#}", result.unwrap_err()).contains("database went away"));
        assert_eq!(flushes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn application_error_wins_over_flush_error() {
        let flushes = Arc::new(AtomicUsize::new(0));
        let result = run_flushed(
            async { Err(eyre!("app failed")) },
            counting_flush(&flushes, Err(eyre!("flush failed"))),
        )
        .await;
        let rendered = format!("{:#}", result.unwrap_err());
        assert!(rendered.contains("app failed"), "{rendered}");
        assert!(!rendered.contains("flush failed"), "{rendered}");
        assert_eq!(flushes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn flush_error_is_returned_when_the_application_succeeded() {
        let flushes = Arc::new(AtomicUsize::new(0));
        let result = run_flushed(
            async { Ok(()) },
            counting_flush(&flushes, Err(eyre!("flush failed"))),
        )
        .await;
        assert!(format!("{:#}", result.unwrap_err()).contains("flush failed"));
        assert_eq!(flushes.load(Ordering::SeqCst), 1);
    }
}
