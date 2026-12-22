# feat(runner): report the 20 slowest tests

## What changed

Each test-runner process appends up to 20 individual tests, ordered by descending duration, after the TAP output. Each TAP comment includes the duration in milliseconds, file and test name. Suites are excluded and embedded line breaks are escaped.

## Why

Make new slow tests visible in Foreman, Pair and Workflow CI logs without adding a duration threshold or changing exit status.
