use std::path::{Path, PathBuf};
use std::process::Command as ProcCommand;

use anyhow::{bail, Context};
use clap::{Args, Parser, Subcommand};

use crate::config::{self, HookConfig, Settings};

#[derive(Parser)]
#[command(
    name = "horizon",
    version,
    about = "Horizon webhook runner & control CLI"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Run the webhook server (this is the default with no subcommand).
    Serve {
        /// Path to the settings file.
        #[arg(default_value_os_t = default_settings_path())]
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
    /// Deploy (and enable) an nginx site config for a domain.
    Nginx {
        /// Domain to serve (nginx server_name), e.g. horizon.example.com.
        domain: String,
        /// Obtain a TLS certificate with certbot after deploying.
        #[arg(long)]
        https: bool,
        /// Don't expose the control API (/api/) publicly.
        #[arg(long)]
        no_api: bool,
        /// Settings file to derive the upstream address from.
        #[arg(long, default_value_os_t = default_settings_path())]
        config: PathBuf,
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
    #[arg(long, default_value_os_t = default_settings_path())]
    config: PathBuf,
    /// Override the API base URL (default: derived from settings `listen`).
    #[arg(long, env = "HORIZON_URL")]
    url: Option<String>,
    /// Override the API bearer token (default: settings `api_token`).
    #[arg(long, env = "HORIZON_TOKEN")]
    api_token: Option<String>,
}

#[derive(Subcommand)]
pub enum HooksCommand {
    /// List configured hooks with their URLs.
    Ls {
        #[command(flatten)]
        client: ClientArgs,
    },
    /// Validate the merged config without applying it.
    Validate {
        #[arg(long, default_value_os_t = default_settings_path())]
        config: PathBuf,
    },
    /// Add a hook to hooks.d, then reload.
    ///
    /// Simple mode builds a plain hook from flags:
    ///   horizon hooks add deploy --command "deploy.sh"
    /// For anything more complex, write the JSON yourself:
    ///   horizon hooks add --from-file ./hook.json
    Add {
        /// Hook name (also the fragment filename and default path).
        name: Option<String>,
        /// Use an existing JSON fragment instead of the flags below.
        #[arg(long, value_name = "PATH")]
        from_file: Option<PathBuf>,
        /// Shell command to run, wrapped in `sh -c` (simple mode).
        #[arg(long, value_name = "CMD")]
        command: Option<String>,
        /// Webhook path (simple mode; default: /hooks/<name>).
        #[arg(long)]
        path: Option<String>,
        /// Shared bearer token (simple mode). This is the default auth; a token
        /// is generated and printed if neither --token nor --secret is given.
        #[arg(long)]
        token: Option<String>,
        /// HMAC secret instead of a bearer token (GitHub-style signing).
        #[arg(long)]
        secret: Option<String>,
        /// OS user to run the command as (simple mode; requires the service
        /// to run as root).
        #[arg(long)]
        user: Option<String>,
        /// Serialize runs: a new run waits for the previous one to finish
        /// (simple mode).
        #[arg(long)]
        exclusive: bool,
        /// Command timeout in seconds; 0 disables the timeout (simple mode).
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        /// Static env var, repeatable: --env KEY=VALUE
        #[arg(long = "env", value_name = "KEY=VALUE")]
        env: Vec<String>,
        /// Map a request-body field to an env var, repeatable: --env-from-body VAR=path
        #[arg(long = "env-from-body", value_name = "VAR=PATH")]
        env_from_body: Vec<String>,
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
    /// Stop a queued or running run.
    #[command(alias = "cancel")]
    Stop {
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
    /// List a run's artifacts, or download one.
    Artifacts {
        id: String,
        /// Artifact path to download (omit to list all).
        path: Option<String>,
        /// Where to write the downloaded file (default: its file name).
        #[arg(long, short)]
        output: Option<PathBuf>,
        #[command(flatten)]
        client: ClientArgs,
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

/// Default settings path: `./settings.json` when present (source/dev layout),
/// otherwise the packaged `/etc/horizon/settings.json` when that exists.
fn default_settings_path() -> PathBuf {
    let local = PathBuf::from("settings.json");
    if local.exists() {
        return local;
    }
    let system = PathBuf::from("/etc/horizon/settings.json");
    if system.exists() {
        return system;
    }
    local
}

pub async fn run(cli: Cli) -> anyhow::Result<()> {
    match cli.command.unwrap_or_else(|| Command::Serve {
        settings: default_settings_path(),
    }) {
        Command::Serve { settings } => crate::serve(path_str(&settings)?).await,
        Command::Reload(client) => cmd_reload(&client).await,
        Command::Hooks { command } => match command {
            HooksCommand::Ls { client } => cmd_hooks_ls(&client),
            HooksCommand::Validate { config } => cmd_hooks_validate(&config),
            HooksCommand::Add {
                name,
                from_file,
                command,
                path,
                token,
                secret,
                user,
                exclusive,
                timeout,
                env,
                env_from_body,
                client,
                no_reload,
            } => {
                let opts = AddOpts {
                    name,
                    from_file,
                    command,
                    path,
                    token,
                    secret,
                    user,
                    exclusive,
                    timeout,
                    env,
                    env_from_body,
                    no_reload,
                };
                cmd_hooks_add(opts, &client).await
            }
            HooksCommand::Rm {
                name,
                client,
                no_reload,
            } => cmd_hooks_rm(&name, &client, no_reload).await,
        },
        Command::Runs { command } => match command {
            RunsCommand::Ls { client, limit } => cmd_runs_ls(&client, limit).await,
            RunsCommand::Show { id, client } => cmd_runs_show(&id, &client).await,
            RunsCommand::Stop { id, client } => cmd_runs_stop(&id, &client).await,
            RunsCommand::Logs { id, client, tail } => cmd_runs_logs(&id, &client, tail).await,
            RunsCommand::Artifacts {
                id,
                path,
                output,
                client,
            } => cmd_runs_artifacts(&id, path.as_deref(), output, &client).await,
        },
        Command::Nginx {
            domain,
            https,
            no_api,
            config,
        } => cmd_nginx(&domain, https, no_api, &config),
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

/// Best-effort base URL: `--url` if given, else derived from settings `listen`.
/// Returns None only when neither is available.
fn resolve_base(c: &ClientArgs) -> Option<String> {
    if let Some(u) = &c.url {
        return Some(u.trim_end_matches('/').to_string());
    }
    let listen = read_settings(&c.config)?.listen;
    // A wildcard bind address isn't dialable; talk to loopback.
    let hostport = listen.replace("0.0.0.0", "127.0.0.1");
    Some(format!("http://{hostport}"))
}

fn resolve_endpoint(c: &ClientArgs) -> anyhow::Result<Endpoint> {
    let base = resolve_base(c).ok_or_else(|| {
        anyhow::anyhow!(
            "cannot determine API URL: pass --url or provide a readable {}",
            c.config.display()
        )
    })?;
    let token = c
        .api_token
        .clone()
        .or_else(|| read_settings(&c.config).and_then(|s| s.api_token));
    Ok(Endpoint { base, token })
}

/// Extract the webhook path(s) declared in a fragment (single hook or array).
fn fragment_paths(raw: &str) -> Vec<String> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    let items: Vec<&serde_json::Value> = match val.as_array() {
        Some(a) => a.iter().collect(),
        None => vec![&val],
    };
    items
        .iter()
        .filter_map(|h| h.get("path").and_then(|v| v.as_str()).map(str::to_string))
        .collect()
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

fn cmd_hooks_ls(client: &ClientArgs) -> anyhow::Result<()> {
    let settings = config::load(path_str(&client.config)?.as_str())?;
    if settings.hooks.is_empty() {
        println!("(no hooks)");
        return Ok(());
    }
    let base = resolve_base(client);
    let col = if base.is_some() { "URL" } else { "PATH" };
    println!("{:<22} {:<12} {}", "NAME", "TYPE", col);
    for h in &settings.hooks {
        let ty = match h {
            HookConfig::Plain(_) => "plain",
            HookConfig::GithubApp(_) => "github_app",
        };
        let loc = match &base {
            Some(b) => format!("{b}{}", h.path()),
            None => h.path().to_string(),
        };
        println!("{:<22} {:<12} {}", h.name(), ty, loc);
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

struct AddOpts {
    name: Option<String>,
    from_file: Option<PathBuf>,
    command: Option<String>,
    path: Option<String>,
    token: Option<String>,
    secret: Option<String>,
    user: Option<String>,
    exclusive: bool,
    timeout: u64,
    env: Vec<String>,
    env_from_body: Vec<String>,
    no_reload: bool,
}

/// Auth that `add` generated and should show the user so they can call the hook.
struct GeneratedAuth {
    kind: &'static str, // "token" or "secret"
    value: String,
}

async fn cmd_hooks_add(opts: AddOpts, client: &ClientArgs) -> anyhow::Result<()> {
    let settings = read_settings(&client.config)
        .with_context(|| format!("read/parse {}", client.config.display()))?;
    let hooks_dir = config::resolve_hooks_dir(&client.config, &settings);
    std::fs::create_dir_all(&hooks_dir)
        .with_context(|| format!("create {}", hooks_dir.display()))?;

    // Produce the fragment JSON and the filename stem, from a file or the flags.
    let (raw, stem, generated) = if let Some(file) = &opts.from_file {
        let raw =
            std::fs::read_to_string(file).with_context(|| format!("read {}", file.display()))?;
        let val: serde_json::Value =
            serde_json::from_str(&raw).with_context(|| format!("parse {}", file.display()))?;
        let stem = opts
            .name
            .clone()
            .or_else(|| val.get("name").and_then(|v| v.as_str()).map(str::to_string))
            .or_else(|| {
                file.file_stem()
                    .and_then(|s| s.to_str())
                    .map(str::to_string)
            })
            .context("cannot determine fragment name; pass a NAME")?;
        (raw, stem, None)
    } else {
        build_simple_hook(&opts)?
    };

    let dest = hooks_dir.join(format!("{stem}.json"));
    if dest.exists() {
        bail!(
            "{} already exists (pick another name or remove it first)",
            dest.display()
        );
    }
    std::fs::write(&dest, raw.as_bytes()).with_context(|| format!("write {}", dest.display()))?;

    // Validate the merged config; revert on failure so we never leave a broken
    // fragment behind that would fail the next reload.
    if let Err(e) = config::load(path_str(&client.config)?.as_str()) {
        let _ = std::fs::remove_file(&dest);
        bail!(
            "config invalid after adding {}, reverted: {e}",
            dest.display()
        );
    }
    println!("added {}", dest.display());
    let base = resolve_base(client);
    for p in fragment_paths(&raw) {
        match &base {
            Some(b) => println!("url: {b}{p}"),
            None => println!("path: {p}"),
        }
    }
    match &generated {
        Some(g) if g.kind == "token" => {
            println!(
                "token: {v}   (call with header: Authorization: Bearer {v})",
                v = g.value
            );
        }
        Some(g) => {
            println!(
                "secret: {}   (HMAC-sign the body: X-Hub-Signature-256)",
                g.value
            );
        }
        None => {}
    }
    if !opts.no_reload {
        cmd_reload(client).await?;
    }
    Ok(())
}

/// Build a plain-hook fragment from the simple-mode flags. Returns
/// (json, filename_stem, generated_auth_if_any).
///
/// Auth precedence: explicit --secret (HMAC) > explicit --token (bearer) >
/// a freshly generated bearer token (the default — simplest to call).
fn build_simple_hook(opts: &AddOpts) -> anyhow::Result<(String, String, Option<GeneratedAuth>)> {
    let name = opts
        .name
        .clone()
        .context("provide a hook NAME (simple mode), or --from-file for a full JSON fragment")?;
    let command = opts
        .command
        .clone()
        .context("simple mode needs --command; for anything more complex use --from-file")?;
    let path = opts
        .path
        .clone()
        .unwrap_or_else(|| format!("/hooks/{name}"));

    let (auth_field, auth_value, generated) = if let Some(s) = &opts.secret {
        ("secret", s.clone(), None)
    } else if let Some(t) = &opts.token {
        ("token", t.clone(), None)
    } else {
        let t = random_hex();
        (
            "token",
            t.clone(),
            Some(GeneratedAuth {
                kind: "token",
                value: t,
            }),
        )
    };

    let mut hook = serde_json::json!({
        "type": "plain",
        "name": name,
        "path": path,
        "command": ["sh", "-c", command],
        "timeout_secs": opts.timeout,
    });
    hook[auth_field] = serde_json::Value::String(auth_value);
    if let Some(user) = &opts.user {
        hook["user"] = serde_json::Value::String(user.clone());
    }
    if opts.exclusive {
        hook["exclusive"] = serde_json::Value::Bool(true);
    }
    let env = parse_kv(&opts.env).context("--env")?;
    if !env.is_empty() {
        hook["env"] = serde_json::Value::Object(env);
    }
    let efb = parse_kv(&opts.env_from_body).context("--env-from-body")?;
    if !efb.is_empty() {
        hook["env_from_body"] = serde_json::Value::Object(efb);
    }

    let json = serde_json::to_string_pretty(&hook)? + "\n";
    Ok((json, name, generated))
}

/// Parse repeated `KEY=VALUE` flags into a JSON object.
fn parse_kv(items: &[String]) -> anyhow::Result<serde_json::Map<String, serde_json::Value>> {
    let mut map = serde_json::Map::new();
    for item in items {
        let (k, v) = item
            .split_once('=')
            .ok_or_else(|| anyhow::anyhow!("expected KEY=VALUE, got '{item}'"))?;
        map.insert(k.to_string(), serde_json::Value::String(v.to_string()));
    }
    Ok(map)
}

/// A 64-hex-char random token/secret (two v4 UUIDs; no extra deps).
fn random_hex() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

async fn cmd_hooks_rm(name: &str, client: &ClientArgs, no_reload: bool) -> anyhow::Result<()> {
    let settings = read_settings(&client.config)
        .with_context(|| format!("read/parse {}", client.config.display()))?;
    let hooks_dir = config::resolve_hooks_dir(&client.config, &settings);
    let target = find_fragment_file(&hooks_dir, name)?;
    std::fs::remove_file(&target).with_context(|| format!("remove {}", target.display()))?;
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

async fn cmd_runs_stop(id: &str, client: &ClientArgs) -> anyhow::Result<()> {
    let ep = resolve_endpoint(client)?;
    let http = reqwest::Client::new();
    let resp = with_auth(&ep, http.post(format!("{}/api/runs/{}/stop", ep.base, id)))
        .send()
        .await
        .with_context(|| format!("POST {}/api/runs/{}/stop", ep.base, id))?;
    let resp = check_status(resp).await?;
    print!("{}", resp.text().await.unwrap_or_default());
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

async fn cmd_runs_artifacts(
    id: &str,
    path: Option<&str>,
    output: Option<PathBuf>,
    client: &ClientArgs,
) -> anyhow::Result<()> {
    let ep = resolve_endpoint(client)?;
    let http = reqwest::Client::new();
    match path {
        None => {
            let resp = with_auth(
                &ep,
                http.get(format!("{}/api/runs/{}/artifacts", ep.base, id)),
            )
            .send()
            .await?;
            let resp = check_status(resp).await?;
            #[derive(serde::Deserialize)]
            struct Entry {
                path: String,
                size: u64,
            }
            let entries: Vec<Entry> = resp.json().await?;
            if entries.is_empty() {
                println!("(no artifacts)");
                return Ok(());
            }
            println!("{:<12} PATH", "SIZE");
            for e in entries {
                println!("{:<12} {}", e.size, e.path);
            }
        }
        Some(p) => {
            let resp = with_auth(
                &ep,
                http.get(format!("{}/api/runs/{}/artifacts/{}", ep.base, id, p)),
            )
            .send()
            .await?;
            let resp = check_status(resp).await?;
            let bytes = resp.bytes().await?;
            let out = output.unwrap_or_else(|| {
                PathBuf::from(
                    std::path::Path::new(p)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "artifact".into()),
                )
            });
            std::fs::write(&out, &bytes).with_context(|| format!("write {}", out.display()))?;
            println!("saved {} ({} bytes)", out.display(), bytes.len());
        }
    }
    Ok(())
}

// ---- nginx deploy ------------------------------------------------------------

/// Render the nginx server block for `domain`, proxying /hooks/ (and /api/
/// when `api` is set) to `upstream`.
fn nginx_site_conf(domain: &str, upstream: &str, api: bool) -> String {
    let location = |path: &str| {
        format!(
            "    location {path} {{\n\
             \x20       proxy_pass http://{upstream};\n\
             \x20       proxy_set_header Host $host;\n\
             \x20       proxy_set_header X-Real-IP $remote_addr;\n\
             \x20       proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;\n\
             \x20       proxy_set_header X-Forwarded-Proto $scheme;\n\
             \x20   }}\n"
        )
    };
    let mut conf = format!(
        "# Deployed by `horizon nginx {domain}`. Re-run that command to update.\n\
         server {{\n\
         \x20   listen 80;\n\
         \x20   server_name {domain};\n\n{}",
        location("/hooks/")
    );
    if api {
        conf.push('\n');
        conf.push_str(&location("/api/"));
    }
    conf.push_str("}\n");
    conf
}

/// Write the nginx site config for `domain`, enable it, reload nginx, and
/// optionally obtain a TLS certificate via certbot.
fn cmd_nginx(domain: &str, https: bool, no_api: bool, config: &Path) -> anyhow::Result<()> {
    if unsafe { libc::geteuid() } != 0 {
        bail!("this command writes /etc/nginx — run it with sudo");
    }

    // Proxy target: the address Horizon listens on (wildcard → loopback).
    let upstream = read_settings(config)
        .map(|s| s.listen.replace("0.0.0.0", "127.0.0.1"))
        .unwrap_or_else(|| "127.0.0.1:8080".to_string());
    let conf = nginx_site_conf(domain, &upstream, !no_api);

    // Debian layout first (sites-available + enable symlink), conf.d otherwise.
    let sites_available = Path::new("/etc/nginx/sites-available");
    let sites_enabled = Path::new("/etc/nginx/sites-enabled");
    let conf_d = Path::new("/etc/nginx/conf.d");
    let site_path = if sites_available.is_dir() {
        sites_available.join("horizon")
    } else if conf_d.is_dir() {
        conf_d.join("horizon.conf")
    } else {
        bail!(
            "neither /etc/nginx/sites-available nor /etc/nginx/conf.d exists — is nginx installed?"
        );
    };
    std::fs::write(&site_path, &conf).with_context(|| format!("write {}", site_path.display()))?;
    println!("wrote {}", site_path.display());

    if sites_available.is_dir() && sites_enabled.is_dir() {
        let link = sites_enabled.join("horizon");
        if std::fs::symlink_metadata(&link).is_err() {
            std::os::unix::fs::symlink(&site_path, &link)
                .with_context(|| format!("symlink {}", link.display()))?;
            println!("enabled {}", link.display());
        }
    }

    run_cmd("nginx", &["-t"])?;
    run_cmd("systemctl", &["reload", "nginx"])?;

    if https {
        let certbot_ok = ProcCommand::new("certbot")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !certbot_ok {
            bail!(
                "certbot not found; install it first:\n  sudo apt install certbot python3-certbot-nginx\nthen re-run: horizon nginx {domain} --https"
            );
        }
        run_cmd("certbot", &["--nginx", "-d", domain])?;
    }

    let scheme = if https { "https" } else { "http" };
    println!("done: hooks at {scheme}://{domain}/hooks/<name>");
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nginx_conf_renders_domain_upstream_and_api_toggle() {
        let with_api = nginx_site_conf("h.example.com", "127.0.0.1:9999", true);
        assert!(with_api.contains("server_name h.example.com;"));
        assert!(with_api.contains("proxy_pass http://127.0.0.1:9999;"));
        assert!(with_api.contains("location /hooks/"));
        assert!(with_api.contains("location /api/"));

        let without_api = nginx_site_conf("h.example.com", "127.0.0.1:8080", false);
        assert!(!without_api.contains("location /api/"));
        assert_eq!(without_api.matches("location ").count(), 1);
    }
}

// ---- helpers -----------------------------------------------------------------

fn path_str(p: &Path) -> anyhow::Result<String> {
    p.to_str()
        .map(str::to_string)
        .with_context(|| format!("path is not valid UTF-8: {}", p.display()))
}
