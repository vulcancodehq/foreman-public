CREATE TABLE qa_baselines (
    repo TEXT NOT NULL,
    base_sha TEXT NOT NULL,
    scenario_id TEXT NOT NULL,
    viewport_key TEXT NOT NULL,
    dep_manifest_hash TEXT NOT NULL,
    recipe_revision TEXT NOT NULL,
    screenshot_sha256 TEXT NOT NULL,
    artifacts_dir TEXT NOT NULL,
    measurements_json TEXT NOT NULL DEFAULT '{}',
    created_at INTEGER NOT NULL,
    PRIMARY KEY (repo, base_sha, scenario_id, viewport_key, dep_manifest_hash, recipe_revision)
);

CREATE INDEX idx_qa_baselines_lookup
    ON qa_baselines (repo, scenario_id, dep_manifest_hash);

CREATE TABLE qa_runs (
    run_id TEXT PRIMARY KEY,
    repo TEXT NOT NULL,
    pr INTEGER NOT NULL,
    head_sha TEXT NOT NULL,
    base_sha TEXT NOT NULL,
    review_id TEXT NOT NULL,
    stable_id TEXT NOT NULL,
    run_name TEXT NOT NULL,
    viewport_key TEXT NOT NULL,
    dep_manifest_hash TEXT NOT NULL,
    recipe_revision TEXT NOT NULL,
    actual_screenshot_sha256 TEXT NOT NULL,
    reference_screenshot_sha256 TEXT,
    stage TEXT NOT NULL CHECK (
        stage IN ('capture', 'diff', 'assess', 'publish', 'gate', 'done', 'failed', 'blocked')
    ),
    verdict TEXT CHECK (
        verdict IN ('passed', 'failed', 'blocked', 'inconclusive', 'delegated')
    ),
    reused_from_run TEXT,
    baseline_hit INTEGER NOT NULL DEFAULT 0 CHECK (baseline_hit IN (0, 1)),
    evidence_commit TEXT,
    evidence_files_json TEXT,
    review_id_gh INTEGER,
    review_url TEXT,
    gate_check_run_id INTEGER,
    findings_json TEXT NOT NULL DEFAULT '[]',
    result_json TEXT,
    started_at INTEGER NOT NULL,
    ended_at INTEGER
);

CREATE INDEX idx_qa_runs_pr_head
    ON qa_runs (repo, pr, head_sha);

CREATE UNIQUE INDEX idx_qa_runs_repo_pr_head_review_run
    ON qa_runs (repo, pr, head_sha, review_id, run_name);

CREATE INDEX idx_qa_runs_pass_reuse
    ON qa_runs (
        repo,
        stable_id,
        base_sha,
        viewport_key,
        dep_manifest_hash,
        recipe_revision,
        actual_screenshot_sha256
    );

CREATE TABLE qa_obligations (
    repo TEXT NOT NULL,
    pr INTEGER NOT NULL,
    head_sha TEXT NOT NULL,
    review_id TEXT NOT NULL,
    base_sha TEXT NOT NULL,
    classification TEXT NOT NULL CHECK (classification IN ('ui', 'non-ui', 'unknown')),
    policy_digest TEXT NOT NULL,
    override_json TEXT,
    delegation_json TEXT,
    attestation_check_id INTEGER,
    status TEXT NOT NULL CHECK (
        status IN ('pending', 'assessed', 'published', 'approved', 'changes_requested', 'waived')
    ),
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (repo, pr, head_sha, review_id)
);

CREATE TABLE pr_checks (
    repo TEXT NOT NULL,
    pr INTEGER NOT NULL,
    head_sha TEXT NOT NULL,
    name TEXT NOT NULL,
    round INTEGER NOT NULL,
    attempt INTEGER NOT NULL,
    run_id TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('running', 'finished', 'interrupted', 'refused')),
    conclusion TEXT CHECK (conclusion IN ('success', 'failure', 'timed_out')),
    verified INTEGER NOT NULL DEFAULT 0 CHECK (verified IN (0, 1)),
    config_commit TEXT NOT NULL,
    config_digest TEXT NOT NULL,
    dep_manifest_hash TEXT,
    check_run_id INTEGER,
    pub_status TEXT NOT NULL CHECK (pub_status IN ('none', 'pending', 'in_progress', 'completed')),
    reasons_json TEXT NOT NULL DEFAULT '[]',
    result_json TEXT,
    started_at INTEGER NOT NULL,
    ended_at INTEGER,
    PRIMARY KEY (repo, pr, head_sha)
);

CREATE INDEX idx_pr_checks_repo_state
    ON pr_checks (repo, state);

CREATE TABLE measure_decisions (
    repo TEXT NOT NULL,
    pr INTEGER NOT NULL,
    head_sha TEXT NOT NULL,
    declaration_identity TEXT NOT NULL,
    verdict TEXT NOT NULL CHECK (
        verdict IN ('passed', 'failed', 'blocked', 'inconclusive', 'staged', 'none')
    ),
    decision_digest TEXT NOT NULL,
    decision_json TEXT NOT NULL,
    check_run_id INTEGER,
    external_id TEXT,
    conclusion TEXT CHECK (conclusion IN ('success', 'failure', 'action_required')),
    decided_at INTEGER NOT NULL,
    PRIMARY KEY (repo, pr, head_sha, declaration_identity)
);
