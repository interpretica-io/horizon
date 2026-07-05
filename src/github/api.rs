use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::github::tokens::TokenCache;
use crate::github::USER_AGENT;
use crate::store::RunStatus;

pub struct CheckRunsApi {
    http: reqwest::Client,
    tokens: Arc<TokenCache>,
}

impl CheckRunsApi {
    pub fn new(http: reqwest::Client, tokens: Arc<TokenCache>) -> Self {
        Self { http, tokens }
    }

    pub async fn create(
        &self,
        app_id: i64,
        installation_id: i64,
        repo_full_name: &str,
        name: &str,
        head_sha: &str,
        external_id: &str,
    ) -> anyhow::Result<i64> {
        let token = self
            .tokens
            .installation_token(app_id, installation_id)
            .await?;
        let url = format!("https://api.github.com/repos/{repo_full_name}/check-runs");

        #[derive(Serialize)]
        struct Body<'a> {
            name: &'a str,
            head_sha: &'a str,
            external_id: &'a str,
            status: &'a str,
        }
        let body = Body {
            name,
            head_sha,
            external_id,
            status: "queued",
        };

        let resp = self
            .http
            .post(&url)
            .bearer_auth(&token)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", USER_AGENT)
            .json(&body)
            .send()
            .await?;

        let status = resp.status();
        if !status.is_success() {
            let txt = resp.text().await.unwrap_or_default();
            anyhow::bail!("create check_run failed: {status} {txt}");
        }

        #[derive(Deserialize)]
        struct CheckRunResp {
            id: i64,
        }
        let r: CheckRunResp = resp.json().await?;
        Ok(r.id)
    }

    pub async fn update(
        &self,
        app_id: i64,
        installation_id: i64,
        repo_full_name: &str,
        check_run_id: i64,
        status: RunStatus,
        title: &str,
        summary: &str,
    ) -> anyhow::Result<()> {
        let token = self
            .tokens
            .installation_token(app_id, installation_id)
            .await?;
        let url =
            format!("https://api.github.com/repos/{repo_full_name}/check-runs/{check_run_id}");

        #[derive(Serialize)]
        struct Output<'a> {
            title: &'a str,
            summary: &'a str,
        }
        #[derive(Serialize)]
        struct Body<'a> {
            status: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            conclusion: Option<&'a str>,
            output: Output<'a>,
            #[serde(skip_serializing_if = "Option::is_none")]
            completed_at: Option<String>,
        }

        let (gh_status, conclusion) = map_status(status);
        let completed_at = if gh_status == "completed" {
            Some(chrono::Utc::now().to_rfc3339())
        } else {
            None
        };

        let body = Body {
            status: gh_status,
            conclusion,
            output: Output { title, summary },
            completed_at,
        };

        let resp = self
            .http
            .patch(&url)
            .bearer_auth(&token)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", USER_AGENT)
            .json(&body)
            .send()
            .await?;

        let st = resp.status();
        if !st.is_success() {
            let txt = resp.text().await.unwrap_or_default();
            anyhow::bail!("update check_run failed: {st} {txt}");
        }
        Ok(())
    }
}

fn map_status(status: RunStatus) -> (&'static str, Option<&'static str>) {
    match status {
        RunStatus::Queued => ("queued", None),
        RunStatus::Running => ("in_progress", None),
        RunStatus::Success => ("completed", Some("success")),
        RunStatus::Failure => ("completed", Some("failure")),
        RunStatus::Cancelled => ("completed", Some("cancelled")),
        RunStatus::Timeout => ("completed", Some("timed_out")),
        RunStatus::Error => ("completed", Some("action_required")),
    }
}
