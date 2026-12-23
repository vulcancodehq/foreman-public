# feat(supervision): update repository state at once after lane and founder changes

## What changed

foremand now works out what is ready, what can be refined and which PRs need attention again as soon as one of these happens:

- a lane starts, parks, resumes or exits
- a launch or a resume fails and is rolled back
- `verify`, or a `tracker.*`, `refine.*` or `measure.*` command that writes, ends, even if it failed part-way

A dry run or a read-only command does not trigger this. The webhooks GitHub sends for the same changes add no second event.

After `authority grant`, `update`, `revoke`, `role set` or `role clear`, foremand runs Visual QA again for every open PR the grant or role covers. For an organization role, that is every registered repository of the organization.

foremand also checks authority again right before each step that relies on it: writing a delegated Visual QA classification, asking for the check that passes on it, switching auto-merge on, and merging a PR that is already clean. A grant that was revoked or has expired in the meantime does none of these. If it ends after the classification was written, foremand withdraws the classification first, so that it does not stand even if Visual QA cannot be reached, and the check does not pass.

## Why

When a lane exited, nothing worked out what had become ready, so that waited for the next webhook or the catch-up sync. Founder commands waited in the same way when GitHub's webhook was lost. A PR could also be armed on a revoked grant until Visual QA next looked at it.

## Decisions

- The wake is raised where a lane event is stored, not from the event broadcast. The broadcast drops messages when a receiver falls behind, and it also carries the events this work produces.
- A rolled-back resume stores no event, so it raises its own wake.
- A grant or role cannot move to another repository or organization, so its scope after a change also covers what it covered before.
- Before arming, foremand asks whether some grant or role covers the PR now, not whether it is the one named in the published check. Otherwise any unrelated authority change would block PRs covered by a role.
- If GitHub's file comparison cannot be read before arming, the PR is not armed. Before, that failed read skipped the acceptance check.
- A command that will change an issue now first stores the version it reads from GitHub, in one step with the blockers and sub-issues that came with it. Otherwise an issue that got `needs: human` or a blocker on GitHub could be announced as ready because of an older or missing stored copy. A version that is not stored leaves none of its blockers or sub-issues behind.
- If foremand's copy is newer, or differs with the same time, the command reads GitHub again, up to three reads in all. If GitHub still returns an older version, the command ends with `conflict` and changes nothing on GitHub for that issue. Otherwise it could be checked against an old body and overwrite a newer one.
- A body, type or label change that GitHub confirmed is now stored even if the command then fails, for example because the issue could not be read back. This covers `tracker.*` and `refine.apply`. A label change is only added to the copy foremand held before it, and never over a newer one.
- A PR that loses its authority while it is being armed is not retried. A new grant runs Visual QA again, and that can arm it.
- When `rearm` merges a PR that is already clean, `pr_merged` still comes with the merge webhook, which carries the merge commit. Check runs published by `measure` commands also still arrive by webhook.
