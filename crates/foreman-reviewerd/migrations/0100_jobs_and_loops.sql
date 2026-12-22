
CREATE TABLE IF NOT EXISTS review_loops (
    loop_id TEXT PRIMARY KEY,
    repo TEXT NOT NULL,
    pr_number INTEGER NOT NULL,
    base_ref_name TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_review_loops_repo_pr
    ON review_loops (repo, pr_number, updated_at DESC);

CREATE TABLE IF NOT EXISTS review_jobs (
    job_id TEXT PRIMARY KEY,
    loop_id TEXT NOT NULL REFERENCES review_loops(loop_id) ON DELETE CASCADE,
    repo TEXT NOT NULL,
    pr_number INTEGER NOT NULL,
    kind TEXT NOT NULL,
    scope TEXT NOT NULL,
    round INTEGER NOT NULL,
    state TEXT NOT NULL,
    head_sha TEXT NOT NULL,
    base_sha TEXT NOT NULL,
    base_ref_name TEXT NOT NULL,
    merge_base_sha TEXT NOT NULL,
    verdict TEXT,
    summary TEXT,
    review_url TEXT,
    check_run_id INTEGER,
    error_code TEXT,
    error_message TEXT,
    payload_json TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    completed_at INTEGER
);
CREATE INDEX IF NOT EXISTS idx_review_jobs_repo_pr_state
    ON review_jobs (repo, pr_number, state);
CREATE INDEX IF NOT EXISTS idx_review_jobs_loop_round
    ON review_jobs (loop_id, round);
CREATE UNIQUE INDEX IF NOT EXISTS idx_review_jobs_one_active_per_pr
    ON review_jobs (repo, pr_number)
    WHERE state IN ('queued', 'running');
CREATE UNIQUE INDEX IF NOT EXISTS idx_review_jobs_unique_review_round
    ON review_jobs (loop_id, round)
    WHERE kind = 'review';

CREATE TABLE IF NOT EXISTS review_rounds (
    loop_id TEXT NOT NULL REFERENCES review_loops(loop_id) ON DELETE CASCADE,
    round INTEGER NOT NULL,
    job_id TEXT NOT NULL REFERENCES review_jobs(job_id) ON DELETE CASCADE,
    head_sha TEXT NOT NULL,
    base_sha TEXT NOT NULL,
    base_ref_name TEXT NOT NULL,
    merge_base_sha TEXT NOT NULL,
    verdict TEXT NOT NULL,
    findings_json TEXT NOT NULL,
    review_url TEXT,
    session_id TEXT,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (loop_id, round)
);

CREATE TABLE IF NOT EXISTS review_discussions (
    discussion_id TEXT PRIMARY KEY,
    loop_id TEXT NOT NULL REFERENCES review_loops(loop_id) ON DELETE CASCADE,
    round INTEGER NOT NULL,
    finding_id TEXT NOT NULL,
    exchange_index INTEGER NOT NULL,
    actor TEXT NOT NULL,
    body TEXT NOT NULL,
    disposition TEXT,
    created_at INTEGER NOT NULL,
    UNIQUE (loop_id, round, finding_id, exchange_index)
);
CREATE INDEX IF NOT EXISTS idx_review_discussions_lookup
    ON review_discussions (loop_id, round, finding_id, exchange_index);

CREATE TABLE IF NOT EXISTS performance_decisions (
    repo TEXT NOT NULL,
    pr_number INTEGER NOT NULL,
    head_sha TEXT NOT NULL,
    declaration_identity TEXT NOT NULL,
    block_digest TEXT NOT NULL,
    verdict TEXT NOT NULL,
    issues_json TEXT NOT NULL,
    decided_at INTEGER NOT NULL,
    recorded_at INTEGER NOT NULL,
    PRIMARY KEY (repo, pr_number, head_sha, declaration_identity, block_digest)
);
