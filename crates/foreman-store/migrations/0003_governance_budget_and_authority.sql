CREATE TABLE rate_limits (
    bucket TEXT PRIMARY KEY,
    remaining INTEGER NOT NULL,
    limit_total INTEGER NOT NULL,
    reset_at INTEGER NOT NULL,
    secondary_retry_at INTEGER,
    updated_at INTEGER NOT NULL
);

CREATE TABLE route_exhaustion (
    role TEXT NOT NULL,
    harness TEXT NOT NULL,
    route TEXT NOT NULL,
    reason TEXT NOT NULL,
    reset_at INTEGER,
    marked_at INTEGER NOT NULL,
    PRIMARY KEY (role, harness, route)
);

CREATE TABLE authority_grants (
    grant_id TEXT PRIMARY KEY,
    repo TEXT NOT NULL,
    scope TEXT NOT NULL,
    granted_by TEXT NOT NULL,
    expires_at INTEGER,
    revoked_at INTEGER,
    created_at INTEGER NOT NULL
);

CREATE INDEX idx_authority_grants_repo
    ON authority_grants (repo, revoked_at, expires_at);

CREATE TABLE approvals (
    approval_id TEXT PRIMARY KEY,
    repo TEXT NOT NULL,
    issue INTEGER,
    pr INTEGER,
    kind TEXT NOT NULL,
    decision TEXT NOT NULL,
    decided_by TEXT NOT NULL,
    commit_sha TEXT,
    created_at INTEGER NOT NULL
);

CREATE INDEX idx_approvals_repo_target
    ON approvals (repo, issue, pr);

CREATE TABLE alerts (
    fingerprint TEXT PRIMARY KEY,
    repo TEXT NOT NULL,
    lifecycle TEXT NOT NULL CHECK (lifecycle IN ('health', 'release')),
    kind TEXT NOT NULL CHECK (kind IN ('source', 'infrastructure', 'release')),
    commit_sha TEXT NOT NULL,
    checks_json TEXT NOT NULL,
    truncated INTEGER NOT NULL DEFAULT 0 CHECK (truncated IN (0, 1)),
    resolved_at INTEGER,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX idx_alerts_repo_lifecycle
    ON alerts (repo, lifecycle, resolved_at);
