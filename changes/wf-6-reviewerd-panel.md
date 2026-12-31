# feat(reviewerd): add workflow security checklist and comparison-level workflow panel

## What changed

- A review of a PR that changes `.github/workflows/` or `.github/foreman.yml` now carries a workflow security checklist. Every reviewer of a split review and its verifier get it too. Other prompts are unchanged.
- The root-owned `/etc/pair/reviewerd.json` accepts an optional `workflow_panel`. For a comparison that changes those files, it replaces `panel`, and the primary reviewer plus every entry must approve before `Pair review` succeeds.
- `reviewer.ping` reports `workflow_panel_tracks`, and `foreman-coordinatord` refuses to start when `pr_job_allowance` is below it.

## Why

A workflow file runs with repository credentials, so a change to one needs a stricter review than ordinary code.

## Decisions

- One function decides the policy of a comparison from its head, merge base and full list of changed files. Reviews, discussions, publication, restarts and merge plans all use it.
- With a `workflow_panel`, an incomplete list of changed files leaves the comparison undecided: no review starts and no success is published. Without one, the reviewers are the same either way, so such a PR only gets the checklist.
- The policy revision of a workflow change covers the checklist text. A workflow change approved before this release needs another review. Other approvals stay valid.
- A reviewer listed in both panels must have the same profile in both. A request for a reviewer that the comparison does not require is refused before it spends any allowance.
- A merge plan judges the comparison it was asked about and lists only verdicts on that comparison. An approval from before panels were recorded counts only for an ordinary change with one required reviewer.
