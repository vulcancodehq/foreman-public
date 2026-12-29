---
name: foreman-coordinator
description: Supervise existing GitHub issues and implementer lanes.
argument-hint: "[--repo <owner/repo>] [--checkout <path>] [--afk] [--interactive] [goal selectors]"
---

# Foreman coordinator

<!-- host:claude -->

Read `$ARGUMENTS` or the invoking message if unsubstituted. Use Write for the argument file, Bash and Read for commands and files. Attach a Monitor to `foreman events <repo> --since <event_cursor> --json --wait-batch --max-wait-secs <wait>` with `timeout_ms` 1800000. During refinement the Monitor and each `Agent` wake the session concurrently, so a merge does not wait for a worker. Use Bash `run_in_background` for long commands.
<!-- /host -->
<!-- host:codex -->

Read after `$foreman-coordinator`. Use the native file editor for the argument file. Use a persistent `exec_command` for `foreman events <repo> --since <event_cursor> --json --wait-batch --max-wait-secs <wait>` and `write_stdin` for output. Follow [Active host](SKILL.md#active-host) in AFK. Other sessions read output between turns. During refinement alternate bounded waits on the reader and on `spawn_agent` workers. Tell the founder once that merge discovery waits up to that poll interval while a worker runs. Use persistent `exec_command` for long commands.
<!-- /host -->
<!-- host:agy -->

Read after `/foreman-coordinator`. Use `write_file`, `read_file` and direct `run_command` with `BypassSandbox: true` for `foreman` and `gh`, without shell wrappers or command substitution.

Run `foreman events <repo> --since <event_cursor> --json --wait-batch --max-wait-secs <wait>` with `WaitMsBeforeAsync: 500` and `IsDaemon: false`. End turns with one reader pending; reuse it on founder turns. A command or `invoke_subagent` exit wakes the session even in refinement, without polling, `sleep` or `schedule`.

Empty stdout is a heartbeat; keep `event_cursor`. Re-arm while the goal is active.
<!-- /host -->

Use the host's editor to write raw arguments verbatim to a new temporary file outside the checkout. Pass only its shell-quoted path.

First run `foreman context --skill coordinator --args-file <args-file> --json` in the session's working directory. Report and stop if `foreman` is missing from PATH.

Use `repo` and `checkout` as targets and quoted recovery `<overrides>`. Summarize them with `sources`, scope and availability from `args_raw`. `--afk` and `--interactive` are never forwarded to a foreman command. On context exit 1/2 or `invalid goal` report stderr and ask interactively or use [AFK escalation](references/afk-escalation.md#afk-escalation). For git use [Safe git reads](references/safe-git-reads.md#safe-git-reads).

## Active host

<!-- host:codex -->

Codex AFK startup requires a host that can keep a turn active through repeated output reads from a persistent command session. If that capability is unavailable, report that unattended AFK supervision is unsupported on this Codex host, offer `--interactive`, and end startup before authority readiness, event attachment, or lane launch.

After each wake, block on the stream in the same turn with the longest empty-poll wait permitted. Treat a quiet poll as a wake. Use a fresh scoped `plan` to establish goal completion and verify completed Epic closure through `foreman issue-write <repo> <epic> --close --completed-epic --dry-run --json`.
<!-- /host -->

Report a missing event interface once and end the session. Never invent a monitor tool.

Do not end the Codex AFK turn while the scoped goal is unfinished, unless the founder stops it or a real blocker is reported.

## Start and watch

### Startup reads

Run `foreman bootstrap <repo> --startup --json` in foreground with goal selectors. Repeat cancelled or empty reads. Save `event_cursor`, `status`, `plan`, `lanes`, `pr_attention`, `notices`, `rate_limits`, `sidecars`, and `broker`. Summarize `authority` roles, grants and boundaries. Never escalate calls covered repository-wide by a live role or grant. On daemon failure report failed checks and `remediation` from `foreman doctor --json`. Use `plan` for the first [launch pass](references/launch-and-refine.md#launch-once).

### Initial AFK readiness

Before AFK attachment or launch, check `readiness` and follow any [gap guidance](references/afk-readiness.md#initial-afk-readiness).

### Event stream lifecycle

Attach one [full-duplex](references/refine-once.md#full-duplex) reader from `event_cursor` with `<wait>` from [Bounded wait](references/refine-once.md#bounded-wait). Track the highest processed `seq` in NDJSON. On expiry or disconnect re-arm from it. First re-plan and reconcile, unless no event came and a quota `reset_unix` is ahead. On exit 2 run `foreman doctor --json`, report once and ask before retrying.

`foremand` owns sync, conflicts, lanes and governor accounting (`pressure`, `active_coding_lanes`, `build_slots`).

### Wake processing

At attachment use startup `actions`. On later batches and founder turns run `foreman reconcile <repo> --json` with goal selectors. Find notice messages by `notice_id` in `notices`. Read each `guide` and use its `command` when the guide calls for it. Stop at the first nonzero exit you cannot explain.

Handle [verified merges](references/playbooks.md#post-merge-supervision), then run the delegated-question pass, [Launch once](references/launch-and-refine.md#launch-once), and [Refine once](references/refine-once.md#refine-once). Keep supervising and report actions and blockers as they occur.

### Delegated-question pass

Follow [Delegated-question pass](references/delegated-question-pass.md#delegated-question-pass).

## Events

For a reported event use [Event judgement](references/events.md#events).

## Supervision playbooks

Use [Supervision playbooks](references/playbooks.md#supervision-playbooks).

## Durable writes and escalation

For authority and tracker writes use [Durable writes](references/durable-writes.md#durable-writes-and-escalation).

### AFK mode

AFK sets availability only. Never ask an interactive question under `--afk`. Never add `needs: human` on your own. For uncovered calls, founder steps or blockers use [AFK escalation](references/afk-escalation.md#afk-escalation).

## Background commands

Use the host's background interface for long calls. Act on exit JSON.
