# fix(review): fail closed on partial split failure and verify merge-plan evidence parity

## What changed

- A split review fails when any of its concern reviewers fails. The job error names each failed concern with its sanitized diagnostic. The verifier does not run, and no review or passing `Pair review` check is posted.
- `reviewer.merge_plan` checks the first `Red commit:` marker in `## Checks` against the PR's commits. The commit must be in the PR, change only test paths, and precede every non-merge commit that changes a non-test path. The gate runs when the caller sets `red_commit_required` or when the marker is present.
- `reviewer.merge_plan` checks `## Screens` when the caller sets `screens` to `required` or to `regression-only` with the declared scenario paths.
- `pair merge-plan` accepts `--red-commit-required`, `--screens-required` and a repeatable `--regression-scenario <PATH>`.

## Why

A split review could approve a PR although its security reviewer had failed. The native `merge-plan` also lacked the red-commit and Screens gates that contract §7 describes.

## Decisions

- An unreadable, incomplete or possibly truncated commit list refuses to arm. GitHub lists at most 250 commits of a PR, so a list that long is refused.
- The red commit may be abbreviated to 7 or more hex digits, as the implement skill writes it. It must match exactly one commit of the PR. A malformed first marker refuses to arm, even when no red commit is required.
- A merge commit cannot be the red commit.
- Test paths follow the retired Pair runner, extended to the Rust names `tests.rs` and `*_tests.*`.
- Callers that omit the new fields keep their behaviour, except that a `Red commit:` marker in the PR body is now verified.
- The gates hide whole lines only: fenced code, and closed HTML comments that start a line. No line is rewritten, so evidence commands stay exact. `Evidence result:` and `Evidence covers:` lines in such comments are ignored too.
- A counted Screens image stands alone on its line, without indentation. Its label is the nearest non-blank line above it, and a fenced block, heading or other image between them breaks the pair. A pinned image that shares its line is refused.
- Coordinator ruling we-1a-d1 leaves raw HTML blocks, comments that start mid-line and unclosed comments unmodelled. Their lines are read as written.
