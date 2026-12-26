# feat(reviewerd): add local SQLite shadow triage with deterministic risk floors

## What changed

Each whole-PR review also records which review the PR's risk would call for. `foreman-reviewerd` lists every changed file, finds the risk floors it touches (contract, migrations, security isolation, state machine and lifecycle, CI and release), and derives a tier and a recommended review arm. The result goes to the new local table `review_shadow_triage` and to one `foreman_reviewerd::triage` log event.

Nothing acts on it. The review mode, the verdict and everything posted on GitHub stay the same.

## Why

Line count and the docs-only rule miss small high-risk changes; a PR that edits only `contract/CONTRACT.md` counts as documentation. The records show how risk-based triage would have chosen before any review depends on it.

## Decisions

- Risk floors come first. A docs-only PR or a human `complexity:` label never lowers them; `complexity: high` and `complexity: xhigh` can raise the tier.
- A file list that is cut or holds a path that is not UTF-8 gives at least the high tier.
- A rename counts as both its old and its new path, so moving a file out of `contract/` keeps the contract floor.
- Test files do not raise the security or lifecycle floors.
- There is one record per head, merge base and policy version. A later review of the same head replaces it.
- The table and the log event hold counts and fixed names, never file paths or PR text.
- If triage fails, the daemon logs a warning and the review continues.
