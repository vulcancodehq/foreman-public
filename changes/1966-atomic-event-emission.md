# fix(ingress): emit PR and pressure events atomically with recorded changes

## What changed

foremand now stores each of these six events in the same SQLite transaction as the pull request change it describes: `pr_head_changed`, `pr_base_changed`, `pr_conflict_detected`, `check_failed`, `checks_passed` and `review_changes_requested`. If the write fails or foremand stops, neither is stored, and the change is announced once when it is processed again.

That transaction also records the work the change requires: waking a parked lane, or arming an approved pull request. foremand clears the record when the work is done. What is still owed after a restart is settled once the repository's first sync attempt ends. A closed pull request, a problem that is gone, or a deliberate disarm cancels it.

If waking a lane or arming fails, the webhook or sync that caused it still succeeds, because the work stays recorded.

`host_pressure_changed` events that could not be written are kept and sent in order by a later poll, even if the pressure has changed back since.

## Why

The event was written after the change, in a second transaction, and nothing recorded the work that was still owed. If foremand stopped in between, or the second write failed, the change looked already handled. The event, the lane wake or the arming was then lost for good.

## Decisions

- The owed work is kept in the existing `repo_watch_state` table, in one row per repository with the key `follow-ups:<owner>/<repo>`. There is no migration. It is separate from the watch baseline because a repository that has not finished its first sync has no baseline, and creating one early would end its silent start.
- The same row keeps the name of each open pull request's base branch. The name used to be held only in memory, so a base change first seen by a sync after a restart was not announced.
- Arming that fails before GitHub decides, for example because the reviewer sidecar is down or the pull request cannot be read, stays owed until the repository's next catch-up. When GitHub refuses the arming itself, that is final, as before.
- A lane that admission declines to resume is not tried again, as before. A lane whose resume fails on storage or execution stays owed.
- The record of an owed wake lists the lanes already settled. A queued resume notice or an automatic resume commits together with that entry, so an interrupted wake never announces or resumes a lane twice, even if the lane is parked again.
- Every piece of owed work gets its own number, which is never reused. Finishing one can therefore not clear the same kind of work owed later, such as arming the next head.
- When arming parks a lane, the same transaction clears the arming owed for that pull request, so a lane resumed by hand afterwards is not parked again. A lane that parks itself leaves it owed.
- Unwritten pressure events are kept in memory until they are written, without a limit. They are lost if foremand stops first.
- The lane lifecycle model gains an invariant for owed arming and a mutation that reproduces the failure.
