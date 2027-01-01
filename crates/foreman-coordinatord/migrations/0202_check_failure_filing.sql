ALTER TABLE scheduled_checks ADD COLUMN confirm_pending_since INTEGER;

CREATE TABLE check_filing_intents (
    repo TEXT NOT NULL,
    check_id TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN
        ('pending', 'sending', 'filed', 'linked', 'failed', 'uncertain', 'filing_uncertain',
         'skipped')),
    issue INTEGER,
    attempts INTEGER NOT NULL DEFAULT 0,
    attempted_at INTEGER,
    last_error TEXT,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (repo, check_id),
    CHECK ((state IN ('filed', 'linked')) = (issue IS NOT NULL))
) STRICT;
