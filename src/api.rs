use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use uuid::Uuid;

use crate::executor::Executor;
use crate::store::{self, Run};

#[derive(Clone)]
pub struct ApiState {
    pub pool: sqlx::PgPool,
    pub executor: Executor,
    pub artifacts_dir: std::path::PathBuf,
}

#[derive(Deserialize)]
pub struct ListParams {
    #[serde(default = "default_limit")]
    pub limit: i64,
}

fn default_limit() -> i64 {
    50
}

pub async fn list_runs(
    State(state): State<Arc<ApiState>>,
    Query(params): Query<ListParams>,
) -> Result<Json<Vec<Run>>, Response> {
    let limit = params.limit.clamp(1, 500);
    let runs = store::list_runs(&state.pool, limit)
        .await
        .map_err(internal)?;
    Ok(Json(runs))
}

pub async fn get_run(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Run>, Response> {
    match store::get_run(&state.pool, id).await.map_err(internal)? {
        Some(run) => Ok(Json(run)),
        None => Err((StatusCode::NOT_FOUND, "not found\n").into_response()),
    }
}

/// `POST /api/runs/:id/stop` — cancel a queued run or kill a running one.
pub async fn stop_run(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<Uuid>,
) -> Result<Response, Response> {
    let run = match store::get_run(&state.pool, id).await.map_err(internal)? {
        Some(r) => r,
        None => return Err((StatusCode::NOT_FOUND, "not found\n").into_response()),
    };
    // Mark the row first so a queued run is never picked up, then wake the
    // in-flight task (a no-op for runs that never started).
    let stopped = store::cancel_run(&state.pool, id, "stopped via API")
        .await
        .map_err(internal)?;
    if !stopped {
        return Err((
            StatusCode::CONFLICT,
            format!("run already finished ({})\n", run.status),
        )
            .into_response());
    }
    state.executor.cancel(id);
    Ok((StatusCode::OK, "stopping\n").into_response())
}

#[derive(Deserialize)]
pub struct LogParams {
    #[serde(default = "default_tail")]
    pub tail: u64,
}

fn default_tail() -> u64 {
    32 * 1024
}

pub async fn get_run_logs(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<Uuid>,
    Query(params): Query<LogParams>,
) -> Result<Response, Response> {
    let run = match store::get_run(&state.pool, id).await.map_err(internal)? {
        Some(r) => r,
        None => return Err((StatusCode::NOT_FOUND, "not found\n").into_response()),
    };
    let Some(log_path) = run.log_path else {
        return Err((StatusCode::NOT_FOUND, "no log\n").into_response());
    };

    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let path = std::path::PathBuf::from(&log_path);
    let mut f = tokio::fs::File::open(&path).await.map_err(internal)?;
    let len = f.metadata().await.map_err(internal)?.len();
    let start = if len > params.tail {
        len - params.tail
    } else {
        0
    };
    f.seek(std::io::SeekFrom::Start(start))
        .await
        .map_err(internal)?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).await.map_err(internal)?;

    Ok((
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )],
        buf,
    )
        .into_response())
}

#[derive(serde::Serialize)]
pub struct ArtifactEntry {
    pub path: String,
    pub size: u64,
}

/// `GET /api/runs/:id/artifacts` — list a run's artifact files.
pub async fn list_artifacts(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Vec<ArtifactEntry>>, Response> {
    if store::get_run(&state.pool, id)
        .await
        .map_err(internal)?
        .is_none()
    {
        return Err((StatusCode::NOT_FOUND, "not found\n").into_response());
    }
    let base = state.artifacts_dir.join(id.to_string());
    let mut out = Vec::new();
    let mut stack = vec![base.clone()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                if let Ok(rel) = path.strip_prefix(&base) {
                    out.push(ArtifactEntry {
                        path: rel.to_string_lossy().into_owned(),
                        size,
                    });
                }
            }
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(Json(out))
}

/// `GET /api/runs/:id/artifacts/*path` — download one artifact file.
pub async fn get_artifact(
    State(state): State<Arc<ApiState>>,
    Path((id, rel)): Path<(Uuid, String)>,
) -> Result<Response, Response> {
    // Reject anything that could escape the run's artifact directory.
    let rel_path = std::path::Path::new(&rel);
    if rel_path.is_absolute()
        || rel_path
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err((StatusCode::BAD_REQUEST, "invalid path\n").into_response());
    }
    let file_path = state.artifacts_dir.join(id.to_string()).join(rel_path);
    let bytes = tokio::fs::read(&file_path)
        .await
        .map_err(|_| (StatusCode::NOT_FOUND, "not found\n").into_response())?;
    let name = rel_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "artifact".to_string());
    Ok((
        [
            (
                axum::http::header::CONTENT_TYPE,
                "application/octet-stream".to_string(),
            ),
            (
                axum::http::header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
        ],
        bytes,
    )
        .into_response())
}

fn internal<E: std::fmt::Display>(e: E) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("internal: {e}\n"),
    )
        .into_response()
}
