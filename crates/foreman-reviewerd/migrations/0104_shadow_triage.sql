CREATE TABLE review_shadow_triage (
    repo TEXT NOT NULL,
    pr_number INTEGER NOT NULL,
    head_sha TEXT NOT NULL,
    merge_base_sha TEXT NOT NULL,
    policy_version INTEGER NOT NULL,
    job_id TEXT NOT NULL,
    scope TEXT NOT NULL,
    live_strategy TEXT NOT NULL,
    shadow_tier TEXT NOT NULL,
    recommended_arm TEXT NOT NULL,
    risk_floors_json TEXT NOT NULL,
    changed_files_count INTEGER NOT NULL,
    changed_lines INTEGER NOT NULL,
    changed_crates_count INTEGER NOT NULL,
    docs_only INTEGER NOT NULL,
    paths_truncated INTEGER NOT NULL,
    human_complexity_label TEXT,
    recorded_at INTEGER NOT NULL,
    PRIMARY KEY (repo, pr_number, head_sha, merge_base_sha, policy_version)
);

CREATE INDEX idx_review_shadow_triage_pr
    ON review_shadow_triage (repo, pr_number, recorded_at);
