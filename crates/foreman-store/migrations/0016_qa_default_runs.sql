CREATE TABLE qa_default_runs (
    repo TEXT NOT NULL,
    pr INTEGER NOT NULL,
    commit_sha TEXT NOT NULL,
    policy_digest TEXT NOT NULL,
    verdict TEXT NOT NULL CHECK (verdict IN ('passed', 'failed', 'blocked', 'inconclusive')),
    scenario TEXT,
    detail TEXT,
    scenarios_json TEXT NOT NULL DEFAULT '[]',
    recorded_at INTEGER NOT NULL,
    PRIMARY KEY (repo, pr, commit_sha, policy_digest)
);
