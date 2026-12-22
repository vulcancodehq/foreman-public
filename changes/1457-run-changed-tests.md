# chore(lanes): run only changed and invariant tests before a lane pushes

## What changed

`pnpm test:changed [<base>] [<files>]` runs the test files a branch adds or edits against its merge-base with `<base>` (default `origin/main`), the Foreman test named after each changed `src` module, any listed files and an always-run set of repository-wide invariant tests (`ledger-lock-discipline`, `output-formats`, `cli`), across the Foreman, Pair and Workflow suites with their own runners and serial lists. AGENTS.md "Changes and checks" makes it the only pre-push test step: `pnpm test:changed <last pushed head>` after a review fix, only the static checks and conflict-edited tests after a rebase, and no full suite or `pnpm check`. A failure in a test the branch did not add, edit or name is reported in the PR body, not investigated. `pnpm test:hosts` stays required for distribution and host adapter changes, because CI does not run it. The lane note no longer asks for checks to be rerun on a rebased head.

## Why

Lanes ran the full `pnpm check` (10 to 15 minutes) whenever a change touched an exported signature used elsewhere or a rebase brought in changes to the same files, so most epic #1383 refactors ran it at least once and some twice. The pilot repository already runs only changed tests. Foreman keeps an always-run invariant set because a red `check` on `main` stops admission, and the 2026-12-08 incident (#1454) came from a repository-wide test the lane never edited.

## Decisions

The full-suite triggers for shared test support, the hermetic import, the serial list and the test runner (#1250) are removed too: the `check` on `main` runs every suite after each merge. `pair.evidence_repeat: once-per-pr` is left for after the lane, reviewer and coordinator hosts run Pair from v0.261.0 or later, because an older Pair refuses the key.
