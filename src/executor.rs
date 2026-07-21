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
    pub completion: Option<GithubCompletion>,
    pub on_status: Option<OnStatusCallback>,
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
                            run_job(job, pool, logs_dir, cancels, checks).await;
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

enum Outcome {
    Exited(std::io::Result<std::process::ExitStatus>),
    Timeout,
    Cancelled,
}

async fn run_job(
    job: Job,
    pool: sqlx::PgPool,
    logs_dir: PathBuf,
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

    let mut command = Command::new(&job.command[0]);
    command.args(&job.command[1..]);
    // Own process group, so cancel/timeout can kill the whole tree — killing
    // just the direct child leaves grandchildren running and holding the
    // stdout/stderr pipes open.
    command.process_group(0);
    // User env first so hook-configured vars can still override HOME etc.
    if let Some(user) = &job.user {
        if let Err(e) = apply_run_user(&mut command, user) {
            error!(%run_id, error=%e, "run user setup failed");
            finalize(
                &pool,
                &checks,
                &job,
                run_id,
                RunStatus::Error,
                None,
                Some(&format!("run as user: {e}")),
                "",
            )
            .await;
            cancels.remove(&run_id);
            return;
        }
    }
    for (k, v) in &job.env {
        command.env(k, v);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            error!(%run_id, error=%e, "spawn failed");
            finalize(
                &pool,
                &checks,
                &job,
                run_id,
                RunStatus::Error,
                None,
                Some(&format!("spawn: {e}")),
                "",
            )
            .await;
            cancels.remove(&run_id);
            return;
        }
    };

    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdin_payload = job.stdin.clone();
    let stdin_task = tokio::spawn(async move {
        let _ = stdin.write_all(&stdin_payload).await;
    });

    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let log_clone = log_arc.clone();
    let stdout_task = tokio::spawn(async move { tee(stdout, log_clone).await });
    let log_clone = log_arc.clone();
    let stderr_task = tokio::spawn(async move { tee(stderr, log_clone).await });

    let result = tokio::select! {
        r = child.wait() => Outcome::Exited(r),
        _ = tokio::time::sleep(job.timeout) => Outcome::Timeout,
        _ = cancel.notified() => Outcome::Cancelled,
    };

    if !matches!(result, Outcome::Exited(_)) {
        kill_process_group(&child);
        let _ = child.kill().await;
        let _ = child.wait().await;
    }

    let _ = stdin_task.await;
    let _ = stdout_task.await;
    let _ = stderr_task.await;

    let (status, exit_code, error_msg) = match result {
        Outcome::Exited(Ok(s)) => {
            let code = s.code();
            if s.success() {
                (RunStatus::Success, code, None)
            } else {
                (RunStatus::Failure, code, None)
            }
        }
        Outcome::Exited(Err(e)) => (RunStatus::Error, None, Some(format!("wait: {e}"))),
        Outcome::Timeout => (
            RunStatus::Timeout,
            None,
            Some("command exceeded timeout".to_string()),
        ),
        Outcome::Cancelled => (
            RunStatus::Cancelled,
            None,
            Some("superseded or cancelled".to_string()),
        ),
    };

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
    cancels.remove(&run_id);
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

    match tokio::time::timeout(cb.timeout, child.wait()).await {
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
