use std::time::Duration;

use crate::app_state::{self};

use super::Concurrency;
use super::worker::{ConcurrencySlot, JobFromDB};

/// A trait for job registries that can dispatch jobs based on their name.
///
/// This trait is typically implemented using the `impl_job_registry!` macro,
/// which generates the necessary dispatch logic for all registered job types.
#[async_trait::async_trait]
pub trait JobRegistry<AppState: app_state::AppState> {
    /// Run a job from the database by dispatching to the appropriate handler.
    async fn run_job(
        &self,
        job: &JobFromDB,
        app_state: AppState,
        cancellation_token: tokio_util::sync::CancellationToken,
        slot: ConcurrencySlot,
    ) -> color_eyre::Result<()>;

    /// The names of every job type registered with this registry.
    ///
    /// Used for boot-time manifest emission (see [`crate::eyes_manifest`]).
    /// The `impl_job_registry!` macro implements this automatically from the
    /// registered job types' `NAME` constants.
    fn job_names() -> &'static [&'static str]
    where
        Self: Sized;

    /// Per-attempt maximum runtime for the named job type, from its
    /// [`crate::jobs::Job::MAX_RUNTIME`] const.
    ///
    /// `impl_job_registry!` implements this automatically from the
    /// registered types' consts. Hand-written `JobRegistry` impls MUST
    /// implement it (required, like `run_job`) — delegate to the job
    /// types' `MAX_RUNTIME` consts so limits apply.
    fn max_runtime(&self, name: &str) -> Duration;

    /// The declared concurrency limit for the named job type, from its
    /// [`crate::jobs::Job::CONCURRENCY`] const. `Concurrency::Unlimited`
    /// (also the fallback for unknown names) means no per-process cap.
    ///
    /// `impl_job_registry!` implements this automatically from the
    /// registered types' consts. Hand-written `JobRegistry` impls MUST
    /// implement it (required, like `run_job`) — delegate to the job
    /// types' `CONCURRENCY` consts so caps apply.
    fn concurrency(&self, name: &str) -> Concurrency;
}

/// A macro for implementing a job registry that handles job dispatch.
///
/// This macro generates a `Jobs` struct that implements `JobRegistry` for your application state.
/// It creates a match statement that routes jobs to their appropriate handlers based on the job name.
///
/// # Usage
///
/// ```rust
/// use cja::impl_job_registry;
/// use cja::jobs::Job;
/// use cja::app_state::AppState;
/// use cja::server::cookies::CookieKey;
/// use serde::{Serialize, Deserialize};
///
/// // Define your app state
/// #[derive(Clone)]
/// struct MyAppState {
///     db: sqlx::PgPool,
///     cookie_key: CookieKey,
/// }
///
/// impl AppState for MyAppState {
///     fn version(&self) -> &str { "1.0.0" }
///     fn db(&self) -> &sqlx::PgPool { &self.db }
///     fn cookie_key(&self) -> &CookieKey { &self.cookie_key }
/// }
///
/// // Define your job types
/// #[derive(Debug, Serialize, Deserialize, Clone)]
/// struct ProcessPaymentJob {
///     user_id: i32,
///     amount_cents: i64,
/// }
///
/// #[derive(Debug, Serialize, Deserialize, Clone)]
/// struct SendNotificationJob {
///     user_id: i32,
///     message: String,
/// }
///
/// // Implement the Job trait for each job type
/// #[async_trait::async_trait]
/// impl Job<MyAppState> for ProcessPaymentJob {
///     const NAME: &'static str = "ProcessPaymentJob";
///     async fn run(&self, _: MyAppState) -> color_eyre::Result<()> {
///         println!("Processing payment for user {}", self.user_id);
///         Ok(())
///     }
/// }
///
/// #[async_trait::async_trait]
/// impl Job<MyAppState> for SendNotificationJob {
///     const NAME: &'static str = "SendNotificationJob";
///     async fn run(&self, _: MyAppState) -> color_eyre::Result<()> {
///         println!("Sending notification to user {}: {}", self.user_id, self.message);
///         Ok(())
///     }
/// }
///
/// // Register all your job types with the macro
/// impl_job_registry!(MyAppState, ProcessPaymentJob, SendNotificationJob);
/// ```
///
/// # Zero-job registries
///
/// Passing no job types yields a valid registry with no job names, replacing a
/// hand-written empty `JobRegistry`. Its `run_job` always fails with
/// [`UnknownJobType`](crate::jobs::UnknownJobType). Use it only where a
/// `JobRegistry` bound is required and nothing is dispatched (for example a
/// cron-only role emitting a manifest); the cron worker takes a `CronRegistry`
/// instead. Register real jobs for any enqueued work.
///
/// ```rust,ignore
/// cja::impl_job_registry!(MyAppState,);
/// ```
#[macro_export]
macro_rules! impl_job_registry {
    ($state:ty, $($job_type:ty),*) => {
        pub struct Jobs;

        #[async_trait::async_trait]
        impl $crate::jobs::registry::JobRegistry<$state> for Jobs {
            #[allow(unused_imports, unused_variables)]
            async fn run_job(
                &self,
                job: &$crate::jobs::worker::JobFromDB,
                app_state: $state,
                cancellation_token: $crate::jobs::CancellationToken,
                slot: $crate::jobs::worker::ConcurrencySlot,
            ) -> $crate::Result<()> {
                use $crate::jobs::Job as _;

                let payload = job.payload.clone();

                match job.name.as_str() {
                    $(
                        <$job_type>::NAME => <$job_type>::run_from_value(payload, app_state, cancellation_token, slot).await,
                    )*
                    _ => Err($crate::jobs::UnknownJobType(job.name.clone()).into()),
                }
            }

            #[allow(unused_imports, unused_variables)]
            fn job_names() -> &'static [&'static str] {
                use $crate::jobs::Job as _;

                &[$(<$job_type>::NAME),*]
            }

            #[allow(unused_imports, unused_variables)]
            fn max_runtime(&self, name: &str) -> std::time::Duration {
                use $crate::jobs::Job as _;

                match name {
                    $(<$job_type>::NAME => <$job_type as $crate::jobs::Job<$state>>::MAX_RUNTIME,)*
                    _ => $crate::jobs::DEFAULT_MAX_RUNTIME,
                }
            }

            #[allow(unused_imports, unused_variables)]
            fn concurrency(&self, name: &str) -> $crate::jobs::Concurrency {
                use $crate::jobs::Job as _;

                match name {
                    $(<$job_type>::NAME => <$job_type as $crate::jobs::Job<$state>>::CONCURRENCY,)*
                    _ => $crate::jobs::Concurrency::Unlimited,
                }
            }
        }
    };
}

#[cfg(test)]
mod test {
    use crate::app_state::AppState;
    use crate::jobs::Job;
    use crate::server::cookies::CookieKey;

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
    struct FirstJob;

    #[async_trait::async_trait]
    impl Job<TestAppState> for FirstJob {
        const NAME: &'static str = "FirstJob";

        async fn run(&self, _app_state: TestAppState) -> color_eyre::Result<()> {
            Ok(())
        }
    }

    #[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
    struct SecondJob;

    #[async_trait::async_trait]
    impl Job<TestAppState> for SecondJob {
        const NAME: &'static str = "SecondJob";

        async fn run(&self, _app_state: TestAppState) -> color_eyre::Result<()> {
            Ok(())
        }
    }

    impl_job_registry!(TestAppState, FirstJob, SecondJob);

    #[test]
    fn test_job_names_lists_all_registered_jobs() {
        use crate::jobs::registry::JobRegistry;

        let names = <Jobs as JobRegistry<TestAppState>>::job_names();
        assert_eq!(names, &["FirstJob", "SecondJob"]);
    }

    mod zero_jobs {
        use super::{AppState, TestAppState};
        use crate::jobs::registry::JobRegistry as _;

        impl_job_registry!(TestAppState,);

        #[tokio::test]
        async fn run_job_reports_unknown_job_type() {
            let state = TestAppState {
                db: sqlx::PgPool::connect_lazy("postgres://127.0.0.1:1/unused").unwrap(),
                cookie_key: crate::server::cookies::CookieKey::generate(),
            };
            assert_eq!(state.version(), "test");
            let job = crate::jobs::worker::JobFromDB {
                job_id: uuid::Uuid::new_v4(),
                name: "Mystery".to_owned(),
                payload: serde_json::Value::Null,
                priority: 0,
                run_at: jiff::Timestamp::now(),
                created_at: jiff::Timestamp::now(),
                context: String::new(),
                error_count: 0,
                last_error_message: None,
                last_failed_at: None,
            };
            let error = Jobs
                .run_job(
                    &job,
                    state,
                    crate::jobs::CancellationToken::new(),
                    crate::jobs::worker::ConcurrencySlot::untracked(),
                )
                .await
                .unwrap_err();
            let unknown = error
                .downcast_ref::<crate::jobs::UnknownJobType>()
                .expect("UnknownJobType");
            assert_eq!(unknown.0, "Mystery");
        }
    }
}
