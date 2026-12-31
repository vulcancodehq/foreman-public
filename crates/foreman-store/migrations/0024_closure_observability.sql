CREATE TABLE closure_reviews (
    review_id TEXT NOT NULL PRIMARY KEY,
    repo TEXT NOT NULL,
    source_issue INTEGER NOT NULL,
    source_kind TEXT NOT NULL CHECK (source_kind IN ('epic', 'goal')),
    reviewed_leaves INTEGER NOT NULL,
    has_rfc INTEGER NOT NULL CHECK (has_rfc IN (0, 1)),
    product_gaps INTEGER NOT NULL,
    production_items INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL
);
CREATE INDEX idx_closure_reviews_created ON closure_reviews (created_at_ms DESC, review_id DESC);

CREATE TABLE closure_followups (
    repo TEXT NOT NULL,
    source_issue INTEGER NOT NULL,
    followup_issue INTEGER NOT NULL,
    wave INTEGER NOT NULL,
    resolution TEXT NOT NULL CHECK (resolution IN ('created', 'reused')),
    gap_kind TEXT NOT NULL,
    leaked_stage TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (repo, source_issue, followup_issue)
);
CREATE INDEX idx_closure_followups_created
    ON closure_followups (created_at_ms DESC, repo DESC, source_issue DESC, followup_issue DESC);
