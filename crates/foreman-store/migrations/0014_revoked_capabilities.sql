CREATE TABLE revoked_capabilities (
    cap_id TEXT PRIMARY KEY,
    exp_unix INTEGER NOT NULL
);

INSERT INTO revoked_capabilities (cap_id, exp_unix)
SELECT cap_id, exp_unix FROM pending_revocations;
