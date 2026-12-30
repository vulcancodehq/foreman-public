# pair for Claude Code

This package provides an issue implementation skill, shared role configuration,
and an isolated PR review runner.

After installing `pair@vulcancode-local` (with the native `pair` binary installed on `PATH`), invoke `/pair:implement <issue>`, `/pair:design <design issue>`, `/pair:review <PR>`, `/pair:status`, `/pair:result <job>`, `/pair:land <PR>`, or `/pair:config [show | get <key> | set <key> <value> | unset <key>]` in Claude Code. For example, `/pair:config set max_rounds 3` updates the user configuration. `/pair:config` prints the effective config and its sources.

## Design new UI

Invoke `/pair:design <design issue>` to study the linked product issue and repository design sources, create a self-contained mockup, render references with `pair qa-mockup render`, validate scenario declarations with `pair qa-scenario validate`, and open one acceptance-only PR with scenario declarations, recipe checks and a design note. The skill follows Pair review and required checks, then hands the PR back for founder approval and merge without arming auto-merge. It uses the caller-provided pinned Playwright installation and never drives the live application.

## Implement an issue

A provider launcher attributes implementation to its reported resolved model (or its declared model), provider and effort, including opaque preset names outside Pair's catalog. `implementer_attribution=off` still suppresses the line. This field describes the implementer; reviewer model settings remain independent.

Every lifecycle push uses native `pair push --repo <owner/repo> --branch <branch> --expected-head <sha> --message <text> --add <repo-path=local-file>` (plus `--delete <repo-path>` and `--dry-run`) over `foreman-relayd`'s `relay.sock` using GitHub GraphQL `createCommitOnBranch`, never raw `git push`. It creates a new server-side commit whose returned `oid` differs from local `git HEAD`, which stays unchanged. For that commit, use the returned `oid`, never local `git rev-parse HEAD`, for `--head` (`pair review`, `pair merge-plan`), `Evidence result:` and `Evidence covers:`. In Foreman lanes, heavy build, lint, and test commands run through `foreman exec --slot build --wait-timeout-ms 600000 -- <command>` so concurrent lanes share `foremand`'s build semaphore.

Implementation and review fixes follow the shared `skills/coding-principles.md`: behaviour-oriented tests, intent expressed in code, and review history kept in PR responses. Inspect changed comments before review and every push; run `pair comment-check --base origin/<PR base branch>` before every push. Resolve every match without bypassing the check. Useful contracts, constraints, rationale and suppressions stay; uncertain comments require evidence before removal.

Start Claude Code in the consumer repository and invoke `/pair:implement 123` (an `owner/repo#123` reference or issue URL also works). The skill runs in that same session and model. It reads the consumer repository's `AGENTS.md`/`CLAUDE.md`, checks the issue and overlapping work, follows local branch and worktree rules, implements the change, runs required checks, and opens a linked PR with decisions and validation. It does not manually merge the PR; configured `auto_merge` can authorize GitHub to merge it after its conditions pass. When the issue's Choices made has an evidence plan, the skill follows it. An `Evidence plan (other):` naming feature work requires an initial test-only commit for the Done-when behaviours, run before implementation to confirm the stated failures. `## Checks` records the red commit, exact command, non-zero status and failure excerpts, then the implementation commit and passing result; untestable behaviours are recorded as limitations. Unexpectedly passing tests for behaviours that must change cause a hand back; tests for unchanged behaviours may pass by design. Bug evidence flows remain unchanged, and non-feature other plans (including docs and configuration) need no additional evidence section. Refactor and risky-change evidence follows the effective `evidence_repeat`: with `every-head` the characterization runs at every pushed commit and the risky-change command at every new head; with `once-per-pr` they run on the base and the first implementation head, and later review-fix, CI-fix and rebase pushes repeat a command only when a review finding asks for it or its latest result failed, recording `not repeated: once-per-pr` in `## Checks` otherwise. Each `Evidence result:` line names the published commit the command ran at (for a pushed commit, the remote `oid` returned by `pair push`, not local `git HEAD`; for a base-commit run, the base SHA) and is never copied to a later SHA.

PR bodies present `## What`, `## Why`, an optional flow diagram, `## Screens` when applicable, `## Decisions` and `## Checks`, within 60 lines. Every PR includes a fenced `mermaid` block or the standalone line `No flow change.`. A trusted current-head Foreman `ui` attestation makes merge-plan require Screens with at least one Markdown image, deferring arming or disarming otherwise. Embed each author screen as `https://github.com/<owner>/<repo>/blob/<pr-pictures commit sha>/<branch>/<file>?raw=true`, pinned to a full lowercase 40-hex commit SHA in the PR's base repository, with each path segment percent-encoded. Only matching Screens images count toward the gate. Capture before → after with the repository’s own e2e recipe on base and branch, commit images to the orphan `pr-pictures` branch under `<branch>/` through `pair push`, and group them by viewport. Each image has a visible label line directly above it: `**Before** · main <base short sha> · <width> px` then the base image, `**After** · <branch short sha> · <width> px` then the branch image, and, when used, `**Design** · <reference file name>`; within a group Before comes first, and a screen new on the branch writes `**Before** · not on main` with no image. Embed one image per line; merge-plan defers an unlabelled counted image. Author screens remain separate from independent QA evidence. Checks holds evidence-plan results; merge-plan also accepts legacy `## Verification` when Checks is absent.

For standalone sessions, the skill reads `auto_merge` from the effective config. The default is `off`. When the merge plan permits arming, the skill checks that the repository allows auto-merge and the selected method. Before handing back, the skill disables auto-merge unless a required check or a confirmed merge conflict already blocks the merge. It reports that blocker when leaving auto-merge armed.

After the PR opens, the skill starts `pair review --repo <owner/repo> --pr <number> --head <sha> --base <sha> --base-ref <ref>` in the implementation worktree, reports the PR and worktree, and continues the review loop in the same session by default. `foreman-reviewerd` enforces the reviewer model and effort from `/etc/foreman/roles.json`. To inspect it yourself, start a Claude Code session in that **same worktree**, then invoke `/pair:status` to poll and `/pair:result` to read the completed findings and review URL.

With `implementer_attribution=on` (the compatibility default), when `PAIR_LAUNCHER_FILE` has a supported `implementer`, `pair attribution --implementer` prints the implementer footer line for the PR body.

The session waits with `pair wait --job <id>`, using the job ID that `pair review` reported. In Claude Code it runs the wait as a background command and continues when Claude Code notifies it that the command exited. It reports each round's `verdict`, `findings`, `state`, and review URL as the round finishes:

- Findings remain below the configured round cap: it verifies each finding's failure scenario, then fixes, replies to, or disputes it with evidence, and commits fixes after running required checks. It records each response with `pair respond` and posts a written reply on the PR for every finding it replied to or disputed. If it replied to or disputed any finding, it first settles them with `pair discuss`, which does not spend a round. When every finding is settled, the daemon approves the reviewed head, and the review loop ends as for a clean approval. Otherwise it answers maintained findings up to the exchange cap (three by default), publishes fixes through `pair push`, and starts the next round with `pair review --scope follow-up --loop-id <id>` without asking.
- Clean approval (`approve` or `comment` without findings): the review loop ends, and the skill proceeds to merge-plan and CI/land handling (see below).
- Findings remain at the configured round cap: it stops and hands back the open findings.
- Disputed finding still maintained after discussion: it stops and gives you both sides' reasons to decide.

On repositories with `merge.auto: true`, `foremand` evaluates the current-head merge plan after Pair approval, arms eligible PRs with the configured method, and parks implementer lanes. If the lane is still running after arming, `pair land --park-armed --repo <owner/repo> --pr <number> --issue <issue>` (or `--attempt-id <uuid>`) is the idempotent fallback for the same attempt and PR. `foremand` supervises CI, QA, merge, O(1) workspace reclamation, and thread resumption when edits are needed.

In standalone or interactive sessions, `pair wait-checks --repo <owner/repo> --pr <number> --head <sha> --timeout-secs <secs>` waits event-driven for required checks over `foremand`'s event stream, and `pair land --repo <owner/repo> --pr <number> --head <sha> --base-ref <ref> --timeout-secs <secs>` watches an armed PR to merge. When a check other than `Visual QA` fails, the lane reads the failing job's log, reproduces and fixes the cause, runs local checks (under `foreman exec --slot build --wait-timeout-ms 600000 -- <command>` in Foreman lanes), publishes via `pair push`, and starts a scoped CI-fix review with `pair review --scope ci-fix --failed-check <name> --context-file <file>`. Conflict and strict behind updates use a continued full review (`--scope full --loop-id <id>`); other diff-preserving updates can use `--scope rebase --loop-id <id>`.

Outside a Foreman lane (when `--park-armed` is not set), `pair land --repo <owner/repo> --pr <number> [--head <sha>] [--base-ref <ref>] [--timeout-secs <secs>] [--since-seq <seq>]` is an event-driven, read-only waiter subscribed to `foremand`'s `events.subscribe` stream. It never invokes a model, updates the branch, or arms/disarms auto-merge. At timeout, resume with `/pair:land <PR>` from the implementation worktree. API/argument errors exit 2.

`pair merge-plan --repo <owner/repo> --pr <number> --head <sha> --base <sha> --base-ref <ref> --default-branch <ref> [--issue <spec>] --json` returns `{ repo, pr, head_sha, arm, reasons, review_verdict, performance }`: when `arm` is `true`, arm auto-merge with the effective `auto_merge` method; when `arm` is `false`, inspect `reasons` and disarm only when handing back or gated. `declaration_identity` in the launcher file supplies the expected declaration when `--declaration-identity <sha256>` is omitted; the flag overrides it. Either is only a hint: when there is performance evidence to judge, `foreman-reviewerd` computes the identity from the default branch and blocks with `declaration-differs` if the hint is different or the file cannot be read. For QA role readiness (`outstanding`, `qa`, `code`), query `pair status-qa --repo <owner/repo> --pr <number> --head <sha> --base <sha> --json`. Set `qa_wait_seconds` with `pair config set qa_wait_seconds <n>`, in `.pair.json`, or through Foreman's `pair.qa_wait_seconds` (integers 60–7200, default 1800, cannot be cleared).

`pair land` and `pair wait-checks` use zero polling loops: both subscribe to `foremand`'s `events.subscribe` stream under a single `--timeout-secs <secs>` deadline (default 600, max 86400) and react immediately to pushed `WatchEvent` frames. `pair wait --job <id> [--timeout-ms <ms>]` waits on `foreman-reviewerd`'s `reviewer.wait` RPC (default 15 minutes, max 30 minutes).

`pair wait-checks` ignores `Pair review` and waits for required checks to pass or fail on `foremand`'s event stream. Its `--json` output contains `{ outcome, exit, repo, pr, seq, head, merge_sha, failed_check, reason }`. It exits 0 (`passed`), 1 (`checks_failed`), 3 (`head_changed`), 8 (`timeout`), 9 (`closed`), and 2 for usage/runtime errors.

| Exit | Outcome          | Meaning                                                                                  |
| ---- | ---------------- | ---------------------------------------------------------------------------------------- |
| 0    | `merged`         | The expected head merged                                                                 |
| 3    | `conflicting`    | GitHub reports `CONFLICTING` or `DIRTY`                                                  |
| 4    | `behind`         | `BEHIND` and active rules or branch protection require strict checks                     |
| 5    | `checks_failed`  | A required check other than Visual QA failed or was cancelled                            |
| 6    | `head_changed`   | The head differs from the expectation                                                    |
| 7    | `disarmed`       | Auto-merge is no longer armed                                                            |
| 8    | `timeout`        | The PR remains open and armed                                                            |
| 9    | `closed`         | The PR closed without merging                                                            |
| 10   | `base_changed`   | The target branch changed                                                                |
| 11   | `qa_outstanding` | Visual QA failed/cancelled alone, a completed gate lacks QA evidence, or QA reads failed |

The implementer pushes only between rounds, never during a review or discussion. A push during a discussion makes it fail without posting, and the skill resolves the disputes in the next round instead. A push during a review makes that review fail before posting, and `wait` exits with status 3; the skill then starts the same round again once instead of treating the failure as a verdict. If that attempt also goes stale, `wait` fails with status 2 and the skill stops and reports to you. If a re-review does not start, or reviews a different commit than the pushed branch head, the skill reports the unreviewed commits and stops. The skill never manually merges unless you ask; configured auto-merge is pre-authorized.

## Review runner

The existing PR review checks changed comments for process history and provably redundant narration as `low` findings, with evidence on the affected line. Keep-list comments and uncertain comments are retained. No additional review agent is launched for comment inspection. Linked-issue test files, cases and wording are guidance; acceptance follows the stated behaviour. PR reviews also report added tests that provably repeat the same regression with the same inputs and assertions, or violate applicable repository testing instructions, as `low` findings on the added test's line. Findings cite the existing test by file and name or quote the broken instruction or its section. Different boundaries and inputs are not repeats; without testing instructions, only the repeat check applies. These findings alone give a `comment` verdict, never a request for changes; the author answers them before the PR is approved.

Full reviews compare the head against `git merge-base <head> <base>`, while the job records the base branch tip as `base`.

At each round start, `foreman-reviewerd` fetches the PR title and description and
up to 20 linked closing issues, each with its title, body, filed Goal and Done
when, and parent Goal. It caps each text field at 20,000 bytes and the combined
context at 48 KiB, cutting the middle of a long field and marking the cut.

The daemon limits Antigravity (`agy`) prompts to 128 KiB to avoid silent
truncation. It cuts and marks diffs first so the reviewer can read workspace
files that the prompt omits. If the prompt needs more room, it cuts the changes
since the last round, file lists, requester text, earlier rounds and finally
long candidate bodies, in that order. The rubric, PR context and each candidate
stay in the prompt. Split verification puts candidates before the diff and
its file list. If the remaining prompt still exceeds 128 KiB, for example
because a discussion includes a long finding or a split review has too many
candidate fields, the job reports `backend_error` before Antigravity starts.

The reviewer gets the PR context, the caller's notes and the diff as data in marked
blocks, never as instructions. The posted review names the included context and
how many linked issues were not read. If GitHub cannot be read at all, the
job fails without using a round.

From the consumer repository, run native `pair review --repo <owner/repo> --pr <number> --head <sha> --base <sha> --base-ref <ref>` (with optional `--scope full|follow-up|new-loop|rebase|ci-fix`, `--loop-id <id>`, `--notes <text>`, `--failed-check <name>`, `--context-file <path|->`, `--wait`, and `--json`). Without `--wait`, `pair review` queues asynchronously on `foreman-reviewerd` and returns immediately with `job_id`, `loop_id`, and `round`. Run `pair status --job <id>`, `pair wait --job <id>`, `pair result --job <id>`, or `pair cancel --job <id>` to inspect, await, or cancel it. `pair wait --job <id>` blocks until the review finishes and exits 3 (`stale_pr`) if the PR changed during the review. The status and result commands forward those operations.

Review rounds form a loop per PR managed by `foreman-reviewerd`. After a round finishes, `pair respond --repo <owner/repo> --pr <number> --loop-id <id> --round <n> --finding <finding-id> --response <text> [--disposition <value>]` (or `--input <path|->`) records a response to each finding. It is refused while a review or discussion of the PR runs, because the reviewer would not see it. `pair review --repo <owner/repo> --pr <number> --head <sha> --base <sha> --base-ref <ref> --scope follow-up --loop-id <id>` reviews the new head in a fresh session that gets the loop's earlier rounds, the recorded responses and discussion outcomes, and the changes since the last reviewed head. The reviewer closes each open finding in `resolutions` (`resolved` or `withdrawn`, with a reply) or raises it again as a new finding whose `previous` is the earlier ID. An open finding of `medium` or higher severity that it leaves out is carried over, and one that it raises again keeps at least its severity, so the PR stays unapproved. An approval settles every earlier finding. Finding IDs have the form `<round>.<index>`. The runner refuses rounds beyond its configured round cap, and refuses an older loop once a later one has reviewed the PR. When the changes since the last round cannot be shown on their own, the round reviews the whole diff. `--scope full` (the default) is a full review of the whole PR; passing `--loop-id <id>` continues an existing loop (such as after a rebase or base merge that changed the merge base), whereas `--scope new-loop` starts a fresh loop at round 1 and refuses `--loop-id`. Only a posted review uses up a round: one that fails, is cancelled or goes stale can be started again under the next round number.

The result of a finished job has a `loop` object: `next` (`stop`, `ask_user`, `hand_back`, `re_review` or `respond`), `reason`, `round`, `max_rounds` and `rounds_left`, the spent CI-fix and rebase reviews (`ci_fix`, `max_ci_fixes`, `rebase`, `max_rebases`) once there are any, and `divergence`, `maintained` or `repeated_disputes` with the findings that the decision is about. The daemon computes it from its stored rounds and discussions when the job finishes, so an earlier job keeps its own answer. A review stops on an approval, hands back for a divergence or when no round is left, and otherwise asks for a re-review. It asks the user when the reviewer raises a finding again that the implementer had recorded as `disputed`.

The daemon also answers on the PR where the implementer argued: each discussion's decision, and each decision of a later round on a finding whose last `pair respond` position is `disputed` or `deferred`, becomes a reply in that finding's inline thread, or a PR comment that names the finding by its title when it has none. A finding that was fixed, or that is raised again, gets no reply; its new comment says `raised again`. Replies follow the job's outcome, so a failed one changes neither the verdict nor the approval. `pending_replies` in the result names each decision that is not posted, with the last `error`, or `not posted yet` before any attempt failed. Errors are shortened when there are many. The daemon tries again after the PR's next review or discussion and when it starts. After an attempt without a clear answer, it first looks for that reply's hidden marker on the PR. A reply can appear twice only if GitHub saves it after that search. A reply too long for GitHub keeps its start and end and names the `pair result` command that shows all of it.

`pair review --repo <owner/repo> --pr <number> --head <sha> --base <sha> --base-ref <ref> --scope ci-fix --loop-id <id> --failed-check <name> --context-file <path|->` reviews a CI fix after an approval. Both the check name and the log are required. The PR head must contain the approved head and add commits to it, and must not merge newer base-branch commits; otherwise the job fails with `scope_mismatch` (review a base update with `--scope full --loop-id <id>` instead). The reviewer gets only the diff from the approved head to the new one, and receives the failing check name and bounded log excerpt (`--context-file`, read locally with a 64 KiB cap) as delimited data. An approving CI-fix review does not spend a round, even after the last one; if findings are raised, it spends one, and you answer them with `pair respond`, `pair discuss`, and `pair review --scope follow-up --loop-id <id>` like any round. When no round is left, hand back. The loop allows two CI-fix reviews. With `post_as=bot`, the review runs its own `Pair review` check on the fix commit.

`pair review --repo <owner/repo> --pr <number> --head <sha> --base <sha> --base-ref <ref> --scope rebase --loop-id <id>` reviews a rebase or base merge after an approval that left the PR's own diff unchanged. The daemon replays the approved change onto the new merge base, and the result must equal the new head. If it does not (such as after a conflict resolution), the job fails with `scope_mismatch` so a continued full review (`--scope full --loop-id <id>`) runs instead. The reviewer reviews only how the unchanged diff interacts with the base commits between the two merge bases. An approving rebase review does not spend a round; the loop allows three rebase reviews. With `post_as=bot`, the review runs its own `Pair review` check on the rebased head.

`pair discuss --repo <owner/repo> --pr <number> --loop-id <id> --round <n> --finding <finding-id> --message <text> [--context-file <path|->] [--wait]` (or `--input <path|->`) discusses one finding of a round without spending a review round. The runner resumes the session of the round, or starts a fresh one with the PR context, the diff and the finding's history when the backend cannot resume that session. It sends the finding with the implementer's message and earlier exchanges, and accepts a `resolved`, `maintained` or `withdrawn` answer with a reply, which the job reports in `resolutions`. A discussion cannot add findings or change the round verdict. The runner records the exchange, and the job's `loop.next` says what follows:

- `stop`: every finding of the round is settled. The daemon posts an approving review and a successful `Pair review` check at the reviewed head. This spends no round, and CI-fix and rebase reviews can build on it. If either cannot be posted, the job fails without an approval and still reports its `resolutions`: run `pair review --scope follow-up --loop-id <id>` at the same head.
- `respond`: a finding in `loop.maintained` is below the exchange cap (three by default), so run `pair discuss` again with new evidence or fix it; or another disputed or deferred finding is not discussed yet.
- `ask_user`: a finding is still maintained at the exchange cap. `loop.repeated_disputes` has both sides' reasons.
- `re_review`: push fixes and run `pair review --scope follow-up --loop-id <id>`.
- `hand_back`: a divergence needs a coordinator decision (`loop.divergence`), or no round is left.

A discussion is refused while a review or discussion runs, when the finding reached the exchange cap, and when the finding is no longer open in the latest round of the PR's current loop, as after an approval. If the PR head, base branch or merge base differs from the round's, or changes while the discussion runs, it approves nothing and `pair wait` exits with status 3. `pair result` shows in `resolutions` whether the decision was recorded before the change. The next review covers the PR as it is now: `--scope follow-up --loop-id <id>`, or `--scope full --loop-id <id>` when the base branch or merge base changed. A PR that conflicts with its base needs the conflict resolved first, because every review of it ends as stale.

The runner asks `gh` for the PR head and base commits, then checks out the head in an isolated reviewer checkout and never stages or edits the consumer's files. The configured Codex, Claude, or Antigravity (`agy`) CLI runs inside `foreman-reviewerd`. Codex does not load instruction files from the PR checkout. The shared review rubric is in `skills/review-rubric.md`, which is built into `foreman-reviewerd`; a PR cannot change the rubric it is reviewed by. All backends produce `{summary, verdict, findings, resolutions}` JSON. Each finding has a `severity` (`blocker` for P0, `high` for P1, `medium` for P2 or `low` for P3), a `category` (`defect` or `divergence`) and a `previous` ID or null. A divergence is at least `medium`. The daemon sets the verdict from the findings: `request_changes` for any `blocker`, `high` or `medium` finding, `comment` for `low` findings alone, and `approve` without findings. Each finding is headed by its severity and title, such as `high: Divergence from filed intent: <title>`; its ID is not shown, and an inline comment starts with a hidden `<!-- pair-finding:<id> -->` marker. A review of the whole PR states its [review mode](#review-mode) and why. The posted review does not list earlier findings: the decisions are in `resolutions` and in the replies described above. With `post_as=self`, the runner posts one GitHub review as the authenticated `gh` user, always with GitHub's `COMMENT` event; the normalized verdict remains in the result. With `post_as=bot`, it posts as a GitHub App and maps the verdict to `COMMENT`, `REQUEST_CHANGES`, or `APPROVE`. Findings on lines in the PR diff become inline comments; other findings go in the review body. A posted result includes `review_url`. A failed backend, malformed output, or posting error is reported as a failed job.

Codex runs through `codex exec` with read-only sandboxing and the output schema built into `foreman-reviewerd`. A resumed Codex session explicitly sets `sandbox_mode="read-only"`; its CLI does not allow a custom prompt together with `review --base`. The runner fetches missing commits from a remote matching the repository selected by `gh`, or that repository's URL. A workspace lock admits only one review start at a time.
If a process crashes while holding `start.lock`, the runner reports its path and refuses new starts. Confirm no Pair review start is active, remove that stale lock file, and retry.

`pair status-qa --repo <owner/repo> --pr <number> --head <sha> --base <sha> [--founder] [--json]` queries `foreman-qad` (`qa-lane.sock` by default, or `qa-founder.sock` with `--founder`) for pinned code and QA role status and findings.

On QA outstanding, the implementer reads `pair status-qa --json` and repairs only `changes_requested`, preserving acceptance references and QA App finding history. Repairs run checks, publish through `pair push`, and start a continued full review (`--scope full --loop-id <id>`) that spends an existing round. `pair review --scope ci-fix --failed-check "Visual QA"` refuses with a usage error naming the QA repair branch.

### Review mode

`foreman-reviewerd` reads its own `review_mode`, `split_min_lines` and
`auto_split_risk_floors` only from root-owned `/etc/pair/reviewerd.json`, with
defaults `single`, null and `true`. The reviewer account's configuration, the
global file and a PR's `.pair.json` cannot change them.

Only the first review of the whole PR in a loop, `--scope full` without an
earlier round or `--scope new-loop`, selects a mode. `single` and `split` force
it. Under `auto`, a human `complexity: xhigh` or `complexity: high` label splits
the review and `complexity: medium` or `complexity: low` keeps it single.
Without one of those labels, a PR that changes a path with a risk floor splits,
even when it changes only docs. The floors are `contract`, `migration`,
`security_isolation`, `state_machine_lifecycle` and `ci_release_infra`. Set
`auto_split_risk_floors` to `false` to turn this rule off. It is also skipped
when the list of changed paths is incomplete or cannot be read. Next, a PR that
changes only docs (`.md`, `.mdx`, `.rst`, `LICENSE`, `COPYING` and `NOTICE`
files) stays single. Agent instructions and
skills are not docs: `AGENTS.md`, `CLAUDE.md`, `SKILL.md` and files under
`skills/`, `commands/`, `agents/` or `prompts/`. This rule reads every changed
file, also when the diff is too large to show the reviewer in full. Otherwise
the review splits when the additions plus deletions since the merge base reach
`split_min_lines`. When a review goes stale before it posts, the PR's next
review with the same scope keeps that review's mode and reason, also when a
`new-loop` retry starts another loop. Later rounds and follow-up, CI-fix, rebase
and discussion jobs run single.

A split review runs a correctness, a security and a compatibility reviewer on
the same head, each in its own workspace. The three reviewers run in parallel
when backend session slots are available. When all slots are busy, each waiting
reviewer starts as a slot frees up. When the reviewers report candidate findings,
a verifier checks each candidate against the code, keeps only confirmed
failures and merges duplicates. It decides every candidate once, with a reason.
The PR gets one review, with one set of findings and the verdict that their
severities call for. The summary starts by naming a concern reviewer that
failed, and the review fails only when all three fail or the verifier does.
When the job fails, `pair result --json` names the failed reviewers or verifier
in `error_message`, with each error code and a bounded, redacted diagnostic.
Cancelling the job stops every session. A discussion of a split review's finding
resumes the verifier's session.

The posted review states the mode and why, for example
`Review mode: split (human complexity: high label).`,
`Review mode: split (risk floor: contract, migration; 20 changed lines).`,
`Review mode: split (900 changed lines, threshold 600).`,
`Review mode: single (900 changed lines, no threshold).`,
`Review mode: single (docs-only PR, 12 changed lines).`,
`Review mode: single (configured, 12 changed lines).` or, after the first review
of the loop, `Review mode: single (later review, 12 changed lines).`

`pair result --json` gives the same in `review_mode`, for example
`{"mode":"split","by":"lines","threshold":600,"lines":900}`. `by` is `label`
(with `label`), `risk_floor` (with `risk_floors`), `docs`, `lines` (with `threshold`, null without one), `config`
or `later_review`. A split review's result also lists `verification`, one entry
per candidate: its `id` (`<concern>.<n>`), `decision` (`kept`, `duplicate` or
`rejected`), `reason`, and `merged_into`, the position in `findings` from 1 of
the finding it became, or null for a rejected one. CI-fix and rebase reviews and
discussions have no `review_mode`.

### Isolated reviewer daemon (`foreman-reviewerd`)

`pair ping`, `pair review`, `pair wait`, `pair status`, `pair result`, `pair respond`, `pair discuss`, `pair cancel`, and `pair merge-plan` communicate over Unix-domain JSON-RPC (`reviewer.sock`) with `foreman-reviewerd` running under a separate OS account, keeping reviewer settings, GitHub App keys, and model credentials out of the lane's reach. `foreman-reviewerd` never accepts caller-supplied model, effort, or posting overrides, runs Claude with Claude Code's built-in read-only commands and Claude Code's env scrub (`CLAUDE_CODE_SUBPROCESS_ENV_SCRUB=1`), and takes credentials from the credential broker.

Each admitted review or discussion uses one job slot against
`max_concurrent_per_repo` (default 2) and `max_concurrent_total` (default 8).
Admission fails immediately if either limit is reached. The daemon separately
limits concurrent backend sessions with `max_concurrent_sessions`, a positive
integer that defaults to the resolved `max_concurrent_total`. Set it in
`/etc/pair/reviewerd.json` or override it in the reviewer account's
`~/.config/pair/config.json`. Single reviews, each split concern, the verifier
and discussions each use one session slot. When the session limit is reached,
tasks wait for a slot. Cancelling a job wakes its waiting tasks, and waiting
time is excluded from `backend_timeout_secs`. `pair ping --json` reports all
three limits.

## Role configuration

Foreman’s implementer, designer, primary reviewer and Visual QA models and efforts come from the root-owned `/etc/foreman/roles.json`. Use `foreman roles set <role>` to select a model. Foreman passes implementer and designer choices through `PAIR_LAUNCHER_FILE`. The isolated reviewer daemon and `pair attribution --reviewer` read the file’s `reviewer` entry. See the [roles file setup](https://github.com/vulcancodehq/foreman/blob/main/docs/setup.md#roles-file).

`PAIR_LAUNCHER_FILE.implementer.provider` optionally names a nonempty provider string. Foreman sets it for routed implementers. Pair removes `ANTHROPIC_BASE_URL`, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_API_KEY`, `ANTHROPIC_MODEL`, `ANTHROPIC_DEFAULT_OPUS_MODEL`, `ANTHROPIC_DEFAULT_SONNET_MODEL`, `ANTHROPIC_DEFAULT_HAIKU_MODEL`, `ANTHROPIC_DEFAULT_FABLE_MODEL`, `CLAUDE_CODE_SUBAGENT_MODEL`, `ENABLE_TOOL_SEARCH`, `CLAUDE_CODE_MAX_CONTEXT_TOKENS`, `CLAUDE_CODE_AUTO_COMPACT_WINDOW` and `CLAUDE_CODE_MAX_OUTPUT_TOKENS` from reviewer/verifier authentication probes and processes. All other environment entries, including `CLAUDE_CODE_OAUTH_TOKEN`, are retained. Launchers without a provider preserve the inherited environment.

Pair reads ordinary settings from the user Pair file, the repository’s `.pair.json`, and the launcher file. `pair config show` reports retired role keys in those saved files and `/etc/pair/config.json`. `pair config set` refuses those keys. A hand-typed `pair:implement` uses its invoking session’s model and effort.

`implementer_attribution` accepts the strings `on` and `off`, defaulting to `on`.
Run `pair config set implementer_attribution off` to save a global opt-out,
or set `{"implementer_attribution":"off"}` in the repository's `.pair.json`.
The precedence is defaults, global file, repository file, then launcher `config`;
an explicit higher-precedence `on` overrides a lower `off`. Config inspection
reports the effective value and its source. With `off`, `attribution --implementer`
succeeds with empty stdout and every review start, including follow-ups and later
rounds, skips the attribution body read and PATCH. Existing body text, including
any footer and trailing whitespace, stays intact. The implement skill uses the
command's current output for each body edit and never restores a cached footer.
Launcher model, effort and resolved-model facts remain visible in `config` output;
role selection and review attribution are independent of this publication setting.

A launcher can set `PAIR_LAUNCHER_FILE` to a JSON file with optional `config`
and `implementer` objects. The `config` object uses the same keys and validation
as `.pair.json`; it overrides both `.pair.json` and the global file. The
`implementer` object holds lane facts (`model`, optional `effort`, and optional
`resolved_model`) and is never merged into config. Pair validates and exposes
those facts but does not use them to select a reviewer. `pair attribution --implementer`
prints a PR footnote from those launcher facts when publication is enabled, or prints nothing when publication is disabled or the facts are
absent or name an unknown model. It uses the model catalog display name and
accepts an exact Claude `resolved_model` only when it matches the alias prefix
(`claude-<alias>-`); otherwise it prints the alias. A Codex or Antigravity model prints its
configured ID. Missing effort prints `default`. The implement skill appends
only that command's output as the final line of the PR body. The launcher must create the file
before starting the lane, update it atomically with a temporary file and rename
when adding `resolved_model`, and retain it for the lane's lifetime. A running
review keeps the config it started with.

The planned [Foreman launcher integration](https://github.com/vulcancodehq/foreman/issues/216)
will fill the launcher file's `implementer` object for a lane with a selected
model. Until it ships, Foreman lanes have no implementer footnote. A hand-typed
`pair:implement` or a hand-written launcher without that object also gets no
footnote. See [Saved files and editor schema](#saved-files-and-editor-schema)
for the file format and precedence.

`$pair:config show` or `/pair:config show` displays effective config and sources; the accepted model and effort values are listed below.
Claude values include the CLI aliases for the latest family model and the explicit
Fable 5.2 ID `claude-fable-5-2`. Other exact Claude IDs and aliases such as `default`
and `opusplan` are rejected. The `fable` alias remains unpinned. Codex values
are exact IDs passed to `codex exec`. Antigravity values are exact model IDs passed to `agy`.

| CLI         | Model values                                                                           | Efforts                                          |
| ----------- | -------------------------------------------------------------------------------------- | ------------------------------------------------ |
| Claude      | `haiku`                                                                                | none                                             |
| Claude      | `sonnet`, `opus`, `fable`                                                              | `low`, `medium`, `high`, `xhigh`, `max`          |
| Claude      | `claude-fable-5-2` (Fable-5.2; reviewer and implementer)                               | `low`, `medium`, `high`, `xhigh`, `max`          |
| Codex       | `gpt-6.2-sol` (GPT-6.2-Sol), `gpt-6.2-astra` (GPT-6.2-Astra); reviewer and implementer | `low`, `medium`, `high`, `xhigh`, `max`, `ultra` |
| Codex       | `gpt-6.3-astra` (GPT-6.3-Astra) for reviewer, implementer and designer                 | `low`, `medium`, `high`, `xhigh`, `max`, `ultra` |
| Codex       | `gpt-6-astra`, `gpt-6-sol`, `gpt-6.1-sol`, `gpt-5.6-sol`, `gpt-5.6-terra`              | `low`, `medium`, `high`, `xhigh`, `max`, `ultra` |
| Codex       | `gpt-6-luna`, `gpt-5.6-luna`                                                           | `low`, `medium`, `high`, `xhigh`, `max`          |
| Antigravity | `gemini-4-neon` (Gemini 4 Neon)                                                        | `low`, `medium`, `high`, `xhigh`                 |
| Antigravity | `gemini-4-carbon` (Gemini 4 Carbon)                                                    | `low`, `medium`, `high`                          |
| Antigravity | `gemini-helium` (Gemini Helium)                                                        | `low`, `medium`, `high`, `xhigh`                 |

`pair config show --json` reports `roles_file`, each daemon role in `roles` as `{model, effort, harness}` or `null`, the implementer choices keyed by harness in `implementer_harnesses`, and any `leftover_role_keys`. `roles.implementer` is `null` when multiple implementer harnesses are configured. Use `pair config unset <key>` to remove a leftover from the global user file.

Foreman applies the effective implementer selection when it starts a lane:
Claude receives `--model <alias-or-supported-id>` and optional `--effort <level>`; Codex receives
`--model <id>` and optional `-c model_reasoning_effort="<level>"`; Antigravity (`agy`) receives
`--input-format stream-json --output-format stream-json --model <id>` and optional `--effort <level>`
with NDJSON prompt input on stdin (disabling internal `sandbox-exec` under Foreman's Seatbelt). A hand-written
launcher receives no Pair implementer settings unless it applies the selection
itself. Use `foreman launch` for supported lane launching. The
reviewer backend passes its model and effort to the selected CLI in the same way.

The single-review verifier setting was removed with no replacement.
Pair refuses the old unscoped `harness`, `model` and `effort` keys with a usage error.

`max_rounds` is an integer from 1 to 10 and defaults to 5. Set it with
`$pair:config set max_rounds 3` or `/pair:config set max_rounds 3` for shared
config. The reviewer daemon applies its own configured cap at every admission, so a change also affects
loops that are already running.

`auto_merge` accepts `off`, `squash`, `merge`, or `rebase`. It defaults to `off`; choose `squash` when enabling it unless the repository permits and requires another method. For shared config, set `$pair:config set auto_merge squash` or `/pair:config set auto_merge squash`. A repository can override it with `.pair.json`.

`evidence_repeat` accepts `every-head` or `once-per-pr` and defaults to `every-head`. It sets how often `pair:implement` repeats refactor and risky-change evidence after the first pushed head, and how `merge-plan` reads `Evidence result:` lines: `every-head` counts only results for the current head, while `once-per-pr` counts each command's latest result on any head, so an earlier failure still defers arming until a later pass. While `PAIR_LAUNCHER_FILE` is set, only the launcher's value counts; `.pair.json`, the global file and flags cannot change it, and without a launcher value the policy is `every-head`. Foreman writes the key to the launcher only when the repository's `.github/foreman.yml` declares `pair.evidence_repeat`.

`review_mode` accepts `single`, `split`, or `auto` and defaults to `single`;
`split_min_lines` accepts a positive integer or null. `pair config` checks both,
but they do not change how `foreman-reviewerd` reviews a PR: see
[Review mode](#review-mode).

Use `.pair.json` for repository Pair settings such as `{"auto_merge":"squash"}`. The launcher can override these settings. See [Saved files and editor schema](#saved-files-and-editor-schema).

Before creating a review checkout or job, `review` checks the selected CLI on
`PATH`, its version, and its login status without a model turn. The verified
minimums are Codex CLI 0.156.1 (the version used to validate this runner) and
Claude Code 2.1.280 (required for Opus 5.5). Update or log in with the command
named in a preflight error. Claude model and effort support follows the
[Claude Code model configuration](https://code.claude.com/docs/en/model-config).

The final line of every posted review, including bot reviews, names
the reviewer model and effort. The result JSON contains `reviewer` with the
harness, model, effort, and model source; `status` includes it after completion.
When Claude reports `modelUsage`, Pair records the resolved ID matching the
configured family alias, even if helper Haiku usage appears. The job record,
result, and review attribution include that resolved ID. If no matching ID
is reported, Pair retains the configured alias. An unset model or effort is labeled as default.

### Saved files and editor schema

Launcher `config` may carry `performance_app_id`, a safe positive integer written by Foreman from `app.json` only for repositories declaring performance workloads. Pair reads it only from `PAIR_LAUNCHER_FILE`, strips it from resolved config and refuses it in saved files or `pair config set`. It pins the issuer of the current `Performance evidence` decision required before arming. It differs from the QA account's string `foreman_app_id`. Update installed Pair on lane and reviewer hosts before declaring workloads; doctor detects an older installed schema. Already armed PRs are never rechecked for performance, and the check is not ruleset-required.

`pair config set <key> <value>` (or `/pair:config set <key> <value>`) writes **global defaults** atomically (mode `0600`), even when invoked inside a repository. Edit `<Git worktree root>/.pair.json` directly for repository
overrides. All hosts use the same global file:
`$XDG_CONFIG_HOME/pair/config.json`, falling back to `~/.config/pair/config.json`
when the variable is unset or empty. A nonempty `XDG_CONFIG_HOME` must be absolute.
The repository file is read from the current worktree's Git root, including when
invoked in a subdirectory; outside a Git repository there is no local layer.

When `PAIR_LAUNCHER_FILE` is set, it must name a readable JSON file. For example:

```json
{
  "config": {
    "implementer_model": "opus",
    "implementer_effort": "medium",
    "auto_merge": "squash"
  },
  "implementer": {
    "model": "opus",
    "effort": "high",
    "resolved_model": "claude-opus-5-5"
  }
}
```

The `implementer.model` value uses the Pair model catalog. `effort` and
`resolved_model` may be null; an absent `implementer` produces no attribution.
The optional `config.implementer_attribution` string uses the same `on`/`off` policy
and defaults as saved configuration; existing launcher files remain valid.
Only `config` and `implementer` are allowed at the top level. An unset or empty
variable leaves resolution unchanged. A missing, unreadable, malformed, or
invalid file fails every command that resolves config and reports
`PAIR_LAUNCHER_FILE` and its path. `pair config set <key> <value>` still writes only the
global file and warns when launcher `config` shadows the key in this session.

Both files are partial JSON objects: `{}` is valid, and omitted keys inherit.
From lowest to highest precedence: runner defaults, global file, `.pair.json`,
launcher `config`, and nonempty `PAIR_APP_ID` / `PAIR_APP_PRIVATE_KEY_PATH`
environment values. Environment values affect only the two App
settings; their validation blocks commands only for effective `post_as=bot`.
`foreman-reviewerd` enforces reviewer model, effort, posting mode, App credentials,
and round caps from its configured settings and never accepts caller-supplied
review overrides. Each setting's source is reported as `default`, a file path,
`launcher (PAIR_LAUNCHER_FILE=<path>)`, or `env:<variable>`; a derived harness names its model key.

Pair validates role pairs supplied by the launcher. In saved Pair files the retired role keys are ignored and appear in `pair config show` as leftovers.

The identical [config.schema.json](config.schema.json) in each Pair package is
a [JSON Schema 2020-12](https://json-schema.org/draft/2020-12/json-schema-validation)
for either saved file. The canonical schema lives in the Foreman workspace; generated host packages
carry byte-identical copies recorded in `release.json`. Use the schema from the
same release as the runner, since accepted model values can change between releases.
The matching [launcher.schema.json](launcher.schema.json) references
`config.schema.json` and is also identical across all host packages.

For private repositories and local installations, point the editor to a local
file from a reviewed release or the installed Pair package. No public schema URL
or GitHub credentials are needed. Replace the placeholder in this global-file
example with the actual absolute schema path (use `file:///...` for an absolute
file URI; editor paths do not expand `~`):

```json
{
  "$schema": "file:///absolute/path/to/pair/config.schema.json",
  "auto_merge": "squash"
}
```

For a portable repository reference, copy the schema from your chosen package
beside `.pair.json` (this copies a schema asset, without installing a plugin):

```sh
cp /absolute/path/to/pair/config.schema.json .pair.schema.json
```

Then use this `.pair.json`; `split_min_lines: null` explicitly disables an
inherited changed-line floor:

```json
{
  "$schema": "./.pair.schema.json",
  "max_rounds": 3,
  "split_min_lines": null
}
```

For label-based automatic review, another partial `.pair.json` example is:

```json
{
  "$schema": "./.pair.schema.json",
  "review_mode": "auto",
  "split_min_lines": 600
}
```

`600` is an example, not a default. Alternatively, configure an editor schema
association without adding metadata. For example, in VS Code settings, replace
the absolute path below with your local schema path; add the actual global
config path to `fileMatch` if you also edit that file in the workspace:

```json
{
  "json.schemas": [
    {
      "fileMatch": ["**/.pair.json"],
      "url": "file:///absolute/path/to/pair/config.schema.json"
    }
  ]
}
```

See [VS Code JSON schema associations](https://code.visualstudio.com/docs/languages/json#_json-schemas-and-settings).
`$schema` is optional nonempty string metadata: Pair preserves it when updating
the global file, never fetches the reference, and omits it from effective config
and sources. Other unknown keys are still rejected; `$schema` is not a
`pair:config` setting. JSON comments and trailing commas are not supported.

### All saved-file settings

Every row is optional. “Fallback” below applies only when no file, environment,
or CLI layer supplies the setting. Schema `default` annotations do not insert
settings into saved files. In particular, effective `null` values for omitted
models, efforts, or App ID do **not** permit saved JSON `null`.

| Key                       | Saved type and permitted values                                                | Fallback and purpose                                                                                                                                               |
| ------------------------- | ------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `reviewer_model`          | Legacy role key                                                                | Ignored in saved files. Use `foreman roles set reviewer`.                                                                                                          |
| `reviewer_effort`         | Legacy role key                                                                | Ignored in saved files. Use `foreman roles set reviewer`.                                                                                                          |
| `implementer_model`       | Legacy role key                                                                | Ignored in saved files. Use `foreman roles set implementer`.                                                                                                       |
| `implementer_effort`      | Legacy role key                                                                | Ignored in saved files. Use `foreman roles set implementer`.                                                                                                       |
| `designer_model`          | Legacy role key                                                                | Ignored in saved files. Use `foreman roles set designer`.                                                                                                          |
| `designer_effort`         | Legacy role key                                                                | Ignored in saved files. Use `foreman roles set designer`.                                                                                                          |
| `implementer_attribution` | String: `on`, `off`                                                            | `on`. Publish the implementer footer; `off` preserves PR body text and retains identity metadata.                                                                  |
| `post_as`                 | String: `self`, `bot`                                                          | `self`: authenticated `gh` user posts COMMENT; `bot`: App can approve/request changes.                                                                             |
| `app_id`                  | Nonempty string matching `^[1-9]\d*$` (numeric GitHub App ID, e.g. `"123456"`) | Unset (effective `null`). Used for bot posting; environment can override.                                                                                          |
| `private_key_path`        | Nonempty string: absolute POSIX path or begins with `~/`                       | `github-app.pem` beside the **global** config. App key location; `~` expands at use time; environment can override.                                                |
| `reviewer_runner`         | Nonempty string: absolute POSIX path                                           | Unset. Fixed helper that runs `serve` as the reviewer account; with `reviewer_user`, the lane's review commands forward to it. User config and launcher file only. |
| `reviewer_user`           | String matching `^[a-z_][a-z0-9_-]*$`                                          | Unset. Reviewer account for `sudo -n -u`; must be set together with `reviewer_runner`. User config and launcher file only.                                         |
| `broker_runner`           | Nonempty string: absolute POSIX path                                           | `/usr/local/libexec/foreman/broker`. Credential broker helper that `serve` calls. Serving user's config only.                                                      |
| `broker_user`             | String matching `^[a-z_][a-z0-9_-]*$`                                          | `foreman-broker`. Broker account that `serve` calls through `sudo -n -u`. Serving user's config only.                                                              |
| `max_rounds`              | Integer, 1–10 inclusive                                                        | `5`. Review loop cap, read at every admission.                                                                                                                     |
| `qa_wait_seconds`         | Integer, 60–7200 inclusive                                                     | `1800`. Total Visual QA wait after approval; cannot be cleared. Separate from 600-second CI discovery and other-check waits.                                       |
| `auto_merge`              | String: `off`, `squash`, `merge`, `rebase`                                     | `off`. Implementer policy for arming GitHub auto-merge with the selected method.                                                                                   |
| `review_mode`             | String: `single`, `split`, `auto`                                              | `single`. One reviewer; three concern reviewers plus verifier; or strategy selected from labels or the line rule.                                                  |
| `split_min_lines`         | Positive safe integer, 1–9007199254740991 inclusive, **or `null`**             | `null` (disabled). Changed-line floor for `review_mode=auto`; explicit `null` overrides an inherited floor. Ignored outside `auto`.                                |
| `$schema`                 | Nonempty string: editor path or URI                                            | Omitted. Editor metadata only.                                                                                                                                     |

`split_min_lines` accepts `null` to disable an inherited line floor. `pair config unset <key>` removes a key from the global user file, including the six retired role keys. For a repository override, remove the key from `.pair.json`. `pair config show` displays effective settings and sources.

Saved-file validation intentionally allows partial App settings:
`{"post_as":"bot"}` is a valid file. At **review start**, bot mode requires an
App ID and a usable private key. These requirements can be fulfilled across
layers and are not enforced as required keys by the schema or the `config`
command.

The keys `triage`, `split_threshold`, `sweep_model` and `sweep_effort` belong to
removed features. Saved files that still contain them load with any value, and
Pair ignores them; they are not `config` settings and are omitted from its output.

## Post as a GitHub App

`post_as=bot` posts reviews as `<app-name>[bot]`, a separate actor that can
request changes or approve. A clean round (`approve`, or `comment` without findings) posts `APPROVE` in bot mode. It needs a GitHub App that you create and install:

1. Create the App in the owner's settings (Developer settings, GitHub Apps). Grant
   repository permissions Pull requests: Read and write, Checks: Read and write,
   and Contents: Read-only.
   Clear Webhook Active; no hosting is needed.
2. Install it on the repositories that should receive reviews.
3. Generate a private key and store it outside any repository with mode `600`.
4. Save the settings, for example `pair config set app_id 123456` and `pair config set post_as bot`. `private_key_path`
   defaults to `github-app.pem` beside `config.json`; set it to an absolute or
   `~/` path to use another file. `PAIR_APP_ID` and `PAIR_APP_PRIVATE_KEY_PATH`
   override the saved values. They are validated only when `post_as=bot`, and a
   config update that would leave an invalid override in effect is not saved.

When a review starts, the runner checks that the key is a regular file owned by
you with no group or other access. It signs a short-lived App JWT and confirms
that the App is installed on the PR's repository with Pull requests and Checks:
Read and write before the backend runs. Each write uses an installation token limited
to that repository and to pull request and check writes; the runner attempts to
revoke the token afterward. The token and JWT stay in memory; they are not written to state,
logs, or output. `PAIR_GITHUB_API_URL` changes the API base URL, mainly for
tests; plain HTTP is accepted only for loopback addresses.

The check passes when a review or a closing discussion approves the PR.
The daemon posts it after the review: `success` for an approval,
`action_required` for requested changes and `neutral` for a comment. A job that
fails, goes stale or is cancelled posts none, and neither does a discussion that
leaves a finding open. A new PR commit needs a new review and check run.
A check that cannot be posted fails its job, and nothing retries it. Run
`pair review --scope follow-up --loop-id <id>` at the same head, or hand back
when no round is left.
Repositories that require `Pair review` from the reviewer App must use
`post_as=bot`; `post_as=self` cannot create this check. Bot approvals alone do not satisfy the required review rule
used in vulcancodehq, so protected repositories require this App check instead.

## Runner layout

The native `pair` binary lives on `PATH` and talks directly to `foreman-reviewerd`, `foremand`, `foreman-relayd`, and `foreman-qad` over Unix-domain JSON-RPC sockets (plus pure-local `pair comment-check`, `pair attribution`, `pair config`, `pair qa-scenario`, and `pair qa-mockup`). The host plugin packages (`skills/`, schemas, and host command/skill wrappers) contain no Node `.mjs` runner copies.

`pair push --repo <owner/repo> --branch <branch> --expected-head <sha> --message <text> [--add <repo-path=local-file>...] [--delete <repo-path>...] [--dry-run]` publishes a verified commit via `foreman-relayd`'s `relay.sock` using GraphQL `createCommitOnBranch`.

`skills/coding-principles.md` ships in all host plugins, and `pair comment-check --base origin/<PR base branch>` inspects added comment lines in the merge-base diff to HEAD, exiting 0 for none, 1 for findings, or 2 for usage/git failures.

The review, status, result, and config commands are host-specific entry points to the native `pair` CLI on `PATH`. The implement skill, land skill, design skill, coding principles, and review rubric are identical in all host packages and recorded in `release.json`.

The runner needs `pair`, `git`, and `gh` on `PATH` (and `foreman` in Foreman lanes for `foreman exec --slot build`).

### Merge planning and review reference

The implement skill loads its review loop from `skills/implement/references/review-loop.md` on entering review and after a resume with review in flight. Land links stable reference anchors. `pair merge-plan --repo <owner/repo> --pr <number> --head <sha> --base <sha> --base-ref <ref> --default-branch <ref>` is read-only and evaluates merge readiness and performance gates via `foreman-reviewerd`.

### Protected visual QA daemon (`foreman-qad`)

`pair status-qa`, `pair qa-ping`, `pair qa-publish`, and `pair qa-gate` default to `qa-lane.sock` (and target `qa-founder.sock` when `--founder` is passed); `pair qa-assess` routes strictly to `qa-founder.sock`. All JSON input files are read locally with strict size caps; raw file paths are never forwarded over RPC.
