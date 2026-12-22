# fix(visual): hold classified non-UI heads until Pair succeeds

## What changed

Visual QA now holds both UI and non-UI heads after classification when watch
passes `--await-pair-review`. The existing hold persists across watch restarts
and releases when every current-head Pair review check succeeds.

## Why

Non-UI heads repeatedly launched Visual QA while Pair review was pending or
unsuccessful, producing held results and coordinator wakeups without useful work.
