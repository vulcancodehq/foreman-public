# fix(coordinator): use single literal Bash calls in run sessions

## What changed

The coordinator skill directs each Foreman, gh, and git command to run in its own Bash call with literal arguments. It also directs lane checks through Foreman and GitHub state instead of process inspection. Its test checks the rules and rejects shell operators in prescribed command spans.

## Why

Chained commands and shell variables do not match the run session's allow-list, causing permission denials before the coordinator retries separately.

The first live startup after the initial merge also denied a `ps` call made to inspect a lane PID. Process inspection is outside the same allow-list.
