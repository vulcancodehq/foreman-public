# feat(reviewerd): emit shadow oscillation warnings on consecutive substantive heads

## What changed

- The `loop` object of a review result has an optional `oscillation_warning`: `consecutive_heads`, `finding_ids`, `paths` and `reason`. It appears when a blocking finding of a whole-PR review raises one of the previous whole-PR review again, or hits the same place, and the two reviews had different heads.
- The reviewer job transcript gets an `oscillation_warning_shadow` event with the round and two counts, without paths.

## Why

Repeated fixes in one place can swap one defect for another. The warning measures how often that happens before any workflow acts on it.

## Decisions

- The warning is advice only. The next step, the verdict, the round limits and everything posted on GitHub stay the same.
- Findings that a review only carried over never count, and neither do findings that the reviewer withdrew, in any of the forms in which they were raised. A resolved finding counts, because a new blocker in the same place is the pattern to detect.
- The same place means the same file, however its path is spelled, and at most 20 lines apart.
- An approval ends the streak. Failed, `ci_fix` and `rebase` reviews are not counted, but a finding is traced through them. Reviews of one head in a row count once, and a return to an older counted head ends the streak.
- The transcript event is written only after the review is published.
- A warning that would make a result too large to read is left out, so it cannot fail a review.
