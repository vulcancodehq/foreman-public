# fix(ingress): apply PR merges and updates using GitHub timestamps

## What changed

- `foremand` applies a merge event as soon as it arrives, whatever it last recorded for that PR. It emits `pr_merged` and settles the lane without waiting for a sync.
- After `foreman pr-close`, GitHub's `closed` event retires the PR's lane, even if a later event for that PR arrives first.
- `pr-close`, `pr-ready` and `disarm` now hold the PR's lock from reading it to recording the change, as `rearm` already did. A webhook that lands during the command is no longer overwritten.
- A delayed push event no longer replaces a newer head that `foremand` has already seen on GitHub, including one that `pr-ready`, `disarm`, `rearm` or post-approval arming confirmed. A push made after that point still applies, even if a later PR event arrives before it.
- `foremand` logs one `pull request event` line per processed event, with the PR, the action, when it arrived and the final outcome. A skipped out-of-date event also shows GitHub's time for the event and the time already stored.

## Why

`foremand` stamped a PR's row with its own clock when it recorded a check, a review or an arming change. A merge often follows its last check within a second or two, so GitHub's merge event looked older than the row and was skipped.

## Decisions

- A PR's `updated_at` holds only GitHub's time and never moves back. Recording a check or a review leaves it alone. Changes `foremand` makes store the time GitHub returns with its reply, so there are no extra requests.
- If GitHub's reply to a change has no valid time, the command reports an error instead of success.
- A PR first seen without a time is stored with time 0. An update without a time never replaces a dated row, except for a merge or a close that is already recorded.
- `foremand` remembers GitHub's latest time at which each open PR's stored head was known to be current, and nothing older moves that head. A command's own time counts only if GitHub's reply shows the same head. Otherwise the time of its read counts, so a push that lands during the command is kept. After a restart, the row's stored time is the starting point.
- A merge is final on GitHub, so a merge event always applies. The row keeps newer closing issues, auto-merge state and time.
- Catch-up sync skips PR updates older than the stored row, so a sync already in flight cannot briefly undo a newer change. Merges still apply.

## Known limits

- If a PR was closed without merging just before the upgrade, and the old version had stamped its row with a later local time, `foremand` keeps it open until GitHub next updates that PR. Merged PRs are not affected.
- If `foremand` restarts before a delayed push event arrives, and a later PR event was already applied, that push is skipped. The next catch-up sync or push stores the current head.
