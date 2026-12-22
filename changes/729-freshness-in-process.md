# test(freshness): inject retry sleep into live snapshot coverage

## What changed

Run snapshot, file and comparison fetches in process with injected sleep and execution, preserving fault injection and outcome assertions. Share the mock program between in-process execution and CLI wiring cases. Keep CLI wiring cases and remove the temporary snapshot test timeout.

## Why

Real retry backoff made this single test consume about 99 seconds of the shared suite.
