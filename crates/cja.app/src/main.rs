use cja::{
    color_eyre::{self, eyre::Context as _},
    server::{cookies::CookieKey, run_server_until},
    setup::TracingConfig,
    tasks::{ShutdownBudget, Supervisor},
};
use tracing::{error, info};

mod demo;
mod demo_logging;
mod heartbeat;
mod routes;
mod templates;
cja::include_assets!(site_assets);

#[derive(Clone)]
pub(crate) struct AppState {
    demo: std::sync::Arc<demo::Demo>,
    db: sqlx::PgPool,
    cookie_key: CookieKey,
    heartbeat_schedule: cja::cron::Schedule,
    error_detail: bool,
}

impl AppState {
    async fn from_env(heartbeat_schedule: cja::cron::Schedule) -> color_eyre::Result<Self> {
        let database_url = std::env::var("DATABASE_URL").wrap_err("DATABASE_URL must be set")?;
        let db = cja_site::db::setup_db_pool(&database_url).await?;
        let cookie_key = CookieKey::from_env_or_generate()?;
        let error_detail = cja::server::error::error_detail_from_env();

        Ok(Self {
            demo: std::sync::Arc::new(demo::Demo::from_env()?),
            db,
            cookie_key,
            heartbeat_schedule,
            error_detail,
        })
    }
}

cja::impl_job_registry!(AppState, heartbeat::HeartbeatJob);

impl cja::app_state::AppState for AppState {
    fn version(&self) -> &'static str {
        cja::build_info!().version
    }

    fn git_sha(&self) -> &'static str {
        cja::build_info!().git_sha
    }

    fn db(&self) -> &sqlx::PgPool {
        &self.db
    }

    fn cookie_key(&self) -> &CookieKey {
        &self.cookie_key
    }
}

fn main() -> color_eyre::Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()?
        .block_on(async { run_application().await })
}

async fn run_application() -> cja::Result<()> {
    let telemetry_handle = TracingConfig::new("cja-site")
        .version(env!("CARGO_PKG_VERSION"))
        .stdout_layer(demo_logging::layer())
        .init()?;

    // Hold the outcome while telemetry flushes, so an early `?` inside
    // `run_tasks` (a boot failure) still gets its last events out.
    let result = run_tasks().await;
    if let Err(error) = &result {
        error!(error = %format_args!("{error:#}"), "application tasks failed");
    }
    let flush = telemetry_handle.shutdown().await;
    if result.is_ok() {
        flush?;
    }
    result
}

async fn run_tasks() -> cja::Result<()> {
    let cron_registry = heartbeat::cron_registry()?;
    let app_state = AppState::from_env(heartbeat::schedule(&cron_registry)).await?;

    // This process has the complete cron and job registries; emit before the
    // registry moves into the worker. Other roles must not send partial snapshots.
    cja::posthog_manifest::emit_boot_manifest::<Jobs, AppState>(
        &app_state,
        &cja::posthog_manifest::BootManifest::new(
            "cja-site",
            &cron_registry,
            &heartbeat::TIMEZONE,
            &[],
            &[],
        )
        .git_sha(cja::build_info!().git_sha),
    )?;

    info!("Spawning application tasks");
    let mut supervisor = Supervisor::new(ShutdownBudget::from_env())?;

    if is_feature_enabled("SERVER") {
        info!("Server Enabled");
        let pool = app_state.db.clone();
        let token = supervisor.shutdown_token();
        supervisor.spawn("demo-cleanup", async move {
            let mut timer = tokio::time::interval(std::time::Duration::from_secs(300));
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    () = token.cancelled() => return Ok(()),
                    _ = timer.tick() => {
                        if demo::store::sweep(&pool).await.is_err() {
                            error!("Demo cleanup failed");
                        }
                    }
                }
            }
        });
        let router = routes::router(app_state.clone())?;
        supervisor.spawn(
            "server",
            run_server_until(router, supervisor.shutdown_token().cancelled_owned()),
        );
    } else {
        info!("Server Disabled");
    }

    if is_feature_enabled("JOBS") {
        info!("Jobs Enabled");
        supervisor.spawn(
            "jobs",
            cja::jobs::worker::job_worker(
                app_state.clone(),
                Jobs,
                std::time::Duration::from_secs(5),
                cja::jobs::DEFAULT_MAX_RETRIES,
                supervisor.shutdown_token(),
                cja::jobs::worker::JobWorkerConfig::default(),
            ),
        );
    } else {
        info!("Jobs Disabled");
    }

    if is_feature_enabled("CRON") {
        info!("Cron Enabled");
        let worker = cja::cron::Worker::new_with_timezone(
            app_state.clone(),
            cron_registry,
            heartbeat::TIMEZONE.clone(),
            std::time::Duration::from_secs(30),
        );
        let token = supervisor.shutdown_token();
        supervisor.spawn("cron", async move {
            worker.run(token).await;
            Ok(())
        });
    } else {
        info!("Cron Disabled");
    }

    supervisor.run().await
}

fn is_feature_enabled(feature: &str) -> bool {
    let env_var_name = format!("{feature}_DISABLED");
    let value = std::env::var(&env_var_name).unwrap_or_else(|_| "false".to_string());

    value != "true"
}
