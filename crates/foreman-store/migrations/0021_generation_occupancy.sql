ALTER TABLE lane_generations ADD COLUMN peak_input_tokens INTEGER;
ALTER TABLE lane_generations ADD COLUMN context_window_tokens INTEGER;
ALTER TABLE lane_generations ADD COLUMN auto_compact_tokens INTEGER;
ALTER TABLE lane_generations ADD COLUMN compaction_count INTEGER;
ALTER TABLE lane_generations ADD COLUMN uncached_input_tokens INTEGER;
ALTER TABLE lane_generations ADD COLUMN cached_input_tokens INTEGER;
ALTER TABLE lane_generations ADD COLUMN cache_creation_input_tokens INTEGER;
ALTER TABLE lane_generations ADD COLUMN output_tokens INTEGER;
