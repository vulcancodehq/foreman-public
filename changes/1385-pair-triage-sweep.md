# refactor(pair)!: delete triage and the shadow sweep

## What changed

Pair no longer has triage or the shadow sweep. Foreman no longer has `foreman sweep` and no longer schedules sweeps. The status `sweep` field is always `null`, and `lanes --json` no longer includes sweep records. Pair configs that contain `triage`, `split_threshold`, `sweep_model` or `sweep_effort`, and `.github/foreman.yml` files that declare `sweep`, still load, and those keys are ignored.

## Why

Triage was off in every configuration and called an external API when it was on. The shadow sweep was never configured and filed nothing. Together they carried about 7,000 lines.
