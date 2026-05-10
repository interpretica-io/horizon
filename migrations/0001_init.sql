CREATE TABLE deliveries (
    delivery_id   TEXT PRIMARY KEY,
    hook_name     TEXT NOT NULL,
    event         TEXT,
    received_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE runs (
    id                UUID PRIMARY KEY,
    hook_name         TEXT NOT NULL,
    status            TEXT NOT NULL,
    delivery_id       TEXT REFERENCES deliveries(delivery_id) ON DELETE SET NULL,
    repo_full_name    TEXT,
    head_sha          TEXT,
    git_ref           TEXT,
    event             TEXT,
    installation_id   BIGINT,
    check_run_id      BIGINT,
    log_path          TEXT,
    exit_code         INT,
    error             TEXT,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    started_at        TIMESTAMPTZ,
    finished_at       TIMESTAMPTZ
);

CREATE INDEX runs_active_per_ref_idx
    ON runs (repo_full_name, git_ref)
    WHERE status IN ('queued', 'running');

CREATE INDEX runs_created_at_idx ON runs (created_at DESC);
CREATE INDEX runs_hook_name_idx  ON runs (hook_name);

CREATE TABLE installation_tokens (
    installation_id   BIGINT PRIMARY KEY,
    token             TEXT NOT NULL,
    expires_at        TIMESTAMPTZ NOT NULL,
    updated_at        TIMESTAMPTZ NOT NULL DEFAULT now()
);
