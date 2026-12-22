# fix(supervision): never re-arm a PR that was deliberately disarmed

## What changed

- After a person or `foreman disarm` switches off a PR's auto-merge, foremand no longer arms or merges the PR on its own while its head stays the same. This also holds for a disarm made while foremand was down.
- Arming the PR on GitHub, by its lane or with `foreman rearm --pr` ends the hold. So does the approval of a head that was pushed after the disarm.
- `foreman rearm` without `--pr` skips a disarmed PR and names the command that arms it.
- A `foreman rearm --dry-run` without `--pr` and without GitHub access no longer plans to arm PRs it could not check.
- If foremand cannot tell whether a disarm still applies, it leaves the PR disarmed.
- A PR that its own lane disarmed before handing it back is still armed after approval.

## Why

foremand arms a PR when Pair review passes, when the last required check passes and when Visual QA publishes a delegated pass. None of these looked at whether somebody had switched auto-merge off in the meantime, and an unwanted merge cannot be undone.

## Decisions

- One check guards every automatic path. It reads the latest arming event, the latest force-push and the head commit in the same GitHub read that already precedes arming.
- GitHub gives no push time for an ordinary push. A new head counts only if it was force-pushed or committed after the disarm.
- `foreman rearm` without `--pr` arms a newer head only after Pair review has passed on it.
- All lanes act as one GitHub App. A disarm counts as the lane's own only if the bot that opened the PR made it, and the stored lane events show that it fell in a run that ended by handing the PR back. If pruning may have removed part of that history, the PR stays disarmed. No new table is needed.
