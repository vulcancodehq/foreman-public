# fix(ingress): deduplicate superseded check runs on GitHub fetch and record main-health sweep changes

## What changed

- Deduplicated fetched GitHub check runs in `read_commit_checks` after collecting all pages and before appending combined commit statuses, dropping strictly lower check-run IDs among fully identified ordinary check runs sharing `(name, issuer, app_id)` while preserving highest-ID ties, ambiguous rows, commit statuses, and `Pair review` runs.
- Updated `Store::merge_main_health_read` to return `MainHealthMerge { confirmed, changed }` by comparing stored and effective persisted commit windows inside the existing write transaction (ignoring incidental check order) and skipping redundant rewrites when nothing changed.
- Recorded `main_health_changed` in catch-up sync findings (`DeltaSyncer::refresh_main_health`) whenever a sweep modifies persisted default-branch health.

## Why

During the seven-day verification in #1961, manually re-dispatching a failed or cancelled `main` CI check created a second workflow run on the same commit. Although the webhook recorded the recovery, the next catch-up health read fetched both check runs, restored the older failure alongside the newer success, and re-announced a duplicate `health_changed` incident. Ordinary pull request checks fetched through the same reader shared the vulnerability, and default-branch health mutations were omitted from `catch-up sync findings`.

## Decisions

- Keyed ordinary check-run deduplication on `(name, issuer, app_id)` using the check-run ID as the local ordering convention, assuming independent monitored gates on a commit have distinct names and avoiding extra GitHub API calls for workflow IDs.
- Left webhook check upserts untouched; the next clean catch-up read repairs any already polluted main-health commit windows.
