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
use crate::webhook::{verify_signature, SigCheck};

#[derive(Clone)]
pub struct PlainState {
    pub cfg: Arc<PlainHook>,
    pub pool: sqlx::PgPool,
    pub executor: Executor,
}

pub async fn handle(state: PlainState, headers: HeaderMap, body: Bytes) -> Response {
    match verify_signature(&headers, &state.cfg.signature_header, &state.cfg.secret, &body) {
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

    let job = Job {
        run_id,
        command: state.cfg.command.clone(),
        env: vec![
            ("HORIZON_RUN_ID".into(), run_id.to_string()),
            ("HORIZON_HOOK".into(), state.cfg.name.clone()),
        ],
        timeout: Duration::from_secs(state.cfg.timeout_secs),
        stdin: body.to_vec(),
        completion: None,
        on_status,
    };
    if let Err(e) = state.executor.submit(job).await {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("submit: {e}\n")).into_response();
    }

    info!(hook = %state.cfg.name, %run_id, "plain run accepted");
    (StatusCode::ACCEPTED, format!("accepted {run_id}\n")).into_response()
}
