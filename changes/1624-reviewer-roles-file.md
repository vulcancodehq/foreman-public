# feat(reviewerd): select the reviewer from the roles file per job

## What changed

Pair resolves the primary reviewer at review and discussion admission. `pair ping` reports the roles file state and the next primary reviewer's settings.

## Why

Operators can change the reviewer with `foreman roles set reviewer` while the daemon stays live and admitted jobs finish with their selected profile.
