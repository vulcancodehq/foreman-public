# feat(investigate): land approved full-bundle RFC PRs through Pair review

## What changed

An approved full bundle for a `Verified (findings and proposals)` RFC now runs Pair review, arms auto-merge for exactly the reviewed commit, watches the merge, verifies the merged text, removes its worktree and branch, and continues to filing. The Founder Handoff lists these steps before the founder consents, and `foreman routes` discloses them.

The skill's static checks validate `pair` commands and allow only head-locked `gh pr merge`, `gh pr merge --disable-auto` and `gh pr edit --body-file`, in the RFC handoff reference alone.

## Why

The founder had to review, merge and clean up each verified documentation PR by hand before the filed work could be refined without missing-RFC warnings.

## Decisions

Landing needs positive evidence of repository, Pair and host policy and of enforced protections. Without it, the PR stays open for the founder. Repairs never touch the RFC and are limited to one follow-up review. RFC PR only, unverified exceptions and same-family verification keep the founder merge.
