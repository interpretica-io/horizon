use std::path::{Path, PathBuf};
use std::process::Command as ProcCommand;

use anyhow::{bail, Context};
use clap::{Args, Parser, Subcommand};

use crate::config::{self, HookConfig, Settings};

#[derive(Parser)]
#[command(name = "horizon", version, about = "Horizon webhook runner & control CLI")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Run the webhook server (this is the default with no subcommand).
    Serve {
        /// Path to the settings file.
        #[arg(default_value = "settings.json")]
        settings: PathBuf,
    },
    /// Reload hooks (settings.json + hooks.d) on the running server.
    Reload(#[command(flatten)] ClientArgs),
    /// Manage hook fragments in hooks.d.
    Hooks {
        #[command(subcommand)]
        command: HooksCommand,
    },
    /// Inspect runs via the server API.
    Runs {
        #[command(subcommand)]
        command: RunsCommand,
    },
    /// Start the service (docker compose or systemd).
    Up(#[command(flatten)] ServiceArgs),
    /// Stop the service.
    Down(#[command(flatten)] ServiceArgs),
    /// Show service status.
    Status(#[command(flatten)] ServiceArgs),
}

/// Shared options for commands that talk to the server's HTTP API.
#[derive(Args, Clone)]
pub struct ClientArgs {
    /// Settings file to derive the API URL and token from.
    #[arg(long, default_value = "settings.json")]
    config: PathBuf,
    /// Override the API base URL (default: derived from settings `listen`).
    #[arg(long, env = "HORIZON_URL")]
    url: Option<String>,
    /// Override the API bearer token (default: settings `api_token`).
    #[arg(long, env = "HORIZON_TOKEN")]
    token: Option<String>,
}

#[derive(Subcommand)]
pub enum HooksCommand {
    /// List configured hooks (settings.json + hooks.d).
    Ls {
        #[arg(long, default_value = "settings.json")]
        config: PathBuf,
    },
    /// Validate the merged config without applying it.
    Validate {
        #[arg(long, default_value = "settings.json")]
        config: PathBuf,
    },
    /// Copy a hook fragment into hooks.d, then reload.
    Add {
        /// Path to a hook JSON fragment (single hook or array).
        file: PathBuf,
        /// Destination filename stem (default: the hook's `name`).
        #[arg(long)]
        name: Option<String>,
        #[command(flatten)]
        client: ClientArgs,
        /// Don't reload the server after adding.
        #[arg(long)]
        no_reload: bool,
    },
    /// Remove a hook fragment from hooks.d by hook name, then reload.
    Rm {
        /// Name of the hook to remove.
        name: String,
        #[command(flatten)]
        client: ClientArgs,
        /// Don't reload the server after removing.
        #[arg(long)]
        no_reload: bool,
    },
}

#[derive(Subcommand)]
pub enum RunsCommand {
    /// List recent runs.
    Ls {
        #[command(flatten)]
        client: ClientArgs,
        #[arg(long, default_value_t = 50)]
        limit: i64,
    },
    /// Show a single run as JSON.
    Show {
        id: String,
        #[command(flatten)]
        client: ClientArgs,
    },
    /// Print the tail of a run's log.
    Logs {
        id: String,
        #[command(flatten)]
        client: ClientArgs,
        /// Bytes of log to fetch from the end.
        #[arg(long, default_value_t = 16384)]
        tail: u64,
    },
}

/// Options for service lifecycle commands.
#[derive(Args)]
pub struct ServiceArgs {
    /// Manage via systemd instead of docker compose.
    #[arg(long)]
    systemd: bool,
    /// systemd unit name (systemd mode).
    #[arg(long, default_value = "horizon")]
    unit: String,
    /// docker compose file (compose mode).
    #[arg(long, default_value = "docker-compose.yml")]
    compose_file: PathBuf,
}

#[derive(Clone, Copy)]
enum Action {
    Up,
    Down,
    Status,
}

pub async fn run(cli: Cli) -> anyhow::Result<()> {
    match cli
        .command
        .unwrap_or(Command::Serve { settings: PathBuf::from("settings.json") })
    {
        Command::Serve { settings } => crate::serve(path_str(&settings)?).await,
        Command::Reload(client) => cmd_reload(&client).await,
        Command::Hooks { command } => match command {
            HooksCommand::Ls { config } => cmd_hooks_ls(&config),
            HooksCommand::Validate { config } => cmd_hooks_validate(&config),
            HooksCommand::Add { file, name, client, no_reload } => {
                cmd_hooks_add(&file, name, &client, no_reload).await
            }
            HooksCommand::Rm { name, client, no_reload } => {
                cmd_hooks_rm(&name, &client, no_reload).await
            }
        },
        Command::Runs { command } => match command {
            RunsCommand::Ls { client, limit } => cmd_runs_ls(&client, limit).await,
            RunsCommand::Show { id, client } => cmd_runs_show(&id, &client).await,
            RunsCommand::Logs { id, client, tail } => cmd_runs_logs(&id, &client, tail).await,
        },
        Command::Up(s) => cmd_service(&s, Action::Up),
        Command::Down(s) => cmd_service(&s, Action::Down),
        Command::Status(s) => cmd_service(&s, Action::Status),
    }
}

// ---- HTTP endpoint resolution ------------------------------------------------

struct Endpoint {
    base: String,
    token: Option<String>,
}

fn read_settings(path: &Path) -> Option<Settings> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<Settings>(&raw).ok()
}

fn resolve_endpoint(c: &ClientArgs) -> anyhow::Result<Endpoint> {
    let settings = read_settings(&c.config);
    let base = match &c.url {
        Some(u) => u.trim_end_matches('/').to_string(),
        None => {
            let listen = settings.as_ref().map(|s| s.listen.clone()).ok_or_else(|| {
                anyhow::anyhow!(
                    "cannot determine API URL: pass --url or provide a readable {}",
                    c.config.display()
                )
            })?;
            // A wildcard bind address isn't dialable; talk to loopback.
            let hostport = listen.replace("0.0.0.0", "127.0.0.1");
            format!("http://{hostport}")
        }
    };
    let token = c.token.clone().or_else(|| settings.and_then(|s| s.api_token));
    Ok(Endpoint { base, token })
}

fn with_auth(ep: &Endpoint, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    match &ep.token {
        Some(t) => rb.bearer_auth(t),
        None => rb,
    }
}

async fn check_status(resp: reqwest::Response) -> anyhow::Result<reqwest::Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let body = resp.text().await.unwrap_or_default();
    bail!("request failed: {status} {}", body.trim());
}

// ---- reload ------------------------------------------------------------------

async fn cmd_reload(c: &ClientArgs) -> anyhow::Result<()> {
    let ep = resolve_endpoint(c)?;
    let http = reqwest::Client::new();
    let resp = with_auth(&ep, http.post(format!("{}/api/reload", ep.base)))
        .send()
        .await
        .with_context(|| format!("POST {}/api/reload", ep.base))?;
    let resp = check_status(resp).await?;
    let body = resp.text().await.unwrap_or_default();
    println!("reload: {}", body.trim());
    Ok(())
}

// ---- hooks -------------------------------------------------------------------

fn cmd_hooks_ls(config: &Path) -> anyhow::Result<()> {
    let settings = config::load(path_str(config)?.as_str())?;
    if settings.hooks.is_empty() {
        println!("(no hooks)");
        return Ok(());
    }
    println!("{:<22} {:<12} {}", "NAME", "TYPE", "PATH");
    for h in &settings.hooks {
        let ty = match h {
            HookConfig::Plain(_) => "plain",
            HookConfig::GithubApp(_) => "github_app",
        };
        println!("{:<22} {:<12} {}", h.name(), ty, h.path());
    }
    Ok(())
}

fn cmd_hooks_validate(config: &Path) -> anyhow::Result<()> {
    match config::load(path_str(config)?.as_str()) {
        Ok(s) => {
            println!("ok: {} hook(s)", s.hooks.len());
            Ok(())
        }
        Err(e) => bail!("invalid: {e}"),
    }
}

async fn cmd_hooks_add(
    file: &Path,
    name: Option<String>,
    client: &ClientArgs,
    no_reload: bool,
) -> anyhow::Result<()> {
    let settings = read_settings(&client.config)
        .with_context(|| format!("read/parse {}", client.config.display()))?;
    let hooks_dir = config::resolve_hooks_dir(&client.config, &settings);
    std::fs::create_dir_all(&hooks_dir)
        .with_context(|| format!("create {}", hooks_dir.display()))?;

    let raw = std::fs::read_to_string(file)
        .with_context(|| format!("read {}", file.display()))?;
    let val: serde_json::Value =
        serde_json::from_str(&raw).with_context(|| format!("parse {}", file.display()))?;

    let stem = if let Some(n) = name {
        n
    } else if let Some(n) = val.get("name").and_then(|v| v.as_str()) {
        n.to_string()
    } else {
        file.file_stem()
            .and_then(|s| s.to_str())
            .map(str::to_string)
            .context("cannot determine fragment name; pass --name")?
    };
    let dest = hooks_dir.join(format!("{stem}.json"));
    if dest.exists() {
        bail!("{} already exists (use --name or remove it first)", dest.display());
    }
    std::fs::write(&dest, raw.as_bytes())
        .with_context(|| format!("write {}", dest.display()))?;

    // Validate the merged config; revert on failure so we never leave a broken
    // fragment behind that would fail the next reload.
    if let Err(e) = config::load(path_str(&client.config)?.as_str()) {
        let _ = std::fs::remove_file(&dest);
        bail!("config invalid after adding {}, reverted: {e}", dest.display());
    }
    println!("added {}", dest.display());
    if !no_reload {
        cmd_reload(client).await?;
    }
    Ok(())
}

async fn cmd_hooks_rm(name: &str, client: &ClientArgs, no_reload: bool) -> anyhow::Result<()> {
    let settings = read_settings(&client.config)
        .with_context(|| format!("read/parse {}", client.config.display()))?;
    let hooks_dir = config::resolve_hooks_dir(&client.config, &settings);
    let target = find_fragment_file(&hooks_dir, name)?;
    std::fs::remove_file(&target)
        .with_context(|| format!("remove {}", target.display()))?;
    println!("removed {}", target.display());
    if !no_reload {
        cmd_reload(client).await?;
    }
    Ok(())
}

/// Find the hooks.d file that defines a hook named `name`. Refuses to touch a
/// file that bundles multiple hooks (ambiguous — remove it by hand).
fn find_fragment_file(hooks_dir: &Path, name: &str) -> anyhow::Result<PathBuf> {
    if !hooks_dir.exists() {
        bail!("hooks dir {} does not exist", hooks_dir.display());
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(hooks_dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().map(|x| x == "json").unwrap_or(false))
        .collect();
    files.sort();
    for path in files {
        let raw = std::fs::read_to_string(&path)?;
        let val: serde_json::Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let names: Vec<String> = if let Some(arr) = val.as_array() {
            arr.iter()
                .filter_map(|h| h.get("name").and_then(|v| v.as_str()).map(str::to_string))
                .collect()
        } else {
            val.get("name")
                .and_then(|v| v.as_str())
                .map(|s| vec![s.to_string()])
                .unwrap_or_default()
        };
        if names.iter().any(|n| n == name) {
            if names.len() > 1 {
                bail!(
                    "{} defines multiple hooks including '{}'; remove it manually",
                    path.display(),
                    name
                );
            }
            return Ok(path);
        }
    }
    bail!("no hook named '{name}' found in {}", hooks_dir.display());
}

// ---- runs --------------------------------------------------------------------

#[derive(serde::Deserialize)]
struct RunRow {
    id: String,
    hook_name: String,
    status: String,
    repo_full_name: Option<String>,
    head_sha: Option<String>,
    created_at: String,
}

async fn cmd_runs_ls(client: &ClientArgs, limit: i64) -> anyhow::Result<()> {
    let ep = resolve_endpoint(client)?;
    let http = reqwest::Client::new();
    let resp = with_auth(&ep, http.get(format!("{}/api/runs", ep.base)))
        .query(&[("limit", limit)])
        .send()
        .await?;
    let resp = check_status(resp).await?;
    let runs: Vec<RunRow> = resp.json().await?;
    if runs.is_empty() {
        println!("(no runs)");
        return Ok(());
    }
    println!(
        "{:<38} {:<16} {:<10} {:<20} {}",
        "ID", "HOOK", "STATUS", "CREATED", "REPO@SHA"
    );
    for r in runs {
        let created: String = r.created_at.chars().take(19).collect();
        let repo = r.repo_full_name.unwrap_or_default();
        let sha: String = r
            .head_sha
            .map(|s| s.chars().take(7).collect())
            .unwrap_or_default();
        let rs = if repo.is_empty() {
            String::new()
        } else {
            format!("{repo}@{sha}")
        };
        println!(
            "{:<38} {:<16} {:<10} {:<20} {}",
            r.id, r.hook_name, r.status, created, rs
        );
    }
    Ok(())
}

async fn cmd_runs_show(id: &str, client: &ClientArgs) -> anyhow::Result<()> {
    let ep = resolve_endpoint(client)?;
    let http = reqwest::Client::new();
    let resp = with_auth(&ep, http.get(format!("{}/api/runs/{}", ep.base, id)))
        .send()
        .await?;
    let resp = check_status(resp).await?;
    let v: serde_json::Value = resp.json().await?;
    println!("{}", serde_json::to_string_pretty(&v)?);
    Ok(())
}

async fn cmd_runs_logs(id: &str, client: &ClientArgs, tail: u64) -> anyhow::Result<()> {
    let ep = resolve_endpoint(client)?;
    let http = reqwest::Client::new();
    let resp = with_auth(&ep, http.get(format!("{}/api/runs/{}/logs", ep.base, id)))
        .query(&[("tail", tail)])
        .send()
        .await?;
    let resp = check_status(resp).await?;
    print!("{}", resp.text().await?);
    Ok(())
}

// ---- service lifecycle -------------------------------------------------------

fn cmd_service(args: &ServiceArgs, action: Action) -> anyhow::Result<()> {
    // Prefer the compose file when it exists; fall back to systemd. --systemd forces it.
    let use_systemd = args.systemd || !args.compose_file.exists();
    if use_systemd {
        let sub = match action {
            Action::Up => "start",
            Action::Down => "stop",
            Action::Status => "status",
        };
        run_cmd("systemctl", &[sub, &args.unit])
    } else {
        let cf = path_str(&args.compose_file)?;
        let mut a: Vec<&str> = vec!["compose", "-f", &cf];
        match action {
            Action::Up => a.extend(["up", "-d"]),
            Action::Down => a.push("down"),
            Action::Status => a.push("ps"),
        }
        run_cmd("docker", &a)
    }
}

fn run_cmd(program: &str, args: &[&str]) -> anyhow::Result<()> {
    eprintln!("$ {program} {}", args.join(" "));
    let status = ProcCommand::new(program)
        .args(args)
        .status()
        .with_context(|| format!("failed to run {program}"))?;
    if !status.success() {
        bail!("{program} exited with {status}");
    }
    Ok(())
}

// ---- helpers -----------------------------------------------------------------

fn path_str(p: &Path) -> anyhow::Result<String> {
    p.to_str()
        .map(str::to_string)
        .with_context(|| format!("path is not valid UTF-8: {}", p.display()))
}
