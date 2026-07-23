use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::config::GithubAppHook;
use crate::executor::{Executor, GithubCompletion, Job, OnStatusCallback};
use crate::github::api::CheckRunsApi;
use crate::github::tokens::TokenCache;
use crate::store::{self, DeliveryInsert, NewRun, RunStatus};
use crate::webhook::{apply_config_env, verify_signature, SigCheck};

#[derive(Clone)]
pub struct GithubState {
    pub cfg: Arc<GithubAppHook>,
    pub pool: sqlx::PgPool,
    pub executor: Executor,
    pub checks: Arc<CheckRunsApi>,
    pub tokens: Arc<TokenCache>,
}

pub async fn handle(state: GithubState, headers: HeaderMap, body: Bytes) -> Response {
    match verify_signature(
        &headers,
        "X-Hub-Signature-256",
        &state.cfg.webhook_secret,
        &body,
    ) {
        SigCheck::Ok => {}
        SigCheck::MissingHeader => {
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

    let event = headers
        .get("X-GitHub-Event")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let delivery = headers
        .get("X-GitHub-Delivery")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let Some(delivery_id) = delivery else {
        return (StatusCode::BAD_REQUEST, "missing X-GitHub-Delivery\n").into_response();
    };

    if event.as_deref() == Some("ping") {
        return (StatusCode::OK, "pong\n").into_response();
    }

    match store::insert_delivery(&state.pool, &delivery_id, &state.cfg.name, event.as_deref()).await
    {
        Ok(DeliveryInsert::Inserted) => {}
        Ok(DeliveryInsert::Duplicate) => {
            info!(delivery = %delivery_id, "duplicate delivery, ignoring");
            return (StatusCode::OK, "duplicate\n").into_response();
        }
        Err(e) => {
            error!(error=%e, "insert_delivery failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "store error\n").into_response();
        }
    }

    let payload: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return (StatusCode::BAD_REQUEST, "invalid json\n").into_response(),
    };

    let Some(intent) = parse_intent(event.as_deref().unwrap_or(""), &payload) else {
        return (StatusCode::OK, "ignored\n").into_response();
    };

    tokio::spawn({
        let state = state.clone();
        let event = event.clone().unwrap_or_default();
        let body = body.clone();
        async move {
            if let Err(e) = enqueue_run(state, intent, delivery_id, event, body).await {
                error!(error=%e, "enqueue_run failed");
            }
        }
    });

    (StatusCode::ACCEPTED, "accepted\n").into_response()
}

#[derive(Debug)]
struct Intent {
    repo_full_name: String,
    head_sha: String,
    git_ref: String,
    installation_id: i64,
}

fn parse_intent(event: &str, payload: &serde_json::Value) -> Option<Intent> {
    let installation_id = payload.get("installation")?.get("id")?.as_i64()?;
    let repo_full_name = payload
        .get("repository")?
        .get("full_name")?
        .as_str()?
        .to_string();
    match event {
        "push" => {
            if payload.get("deleted").and_then(|v| v.as_bool()) == Some(true) {
                return None;
            }
            let head_sha = payload.get("after")?.as_str()?.to_string();
            if head_sha.chars().all(|c| c == '0') {
                return None;
            }
            let git_ref = payload.get("ref")?.as_str()?.to_string();
            Some(Intent {
                repo_full_name,
                head_sha,
                git_ref,
                installation_id,
            })
        }
        "pull_request" => {
            let action = payload.get("action")?.as_str()?;
            if !matches!(
                action,
                "opened" | "synchronize" | "reopened" | "ready_for_review"
            ) {
                return None;
            }
            let pr = payload.get("pull_request")?;
            let head_sha = pr.get("head")?.get("sha")?.as_str()?.to_string();
            let head_ref = pr.get("head")?.get("ref")?.as_str()?;
            Some(Intent {
                repo_full_name,
                head_sha,
                git_ref: format!("refs/heads/{head_ref}"),
                installation_id,
            })
        }
        "check_run" => {
            let action = payload.get("action")?.as_str()?;
            if action != "rerequested" {
                return None;
            }
            let cr = payload.get("check_run")?;
            let head_sha = cr.get("head_sha")?.as_str()?.to_string();
            Some(Intent {
                repo_full_name,
                head_sha: head_sha.clone(),
                git_ref: format!("rerun:{head_sha}"),
                installation_id,
            })
        }
        _ => None,
    }
}

async fn enqueue_run(
    state: GithubState,
    intent: Intent,
    delivery_id: String,
    event: String,
    body: Bytes,
) -> anyhow::Result<()> {
    let cfg = state.cfg.clone();

    let active =
        store::find_active_runs_for_ref(&state.pool, &intent.repo_full_name, &intent.git_ref)
            .await?;
    for r in active {
        if store::cancel_run(&state.pool, r.id, "superseded").await? {
            state.executor.cancel(r.id);
            if let (Some(crid), Some(iid), Some(repo)) =
                (r.check_run_id, r.installation_id, r.repo_full_name.clone())
            {
                if let Err(e) = state
                    .checks
                    .update(
                        cfg.app_id,
                        iid,
                        &repo,
                        crid,
                        RunStatus::Cancelled,
                        &cfg.check_name,
                        "Superseded by newer run",
                    )
                    .await
                {
                    warn!(run=%r.id, error=%e, "could not mark superseded check_run");
                }
            }
        }
    }

    let run_id = Uuid::new_v4();
    store::insert_run(
        &state.pool,
        &NewRun {
            id: run_id,
            hook_name: cfg.name.clone(),
            delivery_id: Some(delivery_id),
            repo_full_name: Some(intent.repo_full_name.clone()),
            head_sha: Some(intent.head_sha.clone()),
            git_ref: Some(intent.git_ref.clone()),
            event: Some(event.clone()),
            installation_id: Some(intent.installation_id),
        },
    )
    .await?;

    let check_run_id = state
        .checks
        .create(
            cfg.app_id,
            intent.installation_id,
            &intent.repo_full_name,
            &cfg.check_name,
            &intent.head_sha,
            &run_id.to_string(),
        )
        .await?;
    store::set_check_run_id(&state.pool, run_id, check_run_id).await?;

    let token = state
        .tokens
        .installation_token(cfg.app_id, intent.installation_id)
        .await?;

    let mut env: Vec<(String, String)> = Vec::new();
    // Configured static + payload-derived vars first...
    let body_json = serde_json::from_slice::<serde_json::Value>(&body).ok();
    apply_config_env(
        &mut env,
        &cfg.name,
        &cfg.env,
        &cfg.env_from_body,
        body_json.as_ref(),
    );
    // ...then built-in vars, which always take precedence.
    env.extend([
        ("HORIZON_RUN_ID".into(), run_id.to_string()),
        ("HORIZON_HOOK".into(), cfg.name.clone()),
        ("HORIZON_REPO".into(), intent.repo_full_name.clone()),
        ("HORIZON_HEAD_SHA".into(), intent.head_sha.clone()),
        ("HORIZON_REF".into(), intent.git_ref.clone()),
        ("HORIZON_EVENT".into(), event),
        (
            "HORIZON_INSTALLATION_ID".into(),
            intent.installation_id.to_string(),
        ),
        ("HORIZON_GH_TOKEN".into(), token),
    ]);

    let on_status = cfg.on_status.as_ref().map(|s| OnStatusCallback {
        command: s.command.clone(),
        timeout: Duration::from_secs(s.timeout_secs),
    });

    state
        .executor
        .submit(Job {
            run_id,
            hook: cfg.name.clone(),
            command: cfg.command.clone(),
            env,
            timeout: Duration::from_secs(cfg.command_timeout_secs),
            stdin: body.to_vec(),
            user: cfg.user.clone(),
            exclusive: cfg.exclusive,
            workspace: cfg.workspace.clone(),
            artifacts: cfg.artifacts.clone(),
            completion: Some(GithubCompletion {
                app_id: cfg.app_id,
                installation_id: intent.installation_id,
                repo_full_name: intent.repo_full_name,
                check_run_id,
                check_name: cfg.check_name.clone(),
            }),
            on_status,
        })
        .await?;

    info!(%run_id, hook = %cfg.name, "github run accepted");
    Ok(())
}
