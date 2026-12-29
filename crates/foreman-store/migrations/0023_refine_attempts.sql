CREATE TABLE refine_attempts (
    attempt_id TEXT NOT NULL PRIMARY KEY,
    repo TEXT NOT NULL,
    issue INTEGER NOT NULL,
    body_revision TEXT,
    started_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER NOT NULL,
    outcome TEXT NOT NULL,
    failure_code TEXT,
    preview_ms INTEGER NOT NULL,
    apply_ms INTEGER,
    total_ms INTEGER NOT NULL,
    dry_run INTEGER NOT NULL CHECK (dry_run IN (0, 1)),
    gap_count INTEGER NOT NULL,
    warning_count INTEGER NOT NULL
);
CREATE INDEX idx_refine_attempts_repo_started ON refine_attempts (repo, started_at_ms);
CREATE INDEX idx_refine_attempts_started ON refine_attempts (started_at_ms, attempt_id);
