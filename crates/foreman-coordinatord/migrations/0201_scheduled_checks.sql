CREATE TABLE check_poll_cursor (
    repo TEXT PRIMARY KEY,
    anchor_issue INTEGER,
    anchor_status TEXT NOT NULL CHECK (anchor_status IN ('active', 'suspended')),
    suspended_reason TEXT,
    suspended_at INTEGER,
    last_error_at INTEGER,
    watermark_updated_at TEXT,
    last_poll_at INTEGER NOT NULL,
    last_full_scan_at INTEGER
) STRICT;

CREATE TABLE seen_check_comments (
    comment_id INTEGER PRIMARY KEY,
    updated_at TEXT NOT NULL,
    content_sha256 TEXT NOT NULL,
    disposition TEXT NOT NULL CHECK (disposition IN
        ('admitted', 'cancelled', 'result_seen', 'duplicate_ignored', 'edit_ignored', 'anomaly'))
) STRICT;

CREATE TABLE scheduled_checks (
    repo TEXT NOT NULL,
    check_id TEXT NOT NULL,
    intake_source TEXT NOT NULL DEFAULT 'observations_comment',
    anchor_issue INTEGER NOT NULL,
    schedule_comment_id INTEGER NOT NULL,
    target_issue INTEGER,
    signed_marker TEXT NOT NULL,
    schedule_digest TEXT NOT NULL,
    not_before INTEGER NOT NULL,
    deadline INTEGER NOT NULL,
    spec_json TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('pending', 'completed', 'cancelled')),
    verdict TEXT CHECK (verdict IN ('passed', 'failed', 'expired', 'inconclusive')),
    result_json TEXT,
    anchor_delivery_state TEXT NOT NULL DEFAULT 'pending' CHECK (anchor_delivery_state IN
        ('pending', 'sending', 'delivered', 'uncertain', 'failed', 'skipped')),
    anchor_comment_id INTEGER,
    target_delivery_state TEXT NOT NULL CHECK (target_delivery_state IN
        ('pending', 'sending', 'delivered', 'uncertain', 'failed', 'skipped')),
    target_comment_id INTEGER,
    delivery_attempted_at INTEGER,
    last_error TEXT,
    evaluated_at INTEGER,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (repo, check_id),
    CHECK ((state = 'completed') <= (verdict IS NOT NULL AND result_json IS NOT NULL))
) STRICT;

CREATE TABLE check_cancellations (
    repo TEXT NOT NULL,
    check_id TEXT NOT NULL,
    comment_id INTEGER NOT NULL,
    recorded_at INTEGER NOT NULL,
    PRIMARY KEY (repo, check_id)
) STRICT;

CREATE TRIGGER check_cancellations_are_permanent
BEFORE DELETE ON check_cancellations
BEGIN
    SELECT RAISE(ABORT, 'a cancellation is permanent');
END;

CREATE TABLE check_anomalies (
    comment_id INTEGER NOT NULL,
    check_id TEXT,
    reason TEXT NOT NULL,
    recorded_at INTEGER NOT NULL,
    PRIMARY KEY (comment_id, reason)
) STRICT;
