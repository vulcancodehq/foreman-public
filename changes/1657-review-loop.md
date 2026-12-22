# fix(reviewerd): carry findings through the review loop and narrow scoped reviews

## What changed

A later review round gets the loop's earlier findings, the recorded responses and discussion outcomes, and the changes since the last reviewed head. The reviewer closes each open finding or raises it again. The posted review and `pair result` list the closed ones in `resolutions`, and a raised finding names the earlier one in `previous`.

CI-fix reviews see only the commits after the approved head. Rebase reviews see the unchanged PR diff and the base changes. Discussions ask about one finding, resume the Codex session of the round, and start a fresh session with the diff and the finding's history when that session is unavailable.

## Why

The Rust reviewer forgot its earlier findings between rounds, reviewed the whole PR again for a CI fix or rebase, and never captured a Codex session. A CI fix after an approval in the last round was refused.

## Decisions

- An open blocking finding that the reviewer leaves out is carried into the new round, so silence cannot approve it. An approval settles every earlier finding.
- CI-fix and rebase reviews need an approval as the loop's latest review. The daemon checks the Git history itself: a CI fix only adds commits to the approved head on the same merge base, and replaying the approved change onto the new merge base gives exactly the rebased head. Otherwise the job fails with `scope_mismatch`.
- A round is recorded before its review is posted, so a failed or interrupted publication cannot lose blocking findings that the author may have seen. Its approval does not count.
- An older loop cannot be continued once a later loop has reviewed the PR.
- Approving CI-fix and rebase reviews do not spend a round. A loop allows two CI-fix and three rebase reviews.
- Later rounds start a fresh session with the recorded history. Only discussions resume one.
- Stored rounds and results from earlier versions stay readable, and there is no migration.
