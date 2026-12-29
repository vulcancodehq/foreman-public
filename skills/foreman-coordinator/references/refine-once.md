## Refine once

After the launch pass, after startup and every event batch, run `foreman refine <repo> --next --json` (passing the goal selectors when scoped). Pass the non-empty `--tried`, `--written` and `--in-progress` sets from [Full duplex](refine-once.md#full-duplex). Omit `--count` so freed slots backfill at once. Follow `next`, each candidate's `disposition` and `reasons`, and `complete`; ask the command again as candidates finish.

Urgent gates take precedence: a `disarm` and a founder message in the session. After handling an interruption, resume the same pass from its state. An exit 2 runtime failure of `foreman refine` stops the whole wake: run no further refine command, apply, or launch pass, except `complete` for each pending draft, which you drop unapplied.

When `next` first names a candidate in the session, open [Refinement candidates](refine-candidates.md#refinement-candidates) for candidate handling.

### Full duplex

Use one new private absolute `<state>` file per session, outside the checkout. These verbs belong to `foreman refine pass-state` and all take `--state <state> --repo <repo> --json`. Obey `refused`.

- Before each `foreman events` reader starts, run `arm-reader --handle <label> --cursor <event_cursor>` with a new label. When it ends, run `consume-reader` with that label and the highest `seq`. Never arm a second event reader while one is pending.
- Re-arm before waiting on workers. Wake on an event batch or a worker completion. Handle one at a time, and apply serially.
- On each event wake start a pass with `refresh-pass --open-written <issues>`, naming the `written` issues still open.
- Before any work on `next`, run `reserve --issues <issues>`. Never start a duplicate active draft for an in-progress issue.
- When a candidate ends, run `complete --issue <issue>`, with `--written` after a live write. Then ask `--next` again.

### Retries across wakes

Carry a failure count for each issue body revision across wakes. Charge only failures that a new draft can fix, such as a `revise` verdict or refused findings. Quota, timeouts and interruptions charge nothing. At the third, escalate only with `foreman alert <repo> --key refine:<issue>:<rev> --message <text> --json`, where `<rev>` is the current body revision. A `duplicate` was already reported. `--next` then passes over that revision while the alert is active: until the body changes or the alert expires after 30 days.

### Bounded wait

After the passes, take `<wait>` in seconds from the scoped plan, ignoring unrelated open PRs. Use the first case that applies:

- Active lanes: `600`.
- A quota `reset_unix` is ahead: the seconds until it, from `30` to `600`. A quiet wake before it only re-arms.
- Scoped `refinable` work that the latest `refine --next` for the same goal still lists in `candidates`, which omits exhausted revisions: `30`, doubled after each empty expiry up to `300`. An event or a live refinement write resets it.
- Anything else, including only exhausted drafts or ready work held outside `batch`: `600`.
