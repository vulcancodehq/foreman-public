CREATE TABLE repos (
    repo TEXT PRIMARY KEY,
    checkout_path TEXT,
    default_branch TEXT NOT NULL,
    default_sha TEXT,
    config_yaml TEXT,
    config_sha TEXT,
    release_source_json TEXT,
    etag_issues TEXT,
    etag_pulls TEXT,
    last_sync_at INTEGER
);

CREATE TABLE issues (
    repo TEXT NOT NULL,
    number INTEGER NOT NULL,
    state TEXT NOT NULL,
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    labels_json TEXT NOT NULL,
    milestone TEXT,
    issue_type TEXT,
    foreman_block_json TEXT,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (repo, number),
    FOREIGN KEY (repo) REFERENCES repos(repo) ON DELETE CASCADE
);

CREATE TABLE issue_relations (
    repo TEXT NOT NULL,
    parent_or_blocked INTEGER NOT NULL,
    child_or_blocker INTEGER NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('sub_issue', 'blocked_by')),
    PRIMARY KEY (repo, parent_or_blocked, child_or_blocker, kind),
    FOREIGN KEY (repo) REFERENCES repos(repo) ON DELETE CASCADE
);

CREATE INDEX idx_issue_relations_forward
    ON issue_relations (repo, kind, parent_or_blocked, child_or_blocker);

CREATE INDEX idx_issue_relations_reverse
    ON issue_relations (repo, kind, child_or_blocker, parent_or_blocked);

CREATE TABLE pulls (
    repo TEXT NOT NULL,
    number INTEGER NOT NULL,
    head_sha TEXT NOT NULL,
    base_sha TEXT NOT NULL,
    merge_base_sha TEXT,
    branch TEXT NOT NULL,
    state TEXT NOT NULL,
    draft INTEGER NOT NULL CHECK (draft IN (0, 1)),
    auto_merge INTEGER NOT NULL CHECK (auto_merge IN (0, 1)),
    mergeable_local TEXT NOT NULL DEFAULT 'unknown' CHECK (mergeable_local IN ('unknown', 'clean', 'conflicting')),
    conflicting_files_json TEXT,
    checks_json TEXT NOT NULL DEFAULT '[]',
    reviews_json TEXT NOT NULL DEFAULT '[]',
    closing_issues_json TEXT NOT NULL DEFAULT '[]',
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (repo, number),
    FOREIGN KEY (repo) REFERENCES repos(repo) ON DELETE CASCADE
);

CREATE INDEX idx_pulls_repo_state
    ON pulls (repo, state);
