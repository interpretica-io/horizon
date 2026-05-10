use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Deserialize, Clone)]
pub struct Settings {
    #[serde(default = "default_listen")]
    pub listen: String,
    pub database_url: String,
    #[serde(default = "default_logs_dir")]
    pub logs_dir: PathBuf,
    #[serde(default)]
    pub executor: ExecutorConfig,
    pub hooks: Vec<HookConfig>,
    #[serde(default)]
    pub api_token: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct ExecutorConfig {
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: usize,
}

impl Default for ExecutorConfig {
    fn default() -> Self {
        Self {
            max_concurrent: default_max_concurrent(),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HookConfig {
    Plain(PlainHook),
    GithubApp(GithubAppHook),
}

impl HookConfig {
    pub fn name(&self) -> &str {
        match self {
            HookConfig::Plain(p) => &p.name,
            HookConfig::GithubApp(g) => &g.name,
        }
    }
    pub fn path(&self) -> &str {
        match self {
            HookConfig::Plain(p) => &p.path,
            HookConfig::GithubApp(g) => &g.path,
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct PlainHook {
    pub name: String,
    pub path: String,
    pub secret: String,
    #[serde(default = "default_sig_header")]
    pub signature_header: String,
    pub command: Vec<String>,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub on_status: Option<OnStatus>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct GithubAppHook {
    pub name: String,
    pub path: String,
    pub app_id: i64,
    pub private_key_path: PathBuf,
    pub webhook_secret: String,
    pub command: Vec<String>,
    #[serde(default = "default_gh_timeout")]
    pub command_timeout_secs: u64,
    #[serde(default = "default_check_name")]
    pub check_name: String,
    #[serde(default)]
    pub on_status: Option<OnStatus>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct OnStatus {
    pub command: Vec<String>,
    #[serde(default = "default_on_status_timeout")]
    pub timeout_secs: u64,
}

fn default_listen() -> String {
    "127.0.0.1:8080".to_string()
}
fn default_logs_dir() -> PathBuf {
    PathBuf::from("./logs")
}
fn default_sig_header() -> String {
    "X-Hub-Signature-256".to_string()
}
fn default_timeout() -> u64 {
    60
}
fn default_gh_timeout() -> u64 {
    1800
}
fn default_max_concurrent() -> usize {
    4
}
fn default_check_name() -> String {
    "horizon".to_string()
}
fn default_on_status_timeout() -> u64 {
    30
}

pub fn load(path: &str) -> anyhow::Result<Settings> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("read {path}: {e}"))?;
    let settings: Settings = serde_json::from_str(&raw)
        .map_err(|e| anyhow::anyhow!("parse {path}: {e}"))?;
    settings.validate()?;
    Ok(settings)
}

impl Settings {
    fn validate(&self) -> anyhow::Result<()> {
        if self.hooks.is_empty() {
            anyhow::bail!("no hooks configured");
        }
        let mut seen_paths = std::collections::HashSet::new();
        let mut seen_names = std::collections::HashSet::new();
        for hook in &self.hooks {
            if !hook.path().starts_with('/') {
                anyhow::bail!("hook '{}' path must start with /", hook.name());
            }
            if !seen_paths.insert(hook.path().to_string()) {
                anyhow::bail!("duplicate hook path '{}'", hook.path());
            }
            if !seen_names.insert(hook.name().to_string()) {
                anyhow::bail!("duplicate hook name '{}'", hook.name());
            }
            match hook {
                HookConfig::Plain(p) => {
                    if p.command.is_empty() {
                        anyhow::bail!("hook '{}' has empty command", p.name);
                    }
                }
                HookConfig::GithubApp(g) => {
                    if g.command.is_empty() {
                        anyhow::bail!("hook '{}' has empty command", g.name);
                    }
                    if !g.private_key_path.exists() {
                        anyhow::bail!(
                            "hook '{}' private_key_path does not exist: {}",
                            g.name,
                            g.private_key_path.display()
                        );
                    }
                }
            }
        }
        Ok(())
    }
}
