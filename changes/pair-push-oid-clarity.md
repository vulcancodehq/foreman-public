# fix(pair): clarify that pair push returns a new remote oid distinct from local HEAD

## What changed

`pair push --help`, the Pair implement skill and the Claude host README state that `pair push` creates a new remote commit whose returned `oid` differs from local `git HEAD`, which stays unchanged. For the pushed commit, callers use that `oid` for `--head` (`pair review`, `pair merge-plan`), `Evidence result:` and `Evidence covers:`. Evidence runs on the base commit keep the base SHA. The command's flags, output and exit codes are unchanged.

## Why

Implementer lanes published through `pair push`, then recorded their local `git rev-parse HEAD` in `Evidence result:` lines, naming a commit that does not exist on the PR branch.
