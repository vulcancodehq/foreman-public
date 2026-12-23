# fix(visual-qa): retry external read failures and bound default-branch lookup

## What changed

- A Visual QA pass that cannot read a pull request's changed files or evidence is retried. Until a retry succeeds, it publishes no `Visual QA classification` and leaves a passing `Visual QA` check in place.
- A failed or refused assessment of a default-branch commit is retried when its backoff ends, for that same commit. The charging rule and backoffs are the ones pull requests use.
- The search for the pull request behind a default-branch commit stops after GitHub has answered three times that there is none. A later merge webhook for that commit restarts it. A failed or incomplete answer is retried and does not count.
- `foreman-qad` reports an exhausted GitHub quota as `rate_limited`, with the time at which it resets. `foremand` waits until then and does not count the attempt as a failure. The watch feed shows the assessment as held, not failed.

## Why

A failed read was treated as "nothing there", so the pass succeeded with the wrong answer and nothing retried it. Nothing woke up for a default-branch retry, and a commit with no pull request behind it was looked up again every 60 seconds without limit.

## Decisions

- Each default-branch commit has one wake key, `DefaultQa { repo, sha }`, and its own lock. The state stays in memory, so after a restart only the branch's current commit is picked up again.
- A default-branch commit keeps the deadline of its last failed pass. An earlier wake, a push or a sync waits for it, so nothing runs before a quota resets. A merge webhook restarts the search only while the pull request is still unknown, and never before a quota reset.
- `foremand` keeps every default-branch commit that still owes a retry, and the last 256 settled ones. Settled history never cancels a retry or resets its attempt count.
- `null` for a file or directory is GitHub's answer that it does not exist. An answer that lacks a requested part, or contradicts what GitHub reported for the same commit, is a failed read. For example, a directory that its parent lists cannot be missing, and neither can a file that the comparison says was added or changed, nor a scenario directory that encloses it. A search counts as answered only when every listed pull request can be ruled out and there is no further page.
- An automatic pass on a pull request that turns out to touch UI paths is now withdrawn after its evidence has been read, not before.
- Evidence that is itself invalid or over the limits is not a failed read. A pull request still gets the `unknown` classification. A default-branch commit is settled with a warning, where it used to be read again on every sync.
- A file list that GitHub cut short, such as one for a very large pull request, still withdraws an automatic pass.
