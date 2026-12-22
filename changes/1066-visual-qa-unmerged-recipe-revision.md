# fix(visual): name acceptance-only scenarios pinned to a dropped recipe revision

## What changed

`foreman visual-attest` now reads each changed scenario under `scenario_dir` at the PR head. When a scenario pins `recipe.revision` to a revision that is not an ancestor of the default-branch SHA, or to a value that is not a full lowercase SHA, its `acceptance_only:` reason names the path and revision and says the revision is not on the default branch. Deleted, unreadable and unparseable scenarios keep the plain reason.

## Why

A squash merge replaces PR-branch commits, so a scenario pinned to a branch commit cannot replay after merge. The hold is visible to the coordinator and founder before a bypass merge, instead of blocking the next Visual QA run.

## Decisions

- The check runs in `attest`, not the pure `buildAttestation`, because the snapshot's visual evidence is read from the default branch and does not hold the PR's changed scenario text.
- The `acceptance_only:` prefix is unchanged so the QA gate summary shows the annotated reason without a Pair change. The classification stays `unknown` and the gate conclusion stays `action_required`; this is a hold annotation, not a new failure.
