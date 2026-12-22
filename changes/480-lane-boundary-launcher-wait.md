# test(lanes): wait for the launcher update in the lane boundary test

## What changed

Share the fake Claude harness between the existing boundary test and a new delayed-rename test. Poll the launcher every 10 ms for the resolved model, with a 10-second deadline and exit status 2 on timeout.

## Why

The fixed 80 ms delay could expire before the boundary finished persisting the launcher update on a loaded CI runner. Delaying launcher renames by 300 ms reproduces that stale read and verifies the harness waits for the update before reporting its result.
