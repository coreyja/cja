use cja::{
    color_eyre::{self, eyre::Context as _},
    server::cookies::CookieKey,
    setup::TracingConfig,
};

mod demo;
mod demo_logging;
mod example;
mod heartbeat;
mod routes;
mod templates;
cja::include_assets!(site_assets);

#[derive(Clone)]
pub(crate) struct AppState {
    example_password: Option<String>,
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
        let demo = demo::Demo::from_env()?;
        let configured = match std::env::var("EXAMPLE_DEMO_PASSWORD") {
            Ok(value) => Some(value),
            Err(std::env::VarError::NotPresent) => None,
            Err(_) => {
                return Err(color_eyre::eyre::eyre!(
                    "EXAMPLE_DEMO_PASSWORD must be Unicode"
                ));
            }
        };

        Ok(Self {
            example_password: example::password(demo.origin(), configured),
            demo: demo.into(),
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
        .block_on(cja::run(
            TracingConfig::new("cja-site")
                .version(env!("CARGO_PKG_VERSION"))
                .stdout_layer(demo_logging::layer()),
            |mut supervisor| async move {
                let cron_registry = heartbeat::cron_registry()?;
                let app_state = AppState::from_env(heartbeat::schedule(&cron_registry)).await?;

                // This process has the complete cron and job registries; emit
                // before the registry moves into the worker. Other roles must
                // not send partial snapshots.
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

                // The demo sweep runs only where the server runs.
                if supervisor.spawn_server(|| Ok(routes::router(app_state.clone())?))? {
                    let pool = app_state.db.clone();
                    supervisor.spawn_periodic(
                        "demo-cleanup",
                        std::time::Duration::from_secs(300),
                        move || {
                            let pool = pool.clone();
                            async move {
                                demo::store::sweep(&pool)
                                    .await
                                    .map_err(|e| color_eyre::eyre::eyre!("demo sweep failed: {e}"))
                            }
                        },
                    );
                }
                supervisor.spawn_jobs(
                    app_state.clone(),
                    Jobs,
                    std::time::Duration::from_secs(5),
                    cja::jobs::DEFAULT_MAX_RETRIES,
                );
                supervisor.spawn_cron(|| {
                    Ok(cja::cron::Worker::new_with_timezone(
                        app_state.clone(),
                        cron_registry,
                        heartbeat::TIMEZONE.clone(),
                        std::time::Duration::from_secs(30),
                    ))
                })?;

                supervisor.run().await
            },
        ))
}
