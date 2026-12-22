# feat(pair): scope a scenario's accepted difference to a region owned by another issue

## What changed

An accepted difference may carry an optional `owner` of the form `#<n>`, naming an
issue in the scenario's own repository. Foreman keeps the entry while that issue is
open and removes it before validation and replay when the issue closes, reporting
`owner_closed@<pointer>`. Pair's schema accepts the field and refuses any other shape,
and the assessor records a departure it covers as a note naming the owner.

## Why

A shared component being changed by another issue re-flagged on every QA round because
the scenario could not absorb it, and every absorbing edit needed a founder-bypassed
acceptance-only PR. The owner-scoped entry is recorded once and expires when its owner
closes, with no further file edit.

## Decisions

Owner state comes from Foreman's snapshot, which holds open issues only, so Pair's
offline validator never reads GitHub. Validation still succeeds with a closed owner, so
the stale entry stops applying without demanding an acceptance-only PR. #988 is
unchanged: adding or removing an owner entry is still an edit under `scenario_dir` and
still marks the obligation `acceptance_changed`.
