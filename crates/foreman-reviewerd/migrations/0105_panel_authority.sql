CREATE TABLE review_panel_heads (
    repo TEXT NOT NULL,
    pr_number INTEGER NOT NULL,
    head_sha TEXT NOT NULL,
    merge_base_sha TEXT NOT NULL,
    policy_rev TEXT NOT NULL,
    required_tracks_json TEXT NOT NULL,
    mode_policy_json TEXT NOT NULL,
    evidence_after INTEGER NOT NULL DEFAULT 0,
    state_rev INTEGER NOT NULL DEFAULT 1,
    check_run_id INTEGER,
    aggregate_state TEXT NOT NULL,
    published_state TEXT,
    published_at INTEGER,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (repo, pr_number, head_sha, merge_base_sha)
);

CREATE INDEX idx_review_panel_heads_pr
    ON review_panel_heads (repo, pr_number, updated_at);
CREATE INDEX idx_review_panel_heads_unreconciled
    ON review_panel_heads (repo, pr_number)
    WHERE published_state IS NULL OR published_state != aggregate_state;
