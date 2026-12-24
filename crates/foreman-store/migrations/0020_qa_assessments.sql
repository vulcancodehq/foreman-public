CREATE TABLE qa_assessments (
    assessment_id TEXT PRIMARY KEY,
    request_task_id TEXT,
    repo TEXT NOT NULL,
    pr INTEGER,
    head_sha TEXT NOT NULL,
    base_sha TEXT,
    target_kind TEXT NOT NULL,
    corr_issue INTEGER,
    corr_attempt_id TEXT,
    status TEXT NOT NULL,
    screens_total INTEGER NOT NULL DEFAULT 0,
    screens_passed INTEGER NOT NULL DEFAULT 0,
    screens_failed INTEGER NOT NULL DEFAULT 0,
    vision_invoked INTEGER NOT NULL DEFAULT 0,
    harness TEXT,
    model TEXT,
    effort TEXT,
    started_at_ms INTEGER NOT NULL,
    ended_at_ms INTEGER,
    duration_ms INTEGER,
    phases_json TEXT,
    capture_status TEXT NOT NULL DEFAULT 'unavailable',
    transcript_bytes INTEGER,
    bytes_dropped INTEGER,
    error_code TEXT
);
CREATE INDEX idx_qa_assessments_started
    ON qa_assessments (started_at_ms, assessment_id);

CREATE TABLE qa_assessment_screens (
    assessment_id TEXT NOT NULL REFERENCES qa_assessments(assessment_id) ON DELETE CASCADE,
    screen_index INTEGER NOT NULL,
    scenario_id TEXT NOT NULL,
    review_id TEXT,
    run_name TEXT,
    viewport_key TEXT,
    status TEXT NOT NULL,
    failing_phase TEXT,
    verdict TEXT,
    vision_invoked INTEGER NOT NULL DEFAULT 0 CHECK (vision_invoked IN (0, 1)),
    linked_run_id TEXT,
    error_code TEXT,
    PRIMARY KEY (assessment_id, screen_index)
);
CREATE INDEX idx_qa_assessment_screens_scenario
    ON qa_assessment_screens (scenario_id, assessment_id);
