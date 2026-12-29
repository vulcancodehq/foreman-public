# feat(reviewerd): promote deterministic risk floors into first-review Auto split mode

## What changed

- Under `review_mode: "auto"`, the first whole-PR review of a loop now splits when the PR changes a path with a risk floor: `contract`, `migration`, `security_isolation`, `state_machine_lifecycle` or `ci_release_infra`. The result says `by: "risk_floor"` and names the floors.
- `auto_split_risk_floors` in `/etc/pair/reviewerd.json` turns this off. It defaults to `true`.
- The `shadow triage` log line includes `loop_id`, `selected_by` and the named `risk_floors`. It is also written when the PR could not be assessed, with `assessment_unavailable`.

## Why

Small PRs that change a risky path got a single review, although triage already recorded their risk.

## Decisions

- A forced mode, the mode of a stale review being retried and a `complexity:` label still win over a risk floor. A risk floor wins over the docs-only rule.
- When the list of changed paths is incomplete or cannot be read, the other `auto` rules decide.
- The setting is not part of the panel policy revision, so changing it keeps the approvals of open PRs.
