mod api;
mod config;
mod executor;
mod github;
mod store;
mod webhook;

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use tracing::{error, info, warn};

use crate::config::HookConfig;
use crate::executor::Executor;
use crate::github::api::CheckRunsApi;
use crate::github::tokens::TokenCache;
use crate::webhook::{github::GithubState, plain::PlainState};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let settings_path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "settings.json".to_string());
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
        settings.executor.max_concurrent,
        checks.clone(),
    );

    let mut app: Router = Router::new();

    for hook in &settings.hooks {
        match hook {
            HookConfig::Plain(p) => {
                let state = PlainState {
                    cfg: Arc::new(p.clone()),
                    pool: pool.clone(),
                    executor: executor.clone(),
                };
                let path = p.path.clone();
                info!(name = %p.name, path = %path, "registering plain hook");
                app = app.route(
                    &path,
                    post(move |headers: HeaderMap, body: Bytes| {
                        let state = state.clone();
                        async move { webhook::plain::handle(state, headers, body).await }
                    }),
                );
            }
            HookConfig::GithubApp(g) => {
                let pem = std::fs::read(&g.private_key_path).map_err(|e| {
                    anyhow::anyhow!(
                        "read private key {}: {e}",
                        g.private_key_path.display()
                    )
                })?;
                tokens.register_app(g.app_id, pem);
                let state = GithubState {
                    cfg: Arc::new(g.clone()),
                    pool: pool.clone(),
                    executor: executor.clone(),
                    checks: checks.clone(),
                    tokens: tokens.clone(),
                };
                let path = g.path.clone();
                info!(name = %g.name, app_id = g.app_id, path = %path, "registering github_app hook");
                app = app.route(
                    &path,
                    post(move |headers: HeaderMap, body: Bytes| {
                        let state = state.clone();
                        async move { webhook::github::handle(state, headers, body).await }
                    }),
                );
            }
        }
    }

    let api_state = Arc::new(api::ApiState { pool: pool.clone() });
    let api_token = settings.api_token.clone().map(Arc::new);
    if api_token.is_none() {
        warn!("api_token not set in settings — /api/* endpoints are unauthenticated");
    }
    let api_router = Router::new()
        .route("/runs", get(api::list_runs))
        .route("/runs/:id", get(api::get_run))
        .route("/runs/:id/logs", get(api::get_run_logs))
        .with_state(api_state)
        .layer(middleware::from_fn(move |req: Request, next: Next| {
            let token = api_token.clone();
            async move { check_bearer(token, req, next).await }
        }));
    app = app.nest("/api", api_router);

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

async fn check_bearer(
    token: Option<Arc<String>>,
    req: Request,
    next: Next,
) -> Response {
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
