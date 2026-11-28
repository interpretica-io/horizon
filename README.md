<p align="center">
  <img src=".github/assets/banner.jpg" alt="horizon" width="100%">
</p>

<p align="center">
  <a href="https://github.com/interpretica-io/horizon/releases/latest"><img src="https://img.shields.io/github/v/release/interpretica-io/horizon?sort=semver&display_name=tag" alt="Latest release"></a>
  <img src="https://img.shields.io/badge/rust-2021-orange?logo=rust" alt="Rust 2021">
  <a href="LICENSE"><img src="https://img.shields.io/github/license/interpretica-io/horizon" alt="License"></a>
</p>

horizon is a self-hosted webhook runner. It checks the signature on an
incoming HTTP webhook, runs the shell command you set up for that hook and
streams the output into a log for the run. For a GitHub App hook it also
reports the result back to GitHub as a Check Run.

- Plain hooks: a bearer token or an HMAC signature authorizes the call, then
  the command runs.
- GitHub App hooks: horizon verifies the webhook, creates a Check Run, runs the
  command with an installation token and sets the Check Run's conclusion
  (`success`, `failure` and so on) when it finishes.
- `hooks.d/`: one JSON file per hook. Send SIGHUP or run `horizon reload` to
  pick up changes; there's no restart.
- The `horizon` CLI manages hooks, reloads them, inspects runs and controls the
  service.

## Install

horizon needs PostgreSQL. If you use GitHub App hooks, GitHub also has to
reach it over public HTTPS, so put a reverse proxy or a tunnel in front.

| Variant | Best for | Postgres | Binary |
|---|---|---|---|
| A. Docker Compose | most servers | bundled | prebuilt image (GHCR) |
| B. Ubuntu/Debian `.deb` | apt-managed hosts | recommended by pkg | packaged binary |
| C. From source | development | you provide | `cargo build` |

---

### Variant A: Docker Compose (recommended)

This pulls the prebuilt image and runs horizon together with PostgreSQL. You
don't build anything and don't need a Rust toolchain; Docker Engine with the
Compose plugin is enough.

**1. Create a working directory and fetch the files:**

```bash
mkdir horizon && cd horizon
base=https://raw.githubusercontent.com/interpretica-io/horizon/main/deploy
curl -fsSLO $base/docker-compose.yml
curl -fsSLO $base/settings.json
mkdir -p hooks.d secrets
```

**2. Edit `settings.json`.** At minimum, set a real `api_token`. Leave
`database_url` pointing at the bundled `postgres` service:

```json
"api_token": "$(openssl rand -hex 16)",
"database_url": "postgres://horizon:horizon@postgres:5432/horizon"
```

**3. Add hooks.** Put one JSON fragment per hook into `hooks.d/` (see
[Configuration](#configuration)). For GitHub App hooks, also copy the app's
private key into `secrets/`; the container mounts it read-only at
`/app/secrets`.

**4. Start:**

```bash
docker compose up -d
```

**5. Check that it runs:**

```bash
docker compose ps
docker compose logs -f horizon
curl -H "Authorization: Bearer <api_token>" http://127.0.0.1:8080/api/runs
```

`docker-compose.yml` reads these environment variables:

| Var | Default | |
|---|---|---|
| `HORIZON_IMAGE` | `ghcr.io/interpretica-io/horizon:latest` | pin a version |
| `HORIZON_BIND` | `127.0.0.1:8080` | host bind for the API/webhooks |
| `POSTGRES_PASSWORD` | `horizon` | database password |
| `RUST_LOG` | `info` | log level |

Day-to-day commands:

```bash
# reload hooks after editing hooks.d/ (no restart):
docker compose exec horizon horizon reload      # or: docker compose kill -s HUP horizon
# upgrade:
docker compose pull && docker compose up -d
```

---

### Variant B: Ubuntu / Debian package (`.deb`)

`apt` installs the binary, the systemd unit, the `horizon` service user and
`/etc/horizon`, and pulls in PostgreSQL.

**1. Install the package.** Download the `.deb` for your architecture from the
[latest release](https://github.com/interpretica-io/horizon/releases/latest):

```bash
sudo apt install ./horizon_*.deb
```

`postgresql` is a recommended dependency, so apt installs it unless you opt out.

**2. Database.** If a local PostgreSQL is running, the package creates the
`horizon` role and database itself, and running it twice is safe. You have to
create them by hand when Postgres lives on another host, or when apt installed
Postgres in the same run but configured it after horizon:

```bash
sudo -u postgres psql -c "CREATE USER horizon PASSWORD 'horizon';"
sudo -u postgres psql -c "CREATE DATABASE horizon OWNER horizon;"
```

For a remote database, set `"database_url"` in `/etc/horizon/settings.json`.

**3. Configure.** Usually there's nothing to do: the install wrote
`/etc/horizon/settings.json` with a random `api_token` and
`"run_user": "horizon"`, and the other settings have working defaults. Set
`"database_url"` only if Postgres isn't local (see
[Configuration](#configuration)).

**4. Add a hook and start:**

```bash
sudo horizon hooks add deploy --command "deploy.sh" --no-reload
sudo systemctl start horizon
systemctl status horizon
```

The CLI reads `./settings.json` if it exists and falls back to
`/etc/horizon/settings.json`, so a packaged install needs no `--config`.

Day-to-day commands:

```bash
sudo systemctl reload horizon        # SIGHUP = reload hooks
horizon hooks ls
horizon runs ls
```

**Expose it through nginx (optional).** `horizon nginx` writes a site config
that proxies `/hooks/` and `/api/` to the local horizon, enables it, checks it
with `nginx -t` and reloads nginx:

```bash
sudo horizon nginx horizon.example.com            # http
sudo horizon nginx horizon.example.com --https    # + certbot TLS
sudo horizon nginx horizon.example.com --no-api   # keep /api/ local-only
```

`--https` needs certbot (`sudo apt install certbot python3-certbot-nginx`).
The package also ships a reference template at
`/usr/share/horizon/nginx-horizon.conf`.

**Upgrade** with `sudo apt install ./horizon_<newer>.deb`; it keeps your config
in `/etc/horizon`.

**Other distros (no dpkg).** The install script does the same setup with a
static binary:

```bash
curl -fsSL https://raw.githubusercontent.com/interpretica-io/horizon/main/deploy/install.sh | sudo bash
```

---

### Variant C: From source

With Docker, this builds the image locally and starts Postgres and horizon:

```bash
git clone https://github.com/interpretica-io/horizon.git && cd horizon
docker compose up -d
```

Natively, you need a Rust toolchain and a running PostgreSQL:

```bash
cargo build --release
export DATABASE_URL=postgres://horizon:horizon@127.0.0.1:5432/horizon
./target/release/horizon serve settings.json
```

## Configuration

`settings.json` holds the global settings, and hooks live as fragments in
`hooks.d/`. Every field has a default, so the minimal file (the one a packaged
install generates) is just:

```json
{
  "api_token": "generated-at-install",
  "run_user": "horizon"
}
```

All fields with their defaults:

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

A relative `hooks_dir` resolves against the directory of the settings file; a
relative `logs_dir` resolves against the working directory. The systemd unit
runs in `/var/lib/horizon`, so its logs end up in `/var/lib/horizon/logs`.

Each `hooks.d/*.json` file holds one hook object or an array of them, and
horizon loads the files in filename order. `env` sets static environment
variables; `env_from_body` copies fields of the JSON request body (dotted
paths) into environment variables:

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

The command gets the raw request body on stdin and `HORIZON_*` variables in
its environment: `HORIZON_RUN_ID` and `HORIZON_HOOK` always, plus the repo,
sha, ref and token for GitHub hooks.

### Run user

When the service runs as root, each hook command can drop to an unprivileged
OS user. Set `"user": "..."` on the hook, or set the global `"run_user"` in
`settings.json` as the default for hooks without their own. The child gets
that user's uid, gid and supplementary groups, plus `HOME`, `USER` and
`LOGNAME`. The `.deb` runs the service as root with `"run_user": "horizon"`,
so nothing runs as root unless a hook asks for `"user": "root"` explicitly. A
service that isn't root fails any run whose hook names another user; naming
the service's own user changes nothing.

### Exclusive runs

`"exclusive": true` serializes the runs of one hook. A new run stays `queued`
until the previous one finishes. Other hooks aren't affected, though the
global `executor.max_concurrent` still applies. `horizon runs stop <id>` drops
a queued exclusive run before it starts.

### Workspaces (CI-style runs)

A hook with a `workspace` block gets a fresh `<dir>/<hook>-<run-id>` directory
for every run, so parallel runs don't share files; only
`executor.max_concurrent` limits them. Before the command starts, horizon
clones the configured repos into the workspace, checks out the requested refs
and runs the optional `pre_command`. The command then runs inside the
workspace with `HORIZON_WORKSPACE` set. Afterwards horizon deletes the
directory unless the block says `"keep": true`, which helps with debugging.

Setup output goes to the run log, and a failing setup step fails the run.
The hook's `timeout_secs` covers setup and command together; `0` turns the
timeout off.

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

`url` and `ref` expand `$VAR` and `${VAR}` from the run environment. A branch
can come from the request body through `env_from_body`, as above (trigger it
with `curl -d '{"branch":"feature/x"}'`), or from `HORIZON_REF` on GitHub App
hooks; a token can come from the hook's static `env`. An unset or empty `ref`
leaves the clone on its default branch, and `path` defaults to the repo's
basename. You configure workspace hooks as JSON fragments
(`horizon hooks add --from-file`).

### Artifacts

`"artifacts"` on a hook lists glob patterns of files to keep after the run,
whatever its status. The patterns are relative to the run's working directory,
which for a workspace hook is the workspace:

```json
"artifacts": ["bflat-ts/te_logs.tar", "bflat-ts/meson-logs/**"]
```

horizon copies the matches to `<artifacts_dir>/<run-id>/…` before it deletes
the workspace, and keeps their relative paths. `artifacts_dir` is a setting
and defaults to `./artifacts`. The command can also write files straight into
`$HORIZON_ARTIFACTS_DIR`. To get them later:

```bash
horizon runs artifacts <run-id>                       # list
horizon runs artifacts <run-id> out/report.tar -o r.tar   # download
```

horizon never prunes artifacts, so clean `<artifacts_dir>` yourself.

### Authentication

Every plain hook sets `token`, `secret` or both:

- With `"token": "..."` the caller sends `Authorization: Bearer <token>`. It's
  the simplest option and needs no signing, which suits scripts and CI.
- With `"secret": "..."` the caller signs the body with HMAC-SHA256 and sends
  the signature in `X-Hub-Signature-256`, the way GitHub does. Use it for
  GitHub, or whenever nobody should be able to alter the body on the way.

With both set, a request needs both. A request that fails the check gets
`401`. GitHub App hooks always use `webhook_secret`.

You set up a GitHub App hook (permissions, events, Check Runs) the same way,
with `"type": "github_app"`; `hooks.d/horizon-ci.json` is a full example.

## CLI

`horizon` is both the server (`serve`) and the control CLI. API commands read
the URL and token from `settings.json`; `--url`, `--config` and the
`HORIZON_URL` and `HORIZON_TOKEN` variables override them.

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

Everything under `/api` takes the `api_token` as a bearer token:

| Method | Path | |
|---|---|---|
| GET  | `/api/runs?limit=N`         | recent runs |
| GET  | `/api/runs/:id`             | one run |
| GET  | `/api/runs/:id/logs?tail=N` | log tail (bytes) |
| POST | `/api/runs/:id/stop`        | cancel a queued / kill a running run |
| GET  | `/api/runs/:id/artifacts`   | list run artifacts |
| GET  | `/api/runs/:id/artifacts/<path>` | download one artifact |
| POST | `/api/reload`               | reload hooks |

Each hook's webhook listens on its configured `path` and accepts POST only.
