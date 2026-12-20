use maud::{DOCTYPE, Markup, PreEscaped, html};

pub fn landing_page() -> Markup {
    base_layout("CJA — Cron, Jobs, and Axum", &landing_content())
}

pub fn status_page(status: &crate::heartbeat::Status) -> Markup {
    base_layout("CJA — Status", &status_content(status))
}

fn status_content(status: &crate::heartbeat::Status) -> Markup {
    use crate::heartbeat::{TIMEZONE, ago};

    let local = |at: &cja::jiff::Timestamp| {
        at.to_zoned_datetime(TIMEZONE.clone())
            .strftime("%b %-d, %-I:%M:%S %p %Z")
            .to_string()
    };

    html! {
        section class="status" {
            div class="site-container" {
                div class="section-heading" {
                    h2 { "Status" }
                    p {
                        "This site runs on cja. A cron fires every five minutes ("
                        (TIMEZONE.iana_name().unwrap_or("UTC"))
                        "), enqueues a job, and the job records a heartbeat."
                    }
                }
                div class="status-summary" {
                    div class="status-stat" {
                        h4 { "Last fired" }
                        @if let Some(at) = &status.last_fired_at {
                            p { (ago(status.now, *at)) }
                            p class="status-detail" { (local(at)) }
                        } @else {
                            p { "Never" }
                        }
                    }
                    div class="status-stat" {
                        h4 { "Next fire" }
                        p { (status.next_fire_at.strftime("%-I:%M %p %Z")) }
                    }
                }
                h3 { "Recent heartbeats" }
                @if status.recent.is_empty() {
                    p class="status-detail" { "No heartbeats yet." }
                } @else {
                    ul class="status-list" {
                        @for beat in &status.recent {
                            li {
                                span { (local(&beat.started_at)) }
                                span class="status-detail" { (ago(status.now, beat.started_at)) }
                                @match beat.finished_at {
                                    Some(finished) => span class="status-detail" {
                                        "took " (finished.duration_since(beat.started_at).as_millis()) "ms"
                                    },
                                    None => span class="status-detail" { "unfinished" },
                                }
                            }
                        }
                    }
                }
                h3 { "Heartbeats per day" }
                ul class="status-list" {
                    @for day in &status.days {
                        li {
                            span { (day.local_date.strftime("%a %b %-d")) }
                            span class="status-detail" { (day.beats) }
                        }
                    }
                }
            }
        }
        (footer_section())
    }
}

fn base_layout(title: &str, content: &Markup) -> Markup {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                meta name="description" content="CJA is a Rust web framework with database-backed background jobs, cron scheduling, and a production-ready Axum server.";
                title { (title) }
                link rel="icon" type="image/svg+xml" href=(crate::site_assets::asset_url("favicon.svg"));
                link rel="preconnect" href="https://fonts.googleapis.com";
                link rel="preconnect" href="https://fonts.gstatic.com" crossorigin;
                link rel="stylesheet" href="https://fonts.googleapis.com/css2?family=Quicksand:wght@400;500;600;700&family=JetBrains+Mono:wght@400;500&display=swap";
                link rel="stylesheet" href=(crate::site_assets::asset_url("app.css"));
                script defer src=(crate::site_assets::asset_url("studio.js")) {}
            }
            body {
                (content)
            }
        }
    }
}

fn landing_content() -> Markup {
    html! {
        (hero_section())
        (features_section())
        (code_showcase_section())
        (getting_started_section())
        (footer_section())
    }
}

fn hero_section() -> Markup {
    html! {
        section class="hero" {
            div class="site-container" {
                div class="hero-inner" {
                    h1 class="hero-title" {
                        span class="accent" { "CJA" }
                    }
                    p class="hero-subtitle" { "Cron, Jobs, and Axum" }
                    p class="hero-tagline" {
                        "A Rust web framework that handles the boring-but-critical infrastructure so you can focus on your app."
                    }
                    a class="accent" href=(crate::demo::Page) { "Try the passkey demo →" }
                    div class="hero-code" {
                        (code_block(r#"#[derive(Clone)]
struct App { db: PgPool, cookie_key: CookieKey }

impl AppState for App {
    fn db(&self) -> &PgPool { &self.db }
    fn cookie_key(&self) -> &CookieKey { &self.cookie_key }
}

async fn run() -> Result<()> {
    let app = App::from_env().await?;
    let mut supervisor = Supervisor::new(ShutdownBudget::from_env())?;
    let shutdown = supervisor.shutdown_token();
    supervisor.spawn("server", run_server_until(
        routes(app.clone()), shutdown.clone().cancelled_owned(),
    ));
    supervisor.spawn("jobs", job_worker(
        app, Jobs, Duration::from_secs(60), DEFAULT_MAX_RETRIES,
        shutdown.clone(), Default::default(),
    ));
    supervisor.run().await
}"#, "rust"))
                    }
                    div class="hero-cta" {
                        a class="btn btn-primary" href="#getting-started" { "Get Started" }
                        a class="btn btn-secondary" href="/docs/cja/index.html" { "Documentation" }
                    }
                }
            }
        }
    }
}

fn features_section() -> Markup {
    html! {
        section id="features" {
            div class="site-container" {
                div class="section-heading" {
                    h2 { "What's in the box" }
                }
                div class="feature-grid" {
                    (feature_card(
                        "Background Jobs",
                        "Database-backed persistence with retry and exponential backoff. Dead letter queue for failed jobs. Cancellation tokens for graceful shutdown.",
                        r#"#[derive(Debug, Serialize, Deserialize, Clone)]
struct SendEmail { to: String }

#[async_trait]
impl Job<AppState> for SendEmail {
    const NAME: &'static str = "SendEmail";
    async fn run(&self, state: AppState) -> Result<()> {
        // your logic here
        Ok(())
    }
}"#,
                        &jobs_icon(),
                    ))
                    (feature_card(
                        "Cron Scheduling",
                        "Interval or cron expression scheduling with timezone awareness. Distributed locking ensures single execution across instances.",
                        r#"fn build_registry() -> cja::Result<CronRegistry<AppState>> {
    let mut registry = CronRegistry::new();

    registry.register_with_cron(
        "daily-report", None,
        "0 0 9 * * *",  // 9am daily
        |state, _| Box::pin(async move {
            generate_report(state).await
        }),
    )?;

    // Keep the sessions table bounded: delete sessions idle 30+ days.
    // prune returns an eyre error; cron callbacks need a std Error, so log it.
    registry.register_with_cron(
        "prune-sessions",
        Some("Delete sessions idle for 30+ days"),
        "0 0 4 * * * *",  // 4am daily
        |state, _| {
            Box::pin(async move {
                if let Err(err) = cja::server::session::prune(
                    &state.db,
                    Duration::from_secs(30 * 24 * 3600),
                ).await {
                    tracing::error!("prune-sessions failed: {err:#}");
                }
                Ok::<(), std::convert::Infallible>(())
            })
        },
    )?;

    Ok(registry)
}"#,
                        &cron_icon(),
                    ))
                    (feature_card(
                        "Production Server",
                        "Axum-based HTTP server with user-aware DB-backed sessions (login rotation, flash, CSRF), structured tracing exported to Eyes, and zero-downtime reloading.",
                        r#"async fn account(State(a): State<AppState>, CurrentUser(user): CurrentUser<AppUser>,
                 jar: CookieJar<AppState>) -> Result<Markup, ServerError> {
    let id = cookie_id(&jar).ok_or(sqlx::Error::RowNotFound)?;
    let flash = session::take_flash(&a.db, id).await?;
    let token = mint_csrf(&a.cookie_key, id, Some(user.user_id));
    Ok(html! {
        @if let Some(f) = flash { p { (f.message) } }
        form method="post" action="/example/logout" {
            input type="hidden" name="csrf" value=(token);
            button { "Sign out" }
        }
    })
}"#,
                        &server_icon(),
                    ))
                    a href="/example/account" { "See the example" }
                }
            }
        }
    }
}

fn feature_card(title: &str, description: &str, code: &str, icon: &Markup) -> Markup {
    html! {
        div class="feature-card" {
            div class="feature-icon" {
                (icon)
            }
            h3 { (title) }
            p { (description) }
            (code_block(code, "rust"))
        }
    }
}

fn code_showcase_section() -> Markup {
    html! {
        section class="code-showcase" {
            div class="site-container" {
                div class="section-heading" {
                    h2 { "A complete app in 30 lines" }
                }
                (code_block(r#"use cja::app_state::AppState;
use cja::server::cookies::CookieKey;
use cja::jobs::Job;

#[derive(Clone)]
struct App { db: PgPool, cookie_key: CookieKey }

impl AppState for App {
    fn version(&self) -> &str { env!("CARGO_PKG_VERSION") }
    fn db(&self) -> &PgPool { &self.db }
    fn cookie_key(&self) -> &CookieKey { &self.cookie_key }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct Digest;

#[async_trait]
impl Job<App> for Digest {
    const NAME: &'static str = "Digest";
    async fn run(&self, app: App) -> Result<()> {
        // send the daily digest
        Ok(())
    }
}

fn routes(app: App) -> Router {
    Router::new()
        .route("/", get(|| async { "Hello from CJA" }))
        .with_state(app)
}"#, "rust"))
            }
        }
    }
}

fn getting_started_section() -> Markup {
    html! {
        section id="getting-started" {
            div class="site-container" {
                div class="section-heading" {
                    h2 { "Get started" }
                }
                div class="steps" {
                    div class="step" {
                        div class="step-number" { "1" }
                        div class="step-content" {
                            h3 { "Add CJA to your project" }
                            (code_block("cargo add cja", "bash"))
                        }
                    }
                    div class="step" {
                        div class="step-number" { "2" }
                        div class="step-content" {
                            h3 { "Set up your database" }
                            (code_block("export DATABASE_URL=postgres://localhost/myapp", "bash"))
                        }
                    }
                    div class="step" {
                        div class="step-number" { "3" }
                        div class="step-content" {
                            h3 { "Run it" }
                            (code_block("cargo run", "bash"))
                        }
                    }
                }
                p class="step-note" {
                    "Requires PostgreSQL. See the "
                    a href="/docs/cja/index.html" { "full documentation" }
                    " for a complete guide."
                }
            }
        }
    }
}

fn footer_section() -> Markup {
    html! {
        footer class="site-footer" {
            div class="site-container" {
                div class="footer-grid" {
                    div class="footer-brand" {
                        h3 { "CJA" }
                        p { "A Rust web framework for background jobs, cron scheduling, and production HTTP servers." }
                    }
                    div class="footer-links" {
                        h4 { "Links" }
                        ul {
                            li { a href="/docs/cja/index.html" { "Documentation" } }
                            li { a href="https://github.com/coreyja/cja" { "GitHub" } }
                            li { a href="https://crates.io/crates/cja" { "Crates.io" } }
                            li { a href=(crate::routes::Status.to_string()) { "Status" } }
                        }
                    }
                    div class="footer-about" {
                        h4 { "About" }
                        p {
                            "Built with CJA by "
                            a href="https://coreyja.com" { "coreyja" }
                        }
                    }
                }
                div class="footer-bottom md:text-center" {
                    p { "© 2026 CJA" }
                }
            }
        }
    }
}

fn code_block(code: &str, _language: &str) -> Markup {
    html! {
        div class="code-block" {
            pre {
                code { (code) }
            }
        }
    }
}

fn jobs_icon() -> Markup {
    PreEscaped(r#"<svg width="32" height="32" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="2" y="6" width="20" height="12" rx="2"/><path d="M12 12h.01"/><path d="M17 12h.01"/><path d="M7 12h.01"/></svg>"#.to_string())
}

fn cron_icon() -> Markup {
    PreEscaped(r#"<svg width="32" height="32" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="10"/><polyline points="12 6 12 12 16 14"/></svg>"#.to_string())
}

fn server_icon() -> Markup {
    PreEscaped(r#"<svg width="32" height="32" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="2" y="2" width="20" height="8" rx="2" ry="2"/><rect x="2" y="14" width="20" height="8" rx="2" ry="2"/><line x1="6" y1="6" x2="6.01" y2="6"/><line x1="6" y1="18" x2="6.01" y2="18"/></svg>"#.to_string())
}

pub fn unavailable(delay: &str) -> Markup {
    base_layout(
        "Passkeys · CJA",
        &html! {
        main.demo{
        h1{"The demo page can’t load yet"}
        p{"The service is busy or temporarily unavailable. Try again in " (delay) " seconds."}
        a href=(crate::demo::Page){"Retry"} " · " a href=(crate::routes::Landing){"CJA home"}
        }
        },
    )
}

pub fn passkeys(csrf: uuid::Uuid, user: Option<String>) -> Markup {
    use crate::demo::{
        Client, Delete, LoginFinish, LoginStart, Logout, Module, Page, SignupFinish, SignupStart,
    };
    base_layout(
        "Passkeys · CJA",
        &html! {
        main.demo data-csrf=(csrf) data-client=(Client) data-signup-start=(SignupStart) data-signup-finish=(SignupFinish)
         data-login-start=(LoginStart) data-login-finish=(LoginFinish) data-logout=(Logout) data-delete=(Delete){
         a href=(crate::routes::Landing){"← CJA home"}
         h1{"Try passkeys"}
         p{"Create a disposable account, sign out, then use the same passkey to come back. This demo grants no other access."}
         section {
         @if let Some(name)=user {
         p{"Signed in as " strong{(name)}}
         button data-action="logout"{"Sign out"}
         button data-action="delete"{"Delete demo account"}
         } @else {
         button data-action="signup"{"Create passkey"}
         button data-action="login"{"Sign in with passkey"}
         }
         button id="cancel" hidden{"Cancel"}
         p role="status" aria-live="polite"{"Ready"}
         a href=(Page){"Reload demo"}
         noscript{" Enable JavaScript to use the demo."}
         }
         h2{"What gets saved?"}
         p{"For 24 hours we keep a random ID shown as a demo alias, public credential data and a signature counter. Your private key stays with your provider."}
         p{"Challenges expire after 5 minutes. A session cookie identifies this browser for 15 minutes before sign-in or up to an hour after."}
         p{"Signing out ends this session. Deleting removes the account, registration and all its sessions. After deletion, expiry or unfinished signup, remove the matching CJA demo entry from your device or password manager."}
         a href="https://github.com/coreyja/cja/tree/main/crates/cja.app/src/demo"{"View the Rust integration →"}
         script type="module" src=(Module){}
        }
        },
    )
}
#[cfg(test)]
mod tests {
    #[test]
    fn status_page_renders_empty_state() {
        let now = cja::jiff::Timestamp::now();
        let status = crate::heartbeat::Status {
            now,
            recent: vec![],
            days: vec![],
            last_fired_at: None,
            next_fire_at: now.to_zoned_datetime(crate::heartbeat::TIMEZONE.clone()),
        };
        let html = super::status_page(&status).into_string();
        assert!(html.contains("Never"));
        assert!(html.contains("No heartbeats yet."));
        assert!(html.contains("America/New_York"));
    }

    #[test]
    fn landing_page_resolves_all_assets() {
        let html = super::landing_page().into_string();
        assert!(html.contains(&crate::site_assets::asset_url("app.css")));
        let css = crate::site_assets::MANIFEST
            .entries
            .iter()
            .find(|asset| asset.logical_name == "app.css")
            .unwrap();
        assert_eq!(css.content_type, "text/css");
        let css_text = std::str::from_utf8(css.bytes).unwrap();
        assert!(
            css_text
                .starts_with("/*! tailwindcss v4.3.3 | MIT License | https://tailwindcss.com */")
        );
        assert!(css_text.contains(".md\\:text-center{"));
        assert!(html.contains(&crate::site_assets::asset_url("favicon.svg")));
        assert!(html.contains(&crate::site_assets::asset_url("studio.js")));
        let js = crate::site_assets::MANIFEST
            .entries
            .iter()
            .find(|asset| asset.logical_name == "studio.js")
            .unwrap();
        let map = crate::site_assets::MANIFEST
            .entries
            .iter()
            .find(|asset| asset.logical_name == "studio.js.map")
            .unwrap();
        let js_text = std::str::from_utf8(js.bytes).unwrap();
        assert!(js_text.contains("studio.ts-ready"));
        assert!(js_text.contains("sourceMappingURL=studio.js."));
        assert_eq!(map.content_type, "application/json");
        let map_json: serde_json::Value = serde_json::from_slice(map.bytes).unwrap();
        assert!(
            map_json["sourcesContent"]
                .as_array()
                .is_some_and(|sources| !sources.is_empty())
        );
    }
}
