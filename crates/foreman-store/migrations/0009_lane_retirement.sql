ALTER TABLE lanes ADD COLUMN retirement TEXT
    CHECK (retirement IN ('closed', 'without_process'));

-- Lanes a launch rolled back before this column existed are recognised once, here. Every launch
-- and resume binds `capability_id` before it spawns and nothing clears it, so a NULL capability
-- proves no process was ever created; the prefixes are the launch failures raised before that
-- bind. `spawn_failed:` is also written after a process was created, so those lanes stay `closed`.
UPDATE lanes
SET retirement = CASE
    WHEN capability_id IS NULL
        AND (exit_cause GLOB 'capability_mint_failed:*'
            OR exit_cause GLOB 'workspace_provision_failed:*')
    THEN 'without_process'
    ELSE 'closed'
END
WHERE state = 'retired';
