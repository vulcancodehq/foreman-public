# docs(rfcs): add RFC for scheduled observation checks v1.1

## What changed

Added the verified RFC `docs/rfcs/2027-01-02-scheduled-checks-v1-1.md` and indexed it under `## RFCs` in `docs/README.md`.

## Why

Records the settled Scheduled Observation Checks v1.1 specification before filing the downstream implementation Epic and leaves, covering deterministic human-readable Markdown rendering, backwards-compatible string-token and sample provenance extensions, opt-in per-issue observation lifecycle with clean cutover, and optional open-weights informational edge summaries.

## Decisions

- Adopted per-issue observation storage (`observations:` in `.github/foreman.yml`, mutually exclusive with `observations_issue`) with two non-reserved labels (`observation` and `observation-failed`) and clean manual cutover instead of a migration CLI or dual-source drain.
- Kept optional `checks.summary_judge` built on Foreman's `/etc/foreman/providers.json` + `ClaudeProviderRoute` + `foremand lane-exec` stack with `ReadonlyTools::None` and an isolated daily summary counter separate from `max_daily_wakes`.
