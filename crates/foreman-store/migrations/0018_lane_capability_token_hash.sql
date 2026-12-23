ALTER TABLE lanes ADD COLUMN token_sha256 TEXT;
ALTER TABLE lanes ADD COLUMN token_exp_unix INTEGER;
CREATE INDEX idx_lanes_capability_token ON lanes (capability_id) WHERE token_sha256 IS NOT NULL;
