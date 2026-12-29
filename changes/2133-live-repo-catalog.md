# feat(tracker): fetch live repository catalog and fail closed on arming and lint

## What changed

Live sync cycles and online `foreman lint` now read repository settings, active default-branch
ruleset required checks, pinned issues, issue types, milestones, and repository label definitions
from GitHub into a `RepoCatalog` cache on `DaemonCore`. Snapshot construction uses only that live
catalog; when it is absent, incomplete, or bound to another default branch, snapshots emit
fail-closed metadata and `ArmingGates`, `approval_plan`, `handle_rearm`, and `handle_lint` refuse
instead of synthesizing settings, required checks, labels, issue types, or milestones from the
repository config. `handle_lint --config` evaluates the override against the live catalog.

## Why

Snapshots previously hardcoded auto-merge as allowed and copied required checks, merge methods,
pinned issues, issue types, and labels from the parsed config, so contract rules could not catch
missing required checks or undefined labels, and arming could authorize config-derived truth.

## Decisions

- `RepoCatalog` is cached in memory on `DaemonCore` rather than persisted, so a daemon restart
  stays fail-closed until the first successful live sync or lint read.
- One catalog fetch per sync cycle reads repository metadata through a single paginated GraphQL
  query family and active branch rules through `GET /repos/{owner}/{repo}/rules/branches/{branch}`;
  truncated pagination, partial GraphQL errors, or missing fields mark the catalog incomplete and
  clear or replace the cached entry.
- `handle_lint` refreshes the live catalog before loading repo state and exits `2` with a plan
  error when catalog metadata is unavailable or incomplete.
- `ApprovalPlan` returns a plan error rather than `Ok(None)` when the catalog is unavailable, so an
  owed `PullFollowUp::Arm` row survives restart and recovery is owed until a live catalog arrives.
