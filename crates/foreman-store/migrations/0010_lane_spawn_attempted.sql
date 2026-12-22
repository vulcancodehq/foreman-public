-- 1 once foremand may have begun creating the lane's process. Existing rows default to 1, so a
-- lane left `starting` by an older daemon is still charged when restart recovery settles it.
ALTER TABLE lanes ADD COLUMN spawn_attempted INTEGER NOT NULL DEFAULT 1
    CHECK (spawn_attempted IN (0, 1));
