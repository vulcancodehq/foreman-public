ALTER TABLE review_jobs ADD COLUMN corr_issue INTEGER;
ALTER TABLE review_jobs ADD COLUMN corr_attempt_id TEXT;
ALTER TABLE review_jobs ADD COLUMN corr_source TEXT;
ALTER TABLE review_jobs ADD COLUMN harness TEXT;
ALTER TABLE review_jobs ADD COLUMN model TEXT;
ALTER TABLE review_jobs ADD COLUMN effort TEXT;
ALTER TABLE review_jobs ADD COLUMN admitted_at_ms INTEGER;
ALTER TABLE review_jobs ADD COLUMN started_at_ms INTEGER;
ALTER TABLE review_jobs ADD COLUMN completed_at_ms INTEGER;
ALTER TABLE review_jobs ADD COLUMN duration_ms INTEGER;
ALTER TABLE review_jobs ADD COLUMN current_phase TEXT;
ALTER TABLE review_jobs ADD COLUMN phases_json TEXT;
ALTER TABLE review_jobs ADD COLUMN capture_status TEXT NOT NULL DEFAULT 'unavailable';
ALTER TABLE review_jobs ADD COLUMN transcript_bytes INTEGER;
ALTER TABLE review_jobs ADD COLUMN bytes_dropped INTEGER;

CREATE INDEX idx_review_jobs_admission_order
    ON review_jobs (COALESCE(admitted_at_ms, created_at * 1000) DESC, job_id DESC);
