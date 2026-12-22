CREATE TABLE lanes (
    attempt_id TEXT PRIMARY KEY,
    repo TEXT NOT NULL,
    issue INTEGER NOT NULL,
    attempt_num INTEGER NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('starting', 'running', 'parked_armed', 'resuming', 'exited', 'merged', 'retired')),
    route TEXT NOT NULL,
    account TEXT NOT NULL CHECK (account IN ('primary', 'routed')),
    pid INTEGER,
    start_time_ns INTEGER,
    thread_id TEXT,
    workspace_path TEXT,
    port_base INTEGER,
    capability_id TEXT,
    pr_number INTEGER,
    exit_cause TEXT,
    started_at INTEGER NOT NULL,
    ended_at INTEGER,
    FOREIGN KEY (repo) REFERENCES repos(repo) ON DELETE CASCADE
);

CREATE INDEX idx_lanes_repo_state
    ON lanes (repo, state);

CREATE INDEX idx_lanes_repo_issue
    ON lanes (repo, issue);

CREATE TABLE events (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    repo TEXT NOT NULL,
    event_type TEXT NOT NULL,
    issue INTEGER,
    pr INTEGER,
    payload_json TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE INDEX idx_events_repo_seq
    ON events (repo, seq);

CREATE INDEX idx_events_created_at
    ON events (created_at);

CREATE TABLE notices (
    notice_id TEXT PRIMARY KEY,
    repo TEXT NOT NULL,
    kind TEXT NOT NULL,
    message TEXT NOT NULL,
    issue INTEGER,
    pr INTEGER,
    acknowledged INTEGER NOT NULL DEFAULT 0 CHECK (acknowledged IN (0, 1)),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX idx_notices_repo_ack
    ON notices (repo, acknowledged, created_at);

CREATE TABLE webhook_deliveries (
    delivery_id TEXT PRIMARY KEY,
    repo TEXT,
    event_name TEXT NOT NULL,
    received_at INTEGER NOT NULL
);

CREATE INDEX idx_webhook_deliveries_received_at
    ON webhook_deliveries (received_at);
