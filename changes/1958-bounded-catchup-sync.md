# fix(sync): bound catch-up staleness and recover unfinished work

## What changed

- A repository gets a full catch-up sync at least every 10 minutes, however many webhooks arrive. Syncs now run at `warn` host pressure and pause only at `critical`.
- A webhook delivery or sync that fails, is interrupted, or cannot read a PR's files or checks makes `foremand` sync the repository again after 15 seconds, then on a backoff of up to 5 minutes.
- That recovery, and the first sync after a restart, also settle the lanes of merged PRs and recheck open PRs for conflicts, even when GitHub reports no change.
- A push to the default branch applies a changed `.github/foreman.yml` at once. If the file was deleted, the old configuration stops applying.
- Up to four repositories sync at once, and a slow one no longer holds up the others, including at startup.
- Each sync logs what it found that no webhook had reported, by kind.

## Why

Any webhook postponed the sweep, so a busy repository could go without a full sync indefinitely. Any elevated host pressure stopped sweeps completely. A delivery that failed after storing its row was never finished, because later syncs saw no change.

## Decisions

- The 10-minute limit takes effect at 585 seconds, because waiting for one more 15-second tick could pass it.
- A failure that arrives during a sync is not settled by that sync.
- A `404` for `.github/foreman.yml` removes only a configuration that was read from GitHub, and only once the default branch is known to exist. Any other failed read keeps it.
- If the default branch moves while conflict checks run, their results are dropped and the repository owes a recovery.
- A repository without a mirror owes no recovery for the conflict checks it cannot run. A commit missing from an existing mirror does.
- Conflict checks use the stored base branch of a PR that the daemon has not seen since it started, so a restart does not check a PR for another branch against the default branch.
- A PR file list with an incomplete entry, and a commit-status read that GitHub denies, count as failed reads. A denied status read used to be skipped, so a sync now fails until the App has the `statuses` read permission that `docs/setup.md` asks for. A file list that reaches GitHub's 3,000-file limit is not a failure, because reading it again cannot complete it.
