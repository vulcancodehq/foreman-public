# ci: dispatch poll-e2e-prs in foreman-sandbox on lanes-bot Pair review pass

## What changed

- Added `.github/workflows/dispatch-e2e-pr-proof.yml` triggered on `check_run` (`completed`) when `Pair review` concludes `success` on an open `vulcan-crafter[bot]` PR targeting `main`, dispatching `poll-e2e-prs.yml` in `vulcancodehq/foreman-sandbox` when `SANDBOX_POLL_DISPATCH_TOKEN` is set (and exiting cleanly as a no-op when unset).
- Updated `AGENTS.md` to include `poll-e2e-prs` among the named private-CI dispatches to `vulcancodehq/foreman-sandbox`.

## Why

GitHub Actions' scheduled cron for `poll-e2e-prs.yml` dropped ~95% of 15-minute ticks (running every 5–8 hours instead of every 15 minutes), risking `extra_check_pending_timeout` on unattended autofix PRs before `E2E Proof` even starts. Event-driven dispatch eliminates schedule lag on `Pair review` approval.

## Decisions

- Used a dedicated minimal repository secret (`SANDBOX_POLL_DISPATCH_TOKEN`, `Actions: write` scoped solely to `vulcancodehq/foreman-sandbox`) rather than reusing `RELEASE_APP_PRIVATE_KEY` or loosening the `release` environment boundary.
