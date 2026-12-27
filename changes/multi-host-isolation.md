# feat(isolation): add multi-host isolation controls

## What changed

- Require capability-authenticated local `foreman-reviewerd` job provenance (`origin_attempt_id`) before binding an unbound local lane to an open PR, auto-arming, rearming, or waking parked lanes, while retaining issue-number PR matching as a blocking safety signal with an `uncorroborated-pr` `ActionRequired` notice and an explicit `foreman rearm --pr <N> --confirm-unlinked` founder override.
- Add per-repo `default_exclude_labels` in `DaemonConfig` applied uniformly across `bootstrap`, `plan`, `refine.{next,brief,apply,refresh}`, `launch`, `queued_launch`, `reconcile`, `watch`, `handover`, and automatic `resume`, plus repeatable CLI `--exclude-label <LABEL>` goal selectors.
- Add opt-in fail-closed `pr_only_protect_labels` to `foremand` and `foreman-coordinatord` so `pr_only` mode can ignore proven-unrelated armed PRs while failing closed whenever link evidence is missing, stale, conflicting, truncated, or unavailable.
- Add `disable_pr_check` and `visual_qa_scope: repo | owned_lanes` to `DaemonConfig` (refusing `owned_lanes` whenever `Visual QA` is a required merge check).

## Why

Running two Foreman hosts against the same GitHub repository (for example, a VPS coordinator and a Mac lane host) caused cross-host PR adoption, unintended `pr_only` lockouts from foreign armed PRs, and duplicate `pr_check` / Visual QA sidecar runs on foreign PRs.

## Decisions

- Implemented `default_exclude_labels` as a planner exclusion filter (`PlanInputs.exclude_issues`) rather than negative-only Goal v1 AST so unseen labels do not fail and global `occupied_issues`, `lint`, and `status` remain repo-wide.
- Kept `emergency_stop` repo-wide even when `pr_only_protect_labels` is configured.
- Left `vulcancodehq/prospector` template updates as a post-release rollout step because `foremand` rejects unknown config fields.
