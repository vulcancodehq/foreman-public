# fix(reviewerd): answer each decision in its finding's thread

## What changed

- Each reviewer decision on an earlier finding, from a later round or a discussion, is posted as a reply in the finding's inline thread, or as a PR comment when the finding has none.
- `pending_replies` in the result names each decision that could not be posted, with the error. The daemon tries again after the PR's next job and when it starts.
- A review that fails after it was posted still reports its findings and decisions.

## Why

The author could not see on GitHub why a finding was closed or kept.

## Decisions

- A job's outcome is stored before its replies are posted, so a failed reply cannot change a verdict or lose an approval. Cancelling the job or not waiting for it does not stop a reply either.
- Pending replies are stored with the decision, in the job's result. The database needs no migration.
- Each comment carries a hidden marker with the decision's random ID, which nobody can know before the comment exists. Before it repeats an attempt that had no clear answer, the daemon looks for that marker, so a lost answer or a restart does not cause a second comment.
- A finding that is raised again gets no reply, because its new comment names the earlier one.
