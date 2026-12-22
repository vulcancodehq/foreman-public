ALTER TABLE lanes ADD COLUMN role_harness TEXT CHECK (role_harness IN ('claude', 'codex', 'agy'));
ALTER TABLE lanes ADD COLUMN role_model TEXT;
ALTER TABLE lanes ADD COLUMN role_effort TEXT;
