CREATE TABLE coordinator_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
) STRICT;

CREATE TABLE pending_work (
    work_key TEXT PRIMARY KEY,
    issue INTEGER NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('active', 'verified', 'done', 'failed')),
    payload_json TEXT NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;

CREATE TABLE job_reservations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL CHECK (kind IN ('judge', 'lane')),
    issue INTEGER NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('reserved', 'running', 'released')),
    baseline_attempt INTEGER NOT NULL,
    attempt_id TEXT,
    review_allowance INTEGER NOT NULL,
    process_json TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;

CREATE UNIQUE INDEX one_open_job_per_kind ON job_reservations (kind) WHERE state <> 'released';

CREATE TABLE budgets (
    scope TEXT NOT NULL,
    kind TEXT NOT NULL,
    used INTEGER NOT NULL,
    PRIMARY KEY (scope, kind)
) STRICT;

CREATE TABLE handoffs (
    pr INTEGER NOT NULL,
    head_sha TEXT NOT NULL,
    issue INTEGER NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('ready_for_founder', 'held', 'invalidated')),
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (pr, head_sha)
) STRICT;

CREATE TABLE delivery_ledger (
    source_id TEXT NOT NULL,
    occurrence TEXT NOT NULL,
    channel TEXT NOT NULL,
    alert_json TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('pending', 'sending', 'delivered', 'uncertain')),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (source_id, occurrence, channel)
) STRICT;
