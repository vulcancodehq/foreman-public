# feat(reviewerd): keep follow-up reviews incremental

## What changed

A follow-up review inspects the changes since the last round, what they break and the callers they affect, and no longer reopens other accepted code when findings recur or the PR grows. A follow-up on an unchanged head only settles the open findings. When the changes since the last round cannot be shown, and in a continued full review, the reviewer still reviews the whole diff.

## Why

The automatic boundary audit asked for a review of the whole PR whenever two heads in a row had blocking findings in one file, which kept converging review loops going for more rounds.

## Decisions

The audit is deleted instead of getting a narrower trigger. The `oscillation` and `bloat` hand-backs still stop a loop that does not converge.
