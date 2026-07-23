mod api;
mod cli;
mod config;
mod executor;
mod github;
mod store;
mod webhook;

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use clap::Parser;
use tracing::{error, info, warn};

use crate::config::HookConfig;
use crate::executor::Executor;
use crate::github::api::CheckRunsApi;
use crate::github::tokens::TokenCache;
use crate::webhook::{github::GithubState, plain::PlainState};

/// Max webhook body we buffer (GitHub caps payloads at 25 MiB).
const MAX_BODY_BYTES: usize = 25 * 1024 * 1024;

/// A hook resolved to everything it needs to run. Cheap to clone (all Arcs).
#[derive(Clone)]
enum HookRuntime {
    Plain(PlainState),
    Github(GithubState),
}

/// Path -> hook, swapped atomically on reload.
type Registry = Arc<RwLock<HashMap<String, HookRuntime>>>;

/// Everything needed to rebuild the hook registry from disk. Shared by the
/// SIGHUP handler and the `POST /api/reload` endpoint.
#[derive(Clone)]
struct AdminState {
    settings_path: String,
    registry: Registry,
    pool: sqlx::PgPool,
    executor: Executor,
    checks: Arc<CheckRunsApi>,
    tokens: Arc<TokenCache>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = cli::Cli::parse();
    cli::run(cli).await
}

/// Run the webhook server against `settings_path`.
pub(crate) async fn serve(settings_path: String) -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let mut settings = config::load(&settings_path)?;
    if let Ok(url) = std::env::var("DATABASE_URL") {
        settings.database_url = url;
    }
    if let Ok(listen) = std::env::var("HORIZON_LISTEN") {
        settings.listen = listen;
    }

    let pool = store::connect(&settings.database_url).await?;
    info!("postgres connected, migrations applied");

    let http = reqwest::Client::builder()
        .user_agent(github::USER_AGENT)
        .build()?;
    let tokens = Arc::new(TokenCache::new(pool.clone(), http.clone()));
    let checks = Arc::new(CheckRunsApi::new(http.clone(), tokens.clone()));

    let executor = Executor::start(
        pool.clone(),
        settings.logs_dir.clone(),
        settings.artifacts_dir.clone(),
        settings.executor.max_concurrent,
        checks.clone(),
    );

    let registry: Registry = Arc::new(RwLock::new(HashMap::new()));
    build_registry(
        &settings.hooks,
        &registry,
        &pool,
        &executor,
        &checks,
        &tokens,
    )?;

    let admin = Arc::new(AdminState {
        settings_path: settings_path.clone(),
        registry: registry.clone(),
        pool: pool.clone(),
        executor: executor.clone(),
        checks: checks.clone(),
        tokens: tokens.clone(),
    });

    // Reload hooks (settings.json + hooks.d) on SIGHUP, without restarting the
    // server or dropping in-flight runs. On any failure the old set is kept.
    #[cfg(unix)]
    {
        let admin = admin.clone();
        tokio::spawn(async move {
            let mut hup =
                match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()) {
                    Ok(s) => s,
                    Err(e) => {
                        warn!(error=%e, "cannot install SIGHUP handler; reload disabled");
                        return;
                    }
                };
            while hup.recv().await.is_some() {
                info!("SIGHUP received, reloading hooks");
                match reload_hooks(&admin) {
                    Ok(n) => info!(hooks = n, "hooks reloaded"),
                    Err(e) => error!(error=%e, "reload failed, keeping previous hooks"),
                }
            }
        });
    }

    let api_state = Arc::new(api::ApiState {
        pool: pool.clone(),
        executor: executor.clone(),
        artifacts_dir: settings.artifacts_dir.clone(),
    });
    let api_token = settings.api_token.clone().map(Arc::new);
    if api_token.is_none() {
        warn!("api_token not set in settings — /api/* endpoints are unauthenticated");
    }
    let runs_router = Router::new()
        .route("/runs", get(api::list_runs))
        .route("/runs/:id", get(api::get_run))
        .route("/runs/:id/logs", get(api::get_run_logs))
        .route("/runs/:id/stop", post(api::stop_run))
        .route("/runs/:id/artifacts", get(api::list_artifacts))
        .route("/runs/:id/artifacts/*path", get(api::get_artifact))
        .with_state(api_state);
    let reload_router = Router::new()
        .route("/reload", post(admin_reload))
        .with_state(admin.clone());
    let api_router = runs_router.merge(reload_router).layer(middleware::from_fn(
        move |req: Request, next: Next| {
            let token = api_token.clone();
            async move { check_bearer(token, req, next).await }
        },
    ));

    let app: Router = Router::new()
        .nest("/api", api_router)
        .fallback(dispatch_hook)
        .with_state(registry.clone());

    let listener = tokio::net::TcpListener::bind(&settings.listen).await?;
    info!(addr = %settings.listen, "listening");

    let pool_for_shutdown = pool.clone();
    let executor_for_shutdown = executor.clone();
    let serve_result = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await;

    if let Err(e) = serve_result {
        error!(error=%e, "serve error");
    }

    info!("stopping executor (cancelling in-flight runs)");
    executor_for_shutdown.shutdown().await;

    info!("draining any leftover active runs");
    if let Err(e) = store::drain_active_on_shutdown(&pool_for_shutdown).await {
        warn!(error=%e, "drain failed");
    }
    pool_for_shutdown.close().await;
    Ok(())
}

/// Re-read config from disk and swap the hook registry. Returns the hook count.
fn reload_hooks(admin: &AdminState) -> anyhow::Result<usize> {
    let settings = config::load(&admin.settings_path)?;
    build_registry(
        &settings.hooks,
        &admin.registry,
        &admin.pool,
        &admin.executor,
        &admin.checks,
        &admin.tokens,
    )?;
    Ok(settings.hooks.len())
}

/// `POST /api/reload` — trigger a hook reload from the CLI or any client.
async fn admin_reload(State(admin): State<Arc<AdminState>>) -> Response {
    match reload_hooks(&admin) {
        Ok(n) => {
            info!(hooks = n, "hooks reloaded via API");
            (StatusCode::OK, format!("{{\"reloaded\":{n}}}\n")).into_response()
        }
        Err(e) => {
            error!(error=%e, "API reload failed, keeping previous hooks");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("reload failed: {e}\n"),
            )
                .into_response()
        }
    }
}

/// Build a fresh path -> hook map from `hooks` and swap it into `registry`
/// atomically. GitHub apps re-register their private key (idempotent). If any
/// key can't be read, nothing is swapped and the previous registry stands.
fn build_registry(
    hooks: &[HookConfig],
    registry: &Registry,
    pool: &sqlx::PgPool,
    executor: &Executor,
    checks: &Arc<CheckRunsApi>,
    tokens: &Arc<TokenCache>,
) -> anyhow::Result<()> {
    let mut map: HashMap<String, HookRuntime> = HashMap::with_capacity(hooks.len());
    for hook in hooks {
        match hook {
            HookConfig::Plain(p) => {
                info!(name = %p.name, path = %p.path, "registering plain hook");
                map.insert(
                    p.path.clone(),
                    HookRuntime::Plain(PlainState {
                        cfg: Arc::new(p.clone()),
                        pool: pool.clone(),
                        executor: executor.clone(),
                    }),
                );
            }
            HookConfig::GithubApp(g) => {
                let pem = std::fs::read(&g.private_key_path).map_err(|e| {
                    anyhow::anyhow!("read private key {}: {e}", g.private_key_path.display())
                })?;
                tokens.register_app(g.app_id, pem);
                info!(name = %g.name, app_id = g.app_id, path = %g.path, "registering github_app hook");
                map.insert(
                    g.path.clone(),
                    HookRuntime::Github(GithubState {
                        cfg: Arc::new(g.clone()),
                        pool: pool.clone(),
                        executor: executor.clone(),
                        checks: checks.clone(),
                        tokens: tokens.clone(),
                    }),
                );
            }
        }
    }
    *registry.write().expect("registry lock") = map;
    Ok(())
}

/// Catch-all handler: resolve the request path to a hook and dispatch it.
async fn dispatch_hook(State(registry): State<Registry>, req: Request) -> Response {
    let path = req.uri().path().to_string();
    let runtime = registry.read().expect("registry lock").get(&path).cloned();
    let Some(runtime) = runtime else {
        return (StatusCode::NOT_FOUND, "no hook\n").into_response();
    };
    if req.method() != Method::POST {
        return (StatusCode::METHOD_NOT_ALLOWED, "method not allowed\n").into_response();
    }
    let (parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => return (StatusCode::PAYLOAD_TOO_LARGE, "body too large\n").into_response(),
    };
    match runtime {
        HookRuntime::Plain(state) => webhook::plain::handle(state, parts.headers, bytes).await,
        HookRuntime::Github(state) => webhook::github::handle(state, parts.headers, bytes).await,
    }
}

async fn check_bearer(token: Option<Arc<String>>, req: Request, next: Next) -> Response {
    let Some(expected) = token else {
        return next.run(req).await;
    };
    let provided = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "));
    if provided == Some(expected.as_str()) {
        next.run(req).await
    } else {
        (StatusCode::UNAUTHORIZED, "unauthorized\n").into_response()
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    info!("shutdown signal received");
}
