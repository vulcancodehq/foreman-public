CREATE TABLE measure_pr_decisions (
    repo TEXT NOT NULL,
    pr INTEGER NOT NULL CHECK (pr > 0),
    head_sha TEXT NOT NULL,
    declaration_identity TEXT NOT NULL,
    verdict TEXT NOT NULL CHECK (
        verdict IN ('passed', 'failed', 'blocked', 'inconclusive', 'staged', 'none')
    ),
    decision_digest TEXT NOT NULL,
    decision_json TEXT NOT NULL,
    check_run_id INTEGER CHECK (check_run_id IS NULL OR check_run_id > 0),
    external_id TEXT,
    conclusion TEXT CHECK (conclusion IN ('success', 'failure', 'action_required')),
    decided_at INTEGER NOT NULL,
    PRIMARY KEY (repo, pr, head_sha, declaration_identity)
);

CREATE INDEX idx_measure_pr_decisions_repo_pr
    ON measure_pr_decisions (repo, pr, decided_at DESC);
