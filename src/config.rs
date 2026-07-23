use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, Deserialize, Clone)]
pub struct Settings {
    #[serde(default = "default_listen")]
    pub listen: String,
    #[serde(default = "default_database_url")]
    pub database_url: String,
    #[serde(default = "default_logs_dir")]
    pub logs_dir: PathBuf,
    /// Where run artifacts are stored, one subdirectory per run id.
    #[serde(default = "default_artifacts_dir")]
    pub artifacts_dir: PathBuf,
    #[serde(default)]
    pub executor: ExecutorConfig,
    /// Hooks defined inline in the main settings file. Additional hooks are
    /// loaded from `hooks_dir` (see below) and appended to this list.
    #[serde(default)]
    pub hooks: Vec<HookConfig>,
    /// Directory of per-hook JSON fragments (Linux `.d` style). Relative paths
    /// resolve against the settings file's directory. Defaults to `hooks.d`.
    #[serde(default)]
    pub hooks_dir: Option<PathBuf>,
    #[serde(default)]
    pub api_token: Option<String>,
    /// Default OS user to run hook commands as, for hooks that don't set their
    /// own `user`. Switching users requires the service to run as root; unset
    /// means commands run as the service user itself.
    #[serde(default)]
    pub run_user: Option<String>,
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
    /// HMAC-SHA256 secret. The caller signs the body (GitHub-style). Optional
    /// if `token` is set instead.
    #[serde(default)]
    pub secret: Option<String>,
    /// Shared bearer token. The caller sends `Authorization: Bearer <token>` —
    /// no signing. Simpler than `secret`; optional if `secret` is set.
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default = "default_sig_header")]
    pub signature_header: String,
    pub command: Vec<String>,
    /// Run the command as this OS user (overrides the global `run_user`;
    /// requires the service to run as root).
    #[serde(default)]
    pub user: Option<String>,
    /// Serialize runs of this hook: a new run waits until the previous one
    /// finishes instead of executing concurrently.
    #[serde(default)]
    pub exclusive: bool,
    /// Per-run throwaway workspace with repo checkouts (see [`WorkspaceConfig`]).
    #[serde(default)]
    pub workspace: Option<WorkspaceConfig>,
    /// Glob patterns (relative to the run's working directory) of files to
    /// keep as artifacts after the run, retrievable via API/CLI. The command
    /// can also drop files into `$HORIZON_ARTIFACTS_DIR` directly.
    #[serde(default)]
    pub artifacts: Vec<String>,
    /// Overall run timeout (workspace setup + command); 0 disables it.
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub on_status: Option<OnStatus>,
    /// Static env vars merged into the command's environment.
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// Map of env var name -> dotted JSON path in the request body.
    #[serde(default)]
    pub env_from_body: HashMap<String, String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct GithubAppHook {
    pub name: String,
    pub path: String,
    pub app_id: i64,
    pub private_key_path: PathBuf,
    pub webhook_secret: String,
    pub command: Vec<String>,
    /// Run the command as this OS user (overrides the global `run_user`;
    /// requires the service to run as root).
    #[serde(default)]
    pub user: Option<String>,
    /// Serialize runs of this hook: a new run waits until the previous one
    /// finishes instead of executing concurrently.
    #[serde(default)]
    pub exclusive: bool,
    /// Per-run throwaway workspace with repo checkouts (see [`WorkspaceConfig`]).
    #[serde(default)]
    pub workspace: Option<WorkspaceConfig>,
    /// Glob patterns (relative to the run's working directory) of files to
    /// keep as artifacts after the run, retrievable via API/CLI. The command
    /// can also drop files into `$HORIZON_ARTIFACTS_DIR` directly.
    #[serde(default)]
    pub artifacts: Vec<String>,
    /// Overall run timeout (workspace setup + command); 0 disables it.
    #[serde(default = "default_gh_timeout")]
    pub command_timeout_secs: u64,
    #[serde(default = "default_check_name")]
    pub check_name: String,
    #[serde(default)]
    pub on_status: Option<OnStatus>,
    /// Static env vars merged into the command's environment.
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// Map of env var name -> dotted JSON path in the webhook payload.
    #[serde(default)]
    pub env_from_body: HashMap<String, String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct OnStatus {
    pub command: Vec<String>,
    /// Callback timeout; 0 disables it.
    #[serde(default = "default_on_status_timeout")]
    pub timeout_secs: u64,
}

/// Per-run throwaway workspace: a fresh `<dir>/<hook>-<run-id>` directory is
/// created for every run, the configured repos are cloned into it, `pre_command`
/// runs, and then the hook command executes with the workspace as its working
/// directory (and `HORIZON_WORKSPACE` in the environment). Parallel runs never
/// share a workspace.
#[derive(Debug, Deserialize, Clone)]
pub struct WorkspaceConfig {
    /// Parent directory for the per-run workspaces.
    pub dir: PathBuf,
    /// Repositories cloned into the workspace before the command runs.
    #[serde(default)]
    pub repos: Vec<RepoConfig>,
    /// Optional setup command executed in the workspace after cloning,
    /// before the hook command.
    #[serde(default)]
    pub pre_command: Option<Vec<String>>,
    /// Keep the workspace after the run instead of deleting it.
    #[serde(default)]
    pub keep: bool,
}

#[derive(Debug, Deserialize, Clone)]
pub struct RepoConfig {
    /// Clone URL. `$VAR` / `${VAR}` are expanded from the run environment, so
    /// tokens can come from hook `env` (e.g. `https://x:$GH_PAT@github.com/...`).
    pub url: String,
    /// Ref (branch/tag/SHA) to check out; also `$VAR`-expanded, so it can come
    /// from the request body (`env_from_body`) or `HORIZON_REF`. When unset or
    /// expanding to empty, the clone's default branch is kept.
    #[serde(default, rename = "ref")]
    pub git_ref: Option<String>,
    /// Directory inside the workspace to clone into (default: repo basename).
    #[serde(default)]
    pub path: Option<String>,
}

fn default_listen() -> String {
    "127.0.0.1:8080".to_string()
}
fn default_database_url() -> String {
    "postgres://horizon:horizon@127.0.0.1:5432/horizon".to_string()
}
fn default_logs_dir() -> PathBuf {
    PathBuf::from("./logs")
}
fn default_artifacts_dir() -> PathBuf {
    PathBuf::from("./artifacts")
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
    let raw = std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("read {path}: {e}"))?;
    let mut settings: Settings =
        serde_json::from_str(&raw).map_err(|e| anyhow::anyhow!("parse {path}: {e}"))?;

    let hooks_dir = resolve_hooks_dir(std::path::Path::new(path), &settings);
    let fragments = load_hook_dir(&hooks_dir)?;
    settings.hooks.extend(fragments);

    // Hooks without their own `user` inherit the global default.
    if let Some(default_user) = settings.run_user.clone() {
        for hook in &mut settings.hooks {
            let user = match hook {
                HookConfig::Plain(p) => &mut p.user,
                HookConfig::GithubApp(g) => &mut g.user,
            };
            if user.is_none() {
                *user = Some(default_user.clone());
            }
        }
    }

    settings.validate()?;
    Ok(settings)
}

/// Resolve the hooks.d directory for a given settings file: an absolute
/// `hooks_dir` is used as-is, a relative one (or the `hooks.d` default) is
/// resolved against the settings file's directory.
pub fn resolve_hooks_dir(settings_path: &std::path::Path, settings: &Settings) -> PathBuf {
    let base_dir = settings_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    match &settings.hooks_dir {
        Some(d) if d.is_absolute() => d.clone(),
        Some(d) => base_dir.join(d),
        None => base_dir.join("hooks.d"),
    }
}

/// Load every `*.json` file in `dir` as a hook fragment. Each file may hold a
/// single hook object or an array of hooks. Files are read in sorted filename
/// order. A missing directory is not an error (returns an empty list).
fn load_hook_dir(dir: &std::path::Path) -> anyhow::Result<Vec<HookConfig>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| anyhow::anyhow!("read hooks dir {}: {e}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().map(|x| x == "json").unwrap_or(false))
        .collect();
    files.sort();

    let mut out = Vec::new();
    for path in files {
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| anyhow::anyhow!("read {}: {e}", path.display()))?;
        // Parse to Value first so we can dispatch on shape and still surface a
        // precise field-level error for the concrete hook type.
        let val: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|e| anyhow::anyhow!("parse {}: {e}", path.display()))?;
        if val.is_array() {
            let hooks: Vec<HookConfig> = serde_json::from_value(val)
                .map_err(|e| anyhow::anyhow!("parse {}: {e}", path.display()))?;
            out.extend(hooks);
        } else {
            let hook: HookConfig = serde_json::from_value(val)
                .map_err(|e| anyhow::anyhow!("parse {}: {e}", path.display()))?;
            out.push(hook);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hooks_dir_orders_by_filename_and_accepts_single_or_array() {
        let dir = std::env::temp_dir().join("horizon-hooksd-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Deliberately out of order on disk; must load a, b, c by filename.
        std::fs::write(
            dir.join("20-b.json"),
            r#"{"type":"plain","name":"b","path":"/b","secret":"s","command":["true"]}"#,
        )
        .unwrap();
        // A file may hold an array of hooks.
        std::fs::write(
            dir.join("10-ac.json"),
            r#"[
              {"type":"plain","name":"a","path":"/a","secret":"s","command":["true"]},
              {"type":"plain","name":"c","path":"/c","secret":"s","command":["true"]}
            ]"#,
        )
        .unwrap();
        // Non-json files are ignored.
        std::fs::write(dir.join("notes.txt"), "ignore me").unwrap();

        let hooks = load_hook_dir(&dir).unwrap();
        let names: Vec<&str> = hooks.iter().map(|h| h.name()).collect();
        assert_eq!(names, ["a", "c", "b"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn minimal_settings_parse_with_defaults() {
        let s: Settings =
            serde_json::from_str(r#"{"api_token":"t","run_user":"horizon"}"#).unwrap();
        assert_eq!(s.listen, "127.0.0.1:8080");
        assert_eq!(
            s.database_url,
            "postgres://horizon:horizon@127.0.0.1:5432/horizon"
        );
        assert_eq!(s.logs_dir, PathBuf::from("./logs"));
        assert_eq!(s.executor.max_concurrent, 4);
        assert_eq!(s.run_user.as_deref(), Some("horizon"));

        // A completely empty file is also valid at the settings level.
        let empty: Settings = serde_json::from_str("{}").unwrap();
        assert!(empty.api_token.is_none());
        assert!(empty.run_user.is_none());
    }

    #[test]
    fn missing_hooks_dir_is_not_an_error() {
        let dir = std::env::temp_dir().join("horizon-hooksd-does-not-exist-xyz");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(load_hook_dir(&dir).unwrap().is_empty());
    }
}

impl Settings {
    fn validate(&self) -> anyhow::Result<()> {
        if self.hooks.is_empty() {
            anyhow::bail!("no hooks configured (none inline and none found in hooks.d)");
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
                    if p.secret.is_none() && p.token.is_none() {
                        anyhow::bail!(
                            "hook '{}' must set `secret` (HMAC) or `token` (bearer)",
                            p.name
                        );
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
            let workspace = match hook {
                HookConfig::Plain(p) => p.workspace.as_ref(),
                HookConfig::GithubApp(g) => g.workspace.as_ref(),
            };
            if let Some(ws) = workspace {
                validate_workspace(hook.name(), ws)?;
            }
        }
        Ok(())
    }
}

fn validate_workspace(hook: &str, ws: &WorkspaceConfig) -> anyhow::Result<()> {
    if ws.dir.as_os_str().is_empty() {
        anyhow::bail!("hook '{hook}' workspace dir is empty");
    }
    if let Some(pre) = &ws.pre_command {
        if pre.is_empty() {
            anyhow::bail!("hook '{hook}' workspace pre_command is empty");
        }
    }
    for repo in &ws.repos {
        if repo.url.is_empty() {
            anyhow::bail!("hook '{hook}' workspace repo has empty url");
        }
        if let Some(p) = &repo.path {
            let path = std::path::Path::new(p);
            if path.is_absolute()
                || path
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                anyhow::bail!(
                    "hook '{hook}' workspace repo path '{p}' must be relative, without .."
                );
            }
        }
    }
    Ok(())
}
