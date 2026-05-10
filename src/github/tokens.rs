use chrono::{DateTime, Duration, Utc};
use dashmap::DashMap;
use serde::Deserialize;
use sqlx::PgPool;

use crate::github::USER_AGENT;
use crate::store;

pub struct TokenCache {
    pool: PgPool,
    http: reqwest::Client,
    apps: DashMap<i64, Vec<u8>>,
    cache: DashMap<i64, CachedToken>,
}

#[derive(Clone)]
struct CachedToken {
    token: String,
    expires_at: DateTime<Utc>,
    app_id: i64,
}

impl TokenCache {
    pub fn new(pool: PgPool, http: reqwest::Client) -> Self {
        Self {
            pool,
            http,
            apps: DashMap::new(),
            cache: DashMap::new(),
        }
    }

    pub fn register_app(&self, app_id: i64, private_key_pem: Vec<u8>) {
        self.apps.insert(app_id, private_key_pem);
    }

    pub fn sign_app_jwt(&self, app_id: i64) -> anyhow::Result<String> {
        let key = self
            .apps
            .get(&app_id)
            .ok_or_else(|| anyhow::anyhow!("app_id {app_id} not registered"))?;
        crate::github::jwt::sign(app_id, &key)
    }

    pub async fn installation_token(
        &self,
        app_id: i64,
        installation_id: i64,
    ) -> anyhow::Result<String> {
        let safe = Utc::now() + Duration::minutes(5);

        if let Some(c) = self.cache.get(&installation_id) {
            if c.app_id == app_id && c.expires_at > safe {
                return Ok(c.token.clone());
            }
        }

        if let Some((tok, exp)) = store::get_token(&self.pool, installation_id).await? {
            if exp > safe {
                self.cache.insert(
                    installation_id,
                    CachedToken {
                        token: tok.clone(),
                        expires_at: exp,
                        app_id,
                    },
                );
                return Ok(tok);
            }
        }

        self.refresh(app_id, installation_id).await
    }

    async fn refresh(&self, app_id: i64, installation_id: i64) -> anyhow::Result<String> {
        let jwt = self.sign_app_jwt(app_id)?;
        let url = format!(
            "https://api.github.com/app/installations/{installation_id}/access_tokens"
        );
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&jwt)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", USER_AGENT)
            .send()
            .await?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("installation token request failed: {status} {body}");
        }

        #[derive(Deserialize)]
        struct Resp {
            token: String,
            expires_at: DateTime<Utc>,
        }
        let r: Resp = resp.json().await?;
        store::upsert_token(&self.pool, installation_id, &r.token, r.expires_at).await?;
        self.cache.insert(
            installation_id,
            CachedToken {
                token: r.token.clone(),
                expires_at: r.expires_at,
                app_id,
            },
        );
        Ok(r.token)
    }
}
