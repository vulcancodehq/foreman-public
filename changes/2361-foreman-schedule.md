# feat(routes): add the schedule route and foreman-schedule skill

## What changed

`foreman routes` lists a `schedule` route that opens the new packaged `foreman-schedule` skill on Claude Code, Codex and Antigravity. The skill turns follow-up notes into observation check drafts, validates and signs them offline, and publishes them after the founder approves one summary. The setup guide covers pinning and holding the observations issue, the signing key and the upgrade that must come before `observations_issue` is committed.

## Why

Founders had to write check drafts by hand and run several commands to schedule an observation after a merge.

## Decisions

- The `verify` route keeps its recipe audit workflow, so scheduling has its own route.
- The skill runs `foreman check list` before asking for approval, so a reused check ID, a missing public key or a different configured issue stops it early.
