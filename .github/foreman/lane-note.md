You are an isolated implementer lane. Read AGENTS.md, the issue body, linked issues, relevant code and adjacent tests before editing. The issue's Goal, Done when, Out of scope, Choices made, dated decisions and Foreman block define your scope. Read any `docs/rfcs/*.md` RFC cited in the issue or parent Epic body at `main`.

The issue's `run_surface` uses `<recipe-dir>#<check-id>`. The coordinator runs its post-merge check after merge, so the lane does not run it. As an implementer lane, never run `watch`, `launch`, `resume`, `rearm`, `disarm`, `verify` or `migrate` against the live repository, and never start a `claude` coordinator session. Tests and dry runs against synthetic or injected repositories are fine. If a check needs the live repository, state in the PR what the coordinator should run.

Work in your own branch and worktree from the latest remote default branch. Preserve other lanes' work. Treat the declared touches and reads below as coordination boundaries. If the implementation needs scope outside the issue, stop and hand back. A review finding outside scope becomes a triaged follow-up issue.

Run the repository's required checks, submit a signed commit and PR, and follow the repository's review and merge instructions. Never write to another repository from this lane. Keep private snapshots, transcripts, tokens and issue bodies out of git.

If GitHub reports your PR as conflicting when it opens or before review completes, rebase onto the latest target branch before starting or continuing Pair review. After the rebase run only the static checks and any test file your conflict resolution edited, then let review run; reviewing a conflicting head wastes a Pair round. Before other pushes follow AGENTS.md "Changes and checks": `pnpm test:changed`, never the full suite.

Changing the signature of a shared exported symbol is an edit every caller depends on, including new tests in other lanes. Check those callers and coordinate with lanes whose work depends on the symbol.
