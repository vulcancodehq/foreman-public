CREATE INDEX idx_lanes_launch_failures
    ON lanes (retirement, ended_at DESC, attempt_id DESC, repo, issue, exit_cause)
    WHERE state = 'retired';

CREATE INDEX idx_lanes_repo_launch_failures
    ON lanes (repo, retirement, ended_at DESC, attempt_id DESC, issue, exit_cause)
    WHERE state = 'retired';

CREATE INDEX idx_lanes_repo_state_started
    ON lanes (repo, state, started_at DESC, attempt_id DESC, ended_at);

CREATE INDEX idx_lanes_state_started
    ON lanes (state, started_at ASC, attempt_id ASC);
