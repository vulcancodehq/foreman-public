CREATE TABLE authority_state (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    revision INTEGER NOT NULL DEFAULT 1 CHECK (revision >= 1),
    updated_at TEXT NOT NULL
);

CREATE TABLE authority_roles (
    repo TEXT PRIMARY KEY,
    role TEXT NOT NULL CHECK (role IN ('routine', 'autonomous')),
    actor TEXT NOT NULL,
    expires_at INTEGER,
    retry_cap INTEGER CHECK (retry_cap IS NULL OR retry_cap >= 1),
    updated_at TEXT NOT NULL
);

CREATE TABLE findings (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    repo TEXT NOT NULL,
    issue INTEGER CHECK (issue IS NULL OR issue > 0),
    category TEXT NOT NULL DEFAULT 'general',
    message TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE UNIQUE INDEX idx_findings_repo_issue_message
    ON findings (repo, COALESCE(issue, 0), message);

CREATE INDEX idx_findings_repo_created
    ON findings (repo, created_at);

CREATE TABLE measure_tickets (
    ticket_id TEXT PRIMARY KEY,
    repo TEXT NOT NULL,
    pr INTEGER CHECK (pr IS NULL OR pr > 0),
    issue INTEGER CHECK (issue IS NULL OR issue > 0),
    head_sha TEXT NOT NULL,
    status TEXT NOT NULL,
    claimed_by TEXT,
    payload_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX idx_measure_tickets_repo_status
    ON measure_tickets (repo, status);
