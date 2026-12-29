---
name: land
description: Park a Foreman lane as armed or resume an armed PR through landing, conflicts, review, and CI from its worktree.
---

Accept a PR number, `owner/repo#number`, or PR URL. Ask for the identifier if none was supplied. Read the consumer repository's applicable `AGENTS.md` and `CLAUDE.md` and resolve the PR with `gh`. Invoke the native `pair` binary on `PATH` for all Pair commands. Read this package's `../implement/SKILL.md` and its [review-loop reference](../implement/references/review-loop.md#wait-for-review) for the review, CI-fix, branch-update, hand-back, and reporting rules.

Run from the PR's implementation worktree. Report the worktree and the recorded `loop_id` and the latest job's `loop` (`round`, `max_rounds`, `rounds_left`). When a loop is recorded, continue it with `--loop-id <id>` without `--scope new-loop`. From another worktree there is no recorded loop: say that any needed review starts a new loop and loses the original round history and cap. Preserve other sessions' work and create a dedicated worktree under the repository's rules before editing if this checkout is not the PR's isolated branch.

Performance evidence is checked only before arming: an already armed PR is never rechecked or disarmed for performance by `pair merge-plan` or `pair land`.

Confirm the PR is open and auto-merge is armed. If already merged in a standalone session, report and perform authorized repository cleanup; in a Foreman lane, never run worktree removal — `foremand` reclaims merged workspaces. If closed or disarmed, report and stop without arming. Capture the current head and target branch as the expectations; compare them with the latest review approval when a recorded loop exists. If the head or target differs, report the external change and stop; do not adopt them or reset the loop.

### Foreman implementer lanes (Decoupled Lane Exit)

`foremand` parks eligible implementer lanes when it confirms auto-merge after Pair approval. If the lane is still running and the PR is armed, use the fallback:

```sh
pair land --park-armed --repo <owner/repo> --pr <number> --issue <issue>
```

(or pass `--attempt-id <uuid>` instead of `--issue <issue>`). This parks the lane over `foremand-lane.sock` and exits `0`. `foremand` refuses unless GitHub shows an open PR of the lane’s issue with auto-merge armed on its current head; if the PR has merged, it settles the lane and returns `merged`. It also succeeds if the daemon parked the same attempt for the same PR first. Finish at [Report](../implement/references/review-loop.md#report) and exit cleanly. `foremand` supervises CI, QA, merge, O(1) workspace reclamation, and thread resumption when code edits are needed.

### Standalone and interactive sessions

Outside a Foreman lane (when `--park-armed` is not set), run `pair merge-plan --repo <owner/repo> --pr <number> --head <sha> --base <sha> --base-ref <ref> --default-branch <ref> --json` to inspect `{arm, reasons, review_verdict, performance}` (and `pair status-qa --repo <owner/repo> --pr <number> --head <sha> --base <sha> --json` for QA/code role status) under [Implementation and publication](../implement/SKILL.md#implementation-and-publication), then watch the armed PR through `foremand`'s event stream:

```sh
pair land --repo <owner/repo> --pr <number> --head <sha> --base-ref <ref> --timeout-secs <secs> --json
```

Follow [Landing](../implement/references/review-loop.md#landing), keeping the same `--head` and `--base-ref` (and optional `--since-seq <seq>`) across timeout pieces. `pair land` is event-driven and read-only; it never arms or disarms auto-merge.

For a conflict (exit 3) or strict behind outcome (exit 4), verify the isolated branch is clean and its head matches the PR. Inspect `loop.rounds_left` before rebasing. Follow [CI and branch updates](../implement/references/review-loop.md#ci-and-branch-updates), publish via `pair push`, and request a continued full review with `pair review --repo <owner/repo> --pr <number> --head <sha> --base <sha> --base-ref <ref> --scope full --loop-id <id>`. Wait for the exact `job_id` with `pair wait --job <job-id>` and apply [the review loop](../implement/references/review-loop.md#wait-for-review) through findings, discussion, CI, and landing. Never push while review or discussion runs.

For `qa_outstanding` (exit 11), or a `qa` entry in `pair status-qa --json`'s `outstanding`, run `pair status-qa --repo <owner/repo> --pr <number> --head <sha> --base <sha> --json` and follow [QA repair](../implement/references/review-loop.md#qa-repair). Only `qa.state: changes_requested` authorizes repair and a continued full review within the existing round cap. Do not send `Visual QA` to CI reruns or `--scope ci-fix`.

For another required check failure (exit 5), follow the CI-fix branch only when this worktree has a recorded approval at the head. Otherwise start a full review to establish this worktree's loop and approval, then follow [the review loop](../implement/references/review-loop.md#wait-for-review).

Finish with [Report](../implement/references/review-loop.md#report): review URLs and resolutions, changes and commits pushed, CI results, landing outcome, auto-merge state, and any blocker. An external disarm never authorizes re-arming. Only re-arm after your own update under [Landing](../implement/references/review-loop.md#landing). After a confirmed merge in a standalone session, follow the consumer repository's cleanup instructions and return to the original checkout.

With `$FOREMAN_RESULT` set, also write one JSON object to that path before exiting. Only `outcome` is required, and no other outcome or cause is valid:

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

Omit fields that do not apply, and `cause` when merged. See [the field limits](../implement/references/findings.md#lane-result).
