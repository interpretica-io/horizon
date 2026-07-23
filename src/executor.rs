use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dashmap::DashMap;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, Notify, Semaphore};
use tokio_util::task::TaskTracker;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::config::WorkspaceConfig;
use crate::github::api::CheckRunsApi;
use crate::store::{self, RunStatus};

#[derive(Clone)]
pub struct GithubCompletion {
    pub app_id: i64,
    pub installation_id: i64,
    pub repo_full_name: String,
    pub check_run_id: i64,
    pub check_name: String,
}

#[derive(Clone)]
pub struct OnStatusCallback {
    pub command: Vec<String>,
    pub timeout: Duration,
}

pub struct Job {
    pub run_id: Uuid,
    pub hook: String,
    pub command: Vec<String>,
    pub env: Vec<(String, String)>,
    pub timeout: Duration,
    pub stdin: Vec<u8>,
    /// OS user to run the command (and on_status callback) as. Switching to a
    /// different user requires the service to run as root.
    pub user: Option<String>,
    /// Serialize with other runs of the same hook: wait until the previous
    /// run finishes before starting.
    pub exclusive: bool,
    /// Per-run throwaway workspace with repo checkouts.
    pub workspace: Option<WorkspaceConfig>,
    /// Glob patterns of files (relative to the run's working directory) to
    /// keep as artifacts after the run.
    pub artifacts: Vec<String>,
    pub completion: Option<GithubCompletion>,
    pub on_status: Option<OnStatusCallback>,
}

/// Expand `$VAR` / `${VAR}` from `env` (last binding wins; unknown vars expand
/// to the empty string). Used for workspace repo URLs and refs so branches and
/// tokens can come from the request body / hook env.
fn expand_env(input: &str, env: &[(String, String)]) -> String {
    let lookup = |name: &str| -> String {
        env.iter()
            .rev()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    let mut out = String::new();
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('{') => {
                chars.next();
                let mut name = String::new();
                for c in chars.by_ref() {
                    if c == '}' {
                        break;
                    }
                    name.push(c);
                }
                out.push_str(&lookup(&name));
            }
            Some(c) if c.is_ascii_alphanumeric() || *c == '_' => {
                let mut name = String::new();
                while let Some(c) = chars.peek() {
                    if c.is_ascii_alphanumeric() || *c == '_' {
                        name.push(*c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                out.push_str(&lookup(&name));
            }
            _ => out.push('$'),
        }
    }
    out
}

/// A resolved OS user to drop privileges to before exec.
#[derive(Clone)]
struct RunUser {
    name: String,
    uid: libc::uid_t,
    gid: libc::gid_t,
    home: String,
}

/// Resolve `name` via the passwd database.
fn lookup_user(name: &str) -> anyhow::Result<RunUser> {
    let cname = std::ffi::CString::new(name)?;
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0u8; 4096];
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    loop {
        let rc = unsafe {
            libc::getpwnam_r(
                cname.as_ptr(),
                &mut pwd,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut result,
            )
        };
        match rc {
            0 => break,
            libc::ERANGE => buf.resize(buf.len() * 2, 0),
            _ => anyhow::bail!(
                "getpwnam_r({name}): {}",
                std::io::Error::from_raw_os_error(rc)
            ),
        }
    }
    if result.is_null() {
        anyhow::bail!("unknown user '{name}'");
    }
    let home = unsafe { std::ffi::CStr::from_ptr(pwd.pw_dir) }
        .to_string_lossy()
        .into_owned();
    Ok(RunUser {
        name: name.to_string(),
        uid: pwd.pw_uid,
        gid: pwd.pw_gid,
        home,
    })
}

/// Make `command` run as `user`: set HOME/USER/LOGNAME and, when we are root,
/// drop supplementary groups, gid, and uid in the child before exec. When not
/// root, only allow a no-op switch to ourselves.
fn apply_run_user(command: &mut Command, user: &str) -> anyhow::Result<()> {
    let u = lookup_user(user)?;
    let euid = unsafe { libc::geteuid() };
    if euid != 0 && u.uid != euid {
        anyhow::bail!(
            "hook wants user '{}' (uid {}) but the service runs as uid {} (not root)",
            u.name,
            u.uid,
            euid
        );
    }
    command.env("HOME", &u.home);
    command.env("USER", &u.name);
    command.env("LOGNAME", &u.name);
    if euid == 0 {
        let cname = std::ffi::CString::new(u.name.as_str())?;
        let (uid, gid) = (u.uid, u.gid);
        // initgroups/setgid must precede setuid, so do all three ourselves in
        // pre_exec rather than via CommandExt::uid/gid.
        unsafe {
            command.pre_exec(move || {
                if libc::initgroups(cname.as_ptr(), gid as _) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::setgid(gid) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::setuid(uid) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    Ok(())
}

#[derive(Clone)]
pub struct Executor {
    tx: mpsc::Sender<Job>,
    cancels: Arc<DashMap<Uuid, Arc<Notify>>>,
    tracker: TaskTracker,
    shutdown_tx: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    semaphore: Arc<Semaphore>,
}

impl Executor {
    pub fn start(
        pool: sqlx::PgPool,
        logs_dir: PathBuf,
        artifacts_dir: PathBuf,
        max_concurrent: usize,
        checks: Arc<CheckRunsApi>,
    ) -> Self {
        let (tx, mut rx) = mpsc::channel::<Job>(1024);
        let cancels: Arc<DashMap<Uuid, Arc<Notify>>> = Arc::new(DashMap::new());
        let semaphore = Arc::new(Semaphore::new(max_concurrent));
        let tracker = TaskTracker::new();
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        // Per-hook serialization locks for `exclusive` hooks. Never shrinks,
        // but is bounded by the number of configured hooks.
        let locks: Arc<DashMap<String, Arc<tokio::sync::Mutex<()>>>> = Arc::new(DashMap::new());

        let cancels_disp = cancels.clone();
        let tracker_disp = tracker.clone();
        let semaphore_disp = semaphore.clone();
        tracker.spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => {
                        info!("executor dispatcher: shutdown received");
                        break;
                    }
                    maybe = rx.recv() => {
                        let Some(job) = maybe else { break; };
                        let pool = pool.clone();
                        let logs_dir = logs_dir.clone();
                        let artifacts_dir = artifacts_dir.clone();
                        let checks = checks.clone();
                        let cancels = cancels_disp.clone();
                        let semaphore = semaphore_disp.clone();
                        // The hook lock is taken before a concurrency permit so
                        // waiting exclusive runs don't starve other hooks.
                        let lock = job
                            .exclusive
                            .then(|| locks.entry(job.hook.clone()).or_default().clone());
                        tracker_disp.spawn(async move {
                            let _serial = match lock {
                                Some(m) => Some(m.lock_owned().await),
                                None => None,
                            };
                            // Errors only when closed by shutdown: drop the job,
                            // the DB drain marks it accordingly.
                            let Ok(permit) = semaphore.acquire_owned().await else { return; };
                            let _permit = permit;
                            run_job(job, pool, logs_dir, artifacts_dir, cancels, checks).await;
                        });
                    }
                }
            }
        });

        Executor {
            tx,
            cancels,
            tracker,
            shutdown_tx: Arc::new(Mutex::new(Some(shutdown_tx))),
            semaphore,
        }
    }

    pub async fn submit(&self, job: Job) -> anyhow::Result<()> {
        self.tx
            .send(job)
            .await
            .map_err(|_| anyhow::anyhow!("executor queue closed"))?;
        Ok(())
    }

    pub fn cancel(&self, run_id: Uuid) {
        if let Some(n) = self.cancels.get(&run_id) {
            n.notify_one();
        }
    }

    pub async fn shutdown(&self) {
        if let Some(tx) = self.shutdown_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        // Wake tasks still waiting for a permit (or an exclusive lock) so they
        // exit instead of starting new work.
        self.semaphore.close();
        for entry in self.cancels.iter() {
            entry.value().notify_one();
        }
        self.tracker.close();
        self.tracker.wait().await;
        info!("executor: all in-flight tasks finished");
    }
}

enum StepOutcome {
    Exited(std::process::ExitStatus),
    SpawnErr(std::io::Error),
    WaitErr(std::io::Error),
    Timeout,
    Cancelled,
}

async fn run_job(
    job: Job,
    pool: sqlx::PgPool,
    logs_dir: PathBuf,
    artifacts_dir: PathBuf,
    cancels: Arc<DashMap<Uuid, Arc<Notify>>>,
    checks: Arc<CheckRunsApi>,
) {
    let run_id = job.run_id;
    let cancel = Arc::new(Notify::new());
    cancels.insert(run_id, cancel.clone());

    let _ = tokio::fs::create_dir_all(&logs_dir).await;
    let log_path = logs_dir.join(format!("{run_id}.log"));

    match store::mark_running(&pool, run_id, &log_path.to_string_lossy()).await {
        Ok(true) => {}
        Ok(false) => {
            info!(%run_id, "run was cancelled before pickup, skipping");
            cancels.remove(&run_id);
            return;
        }
        Err(e) => {
            error!(%run_id, error=%e, "mark_running failed");
        }
    }
    if let Some(c) = &job.completion {
        if let Err(e) = checks
            .update(
                c.app_id,
                c.installation_id,
                &c.repo_full_name,
                c.check_run_id,
                RunStatus::Running,
                &c.check_name,
                "Run started",
            )
            .await
        {
            warn!(%run_id, error=%e, "github in_progress update failed");
        }
    }

    let log_file = match tokio::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&log_path)
        .await
    {
        Ok(f) => f,
        Err(e) => {
            error!(%run_id, error=%e, "cannot open log file");
            finalize(
                &pool,
                &checks,
                &job,
                run_id,
                RunStatus::Error,
                None,
                Some(&format!("log open: {e}")),
                "",
            )
            .await;
            cancels.remove(&run_id);
            return;
        }
    };
    let log_arc = Arc::new(tokio::sync::Mutex::new(log_file));

    // One deadline covers workspace setup + pre_command + the hook command.
    // A zero timeout means no deadline at all.
    let deadline = if job.timeout.is_zero() {
        None
    } else {
        Some(tokio::time::Instant::now() + job.timeout)
    };

    // Per-run artifact directory; the command may drop files there directly.
    let mut job = job;
    let run_artifacts_dir = artifacts_dir.join(run_id.to_string());
    if let Err(e) = std::fs::create_dir_all(&run_artifacts_dir) {
        warn!(%run_id, error=%e, "cannot create artifacts dir");
    } else {
        job.env.push((
            "HORIZON_ARTIFACTS_DIR".into(),
            run_artifacts_dir.display().to_string(),
        ));
    }

    // Per-run workspace, when configured: <dir>/<hook>-<run_id>.
    let mut workspace_dir: Option<PathBuf> = None;
    if let Some(ws) = &job.workspace {
        let dir = ws.dir.join(format!("{}-{}", job.hook, run_id));
        match prepare_workspace(&dir, job.user.as_deref()) {
            Ok(()) => {
                job.env
                    .push(("HORIZON_WORKSPACE".into(), dir.display().to_string()));
                workspace_dir = Some(dir);
            }
            Err(e) => {
                error!(%run_id, error=%e, "workspace setup failed");
                finalize(
                    &pool,
                    &checks,
                    &job,
                    run_id,
                    RunStatus::Error,
                    None,
                    Some(&format!("workspace: {e}")),
                    "",
                )
                .await;
                cancels.remove(&run_id);
                return;
            }
        }
    }

    let (status, exit_code, error_msg) = 'run: {
        // Workspace setup steps: clones, checkouts, pre_command. A failing
        // step aborts the run before the hook command starts.
        if let Some(ws) = &job.workspace {
            let steps = match workspace_steps(ws, &job.env) {
                Ok(s) => s,
                Err(e) => break 'run (RunStatus::Error, None, Some(format!("workspace: {e}"))),
            };
            for (label, mut cmd) in steps {
                if let Err(e) = configure_command(&mut cmd, &job, workspace_dir.as_deref()) {
                    break 'run (RunStatus::Error, None, Some(format!("{label}: {e}")));
                }
                log_note(&log_arc, &label).await;
                match run_step(cmd, None, &log_arc, &cancel, deadline).await {
                    StepOutcome::Exited(s) if s.success() => {}
                    StepOutcome::Exited(s) => {
                        break 'run (RunStatus::Error, s.code(), Some(format!("{label} failed")))
                    }
                    StepOutcome::SpawnErr(e) | StepOutcome::WaitErr(e) => {
                        break 'run (RunStatus::Error, None, Some(format!("{label}: {e}")))
                    }
                    StepOutcome::Timeout => {
                        break 'run (
                            RunStatus::Timeout,
                            None,
                            Some(format!("timeout during {label}")),
                        )
                    }
                    StepOutcome::Cancelled => {
                        break 'run (
                            RunStatus::Cancelled,
                            None,
                            Some("superseded or cancelled".to_string()),
                        )
                    }
                }
            }
        }

        // The hook command itself; the request body arrives on stdin.
        let mut command = Command::new(&job.command[0]);
        command.args(&job.command[1..]);
        if let Err(e) = configure_command(&mut command, &job, workspace_dir.as_deref()) {
            error!(%run_id, error=%e, "run user setup failed");
            break 'run (RunStatus::Error, None, Some(format!("run as user: {e}")));
        }
        match run_step(
            command,
            Some(job.stdin.clone()),
            &log_arc,
            &cancel,
            deadline,
        )
        .await
        {
            StepOutcome::Exited(s) => {
                let code = s.code();
                if s.success() {
                    (RunStatus::Success, code, None)
                } else {
                    (RunStatus::Failure, code, None)
                }
            }
            StepOutcome::SpawnErr(e) => (RunStatus::Error, None, Some(format!("spawn: {e}"))),
            StepOutcome::WaitErr(e) => (RunStatus::Error, None, Some(format!("wait: {e}"))),
            StepOutcome::Timeout => (
                RunStatus::Timeout,
                None,
                Some("command exceeded timeout".to_string()),
            ),
            StepOutcome::Cancelled => (
                RunStatus::Cancelled,
                None,
                Some("superseded or cancelled".to_string()),
            ),
        }
    };

    // Collect declared artifacts (any run status) before the workspace goes.
    if !job.artifacts.is_empty() {
        let base = workspace_dir
            .clone()
            .or_else(|| std::env::current_dir().ok());
        if let Some(base) = base {
            match collect_artifacts(&base, &job.artifacts, &run_artifacts_dir) {
                Ok(n) => log_note(&log_arc, &format!("collected {n} artifact file(s)")).await,
                Err(e) => {
                    warn!(%run_id, error=%e, "artifact collection failed");
                    log_note(&log_arc, &format!("artifact collection failed: {e}")).await;
                }
            }
        }
    }
    // Drop the artifacts dir when nothing ended up in it.
    let _ = std::fs::remove_dir(&run_artifacts_dir);

    let tail = read_tail(&log_path, 4096).await.unwrap_or_default();
    finalize(
        &pool,
        &checks,
        &job,
        run_id,
        status,
        exit_code,
        error_msg.as_deref(),
        &tail,
    )
    .await;

    // Cleanup after finalize so on_status callbacks can still read artifacts.
    if let (Some(ws), Some(dir)) = (&job.workspace, &workspace_dir) {
        if !ws.keep {
            if let Err(e) = tokio::fs::remove_dir_all(dir).await {
                warn!(%run_id, error=%e, "workspace cleanup failed");
            }
        }
    }
    cancels.remove(&run_id);
}

/// Common per-command setup: own process group (so cancel/timeout can kill the
/// whole tree), run user, environment, and the workspace working directory.
fn configure_command(
    command: &mut Command,
    job: &Job,
    workspace: Option<&Path>,
) -> anyhow::Result<()> {
    command.process_group(0);
    // User env first so hook-configured vars can still override HOME etc.
    if let Some(user) = &job.user {
        apply_run_user(command, user)?;
    }
    for (k, v) in &job.env {
        command.env(k, v);
    }
    if let Some(ws) = workspace {
        command.current_dir(ws);
    }
    Ok(())
}

/// Run one command to completion, teeing stdout/stderr into the run log.
/// `stdin_data` (the webhook body) is piped in when given, else stdin is null.
async fn run_step(
    mut command: Command,
    stdin_data: Option<Vec<u8>>,
    log: &Arc<tokio::sync::Mutex<tokio::fs::File>>,
    cancel: &Arc<Notify>,
    deadline: Option<tokio::time::Instant>,
) -> StepOutcome {
    command
        .stdin(if stdin_data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => return StepOutcome::SpawnErr(e),
    };

    let stdin_task = stdin_data.map(|data| {
        let mut stdin = child.stdin.take().expect("piped stdin");
        tokio::spawn(async move {
            let _ = stdin.write_all(&data).await;
        })
    });
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let log_clone = log.clone();
    let stdout_task = tokio::spawn(async move { tee(stdout, log_clone).await });
    let log_clone = log.clone();
    let stderr_task = tokio::spawn(async move { tee(stderr, log_clone).await });

    let timeout = async {
        match deadline {
            Some(d) => tokio::time::sleep_until(d).await,
            None => std::future::pending::<()>().await,
        }
    };
    let result = tokio::select! {
        r = child.wait() => match r {
            Ok(s) => StepOutcome::Exited(s),
            Err(e) => StepOutcome::WaitErr(e),
        },
        _ = timeout => StepOutcome::Timeout,
        _ = cancel.notified() => StepOutcome::Cancelled,
    };

    if matches!(result, StepOutcome::Timeout | StepOutcome::Cancelled) {
        kill_process_group(&child);
        let _ = child.kill().await;
        let _ = child.wait().await;
    }

    if let Some(t) = stdin_task {
        let _ = t.await;
    }
    let _ = stdout_task.await;
    let _ = stderr_task.await;
    result
}

/// Create the per-run workspace dir, owned by the run user so its processes
/// can write there (the service itself may be root).
fn prepare_workspace(dir: &Path, user: Option<&str>) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir).map_err(|e| anyhow::anyhow!("create {}: {e}", dir.display()))?;
    if let Some(name) = user {
        if unsafe { libc::geteuid() } == 0 {
            let u = lookup_user(name)?;
            use std::os::unix::ffi::OsStrExt;
            let cdir = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
            if unsafe { libc::chown(cdir.as_ptr(), u.uid, u.gid) } != 0 {
                anyhow::bail!(
                    "chown {}: {}",
                    dir.display(),
                    std::io::Error::last_os_error()
                );
            }
        }
    }
    Ok(())
}

/// Build the workspace setup commands: one clone (plus optional checkout) per
/// repo, then the pre_command. URLs and refs are `$VAR`-expanded from the run
/// environment. All commands run with the workspace as working directory.
fn workspace_steps(
    ws: &WorkspaceConfig,
    env: &[(String, String)],
) -> anyhow::Result<Vec<(String, Command)>> {
    let mut steps = Vec::new();
    for repo in &ws.repos {
        let url = expand_env(&repo.url, env);
        if url.is_empty() {
            anyhow::bail!("repo url '{}' expanded to empty", repo.url);
        }
        let dest = match &repo.path {
            Some(p) => p.clone(),
            None => repo_basename(&url)?,
        };
        let mut c = Command::new("git");
        c.args(["clone", "--", url.as_str(), dest.as_str()]);
        steps.push((format!("clone {} -> {dest}", redact_url(&url)), c));
        if let Some(r) = &repo.git_ref {
            let r = expand_env(r, env);
            if r.starts_with('-') {
                anyhow::bail!("ref '{r}' must not start with '-'");
            }
            // An unset/empty ref keeps the clone's default branch. Trailing
            // `--` forces <ref> to be a revision, and dwim still materializes
            // remote branches; SHAs/tags give a detached HEAD.
            if !r.is_empty() {
                let mut c = Command::new("git");
                c.args(["-C", dest.as_str(), "checkout", r.as_str(), "--"]);
                steps.push((format!("checkout {dest} @ {r}"), c));
            }
        }
    }
    if let Some(pre) = &ws.pre_command {
        let mut c = Command::new(&pre[0]);
        c.args(&pre[1..]);
        steps.push(("pre_command".to_string(), c));
    }
    Ok(steps)
}

/// Copy files under `base` whose base-relative path matches any of the glob
/// `patterns` into `dest`, preserving relative paths. Symlinks are skipped.
/// Returns the number of files copied.
fn collect_artifacts(base: &Path, patterns: &[String], dest: &Path) -> anyhow::Result<usize> {
    let compiled: Vec<glob::Pattern> = patterns
        .iter()
        .map(|p| glob::Pattern::new(p).map_err(|e| anyhow::anyhow!("bad pattern '{p}': {e}")))
        .collect::<Result<_, _>>()?;

    let mut copied = 0usize;
    let mut stack = vec![base.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            // Never descend into the destination itself.
            if path == dest {
                continue;
            }
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(path);
                continue;
            }
            let Ok(rel) = path.strip_prefix(base) else {
                continue;
            };
            if !compiled.iter().any(|p| p.matches_path(rel)) {
                continue;
            }
            let target = dest.join(rel);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| anyhow::anyhow!("create {}: {e}", parent.display()))?;
            }
            std::fs::copy(&path, &target).map_err(|e| {
                anyhow::anyhow!("copy {} -> {}: {e}", rel.display(), target.display())
            })?;
            copied += 1;
        }
    }
    Ok(copied)
}

/// Directory name for a clone URL: last path segment without `.git`.
fn repo_basename(url: &str) -> anyhow::Result<String> {
    let trimmed = url.trim_end_matches('/');
    let last = trimmed.rsplit(['/', ':']).next().unwrap_or("");
    let name = last.trim_end_matches(".git");
    if name.is_empty() {
        anyhow::bail!("cannot derive directory name from repo url '{url}'");
    }
    Ok(name.to_string())
}

/// Strip userinfo (`user:token@`) from a URL for logging.
fn redact_url(url: &str) -> String {
    match (url.find("://"), url.find('@')) {
        (Some(s), Some(a)) if a > s => format!("{}***@{}", &url[..s + 3], &url[a + 1..]),
        _ => url.to_string(),
    }
}

/// Write a horizon marker line into the run log.
async fn log_note(log: &Arc<tokio::sync::Mutex<tokio::fs::File>>, msg: &str) {
    let mut g = log.lock().await;
    let _ = g
        .write_all(format!(">>> horizon: {msg}\n").as_bytes())
        .await;
    let _ = g.flush().await;
}

/// SIGKILL the child's whole process group (it is its own group leader via
/// `process_group(0)`).
fn kill_process_group(child: &tokio::process::Child) {
    if let Some(pid) = child.id() {
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
}

async fn tee<R: tokio::io::AsyncRead + Unpin>(
    mut r: R,
    log: Arc<tokio::sync::Mutex<tokio::fs::File>>,
) {
    let mut buf = [0u8; 4096];
    loop {
        let n = match r.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        let mut g = log.lock().await;
        if g.write_all(&buf[..n]).await.is_err() {
            break;
        }
        let _ = g.flush().await;
    }
}

async fn read_tail(path: &Path, limit: usize) -> std::io::Result<String> {
    let meta = tokio::fs::metadata(path).await?;
    let len = meta.len();
    let mut file = tokio::fs::OpenOptions::new().read(true).open(path).await?;
    let start = if len > limit as u64 {
        len - limit as u64
    } else {
        0
    };
    file.seek(std::io::SeekFrom::Start(start)).await?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).await?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

async fn finalize(
    pool: &sqlx::PgPool,
    checks: &CheckRunsApi,
    job: &Job,
    run_id: Uuid,
    status: RunStatus,
    exit_code: Option<i32>,
    error: Option<&str>,
    log_tail: &str,
) {
    if let Err(e) = store::mark_finished(pool, run_id, status, exit_code, error).await {
        error!(%run_id, error=%e, "mark_finished failed");
    }
    if let Some(c) = &job.completion {
        let summary = build_summary(status, exit_code, error, log_tail);
        let title = format!("{}: {}", c.check_name, status.as_str());
        if let Err(e) = checks
            .update(
                c.app_id,
                c.installation_id,
                &c.repo_full_name,
                c.check_run_id,
                status,
                &title,
                &summary,
            )
            .await
        {
            warn!(%run_id, error=%e, "github completion update failed");
        }
    }
    if let Some(cb) = &job.on_status {
        fire_on_status(
            cb,
            &job.env,
            job.user.as_deref(),
            run_id,
            status,
            exit_code,
            error,
        )
        .await;
    }
    info!(%run_id, status=%status.as_str(), "run finalized");
}

async fn fire_on_status(
    cb: &OnStatusCallback,
    base_env: &[(String, String)],
    user: Option<&str>,
    run_id: Uuid,
    status: RunStatus,
    exit_code: Option<i32>,
    error_msg: Option<&str>,
) {
    let mut command = Command::new(&cb.command[0]);
    command.args(&cb.command[1..]);
    if let Some(user) = user {
        if let Err(e) = apply_run_user(&mut command, user) {
            warn!(%run_id, error=%e, "on_status run user setup failed");
            return;
        }
    }
    for (k, v) in base_env {
        command.env(k, v);
    }
    command.env("HORIZON_STATUS", status.as_str());
    if let Some(c) = exit_code {
        command.env("HORIZON_EXIT_CODE", c.to_string());
    }
    if let Some(e) = error_msg {
        command.env("HORIZON_ERROR", e);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            warn!(%run_id, error=%e, "on_status spawn failed");
            return;
        }
    };

    // A zero timeout means wait indefinitely.
    let waited = if cb.timeout.is_zero() {
        Ok(child.wait().await)
    } else {
        tokio::time::timeout(cb.timeout, child.wait()).await
    };
    match waited {
        Ok(Ok(s)) => {
            if !s.success() {
                warn!(%run_id, exit=?s.code(), "on_status callback exited non-zero");
            }
        }
        Ok(Err(e)) => warn!(%run_id, error=%e, "on_status wait failed"),
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            warn!(%run_id, "on_status callback timed out");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_user_resolves_root() {
        let u = lookup_user("root").unwrap();
        assert_eq!(u.uid, 0);
        assert!(!u.home.is_empty());
    }

    #[test]
    fn lookup_user_unknown_errors() {
        assert!(lookup_user("horizon-no-such-user").is_err());
    }

    #[test]
    fn expand_env_substitutes_known_and_drops_unknown() {
        let env = vec![
            ("BRANCH".to_string(), "feature/x".to_string()),
            ("GH_PAT".to_string(), "tok123".to_string()),
        ];
        assert_eq!(expand_env("$BRANCH", &env), "feature/x");
        assert_eq!(expand_env("${BRANCH}", &env), "feature/x");
        assert_eq!(
            expand_env("https://x:$GH_PAT@host/r.git", &env),
            "https://x:tok123@host/r.git"
        );
        assert_eq!(expand_env("$MISSING/tail", &env), "/tail");
        assert_eq!(expand_env("a$", &env), "a$");
        assert_eq!(expand_env("no vars", &env), "no vars");
    }

    #[test]
    fn repo_basename_from_urls() {
        assert_eq!(repo_basename("https://h/org/repo.git").unwrap(), "repo");
        assert_eq!(repo_basename("git@h:org/repo.git").unwrap(), "repo");
        assert_eq!(repo_basename("/srv/git/repo").unwrap(), "repo");
        assert_eq!(repo_basename("https://h/org/repo/").unwrap(), "repo");
        assert!(repo_basename("").is_err());
    }

    #[test]
    fn redact_url_strips_userinfo() {
        assert_eq!(
            redact_url("https://x:tok@h/org/repo.git"),
            "https://***@h/org/repo.git"
        );
        assert_eq!(
            redact_url("https://h/org/repo.git"),
            "https://h/org/repo.git"
        );
    }

    #[test]
    fn collect_artifacts_matches_globs_and_preserves_paths() {
        let base = std::env::temp_dir().join("horizon-artifacts-test-base");
        let dest = std::env::temp_dir().join("horizon-artifacts-test-dest");
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&dest);
        std::fs::create_dir_all(base.join("a/logs")).unwrap();
        std::fs::write(base.join("report.tar"), b"t").unwrap();
        std::fs::write(base.join("a/logs/x.log"), b"x").unwrap();
        std::fs::write(base.join("a/logs/y.txt"), b"y").unwrap();
        std::fs::write(base.join("skip.bin"), b"s").unwrap();

        let n = collect_artifacts(
            &base,
            &["*.tar".to_string(), "a/logs/**/*.log".to_string()],
            &dest,
        )
        .unwrap();
        assert_eq!(n, 2);
        assert!(dest.join("report.tar").exists());
        assert!(dest.join("a/logs/x.log").exists());
        assert!(!dest.join("a/logs/y.txt").exists());
        assert!(!dest.join("skip.bin").exists());

        assert!(collect_artifacts(&base, &["[".to_string()], &dest).is_err());

        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&dest);
    }

    #[test]
    fn non_root_cannot_switch_users() {
        if unsafe { libc::geteuid() } == 0 {
            return; // switching is legitimately allowed for root
        }
        let mut cmd = Command::new("true");
        let err = apply_run_user(&mut cmd, "root").unwrap_err();
        assert!(err.to_string().contains("not root"), "{err}");
    }
}

fn build_summary(
    status: RunStatus,
    exit_code: Option<i32>,
    error: Option<&str>,
    tail: &str,
) -> String {
    let mut s = String::new();
    s.push_str(&format!("**Status**: {}\n", status.as_str()));
    if let Some(c) = exit_code {
        s.push_str(&format!("**Exit code**: {}\n", c));
    }
    if let Some(e) = error {
        s.push_str(&format!("**Error**: {}\n", e));
    }
    if !tail.is_empty() {
        s.push_str("\n```\n");
        s.push_str(tail);
        if !tail.ends_with('\n') {
            s.push('\n');
        }
        s.push_str("```\n");
    }
    s
}
