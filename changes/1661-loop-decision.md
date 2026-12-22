# fix(reviewerd): tell the implementer the next step and approve a settled discussion

## What changed

- The result of a finished review or discussion has a `loop` object with `next`, `reason`, the round budget and the findings that the decision is about. `pair wait --json` and `pair result --json` print it.
- When a discussion settles the last open finding, the daemon posts an approving review and a successful `Pair review` check at the reviewed head. `pair merge-plan` accepts that approval, CI-fix and rebase reviews can build on it, and it spends no round.
- A discussion that fails after the reviewer answered still reports the reviewer's decision.
- `pair discuss` refuses a finding that is no longer open in the latest round of the PR's current loop.
- `pair respond` is refused while a review or discussion of the PR runs, because the reviewer would not see the response.
- The Pair documentation no longer promises rulings that settle a repeated divergence, or an extra round after one.

## Why

The Rust reviewer left lanes to guess the next step, and a settled discussion needed another review round before the PR could merge.

## Decisions

- The daemon decides once, when the job finishes, so an earlier job keeps its own answer.
- `loop.rounds_left` is new. Round numbers also count failed jobs and approving CI-fix and rebase reviews, so they cannot say whether another review is allowed.
- The closing approval is recorded on its discussion job. The round keeps its own verdict, and the database needs no migration.
- An older advisory finding that a later review left out does not block a closing approval, as it does not block an approving review.
