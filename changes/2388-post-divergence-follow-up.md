# feat(reviewerd): continue with a follow-up review after a divergence ruling

## What changed

- After a coordinator rules on a divergence, Pair continues the loop with a follow-up review when the base branch and merge base are unchanged, and with a full review otherwise.
- `foreman-reviewerd` reviews the whole diff when the base branch of a PR changed since the last round, even if the head and merge base did not.
- Follow-up prompts tell the reviewer to judge open findings against the current Decisions of the linked issues, and to keep a deferred scope divergence open when its amendment authority cannot be verified.

## Why

Resumed divergence lanes spent a whole-diff review on unchanged code, while a retargeted PR could get an incremental one.

## Decisions

- Accepted code is not audited again after a ruling on an unchanged base (RFC `2027-01-01-post-divergence-refinement-and-slo-gaps`, Decision 1A).
- The daemon does not reject a resolution that lacks authority. An unanswered divergence still carries over at `medium` or higher and hands back.
