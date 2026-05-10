use chrono::{DateTime, Utc};
use sqlx::{postgres::PgPoolOptions, FromRow, PgPool};
use uuid::Uuid;

pub async fn connect(database_url: &str) -> anyhow::Result<PgPool> {
    let pool = PgPoolOptions::new()
        .max_connections(10)
        .connect(database_url)
        .await?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(pool)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Queued,
    Running,
    Success,
    Failure,
    Cancelled,
    Timeout,
    Error,
}

impl RunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            RunStatus::Queued => "queued",
            RunStatus::Running => "running",
            RunStatus::Success => "success",
            RunStatus::Failure => "failure",
            RunStatus::Cancelled => "cancelled",
            RunStatus::Timeout => "timeout",
            RunStatus::Error => "error",
        }
    }
}

#[derive(Debug, Clone, FromRow, serde::Serialize)]
pub struct Run {
    pub id: Uuid,
    pub hook_name: String,
    pub status: String,
    pub delivery_id: Option<String>,
    pub repo_full_name: Option<String>,
    pub head_sha: Option<String>,
    pub git_ref: Option<String>,
    pub event: Option<String>,
    pub installation_id: Option<i64>,
    pub check_run_id: Option<i64>,
    pub log_path: Option<String>,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct NewRun {
    pub id: Uuid,
    pub hook_name: String,
    pub delivery_id: Option<String>,
    pub repo_full_name: Option<String>,
    pub head_sha: Option<String>,
    pub git_ref: Option<String>,
    pub event: Option<String>,
    pub installation_id: Option<i64>,
}

pub enum DeliveryInsert {
    Inserted,
    Duplicate,
}

pub async fn insert_delivery(
    pool: &PgPool,
    id: &str,
    hook_name: &str,
    event: Option<&str>,
) -> anyhow::Result<DeliveryInsert> {
    let res = sqlx::query(
        "INSERT INTO deliveries (delivery_id, hook_name, event) \
         VALUES ($1, $2, $3) ON CONFLICT (delivery_id) DO NOTHING",
    )
    .bind(id)
    .bind(hook_name)
    .bind(event)
    .execute(pool)
    .await?;
    Ok(if res.rows_affected() > 0 {
        DeliveryInsert::Inserted
    } else {
        DeliveryInsert::Duplicate
    })
}

pub async fn insert_run(pool: &PgPool, r: &NewRun) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO runs (id, hook_name, status, delivery_id, repo_full_name, \
         head_sha, git_ref, event, installation_id) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(r.id)
    .bind(&r.hook_name)
    .bind(RunStatus::Queued.as_str())
    .bind(&r.delivery_id)
    .bind(&r.repo_full_name)
    .bind(&r.head_sha)
    .bind(&r.git_ref)
    .bind(&r.event)
    .bind(r.installation_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn mark_running(pool: &PgPool, id: Uuid, log_path: &str) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE runs SET status='running', started_at=now(), log_path=$2 \
         WHERE id=$1 AND status='queued'",
    )
    .bind(id)
    .bind(log_path)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn cancel_run(pool: &PgPool, id: Uuid, error_msg: &str) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE runs SET status='cancelled', error=$2, finished_at=now() \
         WHERE id=$1 AND status IN ('queued','running')",
    )
    .bind(id)
    .bind(error_msg)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn mark_finished(
    pool: &PgPool,
    id: Uuid,
    status: RunStatus,
    exit_code: Option<i32>,
    error: Option<&str>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE runs SET status=$2, exit_code=$3, error=$4, finished_at=now() \
         WHERE id=$1 AND status IN ('queued','running')",
    )
    .bind(id)
    .bind(status.as_str())
    .bind(exit_code)
    .bind(error)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_check_run_id(pool: &PgPool, id: Uuid, check_run_id: i64) -> anyhow::Result<()> {
    sqlx::query("UPDATE runs SET check_run_id=$2 WHERE id=$1")
        .bind(id)
        .bind(check_run_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn find_active_runs_for_ref(
    pool: &PgPool,
    repo: &str,
    git_ref: &str,
) -> anyhow::Result<Vec<Run>> {
    let rows = sqlx::query_as::<_, Run>(
        "SELECT * FROM runs WHERE repo_full_name=$1 AND git_ref=$2 \
         AND status IN ('queued','running')",
    )
    .bind(repo)
    .bind(git_ref)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn list_runs(pool: &PgPool, limit: i64) -> anyhow::Result<Vec<Run>> {
    let rows = sqlx::query_as::<_, Run>("SELECT * FROM runs ORDER BY created_at DESC LIMIT $1")
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn get_run(pool: &PgPool, id: Uuid) -> anyhow::Result<Option<Run>> {
    let row = sqlx::query_as::<_, Run>("SELECT * FROM runs WHERE id=$1")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

pub async fn get_token(
    pool: &PgPool,
    installation_id: i64,
) -> anyhow::Result<Option<(String, DateTime<Utc>)>> {
    let row: Option<(String, DateTime<Utc>)> = sqlx::query_as(
        "SELECT token, expires_at FROM installation_tokens WHERE installation_id=$1",
    )
    .bind(installation_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn upsert_token(
    pool: &PgPool,
    installation_id: i64,
    token: &str,
    expires_at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO installation_tokens (installation_id, token, expires_at, updated_at) \
         VALUES ($1, $2, $3, now()) \
         ON CONFLICT (installation_id) DO UPDATE \
         SET token=EXCLUDED.token, expires_at=EXCLUDED.expires_at, updated_at=now()",
    )
    .bind(installation_id)
    .bind(token)
    .bind(expires_at)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn drain_active_on_shutdown(pool: &PgPool) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE runs SET status='error', error='shutdown', finished_at=now() \
         WHERE status IN ('queued','running')",
    )
    .execute(pool)
    .await?;
    Ok(())
}
