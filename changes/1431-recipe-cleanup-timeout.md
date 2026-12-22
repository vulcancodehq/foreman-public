# fix(pair): allow bounded service shutdown during recipe cleanup

## What changed

Visual QA recipe cleanup receives its full fixed cleanup allowance, 60 seconds by default, independent of time consumed by replay. Timeout diagnostics report the recipe command's elapsed time and limit. Stuck commands still fail cleanup and release owned resources.

## Why

The five-second cap could reject a healthy service shutdown after a successful replay. Command-specific timeout timing distinguishes that failure from recording reads and process teardown.
