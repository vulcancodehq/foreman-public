ALTER TABLE review_loops ADD COLUMN reviewer_id TEXT NOT NULL DEFAULT 'primary';
ALTER TABLE review_jobs ADD COLUMN reviewer_id TEXT NOT NULL DEFAULT 'primary';

DROP INDEX idx_review_jobs_one_active_per_pr;
CREATE UNIQUE INDEX idx_review_jobs_one_active_per_track
    ON review_jobs (repo, pr_number, reviewer_id)
    WHERE state IN ('queued', 'running');
CREATE INDEX idx_review_jobs_track
    ON review_jobs (repo, pr_number, reviewer_id);
CREATE INDEX idx_review_jobs_track_head
    ON review_jobs (repo, pr_number, reviewer_id, head_sha);
CREATE INDEX idx_review_rounds_job_id ON review_rounds (job_id);
CREATE INDEX idx_review_jobs_pending_replies
    ON review_jobs (repo, pr_number)
    WHERE state NOT IN ('queued', 'running')
      AND CASE WHEN json_valid(payload_json) THEN json_type(payload_json, '$.pending_replies[0]') END IS NOT NULL;
