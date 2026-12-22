# fix(health): announce default-branch health and release results once

## What changed

- `foremand` no longer repeats a health or release result when its commit drops out of the five recent commits and comes back, also after a restart.
- A sync keeps the pushes and check results that webhooks recorded while it was reading GitHub. Before, it replaced them with its older copy.
- `release_changed` reports a passing release only when it ends an earlier release failure, once for each failure. While a newer release is unfinished or failed, an older one that passes, also by a rerun, ends nothing.
- When a rerun turns a failed commit green, `foremand` announces the recovery once. If a newer commit has already ended that failure, the rerun announces nothing. Contract §2 now says this.
- A pass ends only the failures it proves: every check that failed must now report `SUCCESS` from the same issuer. A skipped check proves nothing. The failure stays open for a later pass, and is not announced again if the commit fails once more before then. A rerun that leaves its own failure open also ends no older one.

## Why

On 21 December `foremand` announced the same commit as passed twice, 52 minutes apart. It forgot a result as soon as the commit left the list of recent commits, and a sync that finished late could put the old list back. It also announced every passing release, although contract §2 asks for one only when it ends a failure.

## Decisions

- The founder decided on 2026-12-22 that a rerun which turns a failed commit green is announced, because it tells the coordinator that `main` is healthy again.
- `foremand` remembers the results of the last 100 commits it has seen on the default branch, and which checks failed. They stay in the watch state it already saves, so there is no migration.
- The store tracks in memory what webhooks write while a sync reads GitHub. Those checks win over the fetched ones, even if they went back to an earlier value.
- If a push arrives during the read and GitHub's list has a different head, the list alone cannot show which is newer. `foremand` keeps the pushed order and reads GitHub again, up to three times in total.
- State saved by an older release has only a fingerprint of the checks that failed. The first sync after the upgrade finds them in the commits stored with that state, before it replaces those commits. If they are not there, later polls are searched whenever they show a new check. A recovery that the older release had announced is not repeated. A pass saved by that release counts only once its commit is in the list and passes again. Until then `foremand` neither hides a recovery nor forgets that the pass may have announced it.
- A commit that fails again after its failure had ended and a rerun had turned it green counts as a new failure and is announced again.
- `recovered` names the fingerprint announced with the failure, even if more checks failed on that commit later. A rerun that turns a commit green names that commit's own failure, not an older one.

## Known limits

- During the upgrade, the commit that had ended a failure may show no result, because it is being rerun or is out of the list. If another pass ends the failure first, that recovery is announced a second time.
- After the upgrade, a failure stays open without a recovery if its commit is no longer stored with the failed checks, more than 13 checks are reported, and a middle-sized part of them had failed. Small and nearly complete sets are found.
- If GitHub itself answers a sync with an older list, and no push arrived meanwhile, `foremand` stores it, because it cannot tell this from a branch that was reset. The next sync corrects the list, and no result is repeated.
- If a release failure leaves the five recent commits before a release proves its recovery, no recovery is announced.
