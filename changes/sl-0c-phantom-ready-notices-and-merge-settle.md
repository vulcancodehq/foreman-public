# fix(supervision): eliminate phantom became_ready, auto-ack recovered notices, and harden merge settlement

## What changed

- An issue closed by a default-branch merge no longer emits `became_ready` while GitHub has yet to close it. A newer open version of the issue, such as a reopen, emits the event. Merges into other branches hold nothing.
- When a failure recovers, its `main-ci-advisory` founder notices are acknowledged in the same transaction. Other notices stay open.
- `foreman reconcile` exits `0` when it lists only `info` and `health` notices.
- A merge webhook settles its lanes before it updates the mirror and the default branch, so a failure there no longer delays settlement.
- `foreman reconcile` without a goal reads lanes, pull requests and notices from one database snapshot.

## Why

Merged issues woke coordinators as if they were ready to launch, recovered advisories kept `reconcile` at exit `1`, and slow mirror work left merged lanes unsettled.

## Decisions

- A merge in the same second as the issue's last open version still holds the issue, because GitHub's times have a resolution of one second.
- A notice recorded by commit alone is acknowledged only by a main CI recovery. Release failures always carry a fingerprint.
