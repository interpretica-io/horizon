# horizon

A small self-hosted **webhook runner**: it receives signed HTTP webhooks and runs
shell commands in response, streaming output to per-run logs and (for GitHub
Apps) reporting status back as Check Runs.

- **Plain hooks** — token- or HMAC-verified webhooks that run a command.
- **GitHub App hooks** — verify the webhook, create/update a Check Run, run a
  command with an installation token, and report `success`/`failure`/…
- **`hooks.d/`** — drop one JSON file per hook; reload with **SIGHUP** or the CLI,
  no restart.
- **CLI** — manage hooks, trigger reloads, inspect runs, control the service.

Requires **PostgreSQL**.

## Install

Horizon needs **PostgreSQL**, and — if you use GitHub App hooks — a **public
HTTPS** entry point (reverse proxy / tunnel) so GitHub can reach it. Pick one of
the variants below.

| Variant | Best for | Postgres | Binary |
|---|---|---|---|
| A. Docker Compose | most servers | bundled | prebuilt image (GHCR) |
| B. Ubuntu/Debian `.deb` | apt-managed hosts | recommended by pkg | packaged binary |
| C. From source | development | you provide | `cargo build` |

---

### Variant A — Docker Compose (recommended)

Pulls the prebuilt image and runs Horizon **+ PostgreSQL** together. No build,
no Rust toolchain.

**Prerequisites:** Docker Engine with the Compose plugin.

**1. Create a working directory and fetch the files:**

```bash
mkdir horizon && cd horizon
base=https://raw.githubusercontent.com/interpretica-io/horizon/main/deploy
curl -fsSLO $base/docker-compose.yml
curl -fsSLO $base/settings.json
mkdir -p hooks.d secrets
```

**2. Edit `settings.json`** — at minimum set a real `api_token`. Keep
`database_url` pointing at the bundled `postgres` service:

```json
"api_token": "$(openssl rand -hex 16)",
"database_url": "postgres://horizon:horizon@postgres:5432/horizon"
```

**3. Add hooks.** Drop one JSON fragment per hook into `hooks.d/` (see
[Configuration](#configuration)). For GitHub App hooks, also place the app's
private key in `secrets/` (mounted read-only at `/app/secrets`).

**4. Start:**

```bash
docker compose up -d
```

**5. Verify:**

```bash
docker compose ps
docker compose logs -f horizon
curl -H "Authorization: Bearer <api_token>" http://127.0.0.1:8080/api/runs
```

**Configuration knobs** (env vars read by `docker-compose.yml`):

| Var | Default | |
|---|---|---|
| `HORIZON_IMAGE` | `ghcr.io/interpretica-io/horizon:latest` | pin a version |
| `HORIZON_BIND` | `127.0.0.1:8080` | host bind for the API/webhooks |
| `POSTGRES_PASSWORD` | `horizon` | database password |
| `RUST_LOG` | `info` | log level |

**Manage:**

```bash
# reload hooks after editing hooks.d/ (no restart):
docker compose exec horizon horizon reload      # or: docker compose kill -s HUP horizon
# upgrade:
docker compose pull && docker compose up -d
```

---

### Variant B — Ubuntu / Debian package (`.deb`)

The native option: `apt` installs the binary, the systemd unit, the `horizon`
service user, and `/etc/horizon`, and pulls in PostgreSQL.

**1. Install the package** — download the `.deb` for your arch from the
[latest release](https://github.com/interpretica-io/horizon/releases/latest):

```bash
sudo apt install ./horizon_*.deb
```

`postgresql` is a recommended dependency, so apt installs it unless you opt out.

**2. Database — usually automatic.** When a local PostgreSQL is running, the
package creates the `horizon` role and database itself (idempotently). If
Postgres was installed in the same `apt` run and ended up configured *after*
Horizon, or lives on another host, create it manually:

```bash
sudo -u postgres psql -c "CREATE USER horizon PASSWORD 'horizon';"
sudo -u postgres psql -c "CREATE DATABASE horizon OWNER horizon;"
```

(For a remote database set `"database_url"` in `/etc/horizon/settings.json`.)

**3. Configure (usually nothing to do):** the install generated
`/etc/horizon/settings.json` with a random `api_token` and
`"run_user": "horizon"`. Everything else defaults sensibly; only set
`"database_url"` there if Postgres isn't local (see
[Configuration](#configuration)).

**4. Add a hook and start:**

```bash
sudo horizon hooks add deploy --command "deploy.sh" --no-reload
sudo systemctl start horizon
systemctl status horizon
```

The CLI defaults to `./settings.json` when it exists, falling back to
`/etc/horizon/settings.json` — so on a packaged install no `--config` is
needed.

**Manage:**

```bash
sudo systemctl reload horizon        # SIGHUP = reload hooks
horizon hooks ls
horizon runs ls
```

**Expose via nginx (optional):** one command writes the site config
(proxying `/hooks/` and `/api/` to the local Horizon), enables it, checks it
with `nginx -t`, and reloads nginx:

```bash
sudo horizon nginx horizon.example.com            # http
sudo horizon nginx horizon.example.com --https    # + certbot TLS
sudo horizon nginx horizon.example.com --no-api   # keep /api/ local-only
```

`--https` requires certbot (`sudo apt install certbot python3-certbot-nginx`).
A reference template also ships at `/usr/share/horizon/nginx-horizon.conf`.

**Upgrade:** `sudo apt install ./horizon_<newer>.deb` — config in
`/etc/horizon` is preserved.

**Other distros (no dpkg):** the install script does the same setup with a
static binary:

```bash
curl -fsSL https://raw.githubusercontent.com/interpretica-io/horizon/main/deploy/install.sh | sudo bash
```

---

### Variant C — From source

**With Docker** (builds the image locally, starts Postgres + Horizon):

```bash
git clone https://github.com/interpretica-io/horizon.git && cd horizon
docker compose up -d
```

**Native** (needs a Rust toolchain and a running PostgreSQL):

```bash
cargo build --release
export DATABASE_URL=postgres://horizon:horizon@127.0.0.1:5432/horizon
./target/release/horizon serve settings.json
```

## Configuration

`settings.json` holds global settings; hooks live as fragments in `hooks.d/`.
Every field has a default, so a minimal file (what a packaged install
generates) is just:

```json
{
  "api_token": "generated-at-install",
  "run_user": "horizon"
}
```

The full set, with defaults:

```json
{
  "listen": "127.0.0.1:8080",
  "database_url": "postgres://horizon:horizon@127.0.0.1:5432/horizon",
  "logs_dir": "./logs",
  "api_token": null,
  "run_user": null,
  "executor": { "max_concurrent": 4 },
  "hooks_dir": "hooks.d"
}
```

Relative `hooks_dir` resolves against the settings file's directory; relative
`logs_dir` against the working directory (the systemd unit runs in
`/var/lib/horizon`, so logs land in `/var/lib/horizon/logs`).

Each `hooks.d/*.json` file is one hook object or an array of them, loaded in
filename order. `env` injects static environment variables; `env_from_body` maps
request-body JSON fields (dotted paths) into environment variables:

```json
{
  "type": "plain",
  "name": "deploy",
  "path": "/hooks/deploy",
  "token": "change-me",
  "command": ["sh", "-c", "deploy.sh $HORIZON_BRANCH"],
  "env": { "DEPLOY_ENV": "staging" },
  "env_from_body": { "HORIZON_BRANCH": "branch", "HORIZON_PR": "pull_request.number" }
}
```

The command receives the raw request body on **stdin** and `HORIZON_*` env vars
(`HORIZON_RUN_ID`, `HORIZON_HOOK`, plus repo/sha/ref/token for GitHub hooks).

**Run user.** When the service runs as **root**, each hook command can drop to
an unprivileged OS user: set `"user": "..."` on the hook, or the global
`"run_user": "..."` in `settings.json` as the default for hooks that don't set
their own. The child gets that user's uid/gid/supplementary groups and
`HOME`/`USER`/`LOGNAME`. The `.deb` runs the service as root with
`"run_user": "horizon"`, so nothing runs as root unless a hook explicitly says
`"user": "root"`. If the service is *not* root, a hook naming any other user
fails at run time (naming the service's own user is a no-op).

**Exclusive runs.** With `"exclusive": true` on a hook, its runs are
serialized: a newly triggered run stays `queued` until the previous one
finishes, then starts. Runs of different hooks are unaffected (the global
`executor.max_concurrent` still applies). A queued exclusive run can be
dropped with `horizon runs stop <id>` before it ever starts.

**Workspaces (CI-style runs).** A hook with a `workspace` block gets a fresh
`<dir>/<hook>-<run-id>` directory for every run, so parallel runs are fully
isolated (bounded only by `executor.max_concurrent`). Before the hook command
runs, Horizon clones the configured repos into it, checks out the requested
refs, and runs the optional `pre_command`. The command then executes with the
workspace as its working directory and `HORIZON_WORKSPACE` in the environment;
afterwards the directory is deleted (`"keep": true` preserves it, e.g. for
debugging). All setup output lands in the run log; the hook's `timeout_secs`
covers setup plus command (`0` disables the timeout entirely); a failing
setup step fails the run.

```json
{
  "type": "plain",
  "name": "ci",
  "path": "/hooks/ci",
  "token": "...",
  "user": "ci",
  "env": { "GH_PAT": "ghp_..." },
  "env_from_body": { "BRANCH": "branch" },
  "workspace": {
    "dir": "/var/lib/horizon/workspaces",
    "repos": [
      { "url": "https://x:$GH_PAT@github.com/org/app.git", "ref": "$BRANCH" },
      { "url": "https://github.com/org/deps.git", "path": "deps", "ref": "v2.1" }
    ],
    "pre_command": ["sh", "-c", "./app/scripts/setup.sh"]
  },
  "command": ["sh", "-c", "cd app && ./scripts/test.sh"],
  "timeout_secs": 1800
}
```

**Artifacts.** `"artifacts"` on a hook lists glob patterns (relative to the
run's working directory — the workspace for workspace hooks) of files to keep
after the run, whatever its status:

```json
"artifacts": ["bflat-ts/te_logs.tar", "bflat-ts/meson-logs/**"]
```

Matches are copied to `<artifacts_dir>/<run-id>/…` (settings `artifacts_dir`,
default `./artifacts`) before the workspace is deleted, preserving relative
paths. The command can also drop files directly into `$HORIZON_ARTIFACTS_DIR`.
Retrieve them later:

```bash
horizon runs artifacts <run-id>                       # list
horizon runs artifacts <run-id> out/report.tar -o r.tar   # download
```

Nothing is pruned automatically — clean `<artifacts_dir>` per your own policy.

`url` and `ref` support `$VAR` / `${VAR}` expansion from the run environment:
branches can come from the request body (`env_from_body`, as above — trigger
with `curl -d '{"branch":"feature/x"}'`), from `HORIZON_REF` on GitHub App
hooks, and tokens from the hook's static `env`. An unset or empty `ref` keeps
the clone's default branch. `path` defaults to the repo basename. Workspace
hooks are configured via JSON fragments (`horizon hooks add --from-file`).

**Authentication.** Every plain hook must set at least one of:

- `"token": "..."` — the caller sends `Authorization: Bearer <token>`. Simplest;
  no signing. Best for scripts and CI.
- `"secret": "..."` — the caller HMAC-SHA256-signs the body and sends it in
  `X-Hub-Signature-256` (GitHub-style). Use for GitHub or when the body must be
  tamper-proof.

Set both to require both. Requests that fail get `401`. (GitHub App hooks always
use `webhook_secret`.)

GitHub App integration (permissions, events, Check Runs) is set up the same way
with `"type": "github_app"` — see `hooks.d/horizon-ci.json` for a full example.

## CLI

`horizon` is both the server (`serve`) and a control CLI. API commands read the
URL and token from `settings.json` (override with `--url` / `--config` / env
`HORIZON_URL`, `HORIZON_TOKEN`).

```bash
# hooks
horizon hooks ls                     # list hooks with their URLs
horizon hooks ls --url https://horizon.example.com   # show public URLs
horizon hooks validate               # dry-run the merged config

# add a simple plain hook — prints the URL and a generated bearer token:
horizon hooks add deploy --command "deploy.sh"
#   -> url: http://127.0.0.1:8080/hooks/deploy
#      token: <generated>   (call with: Authorization: Bearer <token>)
#   --token <T>       set the token explicitly
#   --secret <S>      use HMAC signing instead of a token (GitHub-style)
#   --user <U>        run the command as this OS user (needs root service)
#   --exclusive       serialize runs: a new run waits for the previous one
#   --path /hooks/x   --timeout 600
#   --env KEY=VALUE   --env-from-body HORIZON_BRANCH=branch
#   --url https://horizon.example.com   (print the public URL)
# for anything more complex, write the JSON and:
horizon hooks add --from-file ./hook.json

# then call it:
curl -X POST -H "Authorization: Bearer <token>" -d '{"branch":"main"}' \
  http://127.0.0.1:8080/hooks/deploy

horizon hooks rm deploy              # remove fragment + reload
horizon reload                       # POST /api/reload (re-read hooks.d)

# runs
horizon runs ls --limit 20
horizon runs show <run-id>
horizon runs logs <run-id> --tail 4096
horizon runs stop <run-id>           # cancel a queued / kill a running run
horizon runs artifacts <run-id> [PATH] [-o FILE]   # list / download artifacts

# service
horizon up | down | status           # docker compose, or --systemd
```

## HTTP API

Under `/api` (Bearer `api_token`):

| Method | Path | |
|---|---|---|
| GET  | `/api/runs?limit=N`         | recent runs |
| GET  | `/api/runs/:id`             | one run |
| GET  | `/api/runs/:id/logs?tail=N` | log tail (bytes) |
| POST | `/api/runs/:id/stop`        | cancel a queued / kill a running run |
| GET  | `/api/runs/:id/artifacts`   | list run artifacts |
| GET  | `/api/runs/:id/artifacts/<path>` | download one artifact |
| POST | `/api/reload`               | reload hooks |

Webhooks are served at each hook's configured `path` (POST only).
