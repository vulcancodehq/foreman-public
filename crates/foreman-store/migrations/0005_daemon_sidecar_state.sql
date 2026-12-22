CREATE TABLE pr_files (
    repo TEXT NOT NULL,
    pr_number INTEGER NOT NULL,
    head_sha TEXT NOT NULL,
    files_json TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (repo, pr_number),
    FOREIGN KEY (repo) REFERENCES repos(repo) ON DELETE CASCADE
);

CREATE TABLE pr_attention_timestamps (
    repo TEXT NOT NULL,
    pr_number INTEGER NOT NULL,
    first_seen_at INTEGER NOT NULL,
    last_auto_merge INTEGER NOT NULL CHECK (last_auto_merge IN (0, 1)),
    disabled_at INTEGER,
    PRIMARY KEY (repo, pr_number),
    FOREIGN KEY (repo) REFERENCES repos(repo) ON DELETE CASCADE
);

CREATE TABLE main_health_commits (
    repo TEXT NOT NULL,
    position INTEGER NOT NULL,
    oid TEXT NOT NULL,
    checks_json TEXT NOT NULL,
    PRIMARY KEY (repo, position),
    UNIQUE (repo, oid),
    FOREIGN KEY (repo) REFERENCES repos(repo) ON DELETE CASCADE
);

CREATE TABLE pending_revocations (
    cap_id TEXT PRIMARY KEY,
    exp_unix INTEGER NOT NULL
);
