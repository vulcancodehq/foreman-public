---
name: implement
description: Implement a GitHub issue in the current repository, open a pull request, and run the isolated Pair review loop through its findings.
---

Implement the supplied issue here with current model/permissions. Accept number, `owner/repo#number` or URL; ask if absent. Never launch another implementer harness.

## Setup

Read `AGENTS.md`, `CLAUDE.md`, the issue, discussion, links, relevant code and adjacent tests. Resolve with `gh` and check overlapping open PRs. Report duplicates or nonactionable work without implementing. Follow repo workflow; record material choices.

## Worktree

Use the prescribed base, branch and worktree location; otherwise fetch the remote default and create an isolated worktree from its latest commit. Preserve others’ work and uncommitted changes. Implement the smallest full issue scope. Report non-blocking [findings](references/findings.md).

## Implementation and publication

Read `../coding-principles.md` (Claude Code: `${CLAUDE_PLUGIN_ROOT}/skills/coding-principles.md`). Implement and run repo checks; in Foreman lanes wrap heavy build/lint/test commands with `foreman exec --slot build --wait-timeout-ms 600000 -- <command>`. Before every push, inspect changed comments and run `pair comment-check --base origin/<PR base branch>`; resolve matches without bypass and keep process history in the PR or response. Follow repo commit rules; push only via `pair push --repo <owner/repo> --branch <branch> --expected-head <sha> --message <text> --add <repo-path=local-file>` (`--delete <repo-path>`), never `git push`. It creates a new remote commit whose returned `oid` differs from local `git HEAD`, which stays unchanged; for that commit use the `oid`, never local `git rev-parse HEAD`, for `--head`, `Evidence result:` and `Evidence covers:`. In a Foreman lane, name the branch `<type>/<issue>-<slug>`; `pair push` and `gh pr create` refuse any other, except pushes to `pr-pictures`. Use `--json` on the first push of an unpublished issue branch. Stop on nonzero exit unless that first push exits 3 with `code: stale_workflow_base`. On that refusal, fetch the default branch named in the diagnostic, rebase the unpublished commits onto its head, rerun the required checks, and retry once with that head as `--expected-head`. Hand back the diagnostic on a rebase conflict or a nonzero retry.

Bodies: stdin `--body-file -`. PR ≤60 lines: What, Why, diagram, Screens, Decisions, Checks; `Closes #N`; `mermaid` or `No flow change.`. UI Screens optional iff ≥1 declared scenario across closing issues, all with exact indented `Rendered element: none (regression check)` in Choices made (dated subsections; ignore fences). Else require Screens. Label regression captures directly above: `**Regression check** · <scenario path> · <viewport>`; Before/After defer. Otherwise e2e-capture base → branch. Preserve orphan `pr-pictures` images; commit under `<branch>/`; publish via `pair push` pinned to `--expected-head` (≤3 disjoint moved-tip replays; overlap/exhaustion fails). Per viewport, Before first: `**Before** · main <base sha> · <viewport>`, `**After** · <branch sha> · <viewport>`, `**Design**` if used; new screens: `**Before** · not on main`. Embed one per line: `https://github.com/<owner>/<repo>/blob/<40-hex sha>/<branch>/<file>?raw=true` in base repo, percent-encoded. Author screens are separate from QA.

Before opening/editing PR bodies run `pair attribution --implementer` in the worktree; fix launcher errors. Append nonempty stdout last; never infer model/effort, reuse cached text, or alter disabled output.

In a Foreman implementer lane with `merge.auto: true`, `foremand` evaluates the current-head merge plan, arms eligible PRs after Pair review, and parks the lane. If the lane is still running after arming, call `pair land --park-armed --repo <owner/repo> --pr <number> --issue <issue>` (or use `--attempt-id <uuid>`) and exit. It refuses a PR without auto-merge armed on its current head, and succeeds when the daemon has already parked the same attempt and PR. See [CI and branch updates](references/review-loop.md#ci-and-branch-updates) for refusal handling.

Run `pair merge-plan --repo <owner/repo> --pr <number> --head <sha> --base <sha> --base-ref <ref> --default-branch <ref> --json` (optional `--issue <spec>`) to inspect `{repo, pr, head_sha, arm, reasons, review_verdict, performance}`. For standalone arming or when the supervisor requires a manual fallback, use `gh pr merge <n> --auto --<method>` when `arm` is `true` and repository gates permit it. Read the effective method using `pair config get auto_merge`. When `arm` is `false`, inspect `reasons`, disarm (`gh pr merge <n> --disable-auto`) only on hand-back or gates, and check QA roles (`outstanding`, `qa`, `code`) via `pair status-qa --json`. On `performance:` defer, continue review and [hand back](references/review-loop.md#ci-and-branch-updates) after approval and CI.

Follow `Evidence plan (<type>):` bullets in Choices made and dated Decisions. For `Visual QA reproduction` bug plans, omit the reproduction commit and `Red commit:` line; report the scenario’s `Visual QA` result in `## Checks`. For other `bug` plans, commit only the reproduction, confirm its planned failure, then commit the fix and rerun. If it passes before fixing, stop and hand back the output as inconclusive for investigation; do not force failure, fix or file an issue. An `Intermittent;` bug plan names `seam:` (test-only flow above) or `bounded run:`. For `bounded run:`, run the declared command at red with the declared load, run limit and budget; at least one match of the written reproduction criterion establishes baseline. Zero matches: stop and hand back inconclusive evidence for investigation with `0/<completed>` runs, load and budget used; do not manufacture failure, fix or file an issue for the defect. After the fix, rerun the same trigger, load, runs, budget and criterion. In `## Checks`, report reproduction counts and completed runs at each SHA and state the limit: zero reproductions within the bounds does not prove absence. Never add retries, reruns or flake tolerance to the repository's required checks. A deterministic seam test joins the normal suite; a bounded stress command stays a declared evidence command. For `refactor`, first run the named characterization check on the base; if it fails, stop and report it without changing the check. Keep that check passing at every pushed commit, including review-fix, CI-fix and rebase commits, and report each result. For `risky change`, run the named command at the local PR-head commit and each later head-moving commit; confirm the pushed head was tested. Later pushes: [Evidence repeats](references/review-loop.md#evidence-repeats). With `mode: api`, accept the API-created commit (`remote`) with the tested tree; `pair push` verifies `--expected-head` and publishes the exact staged files. Fix failures the change causes; if the assumption itself fails, stop and report it. Never weaken a named command or check. Record unavailable plan steps and why as limitations; continue. In Checks, record each plan command’s short SHA, pass/fail and exit status; add before/after excerpts for bugs. After pushing, refresh attribution and plan results before review. Red-first covers bugs and executable critical-path features via public entry points; without repo-defined critical paths, all executable behaviour. Docs, prose, help and configuration add no test; use `docs` or `configuration` plans. Extend existing tables; delete superseded tests in the same PR and list them in its body. Never weaken current critical-path coverage to pass. For `(other): feature` in that scope, follow coding principles and repository testing instructions. Commit and run feature tests before implementing; confirm the stated failure. Boundary cases may share a red commit. A missing issue-named entry point counts as the failure; syntax, fixture, environment and config errors do not. Fix test errors; record corrections. If changed Done-when behaviour passes at red, hand back inconclusive output; do not force failure, implement or file an issue. Unchanged behaviours may pass; record passing by design. Implement and rerun. For bug/feature red evidence, put `Red commit: <short sha>` in `## Checks`; refresh after rewrites. `merge-plan` checks its presence, test-only paths and order before non-test commits, skipping merge commits in ordering; unreadable history stops planning. For features, `## Checks` records red SHA, exact command, nonzero exit and failure excerpt per changing Done-when behaviour, then implementation SHA and passing result. Only initial features need a red commit. For combined plans, commit feature red and bug reproductions separately before fixing; run refactor and risky-change commands as written. `(other)` non-features and absent plans need no extra evidence.

For every evidence-plan run, record unfenced `Evidence result: <pass|fail> <40-hex published sha> <command>` in `## Checks` with its published SHA (for a commit published via `pair push`, the returned `oid`; for a base-commit run, the base SHA) and trimmed command, including reruns and new heads. When an after-change check demonstrably ran and passed the red regression, record unfenced `Evidence covers: <40-hex published sha> <after-change command> => <red command>` after the original failure, alongside the covering pass at that published SHA. Keep results/SHAs; no duplicate focused run. An aggregate alone or setup failure cannot justify coverage. Readers enforce structure; Pair review checks truth.

For high-risk stateful, concurrency, parser or external-I/O changes, you may record one unfenced `Self-probe: <invariant> -> <test and interruption point> -> <observed result>` line per high-risk invariant (at most 3) in `## Checks`, using existing or table-driven tests; `merge-plan` refuses malformed or excess lines.

With `$FOREMAN_RESULT` set, write one JSON object to that path before exiting. Only `outcome` is required, and no other outcome or cause is valid:

```json
{
  "outcome": "merged|hand_back|ask_user|not_actionable|failed",
  "cause": "base_failure|lane_load|missing_environment|spec_gap|review_finding|founder_step|host_failure|other",
  "pr": 123,
  "rounds": 2,
  "followups": [456],
  "notes": "text",
  "questions": [
    {
      "owner": "coordinator|founder|investigation",
      "question": "text",
      "options": ["first", "second"],
      "recommendation": "text"
    }
  ],
  "findings": ["text"]
}
```

Omit fields that do not apply, and `cause` when merged. See [the field limits](references/findings.md#lane-result).

For a question with `$FOREMAN_RESULT` set, use [the structured result handoff](references/findings.md#non-blocking-findings). Otherwise, before handing it to coordinator or founder, edit the issue body, never a comment: append `### Decision needed, YYYY-MM-DD (Q<n>; <owner>)` under `## Choices made`. Use the next free Q identifier, owner `coordinator` or `founder` (`investigation` for an experiment), and include question, options and recommendation. Apply `needs: decision` under the tracker rules (CONTRACT.md §6.3).
Title the PR with a Conventional Commit header `<type>(<scope>): <summary>`. Use `feat` for new behavior, a suitable type such as `fix`, `docs`, or `ci` for other changes, and `!` before the colon for a plugin breaking change (for example, `feat(pair)!: change the review API`). For squash-headline releases, verify `squash_merge_commit_title=PR_TITLE`, including one-commit PRs: the title controls the release bump.

## Start review

From the worktree, run `pair review --repo <owner/repo> --pr <number> --head <sha> --base <sha> --base-ref <ref>` (queues asynchronously; `--wait` blocks). `foreman-reviewerd` enforces reviewer settings.

## Enter review

Keep `job_id` and `loop_id`; report PR URL, worktree, and `/pair:status` / `/pair:result` (Codex: `$pair:status` / `$pair:result`). On start failure, report the error and open PR, then stop. Otherwise re-review within the cap (default 5, 1–10) unless asked to stop.

When a running job is reported, read [references/review-loop.md](references/review-loop.md) and continue there; after a resume with a review in flight, read it again first. Load it only on entering review.
