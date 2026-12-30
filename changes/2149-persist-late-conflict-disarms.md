# fix(foremand): keep late-conflict disarms from raising alerts

## What changed

`foreman disarm --late-conflict` now stores the PR's head and the blocking issue before it switches auto-merge off on GitHub. While that head stands, the PR raises no `disarmed` or `clean-disarmed` alert. Alerts resume when the PR gets a new head, is armed again or closes, and when GitHub refuses the disarm.

## Why

Foreman kept no record of a late-conflict disarm, so PRs held on purpose raised false alerts and misleading founder notices.

## Decisions

- Markers live in `repo_watch_state` under `late-conflicts:<repo>`, so no migration is needed.
- Storing a pull request clears its outdated marker in the same transaction.
