# Unattended hosts

`foreman-coordinatord` runs one repository without a coordinator session. It refines issues of a fixed goal, launches their lanes and hands approved pull requests to the founder. It never merges a pull request and never arms auto-merge.

A host that does not configure it is unaffected. `foreman upgrade` installs the binary and restarts the optional user unit `foreman-coordinatord.service` on Linux. It leaves a stopped unit stopped.

## Accounts

- The daemon runs as the founder account and starts no model as that account.
- Every model job runs as `judge.user`, normally `foreman-judge`, through `sudo -n -H -u <judge.user> -- /usr/bin/env`. The founder needs a `NOPASSWD` rule for `/usr/bin/env` as that account, and the daemon ends jobs through the same rule.
- Add `Defaults:<founder> !use_pty` to the sudoers file, for example on Ubuntu 24.04, which sets `use_pty`. With `use_pty`, `sudo` moves the job into another process group, and the daemon cannot end it.
- Give the judge account a model login in its own home. Give it no `sudo`, no GitHub or Telegram credentials and no access to the founder's home or the Foreman sockets.
- The judge reads a checkout in `judge.exchange_dir`, which the daemon pins to the default-branch commit. Create this directory for the founder with mode `0755`, outside `state_dir`.

## Configuration

`foreman-coordinatord --config <file> run` reads a YAML file that only the founder can access (mode `0600` or `0400`). Unknown keys are refused.

```yaml
repo: acme/app
goal_path: /home/founder/.config/foreman/goal.json
state_dir: /home/founder/.local/state/foreman-coordinatord
foremand_socket: /home/founder/.local/state/foreman/control/foremand.sock
reviewer_app_id: 123456
judge:
  user: foreman-judge
  home: /home/foreman-judge
  harness: claude
  model: opus
  effort: medium
  exchange_dir: /srv/foreman-judge
budgets:
  max_daily_wakes: 20
  max_wakes_per_issue: 8
  max_lane_attempts_per_issue: 2
  max_review_rounds: 8
  wake_timeout_secs: 1800
  max_lane_wall_secs: 14400
telegram:
  token_file: /home/founder/.config/foreman/telegram-token
  chat_id: 1000
```

Optional keys are `extra_required_checks`, `reviewer_socket`, `broker_socket`, `route` (`default`), `github_api_url`, `migration_paths`, `pr_only_protect_labels`, `heartbeat_secs` (`60`), `judge.command`, `fallback_judge`, `budgets.max_lint_repairs` (`2`, from `0` to `4`), `budgets.max_refine_rounds` (`2`, from `1` to `4`), `checks`, `notifier`, `telegram`, `telegram.api_url` and `telegram.alert_filter`. The token file needs mode `0600`.

`notifier` tells where alerts go. `kind: none` only records them, as does a file without `notifier` and `telegram`. Watch `open_holds` in `health.json` then. `kind: telegram` takes the keys of `telegram`, which is its alias. Only one of the two keys may be set. `alert_filter` lists the only [statuses](#alerts) to send. An alert that is not meant to be sent counts as delivered when it is raised, so a later change of the notifier does not send it. An alert that already waited for a retry keeps waiting, and counts in `undelivered_alerts`, until a notifier sends its status.

```yaml
notifier:
  kind: telegram
  token_file: /home/founder/.config/foreman/telegram-token
  chat_id: 1000
  alert_filter: [needs_decision, budget_exhausted, emergency_stop]
```

`fallback_judge` names a second model for refinements. It takes `harness` (`claude` or `codex`), `model`, and optionally `effort` and an absolute `command`. It runs as `judge.user` with the same home, checkout and time limit, so it needs no other `sudo` rule, but that account needs a login for it.

```yaml
fallback_judge:
  harness: codex
  model: gpt-6.3-astra
  effort: high
```

`extra_required_checks` lists check runs that must also pass before a handoff, each with a unique `name` without control characters, the `app_id` of the GitHub App that must report it and a `pending_timeout_secs` from `1` to `86400`. `Pair review` is not allowed here, because `reviewer_app_id` already names its App.

```yaml
extra_required_checks:
  - name: Load test
    app_id: 654321
    pending_timeout_secs: 3600
```

One entry can set `cycles`. Its check must publish [receipts](#verification-cycles) in the `format` that the entry names. The lane then answers a proof that falls short, before the founder has to.

```yaml
extra_required_checks:
  - name: E2E Proof
    app_id: 654321
    pending_timeout_secs: 3600
    cycles:
      format: foreman_v1
      max_cycles: 3
      guidance_path: .github/foreman-e2e-cycle-guidance.md
```

- `format` is `foreman_v1` or `legacy_prospector_perf_v1`, the performance receipts of `M4 Perf Proof`. `perf_cycles` is a deprecated alias for the second one that takes only `max_cycles`. An entry cannot set both keys.
- The entry covers every track whose proofs use its check name and App, such as the cases `linux:*` and `tier3:*`. They share its `pending_timeout_secs`, so size it for the slowest track, up to `86400`. Use `7200` if macOS Tier 3 proofs build and verify in separate jobs. A longer timeout also delays the alert for a missing Linux smoke proof.
- `guidance_path` is optional: a clean path, relative to the repository, of at most 256 printable ASCII bytes. The drafter and the verifier read that file at the default-branch commit from the first refinement on. If it is missing there or is not a regular file, such as a symbolic link, the refinement is held with `corrupt_work` and no judge starts. After you correct the file, edit the issue body to queue the refinement again.

`max_cycles` is from `1` to `4`, with the first implementation, and defaults to `3`. Each further cycle resumes the lane once, so `max_lane_attempts_per_issue` must be at least `max_cycles`. Size `max_wakes_per_issue`, `max_daily_wakes` and `max_review_rounds` for all cycles too. `foremand` must be at least as new as the coordinator, because an older one refuses the fields that a cycle sends.

`checks` turns on [scheduled observation checks](#scheduled-checks). Without `enabled: true` the daemon reads none.

```yaml
checks:
  enabled: true
  founder_public_key: ed25519:<base64url>
  telemetry_snapshot_url: http://127.0.0.1:9000/snapshot
  max_daily_check_wakes: 4
  ready_poll_interval_secs: 300
```

- `founder_public_key` is the key that [`foreman check keygen`](commands.md#foreman-check) prints, as in `check_founder_public_key` of `foremand.yml`. It is required while the checks are enabled.
- `telemetry_snapshot_url` is the only URL that `telemetry` probes read. It may have no query and no fragment. Without it those checks wait until they expire.
- `max_daily_check_wakes` (`4`, from `1` to `100`) caps the judge jobs of checks. Each one also counts in `max_daily_wakes`, but never against an issue.
- `ready_poll_interval_secs` (`300`, from `1` to `3600`) is the time between two runs of the checks.
- `allow_issue_filing` (`false`) lets a failed check whose signed schedule says `on_fail: file_issue` [file a Bug](#scheduled-checks). It needs `filing_area`, such as `app`, and `filing_priority`, from `p0` to `p3`. Together with the optional `filing_milestone`, an open milestone, they apply where the `target_issue` of the check names none. `foremand` must be at least as new as the coordinator.

The goal file has the same access rules. `select` is a [goal](../contract/CONTRACT.md) expression that starts with `all`. It may not use `under`.

```json
{
  "version": 1,
  "select": {
    "all": [
      { "milestone": "v1.x System health" },
      { "type": "Bug" },
      { "label": "perf-regression" }
    ]
  },
  "allowed_issues": [12],
  "case_ids": ["store_listing_page"],
  "admission_check_url": "http://127.0.0.1:9000/episodes"
}
```

- `case_ids` is required. It admits only issues with the title `<case_title_prefix><case_id>` for a listed case.
- `case_title_prefix` is `Performance regression: ` by default. It takes 1 to 128 printable ASCII characters and may not be blank.
- `allowed_issues` limits a trial to these issues.
- `admission_check_url` receives `issue` and `case_id` as query parameters before a refinement, a refresh and a launch. It must answer `{"issue", "case_id", "active": true, "expires_at": <future Unix seconds>}`. Any other answer refuses the issue.

The goal needs `allowed_issues` with at least one issue, `admission_check_url`, or both.

## Start conditions

The daemon exits with an error unless all of these hold:

- No emergency stop awaits a reset.
- `foremand` reports `disable_auto_merge: true` and the relay confirms [PR-only mode](setup.md). Losing this state later stops admissions.
- The implementer and the reviewer use models of different families.
- `foreman-reviewerd` has a `pr_job_allowance` of at most `max_review_rounds`.

`pr_job_allowance` is an optional positive integer in the root-owned `/etc/pair/reviewerd.json`. It caps the reviews and discussions of one pull request, over every loop and reviewer. Without it only the limits of each loop apply.

## What it does

The daemon follows the events of `foremand` and derives the due work again after each one. It matches every issue with the goal itself. It escalates blockers and recovery work outside the goal and never starts them. A judge runs only for work that is new: the same issue revision, pull request head and reason is judged once.

- **Refinement.** One job drafts the lane specification, `foremand` previews it without a write, and a fresh job verifies the draft that passed. The daemon applies exactly the verified bytes to the revision that was verified.
  - A mechanical refusal, such as an invalid `## Foreman` block or a missing evidence plan, returns to the drafter before any verification. `max_lint_repairs` caps these repairs for each issue revision, also across passes and restarts.
  - Findings of the verifier and `Investigation:` questions, which the repository can answer, return to the drafter in a new round. `max_refine_rounds` caps the rounds, with the first draft.
  - A `Founder call:`, an unrecognized open question, a planned file that needs the founder and any other refusal go to the founder at once.
  - If the issue or the default branch moved, or `foremand` does not know the default-branch commit, the daemon drafts again in a later pass.
  - If a judge times out, cannot run or gives an unusable answer, the daemon drafts again after 5 minutes, then after 30 minutes, then after 2 hours. The schedule survives a restart. A fourth failure of the same issue revision raises `needs_decision`.
  - `fallback_judge` drafts and verifies the last round, and every round after a timeout or an unusable answer. If `max_refine_rounds` is `1`, it does every refinement.
  - Every draft needs 3 wakes left for the issue: for itself, its verification and one stopped lane. A verification needs 2. Otherwise the daemon raises `budget_exhausted` and leaves the issue revision, so a `max_wakes_per_issue` below `3` allows no refinement.
  - If the daily wakes are used up, the work continues on the next UTC day. A draft that waits for its verification or correction is kept, unless the default branch moves. A kept correction still obeys `max_lint_repairs` and `max_refine_rounds` if you lower them.
  - Stored work that the daemon cannot read raises `needs_decision` and starts no judge.
- **Launch.** One lane and one review can run at the same time. A launch without an answer is looked up in `foremand` before another one. A launch or resume that `foremand` refuses, for example under host pressure, spends no attempt and is tried again. A lane that runs longer than `max_lane_wall_secs` is stopped, also while GitHub fails or a judge runs.
- **Stopped lane.** A job decides whether a conflict, a failed check or requested changes justify a resume.
- **Handoff.** A pull request is ready when the trusted App's `Pair review` and the required checks pass on its head, `## Checks` has an `Evidence result:` line for that head without an open failure, and it is open, unarmed, free of conflicts and based on the default branch. The daemon reads the pull request again after the diff. An unsent `ready_for_founder` alert is dropped when its head is no longer ready or a lane works on the issue again.
- **Extra required checks.** They are read after `Pair review` and the required checks pass. A run of the same name from another App does not count. A check that fails or is skipped goes to the founder at once. One that is missing or still runs goes there after its `pending_timeout_secs`, counted from the first time the daemon saw it pending, also across restarts. A later run that passes ends the hold. If only extra required checks failed, the daemon does not wake the lane, and only the handoff raises an alert. If other checks failed too, the job for the stopped lane sees only those.
- **Verification cycles.** With `cycles`, the daemon acts on the receipt in the summary of the check run, never on its title. See [Verification cycles](#verification-cycles).
- **Armed pull request.** By default, any open pull request of the repository with auto-merge armed raises an alert and stops new work, and its lane is stopped. When `pr_only_protect_labels` is set, the daemon fails closed and protects every armed pull request matching a local or plausibly unbound lane, any same-repo linked issue carrying a protected label or admitted by the goal, and any armed pull request whose live closing-issue links are missing, stale, truncated or unreadable; unrelated armed pull requests with complete non-goal links are ignored. `emergency-stop` continues to inventory all armed open pull requests in the repository.

Planned files and the whole diff are compared with the `visual_qa` policy, `migration_paths` and added schema statements. A match, or a diff that cannot be read in full, goes to the founder. A patch with fewer lines than its file changed counts as not read in full.

A schema statement counts as changed if any of its lines is added or removed. It lasts until a `;` outside a dollar-quoted body, or until the end of the diff hunk, so other changes after a statement without `;` also go to the founder. GitHub shows only a few lines around a change. The daemon cannot recognize a changed line of inline SQL when the start of its statement lies above them. Keep schema statements in files that `migration_paths` covers.

The daemon does not try a refinement again after it gave up on it. To queue it again, edit the issue body, which makes a new revision. This also applies to refinements that an earlier release gave up on after one failure. The wakes of an issue count over all its revisions, so raise `max_wakes_per_issue` if they are used up.

Before you downgrade to a release without these retries, run `drain`, and wait until `open_judges` is `0`. An older release ignores the wait of a scheduled retry and drafts at once after `undrain`.

If a judge survives the attempt to end it, the daemon raises `circuit_breaker` and starts no other judge. A restart or an emergency stop tries to end it again.

## Verification cycles

A receipt counts only if it names this repository, pull request, issue and case, the current head and base commits, and the conclusion of its check run.

A `foreman_v1` receipt is one HTML comment that ends the summary:

```text
<!-- foreman-verify-receipt:v1
{"schema_version":1,"repo":"acme/app","pr":40,"issue":12,"case_id":"linux:smoke","base_sha":"<sha>","head_sha":"<sha>","run_id":"e2e-run-1","conclusion":"failure","outcome":"resume","reason_code":"assertion_failed","evidence":{"failed_assertions":["..."]}}
-->
```

`run_id` has 1 to 64 letters, digits, `_` or `-`, and `reason_code` the same in lowercase. `outcome` is a string. `evidence` is optional JSON of at most 4,096 bytes and 16 nested levels, which the judges see. The conclusion and `outcome` decide what follows. Any other pair makes the receipt unreadable, so it is held with `extra_check_failed`:

| Conclusion                                     | Outcome      | Effect                                                      |
| ---------------------------------------------- | ------------ | ----------------------------------------------------------- |
| `success`                                      | `pass`       | The check passes. It also ends an earlier hold.             |
| `failure`, `neutral`                           | `rescope`    | The specification is drafted again, then the lane resumes.  |
| `failure`                                      | `resume`     | The lane resumes with the present specification.            |
| `neutral`                                      | `stale_base` | Held once with `extra_check_stale_base`. Update the branch. |
| `neutral`                                      | `superseded` | Pending, until a replacement completes                      |
| `failure`, `neutral`, `cancelled`, `timed_out` | `hold`       | Held once with `extra_check_failed`                         |

In a `legacy_prospector_perf_v1` receipt, the conclusion and `reasonCode` decide:

| Conclusion | Reason                                                                  | Effect                                                      |
| ---------- | ----------------------------------------------------------------------- | ----------------------------------------------------------- |
| `success`  | `verified_improvement`                                                  | The check passes. It also ends an earlier hold.             |
| `failure`  | `no_improvement`                                                        | The specification is drafted again, then the lane resumes.  |
| `neutral`  | `partial_improvement`                                                   | The same                                                    |
| `failure`  | `regression`, `response_mismatch`, `arm_http_error`, `envelope_invalid` | The lane resumes with the present specification.            |
| `neutral`  | `stale_base`                                                            | Held once with `extra_check_stale_base`. Update the branch. |
| `neutral`  | `superseded`                                                            | Pending, until a replacement completes                      |
| any other  | any other                                                               | Held once with `extra_check_failed`                         |

- A run for another head, base, pull request, issue or case is pending too. `pending_timeout_secs` starts again for each head and base. A completed run without one readable receipt, with a summary over 8,192 bytes, or with a conclusion that its receipt contradicts is held with `extra_check_failed`. Such a run holds even if an older run of the head passed. Only a readable run for other facts gives way to an older run.
- A proof that is still pending after `pending_timeout_secs` is held with `extra_check_pending_timeout`. The time counts from when the daemon first saw the check pending for that pull request, base, head and check name, not from the start of the run.
- A moved `head_sha` or `base_sha` makes an earlier receipt obsolete, also one that passed. The automation that publishes the proofs must then run a replacement for the current pair. The daemon starts none. A replacement that completes with `success` and `pass` for the current pair ends the timeout hold, also after the timeout.
- A cycle starts only while new work may start or the daemon drains, on an open, unarmed pull request without conflicts whose `Pair review` and required checks pass, and only for a stopped lane of this daemon with an active episode. No other lane may run, and reviews must leave a slot free, also before the specification is drafted again. Conflicts, requested changes and other failed checks come first. Cycles come before launches and refinements.
- The drafter and the verifier see the measurements of all cycles and a bounded part of the diff. The draft is applied to the issue of the open pull request. If the head or the base moves meanwhile, nothing is applied, and no cycle is used. The refinement stays open until a newer proof of the pull request passes or calls for a cycle, or until the cycles end. A proof older than the last one never starts a cycle.
- The first implementation is cycle 1. The count goes up with the first proof of a head that a resumed lane pushed, never for another run of the same head.
- The cycles end with one alert if a proof falls short in the last cycle (`extra_check_cycles_exhausted`), if the lane stops without a new head or no lane can resume (`extra_check_failed`), if `foremand` refuses the resume, if a budget is used up, or for any reason that ends a refinement, such as a `Founder call:`. The daemon then waits for a new head or another run. Another run of a head whose refinement ended asks no judge again unless the issue body changed.

## Scheduled checks

The founder signs checks with [`foreman check schedule`](commands.md#foreman-check), and they stand as comments on the `observations_issue` of the repository. The daemon polls that issue, evaluates each check in its window and posts one result there through `foremand`. A check gives no authority over the goal: the observations issue and the control issue are never refined or launched.

- **Intake.** The daemon admits only schedules that the founder's key signed. It verifies each signature again before it runs a check, so a check that another key signed waits, with one alert, until you restore that key or cancel the check. An admitted check never changes: an edit or a deletion of its comment is only recorded. A signed cancellation is final, also after someone deletes it. The daemon reads all comments at its start, once a day and after a failure, and otherwise only what changed.
- **Suspension.** Nothing is admitted, evaluated or published while the observations issue is missing, closed, locked or without its marker, or while its comments cannot be read in full. The limit is 1,000 comments. You get one alert, and the checks go on once the issue can be read again.
- **Readiness.** A check waits while its source cannot be read, a condition of `ready_when` does not hold or an asserted metric is missing. A check run or a telemetry run must also have a known end at or after `not_before`. Only if `ready_when` names a `data_day` without `min_finish_at` may the end be missing. `deployed_before_start`, and `deployed_sha` for telemetry, need both `deployed_at` and `started_at`, and the deployment must come first. GitHub reports no deployment time, so a `github` check compares `deployed_sha` only with the commit of its target and never meets `deployed_before_start`. After its `deadline` the check expires without another read, and a read that ends later does not count.
- **Verdict.** The assertions alone decide. A metric of another type than its assertion gives `inconclusive`. With `judge_mode: always`, a judge then sees a check that passed, or a reminder that is due, and can only confirm it or change it to failed or `inconclusive`. A judge that fails gives `inconclusive`. One run asks at most one judge.
- **Delivery.** The result goes to the observations issue first, then a summary to the `target_issue` if the check passed with `on_pass: comment_issue`. Each is posted at most once. If the answer about a result is lost, the daemon reads all comments and posts it again only if it is not there. If the answer about a summary is lost, the daemon does not repeat it. A refused comment is tried again after 15 minutes. A failed check only raises an alert, unless it may file a Bug.
- **Filing.** A failed check files one Bug if its signed schedule says `on_fail: file_issue` and `checks.allow_issue_filing` is `true`. A failed telemetry read must first be confirmed by the read of the next run, without a judge. If that read passes, is not ready or cannot be made, nothing is filed. A telemetry failure that only a judge saw is not filed either.
  - **Duplicates.** The Bug carries the line `<!-- foreman-check-dedup:<check_id> -->`, and an open or closed issue with that line counts as already filed. With a `failure_key`, an open Bug is linked instead if its title is the goal's `case_title_prefix` and the key, or if it has the line `<!-- foreman-check-failure-key:<failure_key> -->`.
  - **Result.** The result waits for the filing and names the Bug as `filed_issue` or `linked_issue`.
  - **Refusals.** A proven refusal, also of a schedule that another key signed, is tried again after 15 minutes, at most three times in all. Then the result is posted without a Bug.
  - **Lost answers.** If the answer is lost or the daemon stops meanwhile, the daemon only looks for the Bug and never requests it again. If it finds none, or cannot search three times, the filing ends as `filing_uncertain`, and you have to look for the Bug.

`drain` starts no judge for a check, but every other check goes on. A paused plan stops none.

A `github` check reads these metrics:

| Target      | Metrics                                        |
| ----------- | ---------------------------------------------- |
| `pr`        | `state`, `open`, `merged`, `draft`, `head_sha` |
| `issue`     | `state`, `open`, `state_reason`                |
| `check_run` | `conclusion`, `app_id`, `head_sha`             |
| `commit`    | `sha`                                          |

A `telemetry` check sends `GET <telemetry_snapshot_url>?view=<view>`. The answer must be a JSON object of at most 256 KiB with these keys and no others:

```json
{
  "view": "checkout",
  "sampled_at": "2027-01-15T07:59:00Z",
  "started_at": "2027-01-15T07:00:00Z",
  "finish_at": "2027-01-15T07:40:00Z",
  "data_day": "2027-01-14",
  "deployed_sha": "0123456789abcdef0123456789abcdef01234567",
  "deployed_at": "2027-01-15T06:00:00Z",
  "metrics": { "p95_ms": 35.5, "is_complete": true }
}
```

Only `view`, `sampled_at` and `metrics` are always required, and `view` repeats the one that was asked for. Without the times that [readiness](#scheduled-checks) needs, the check waits. `metrics` holds at most 256 numbers, booleans or strings of at most 200 bytes. A sample from the future does not count. Otherwise it counts for a day, or for `max_sample_age_secs` if the check sets it. Alerts never hold a string from the endpoint.

A result holds no metric that the check does not assert. It records an asserted number or boolean exactly, and an asserted string only if it is a token: at most 64 characters that match `^[a-z0-9]+(?:[._-][a-z0-9]+)*$`. Any other string is left out. A compromised endpoint can still publish such a token, also one shaped like a domain, so Foreman shows tokens only in code spans, which GitHub does not link.

The result of a `github` or `telemetry` check also has a `sample`, which tells where the evidence came from. A reminder has none, nor has a check that expired.

| Field                                 | Recorded for                                              |
| ------------------------------------- | --------------------------------------------------------- |
| `sampled_at`                          | Every sample                                              |
| `started_at`, `finish_at`, `data_day` | Every sample that has them                                |
| `run_id`                              | A `check_run` target only: the ID of the GitHub check run |
| `deployed_sha`, `deployed_at`         | Telemetry only                                            |

Times have whole seconds. A `data_day` that is not a calendar date, a `deployed_sha` that is not 7 to 40 lowercase hexadecimal characters and an optional time outside the years 0 to 9999 are left out. The check waits if a time is not RFC 3339, `sampled_at` is outside those years, or the answer has an unknown key, which includes `run_id`.

## Alerts

Telegram messages hold only a status, an optional reason, a case ID, an issue number, a pull request number and a short commit SHA. The status is `ready_for_founder`, `needs_decision`, `budget_exhausted`, `circuit_breaker`, `pre_armed_pr_halted`, `emergency_stop`, `ui_qa_required`, `check_passed`, `check_reminder`, `check_failed_filed`, `check_needs_founder`, `check_expired` or `check_inconclusive`. The issue number of `check_failed_filed` is the new Bug.

The line `reason <word>` tells what raised the alert, with one word of a fixed list. It never holds text from a model, an issue, a log or a URL:

- **Refinement:** `founder_questions`, `investigation_questions`, `gated_touches`, `preview_refused`, `lint_repairs_exhausted`, `revisions_exhausted`, `judge_retries_exhausted`, `corrupt_work` and `apply_refused`.
- **Admission:** `outside_goal`, `episode_inactive`, `lane_block_missing`, `route_conflict`, `pr_only_policy` and `armed_pr`.
- **Budgets:** `wakes_exhausted`, `daily_wakes_exhausted`, `lane_attempts_exhausted`, `lane_wall_exceeded` and `review_rounds_exhausted`.
- **Lanes and judges:** `lane_no_pull_request`, `lane_stalled`, `resume_refused`, `judge_escalate`, `judge_fault` and `judge_still_running`.
- **Handoff:** `extra_check_failed`, `extra_check_pending_timeout`, `extra_check_stale_base`, `extra_check_cycles_exhausted`, `handoff_broken`, `handoff_held` and `gated_touches`.
- **Scheduled checks:** `check_failed`, `check_anchor_unavailable`, `check_read_failed`, `check_unverified`, `check_delivery_refused`, `check_delivery_uncertain`, `check_filing_refused`, `check_filing_uncertain` and `daily_wakes_exhausted`.

The questions and refusals behind a reason stay on the host. Read them with `inspect`.

Each alert is sent at most once. If a crash or a timeout leaves it unknown whether a message arrived, the daemon does not repeat it and counts it in `uncertain_alerts`.

## Control

Each command needs `--config <file>`.

| Command                             | Effect                                                                                       |
| ----------------------------------- | -------------------------------------------------------------------------------------------- |
| `status`                            | Prints the health of the running daemon.                                                     |
| `inspect [--issue <N>]`             | Prints why work of the running daemon ended or waits, for one issue or for all.              |
| `drain`                             | Starts nothing new. The active pull request can finish. The choice survives a restart.       |
| `undrain`                           | Starts new work again.                                                                       |
| `emergency-stop`                    | Stops everything and blocks the next start. It also works while the daemon does not run.     |
| `reset-emergency-stop --reconciled` | Allows the next start, after you resolved the failures in `<state_dir>/emergency-stop.lock`. |

`inspect` asks the running daemon over its control socket, which only the founder can use, and changes nothing. Its JSON has these parts:

- `mode`, `active_judge` and `admission_pause`. Its `reason` is `none`, `emergency_stopped`, `draining`, `pr_only_policy` (PR-only mode is not confirmed), `pre_armed_pr_halted` or `planner_paused` (`foremand` paused the plan). If several apply, it is the first in this order. The last three and `armed_pull_requests` tell what the last pass found. `armed_pull_requests_total` also counts armed pull requests that the list leaves out.
- `budgets`: the caps, the daily wakes, and the wakes and lane attempts that each issue used.
- `active_work` and `pending_extra_checks`: open refinements with their next retry, and extra required checks that are pending.
- `extra_check_cycles`: the [verification cycles](#verification-cycles) of each pull request, `active`, `done` after a passing proof or `failed` while held. `details` has the `cycle`, `max_cycles`, `phase`, `pending_proof`, `terminal_hold` and the `history` of measurements.
- `terminal_work`: refinements that the daemon gave up on and wakes that ended. `details` has the reason and at most 5 founder questions and 5 refusals of at most 300 bytes each; `truncated` tells if more was cut. Records of earlier releases have `details_available: false`.
- `recent_job_reservations`, `recent_handoffs`, `recent_alerts` and `no_pr_exits`, which are lanes that ended without a pull request. The `hold_reason` of a held handoff is the latest one, also if its only alert named another. It is `null` after a restart until the next pass.

- `checks`: the state of the [scheduled checks](#scheduled-checks). `anchor` tells if they are suspended and why, `daily_check_wakes` has the used wakes and the cap, `scheduled` has each check with its verdict, its `observed` values, its `sample`, its deliveries, the state of its `filing` and its `filed_issue` or `linked_issue`, and `anomalies` has the comments that were ignored. With `--issue`, `scheduled` has only the checks on or about that issue.

Lists of open work, issues and armed pull requests hold at most 100 rows, all others the newest 20.

An emergency stop cancels queued launches and reviews, stops lanes and the judge, and confirms that the lanes' capabilities are revoked. It then lists the pull requests that are armed. Open pull requests stay as they are.

Each step runs even if another one fails, also without a Telegram token or a readable database. The report and the interlock file list every failure, and the command then exits with status `1`. A running daemon stays stopped until you restart it, so `undrain` fails after an emergency stop.

The daemon writes `<state_dir>/health.json` after each pass and when a judge job starts or ends, at least every `heartbeat_secs` while no job runs. Watch it from outside the daemon:

- `loop_heartbeat_at` is the time of the last write. It does not change while a judge runs, so allow for `wake_timeout_secs`.
- `daemon_sync_age` and `oldest_undelivered_alert_age` are in seconds.
- `draining` and `emergency_stopped` give the mode.
- `wakes_today`, `open_judges`, `open_lanes`, `undelivered_alerts` and `uncertain_alerts` are counters.
- `open_holds` counts the issues that wait for you, whatever the notifier sends, and one more for an emergency stop. An issue counts while its handoff is held, or after a `needs_decision`, `budget_exhausted` or `ui_qa_required` alert until a later judge, lane or ready pull request. An issue that you close without one of these still counts. An issue that waits again for the same reason counts again, although its alert is not repeated. An alert that an earlier release raised, before this counter existed, counts only if the daemon meets the same refusal again. A broken handoff does not count, because its lane may still fix it.
- `active_judge` is present only while a judge job is open. It has the `role` (`drafter`, `verifier`, `wake` or `observation_judge`) and the `issue`. It stays if the judge may still run after its job failed.
- `checks` sums up the scheduled checks: `enabled`, `anchor_suspended`, the counters `pending`, `completed`, `cancelled`, `check_wakes_today`, `uncertain_deliveries` and `filing_uncertain`, and the times `last_poll_at` and `last_full_scan_at`.

## Host observer

`vps-observe` lets an unprivileged account read the state of a host and of its Foreman guests. It runs as root, changes nothing and projects every answer to fixed fields. `foreman upgrade` does not install it. The bundle has it in `share/foreman/libexec/`:

```sh
sudo install -o root -g root -m 0755 <prefix>/share/foreman/libexec/vps-observe /usr/local/libexec/vps-observe
```

The sudoers file allows it without arguments. `!use_pty` is needed where `use_pty` is set, for example on Ubuntu 24.04: otherwise `sudo` stands between the helper and its reader, and hides that the reader left.

```text
Defaults:vps-observer !use_pty
vps-observer ALL=(root) NOPASSWD: /usr/local/libexec/vps-observe ""
```

`/etc/vps-observe/host.json` lists the guests, units and containers that a request can name. Deploy it before you install or upgrade `vps-observe`: if the file is missing, unsafe or invalid, every request fails with `host_config_unavailable`. The file (mode `0644` or `0600`) and its directory must belong to root and be writable only by root:

```json
{
  "version": 1,
  "default_target": "main",
  "targets": {
    "main": { "guest": "main-foreman", "repo": "acme/app" },
    "e2e": {
      "guest": "e2e-foreman",
      "repo": "acme/e2e",
      "guest_cgroup": "/sys/fs/cgroup/machine.slice/e2e-foreman.service"
    }
  },
  "status_units": ["systemd-nspawn@main-foreman.service", "acme-backup.timer"],
  "log_units": ["foreman-tier4-viewer.service"],
  "docker": {
    "ci_prefix": "acme-ci-",
    "compose_prefix": "acme-monitoring-",
    "containers": [
      { "name": "acme-alert-bridge", "aliases": ["alert-bridge"] },
      { "name": "vmalert" }
    ]
  }
}
```

- `targets` maps a name to a `guest` and the only `repo` that is shown of it. A name has 1 to 64 lowercase letters, digits, `-` and `_`, with a letter or digit first. `guest_cgroup` is optional (default `/sys/fs/cgroup/machine.slice/systemd-nspawn@<guest>.service`). `default_target` must be one of the names.
- `unit-status` shows the `status_units`. `unit-logs` accepts only the `log_units`. Neither list includes the other.
- `docker` and each of its fields are optional. `docker-ps` shows the `containers` and those whose name starts with `ci_prefix`. A container is also found by its Compose name, `<compose_prefix><name>-1`, where an entry of `aliases` can stand for the name. `docker-logs` accepts only a `name`.

It reads one JSON object from stdin, up to the end of input: at most 4 KiB within 2 seconds, without duplicate or unknown keys. It prints one JSON object per line.

| `verb`                                                                               | Other fields                                         | Answer                                                                                |
| ------------------------------------------------------------------------------------ | ---------------------------------------------------- | ------------------------------------------------------------------------------------- |
| `docker-ps`, `unit-status`                                                           |                                                      | One summary                                                                           |
| `host-health`, `coord-health`, `foreman-status`, `foreman-lanes`, `foreman-sidecars` | `target`                                             | One summary                                                                           |
| `foreman-log-review`                                                                 | `job_id`, a lowercase UUID (v4), `target`            | `{"status", "capture_status", "records"}` with all stored output of a Pair review job |
| `foreman-log-qa`                                                                     | `assessment_id`, a lowercase UUID (v4), `target`     | The same for a Visual QA assessment                                                   |
| `foreman-events`                                                                     | `since` (`0`), `target`                              | Events after this sequence number, without prose                                      |
| `docker-logs`                                                                        | `container`, `tail` (`100`)                          | `{"stream", "text", "event"}` for each line, `event` if text is missing               |
| `unit-logs`                                                                          | `unit` (with its suffix, such as `.service`), `tail` | The same                                                                              |
| `foreman-log-lane`                                                                   | `attempt_id`, a lowercase UUID (v4), `target`        | Lane log records; messages of `foreman` itself have stream `command`                  |

`target` is optional and names one of the `targets` in `host.json`. Without it, the request reads `default_target`. The verbs for containers and units cover the whole host and refuse a `target`.

`foreman-sidecars` lists the review jobs and Visual QA assessments among the 50 newest telemetry records. Foreman data is limited to the `repo` of the target. `tail` is at most `200`. Text is redacted, freed of terminal controls and cut to 4 KiB. The `skill` of a lane is `pair:implement`, `pair:design`, `custom` or `null`. In `foreman-log-lane`, a `generation_start` record also has its known `role`, `harness` and `model`.

`docker-logs`, `unit-logs` and the `foreman-log-*` verbs print transcripts and are refused until `/etc/vps-observe/policy.json` grants them. The file and its directory must belong to root and be writable only by root. `targets` is optional, and `foreman_log_review` and `foreman_log_qa` are `false` if they are absent. All other keys at the top level are required:

```json
{
  "version": 1,
  "docker_logs": ["vmalert"],
  "unit_logs": ["foreman-tier4-viewer.service"],
  "foreman_log_lane": false,
  "foreman_log_review": false,
  "foreman_log_qa": false,
  "targets": {
    "e2e": {
      "foreman_log_lane": true,
      "foreman_log_review": true,
      "foreman_log_qa": false
    }
  }
}
```

The `foreman_log_*` keys at the top level apply only to `default_target`; no other target inherits them. An entry in `targets` grants the transcripts of that target, and a key that it leaves out is `false`. An entry for `default_target` replaces the keys at the top level.

`docker_logs` accepts the container names and `unit_logs` the `log_units` of `host.json`. A missing, unsafe or invalid file grants nothing, and so does one that names an unknown container, unit or target. Removing a grant ends its running transcripts within about a second.

In a `foreman-log-*` answer, a `stdout` record of Claude, Codex or Antigravity has its formatted lines in `display`, each with a `kind` and a `text`, and `null` as `text`. Without `display`, `text` and `event`, it only carried telemetry. Secrets are removed from the whole record before it is formatted.

Each target in `host.json` has one event stream slot and one lane log slot, and four more transcript slots are shared across the host by `docker-logs` and `unit-logs`. Eight more requests can wait for input, produce a summary or read a review or QA transcript. A request beyond these limits, or too soon after the last start in every free slot, fails with `busy`. Failures print `vps-observe: <code>: <message>` on stderr and exit with status `2`. If the reader leaves, the status is `0`.

## Pane bridge

`foreman-pane-bridge` shows running lanes, Pair review jobs and Visual QA assessments in read-only panes of `hc`, `herdr` or both. It works on any host with Foreman, changes nothing in Foreman and acknowledges no notice. The native tarball has it as `bin/foreman-pane-bridge`, and `foreman upgrade` and the Homebrew formula install it. Run it as the founder:

```sh
foreman-pane-bridge run --backend hc --backend herdr --parent "$HC_TERMINAL_ID"
```

On an unattended host, the observer account reads through `vps-observe` instead. The pane of the coordinator then shows the last reported health of `foreman-coordinatord`, the judge while one is open, and the tracked lanes, reviews and assessments. It prints this status when its terminal connects. After that, it prints a line only if the status changes in more than its ages, or if a lane, pull request, review or assessment of the repository starts, ends or needs attention:

```sh
foreman-pane-bridge run --source vps-observe --repo acme/app
```

This reads the `default_target` of the host. To show another target, run one more bridge with `--target` and the repository of that target. Each target gets its own event and lane log slots in `vps-observe`, and needs its own `--state-dir` so that no bridge uses the state or the panes of another:

```sh
foreman-pane-bridge run --source vps-observe --repo acme/e2e --target e2e --state-dir ~/.local/state/foreman-pane-bridge-e2e
```

| Flag                                                         | Meaning                                                                                                                                                                                     |
| ------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `--source`                                                   | `local` (default) or `vps-observe`                                                                                                                                                          |
| `--repo`                                                     | Show only this repository. Required with `--source vps-observe`: the `repo` of the target in `host.json`                                                                                    |
| `--target`                                                   | Target that `vps-observe` reads (default: the `default_target` of the host). Needs `--source vps-observe` and an explicit `--state-dir` that no other target uses                           |
| `--backend`                                                  | `hc` (default) or `herdr`; repeat it for both                                                                                                                                               |
| `--state-dir`                                                | Private directory for one bridge (default `$XDG_STATE_HOME/foreman-pane-bridge` or `~/.local/state/foreman-pane-bridge`; no default with `--target`)                                        |
| `--parent`                                                   | `hc` terminal to nest every pane under (default: the coordinator of the repository, see below)                                                                                              |
| `--hc-space`                                                 | Herdr Desktop space for top-level `hc` terminals without a parent (default: auto-detected for coordinator panes only)                                                                       |
| `--herdr-pane`, `--herdr-workspace`                          | Pane to split, or workspace for new tabs                                                                                                                                                    |
| `--coord-health-file`                                        | Read the coordinator's `health.json` directly; needs `--repo`                                                                                                                               |
| `--coord-health-interval-secs`, `--reconcile-interval-secs`  | Seconds between reads of the health (`12`) and of the lanes (`60`)                                                                                                                          |
| `--done-retention-secs`                                      | Seconds to keep finished (`done`) lane and sidecar panes open before closing them (`300`, 5 minutes; `0` closes immediately)                                                                |
| `--sidecar-interval-secs`                                    | Seconds between reads of the review jobs, the assessments and their transcripts (`12`)                                                                                                      |
| `--foreman-bin`, `--hc-bin`, `--herdr-bin`, `--follower-bin` | Absolute paths. By default the bridge looks beside itself, then in `~/.local/bin`, `/opt/homebrew/bin`, `/usr/local/bin` and `/usr/bin`, never in `PATH`. The follower is the bridge itself |
| `--sudo-bin`, `--vps-observe-bin`                            | Absolute paths (`/usr/bin/sudo`, `/usr/local/libexec/vps-observe`)                                                                                                                          |

Locally, the bridge reads review jobs and assessments from the sockets of `foreman-reviewerd` and `foreman-qad`, and accepts only the service account of each. `PAIR_REVIEWER_SOCKET`, `PAIR_REVIEWER_UID`, `PAIR_QA_FOUNDER_SOCKET` and `PAIR_QA_UID` replace these, as for `foreman logs`. A sidecar that is not installed is left out.

- Only a job that is queued or runs gets a new pane. The pane then shows how the job ends. A running job that is not listed for 10 minutes shows `not listed any more, outcome unknown`.
- The output of a review or an assessment appears after each model call ends, not while it runs. It is read a last time after the job ends.
- If the host policy refuses a transcript, its pane says so and shows only the state. The bridge asks for it again after a restart.

The bridge starts `foreman-pane-bridge follower` in each pane. A pane keeps the state of its lane or job:

- A pane of a finished lane or job (including cancelled or stale reviews) stays for 5 minutes by default (configurable with `--done-retention-secs`). A pane that needs the founder, or that shows a failure, stays until you close it, for at most 24 hours. Only the 10 newest panes of ended lanes and jobs stay; `state.json` keeps a summary of the last 50 that had to go.
- `PR #<N> armed` needs an event that says so. A lane that ended unseen shows `ended, outcome unknown`.
- The JSON records of Claude, Codex and Antigravity show as styled text: prose, one line for each tool call and the first lines of its result. A record gives at most 16 lines and 4 KiB, and tells how many lines it left out. Records that only carry telemetry show nothing. All other output stays as it is.
- Lines are free of terminal controls and cut to 4 KiB; only the bridge adds colors. A slow pane loses old lines and says how many.
- `herdr` has no `done` or `error` state. These show as `idle` with `done:` and as `blocked` with `ERROR:`.

In `hc`, a pane reports which logo Herdr Desktop shows for it: `claude`, `codex`, `antigravity`, `deepseek` or, if none of these is known, `foreman`. A DeepSeek model decides first, then the harness, then a native route (`claude`, `codex` or `agy`). The logo changes in place when a resume or another route changes the agent. `herdr` panes report only their role.

- A lane on a custom route shows `foreman` until the bridge reads the start of its current generation in the lane log. On an unattended host this is best effort: `vps-observe` follows one lane log at a time, and the host policy can disable transcripts. Native routes do not need the log.
- A review or an assessment needs a known harness or a DeepSeek model in its summary.

Herdr Desktop has no DeepSeek logo of its own. To add one, save an SVG as `~/.config/herdr-app/foreman-icons/deepseek.svg` and merge this entry into `~/.config/herdr-app/programs.json`. The icon path is relative to `~/.config/herdr-app`, and Herdr Desktop applies the edit at once. The bridge never writes there:

```json
{
  "programs": {
    "deepseek": { "name": "DeepSeek", "icon": "foreman-icons/deepseek.svg" }
  }
}
```

In `hc`, a pane is named after the first four letters or digits of the repository name (`repo` if it has none), what runs in it and the issue:

| Pane              | Name                              | Example            |
| ----------------- | --------------------------------- | ------------------ |
| Implementer lane  | `<repo4>-lane-<issue>`            | `pros-lane-3576`   |
| Designer          | `<repo4>-design-<issue>`          | `pros-design-3576` |
| Review            | `<repo4>-review-<issue>-<round>`  | `pros-review-7-2`  |
| Review discussion | `<repo4>-discuss-<issue>-<round>` | `pros-discuss-7-2` |
| Visual QA         | `<repo4>-qa-<issue>`              | `pros-qa-7`        |
| Coordinator       | `<repo4>-coord`                   | `pros-coord`       |

- A review, discussion or assessment takes the issue that its job records, or else the issue of the tracked lanes with its pull request, if they agree on one. Without an issue its name has `pr<pr>` instead, such as `pros-review-pr9-2`. Without a pull request too, only the role and the round remain: `pros-review-2` or `pros-qa`.
- If `hc` already has a terminal with that name, the bridge tries `-2` up to `-16` at the end, such as `pros-lane-3576-2`. If all 16 names are taken, the terminal gets no name. The bridge recognizes its terminals by their labels, never by their names.
- Names without a suffix have at most 29 bytes, so that every suffix fits the 32 bytes that `hc` allows. A longer issue or pull request number keeps only its last digits; the round is never cut.
- `hc` cannot rename a terminal. A lane that starts or resumes unseen therefore gets its pane and its log reader only when Foreman's lane list tells whether it is a designer, when that list cannot be read, or after 2 seconds.

Herdr Desktop hides an `hc` terminal that has neither a space nor a parent in one. The bridge therefore nests the pane of a lane, designer, review or assessment under the first of these that is live:

1. The terminal given with `--parent`. If it is gone, no pane is created.
2. The newest terminal of this machine with the label `foreman_coordinator=<owner>/<repo>`. `foreman bootstrap <repo> --startup` sets this label on the `hc` terminal that it runs in.
3. The bridge's own pane of the coordinator, if it shows one. The bridge reads the coordinator's health once before it creates any pane, so that this pane comes first.

Herdr Desktop shows a nested pane as a collapsible sub-agent of its parent in the **Agents** sidebar, under its own name and without a tab. Without a live parent or an explicit `--hc-space`, non-coordinator `hc` panes wait rather than opening top-level space tabs, and nest automatically if a coordinator becomes live while the lane or job is still running. Only a coordinator pane (or a pane with explicit `--hc-space`) becomes a top-level tab in a Herdr Desktop space. Each `hc` coordinator pane also sets its OSC 2 terminal title from its status title (for example, `app (acme)` or `e2e (acme)`), so multiple top-level coordinator tabs sharing one space remain distinguishable by repository in Herdr Desktop's **Agents** sidebar. For a coordinator pane without `--hc-space`, the bridge takes the space with a terminal whose `where` label or working directory names the repository, or else the only space there is. If several match equally well, or there are several and none matches, the pane gets no space.

The parent is chosen when a pane is created. For live non-coordinator `hc` panes without an explicit `--parent`, the bridge checks parent liveness and moves a pane (starting a replacement follower under the new parent before retiring the old terminal) when its coordinator parent ends or is removed, or when a newer live interactive coordinator for the same repository appears. Panes pinned with `--parent` never move. When no live coordinator exists, a pane moves to a top-level fallback only if `--hc-space` was given; otherwise it stays put rather than opening an unrequested top-level space tab. Because `hc` sets parentage only at creation, a moved pane starts empty rather than replaying earlier lines.

After a restart with the same `--source`, `--repo` and `--target`, the bridge shows the lanes and jobs it still tracks again. With another source, repository or target it starts without them.

In `hc`, the bridge removes only terminals whose labels prove that they are its own. In `herdr`, the follower replaces the shell of a new pane, and `herdr` removes the pane when the follower ends: when the lane expires, when the bridge stops or if you press Ctrl-C. The bridge never closes a `herdr` pane itself, and after a restart it creates new ones. If a follower does not start, or `herdr` gives no usable answer about a new pane, the pane can stay open as a shell that you can close. After three such attempts in a row, the bridge creates no more for that lane until it restarts.

It exits with status `0` on `SIGTERM`, `SIGINT` or `SIGHUP`, and with `2` on a failure.
