# feat(foremand): add clean-checkpoint thread-reuse toggle for native resumes

## What changed

`foremand.yml` accepts `resume_thread_policy`. The default, `reuse_compatible`, continues the recorded conversation whenever the route is compatible, as before.

With `fresh_on_clean_checkpoint`, a lane that wakes for a conflict, a failed check or requested changes starts a new conversation if it has a pull request and its worktree is clean. The recorded thread, the harness resume arguments and `FOREMAN_RESUME_THREAD_ID` are cleared together. The account, attempt, skill and allocated resources stay the same. A worktree with uncommitted files, an unfinished Git operation, hidden index entries or a Git warning, a lane whose earlier process is still running, a lane without a pull request, and `manual`, `retry` and `stalled` resumes keep the conversation.

A resume that starts a new conversation on a lane with a pull request now tells the harness to compare the worktree with the published head, reread the issue, and check the review and CI state. This also applies when a route change ends the old conversation.

`foremand` logs the choice as `resume_context_mode`.

## Why

A new conversation at a published checkpoint may resolve findings better than a long, compacted one. The setting allows that comparison without a new lane state.

## Decisions

- The worktree inspection runs as the lane's own user, and inside a read-only Seatbelt profile when `seatbelt_write_fence` is on, because a lane controls its Git config and can plant a filter there.
- A local commit that differs from the pull request head does not block a new conversation. `pair push` creates commits through the GitHub API, so the heads normally differ. The prompt tells the harness to reconcile them.
