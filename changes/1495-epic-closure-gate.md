# fix(issue-write): harden completed-Epic closure resolutions

## What changed

Production closure-review links now require a verification sub-issue labelled `needs: human` with complete label evidence. Future-dated observations are refused using the command's current UTC date. Merged-PR closure refuses Epics, including already-closed Epics. Indented continuation lines remain part of the preceding review item.

## Why

Implementation leaves and future observations did not establish production verification, and merged-PR closure bypassed the Epic gate. Continuations also caused valid review items to be refused.

## Decisions

Read child labels in the existing bounded closure query, fail closed on incomplete labels, and use the existing injected clock. Keep review freshness with the coordinator.
