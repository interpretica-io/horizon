use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use tracing::{info, warn};
use uuid::Uuid;

use crate::config::PlainHook;
use crate::executor::{Executor, Job, OnStatusCallback};
use crate::store::{self, NewRun};
use crate::webhook::{apply_config_env, bearer_token_ok, verify_signature, SigCheck};

#[derive(Clone)]
pub struct PlainState {
    pub cfg: Arc<PlainHook>,
    pub pool: sqlx::PgPool,
    pub executor: Executor,
}

pub async fn handle(state: PlainState, headers: HeaderMap, body: Bytes) -> Response {
    // Auth: every configured mechanism must pass. A hook has `secret` (HMAC),
    // `token` (bearer), or both; validation guarantees at least one is set.
    if let Some(secret) = &state.cfg.secret {
        match verify_signature(&headers, &state.cfg.signature_header, secret, &body) {
            SigCheck::Ok => {}
            SigCheck::MissingHeader => {
                warn!(hook = %state.cfg.name, "missing signature");
                return (StatusCode::UNAUTHORIZED, "missing signature\n").into_response();
            }
            SigCheck::BadHeader => {
                return (StatusCode::BAD_REQUEST, "invalid signature header\n").into_response();
            }
            SigCheck::Mismatch => {
                warn!(hook = %state.cfg.name, "signature mismatch");
                return (StatusCode::UNAUTHORIZED, "bad signature\n").into_response();
            }
        }
    }
    if let Some(token) = &state.cfg.token {
        if !bearer_token_ok(&headers, token) {
            warn!(hook = %state.cfg.name, "missing or bad bearer token");
            return (StatusCode::UNAUTHORIZED, "bad token\n").into_response();
        }
    }

    let run_id = Uuid::new_v4();
    let new_run = NewRun {
        id: run_id,
        hook_name: state.cfg.name.clone(),
        delivery_id: None,
        repo_full_name: None,
        head_sha: None,
        git_ref: None,
        event: None,
        installation_id: None,
    };
    if let Err(e) = store::insert_run(&state.pool, &new_run).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("insert_run: {e}\n"),
        )
            .into_response();
    }

    let on_status = state.cfg.on_status.as_ref().map(|s| OnStatusCallback {
        command: s.command.clone(),
        timeout: Duration::from_secs(s.timeout_secs),
    });

    // Body may or may not be JSON; only parse if env_from_body needs it.
    let body_json = if state.cfg.env_from_body.is_empty() {
        None
    } else {
        serde_json::from_slice::<serde_json::Value>(&body).ok()
    };
    let mut env: Vec<(String, String)> = Vec::new();
    apply_config_env(
        &mut env,
        &state.cfg.name,
        &state.cfg.env,
        &state.cfg.env_from_body,
        body_json.as_ref(),
    );
    // Built-in vars pushed last so they always win over configured ones.
    env.push(("HORIZON_RUN_ID".into(), run_id.to_string()));
    env.push(("HORIZON_HOOK".into(), state.cfg.name.clone()));

    let job = Job {
        run_id,
        hook: state.cfg.name.clone(),
        command: state.cfg.command.clone(),
        env,
        timeout: Duration::from_secs(state.cfg.timeout_secs),
        stdin: body.to_vec(),
        user: state.cfg.user.clone(),
        exclusive: state.cfg.exclusive,
        workspace: state.cfg.workspace.clone(),
        artifacts: state.cfg.artifacts.clone(),
        completion: None,
        on_status,
    };
    if let Err(e) = state.executor.submit(job).await {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("submit: {e}\n")).into_response();
    }

    info!(hook = %state.cfg.name, %run_id, "plain run accepted");
    (StatusCode::ACCEPTED, format!("accepted {run_id}\n")).into_response()
}
