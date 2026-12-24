ALTER TABLE lanes ADD COLUMN role TEXT;
ALTER TABLE lanes ADD COLUMN next_generation INTEGER NOT NULL DEFAULT 1;
ALTER TABLE lanes ADD COLUMN last_start_failure_stage TEXT;
ALTER TABLE departing_lane_processes ADD COLUMN generation INTEGER;

CREATE TABLE lane_generations (
    attempt_id TEXT NOT NULL REFERENCES lanes(attempt_id),
    generation INTEGER NOT NULL,
    role TEXT,
    route TEXT NOT NULL,
    account TEXT NOT NULL,
    harness TEXT,
    model TEXT,
    effort TEXT,
    pid INTEGER,
    start_time_ns INTEGER,
    started_at_ms INTEGER NOT NULL,
    ended_at_ms INTEGER,
    duration_ms INTEGER,
    provision_ms INTEGER,
    spawn_ms INTEGER,
    first_observed_pr_ms INTEGER,
    outcome TEXT,
    exit_code TEXT,
    exit_cause TEXT,
    rounds_reported INTEGER,
    followups_count INTEGER,
    capture_status TEXT NOT NULL DEFAULT 'unavailable',
    bytes_captured INTEGER,
    bytes_dropped INTEGER,
    PRIMARY KEY (attempt_id, generation)
);
CREATE INDEX idx_lane_generations_started
    ON lane_generations (started_at_ms, attempt_id, generation);
