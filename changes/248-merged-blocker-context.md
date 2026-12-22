# feat(lanes): tell dependent lanes what their merged blockers delivered

## What changed

Launch prompts now point to merged PRs and decisions for closed local blockers. Cross-repository blockers appear by repository and number.

## Why

Dependent lanes can find a blocker's delivered work without rediscovering its PR or copying issue bodies into the prompt.

## Decisions

One batched lookup runs only for admitted lanes with closed local blockers. A failed lookup leaves a pointer to the blocker issue and does not prevent launch.
